//! Download manager: the list of downloads, the queue, and running them with
//! the engine. Front ends (the desktop app, later a background service)
//! drive it through [`Manager`].
//!
//! - Downloads wait in a queue; at most [`Settings::max_active`] run at once
//!   (a torrent that is only seeding doesn't count).
//! - The list and the settings are saved in a data folder and restored on
//!   start; downloads that were running are queued again and resume.
//! - Video streams (HLS, DASH) are downloads too, at the quality chosen.
//! - A [`Schedule`] can keep downloads to certain hours; one speed limit is
//!   shared by all of them; a proxy and site logins apply to every link.
//! - Besides the main queue, named [`Queue`]s each have their own hours,
//!   number at once and speed limit (within the one for all).
//! - Every method is synchronous and cheap, so a UI thread can call it; the
//!   work runs on the Tokio runtime handed to [`Manager::open`].

mod batch;
mod job;
mod meter;
mod moving;
mod playback;
mod schedule;
mod settings;
mod sort;
mod store;
mod track;
mod vault;

pub use batch::{expand_batch, MAX_BATCH};
pub use job::{
    AddRequest, Job, JobId, Kind, Live, MediaPick, Peer, Status, TorrentEntry, TorrentMeta,
};
pub use playback::Playback;
/// A site grab's rules, progress and scope.
pub use relay_engine::grab::{Progress as GrabProgress, Rules as GrabRules, Scope as GrabScope};
pub use relay_engine::media::{find_ffmpeg, AudioTrack, StreamKind, Variant, DENO};
/// The HTTP client library, for front ends that fetch something of their
/// own through [`Manager::client`].
pub use relay_engine::reqwest;
pub use relay_engine::reqwest::Url;
pub use relay_engine::{
    io_in_words, is_stream_type, is_stream_url, is_torrent, stream_name, unsupported_site,
    BrowserContext, Cookie, Found, FoundKind, Grabbed, GrabbedFile, Inspection, Login, MediaChoice,
    MediaInfo, Page, Peek, Quality, SourceStatus,
};
#[cfg(feature = "torrent")]
pub use relay_engine::{magnet_glance, torrent_glance, TorrentFile, TorrentGlance, TorrentInfo};
pub use schedule::{format_time, parse_time, Schedule};

/// The answer for a site's video when yt-dlp or Deno isn't there
/// ([`Manager::get_video_helpers`] fetches them).
pub const NEEDS_YTDLP: &str = "Videos on this site need yt-dlp and Deno, free helper programs.";
/// Touched when Relay's own yt-dlp was fetched or updated.
const YTDLP_STAMP: &str = "yt-dlp.updated";
pub use settings::{Queue, Settings, MAIN_QUEUE};
pub use sort::Category;
pub use store::{Damage, Damaged};
pub use vault::Vault;

use meter::Meter;
use percent_encoding::percent_decode_str;
use relay_engine::reqwest::Client;
use relay_engine::{
    download, plan, with_login, Checksum, ClientOptions, Early, Options, Outcome, Progress,
    Request, ServerLimits, SpeedLimit,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The file in the data folder with the connection limits of servers. The
/// command line uses the same one.
pub const SERVERS: &str = "servers.json";

/// Cheap to clone; all clones drive the same list.
#[derive(Clone)]
pub struct Manager {
    inner: Arc<Inner>,
}

struct Inner {
    rt: Handle,
    data_dir: PathBuf,
    damaged: Damaged,
    state: Mutex<State>,
    /// Bumped on every change, for front ends to redraw.
    changed: watch::Sender<u64>,
    /// Bumped each time the queue runs out (see [`Manager::queue_done`]).
    queue_done: watch::Sender<u64>,
    /// Shared by every web and video download.
    limit: Arc<SpeedLimit>,
    /// The connection limits of servers, kept from one download to the next.
    servers: Arc<ServerLimits>,
    /// Each named queue's own, within `limit`.
    queue_limits: Mutex<HashMap<u32, Arc<SpeedLimit>>>,
    /// Where passwords are kept, if not in the settings file.
    vault: Option<VaultWriter>,
    /// One fetch of yt-dlp and Deno at a time.
    helpers: tokio::sync::Mutex<()>,
    /// One fetch of ffmpeg at a time.
    ffmpeg: tokio::sync::Mutex<()>,
    /// Fetch them when a site's video needs them (see
    /// [`Manager::fetch_video_helpers_when_needed`]).
    auto_helpers: std::sync::atomic::AtomicBool,
    /// Pages yt-dlp read lately, or is reading: the browser's menu, the add
    /// dialog and the download all use one read.
    site_reads: Mutex<HashMap<String, SiteRead>>,
    /// At most this many pages read at once (each is a yt-dlp).
    site_readers: tokio::sync::Semaphore,
    /// Plays files that are still being downloaded ([`Manager::play`]).
    player: tokio::sync::OnceCell<playback::Server>,
}

/// When a page was read, and what yt-dlp made of it (once it has).
type SiteRead = (
    Instant,
    Arc<tokio::sync::OnceCell<Result<MediaInfo, String>>>,
);

/// How long what a page offers is trusted (its links expire after hours).
const SITE_READ_KEPT: Duration = Duration::from_secs(10 * 60);

/// Writes passwords to the vault away from the caller's thread: a system
/// vault can be slow, or wait for the user to unlock it. Only the latest
/// settings are written when several arrive while it's busy.
struct VaultWriter {
    vault: Arc<dyn Vault>,
    queue: Mutex<VaultQueue>,
    idle: Condvar,
}

struct VaultQueue {
    /// The settings the vault holds the passwords of.
    written: Settings,
    next: Option<Settings>,
    busy: bool,
}

impl VaultWriter {
    fn lock(&self) -> MutexGuard<'_, VaultQueue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn busy(&self) -> bool {
        self.lock().busy
    }

    fn wait(&self) {
        let mut q = self.lock();
        while q.busy {
            q = self.idle.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct State {
    jobs: Vec<Job>,
    next_id: JobId,
    settings: Settings,
    /// For links without browser cookies; an error if the proxy setting
    /// is unusable.
    client: Result<Client, String>,
    /// Which queues' schedules allow downloads now (as of the last check);
    /// `None` is the main queue.
    in_window: HashMap<Option<u32>, bool>,
    /// A download ended (done or failed) since the queue last ran out.
    finished_any: bool,
    running: HashMap<JobId, Running>,
    /// Names of the passwords the vault holds (left out of the file).
    vaulted: HashSet<String>,
    /// The list or settings changed and must be saved soon.
    dirty: bool,
    /// Only progress changed; saved now and then.
    progress_dirty: bool,
    stopping: bool,
    /// A download whose next link from the browser, whatever its name, is
    /// taken as its new link, and since when.
    awaiting_link: Option<(JobId, Instant)>,
    /// Where removed downloads' files are still being deleted: not a place
    /// for a new download yet.
    deleting: Vec<PathBuf>,
}

struct Running {
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
    after: After,
    /// A running torrent takes changes to its chosen files here.
    file_choice: Option<watch::Sender<Option<Vec<usize>>>>,
    /// Its file, to play before it's complete.
    early: Arc<Early>,
}

/// What to do once a running download has stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    Pause,
    /// Shutting down: queue it again, so it resumes on the next start.
    Requeue,
    Remove {
        delete_files: bool,
    },
}

/// How a run ended.
enum Ended {
    Completed,
    Stopped,
    Failed(String),
    /// Failed because of the network: trying again later may work.
    Network(String),
    /// The link no longer leads to the file: a new one may let it go on.
    Expired(String),
}

impl From<relay_engine::Error> for Ended {
    fn from(e: relay_engine::Error) -> Self {
        if e.is_link_dead() {
            Ended::Expired(dead_link(&e))
        } else if e.is_transient() {
            Ended::Network(e.in_words(None))
        } else {
            Ended::Failed(e.in_words(None))
        }
    }
}

/// Why a link stopped leading to its file, in words.
fn dead_link(e: &relay_engine::Error) -> String {
    use relay_engine::Error as E;
    let code = match e {
        E::LinkDead(_, text) => return text.clone(),
        E::Status(c) | E::RangeIgnored(c) => Some(*c),
        E::Http(h) => h.status().map(|s| s.as_u16()),
        _ => None,
    };
    match code {
        Some(c) => format!("the link stopped working (HTTP {c}); it may have expired"),
        None => e.to_string(),
    }
}

const RELINKED: &str = "Its link had expired: a new one was found on its page.";

/// How long a download waits for its new link from the browser
/// ([`Manager::wait_for_new_link`]).
const NEW_LINK_WAIT: Duration = Duration::from_secs(10 * 60);
/// The second copies of the list and settings are written at most this often.
const BACKUP_EVERY: Duration = Duration::from_secs(60);

/// When to try a download again by itself after its `n`th network failure
/// (from 0): after 1, 5, then 15 minutes.
fn retry_delay(n: u32) -> u64 {
    match n {
        0 => 60,
        1 => 5 * 60,
        _ => 15 * 60,
    }
}

fn client_for(settings: &Settings, browser: Option<&BrowserContext>) -> Result<Client, String> {
    relay_engine::build_client_with(&ClientOptions {
        connect_timeout: Duration::from_secs(settings.timeout_secs.max(1)),
        proxy: settings.proxy.clone().filter(|p| !p.trim().is_empty()),
        browser: browser.cloned(),
    })
    .map_err(|e| e.to_string())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Manager {
    /// Load the list and settings from `data_dir` (created if missing) and
    /// start whatever is queued. `default_download_dir` is used until the
    /// settings say otherwise. Work runs on `rt`.
    pub fn open(
        data_dir: &Path,
        default_download_dir: PathBuf,
        rt: Handle,
    ) -> std::io::Result<Manager> {
        Self::open_with(data_dir, default_download_dir, rt, None)
    }

    /// As [`Manager::open`], keeping passwords (site logins, the proxy's) in
    /// `vault` rather than in `settings.json`. Passwords found in the file
    /// move into the vault.
    pub fn open_with_vault(
        data_dir: &Path,
        default_download_dir: PathBuf,
        rt: Handle,
        vault: Arc<dyn Vault>,
    ) -> std::io::Result<Manager> {
        Self::open_with(data_dir, default_download_dir, rt, Some(vault))
    }

    fn open_with(
        data_dir: &Path,
        default_download_dir: PathBuf,
        rt: Handle,
        vault: Option<Arc<dyn Vault>>,
    ) -> std::io::Result<Manager> {
        std::fs::create_dir_all(data_dir)?;
        let (settings, settings_damage) = store::load_settings(data_dir);
        let mut settings = settings.unwrap_or_else(|| Settings {
            download_dir: default_download_dir,
            ..Settings::default()
        });
        let (vaulted, moved) = match &vault {
            Some(v) => vault::fill(&mut settings, v.as_ref()),
            None => Default::default(),
        };
        let (mut jobs, next_id, list_damage) = store::load_jobs(data_dir);
        let damaged = Damaged {
            list: list_damage,
            settings: settings_damage,
        };
        for j in &mut jobs {
            if j.status.is_running() {
                j.status = Status::Queued; // it was running when we stopped
            }
        }
        // A proxy that can't be used fails the downloads (with the reason),
        // rather than letting them bypass it.
        let client = client_for(&settings, None);
        let limit = Arc::new(SpeedLimit::new(settings.speed_limit.unwrap_or(0)));
        let vault = vault.map(|vault| VaultWriter {
            vault,
            queue: Mutex::new(VaultQueue {
                written: settings.clone(),
                next: None,
                busy: false,
            }),
            idle: Condvar::new(),
        });
        let manager = Manager {
            inner: Arc::new(Inner {
                rt,
                data_dir: data_dir.to_owned(),
                damaged,
                limit,
                servers: ServerLimits::open(&data_dir.join(SERVERS)),
                queue_limits: Mutex::new(HashMap::new()),
                vault,
                queue_done: watch::channel(0).0,
                helpers: tokio::sync::Mutex::new(()),
                ffmpeg: tokio::sync::Mutex::new(()),
                auto_helpers: std::sync::atomic::AtomicBool::new(false),
                site_reads: Mutex::new(HashMap::new()),
                site_readers: tokio::sync::Semaphore::new(2),
                player: Default::default(),
                state: Mutex::new(State {
                    jobs,
                    next_id,
                    in_window: windows(&settings),
                    settings,
                    client,
                    finished_any: false,
                    running: HashMap::new(),
                    vaulted,
                    // Passwords that moved to the vault leave the file now,
                    // and a damaged file gets replaced.
                    dirty: moved || damaged != Damaged::default(),
                    progress_dirty: false,
                    stopping: false,
                    awaiting_link: None,
                    deleting: Vec::new(),
                }),
                changed: watch::channel(0).0,
            }),
        };
        manager.sync_queue_limits(&manager.settings());
        manager.spawn_saver();
        manager.schedule();
        manager.mark_finished();
        Ok(manager)
    }

    /// The speed limit a download in `queue` keeps to: its queue's, within
    /// the one for all.
    fn limit_for(&self, queue: Option<u32>) -> Arc<SpeedLimit> {
        let limits = self
            .inner
            .queue_limits
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        queue
            .and_then(|q| limits.get(&q).cloned())
            .unwrap_or_else(|| self.inner.limit.clone())
    }

    /// Each named queue's speed limit as the settings say, applying at once
    /// to its running downloads.
    fn sync_queue_limits(&self, settings: &Settings) {
        let mut limits = self
            .inner
            .queue_limits
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        limits.retain(|id, _| settings.queue(*id).is_some());
        for q in &settings.queues {
            let rate = q.speed_limit.unwrap_or(0);
            limits
                .entry(q.id)
                .or_insert_with(|| Arc::new(SpeedLimit::within(self.inner.limit.clone(), rate)))
                .set_rate(rate);
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn notify(&self) {
        self.inner.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// A receiver that changes whenever anything in the list does.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.inner.changed.subscribe()
    }

    /// The downloads, oldest first.
    pub fn jobs(&self) -> Vec<Job> {
        self.lock()
            .jobs
            .iter()
            .filter(|j| !j.removing)
            .cloned()
            .collect()
    }

    pub fn job(&self, id: JobId) -> Option<Job> {
        self.lock()
            .jobs
            .iter()
            .find(|j| j.id == id && !j.removing)
            .cloned()
    }

    /// The quality and sound a download with `pick` would get of `info`
    /// (the ones picked by id if it has them, else by quality, language
    /// and the settings): for a program showing the choice before adding.
    pub fn chosen(&self, info: &MediaInfo, pick: &MediaPick) -> relay_engine::MediaChoice {
        choose(info, pick, &self.settings())
    }

    /// Files that couldn't be read at the start: the user should know that
    /// something may be missing.
    pub fn damaged(&self) -> Damaged {
        self.inner.damaged
    }

    pub fn settings(&self) -> Settings {
        self.lock().settings.clone()
    }

    /// A receiver that changes each time the queue runs out: the last
    /// download has ended (done or failed) and none waits to start. For
    /// "when the downloads are done" actions such as shutting down.
    pub fn queue_done(&self) -> watch::Receiver<u64> {
        self.inner.queue_done.subscribe()
    }

    /// Takes effect for downloads started from now on; the queue limit,
    /// speed limit and schedule apply at once. Refused if the proxy isn't
    /// usable.
    pub fn set_settings(&self, settings: Settings) -> Result<(), String> {
        settings.check_queues()?;
        let client = {
            let st = self.lock();
            let old = &st.settings;
            (old.proxy != settings.proxy || old.timeout_secs != settings.timeout_secs)
                .then(|| client_for(&settings, None))
        };
        if let Some(Err(e)) = &client {
            return Err(e.clone());
        }
        self.inner.limit.set_rate(settings.speed_limit.unwrap_or(0));
        {
            let mut st = self.lock();
            if let Some(c) = client {
                st.client = c;
            }
            st.in_window = windows(&settings);
            // A removed queue's downloads go to the main one.
            for j in &mut st.jobs {
                if j.queue.is_some() && settings.queue_of(j.queue).is_none() {
                    j.queue = None;
                }
            }
            st.settings = settings.clone();
            st.dirty = true;
        }
        self.sync_queue_limits(&settings);
        self.write_vault(settings);
        self.notify();
        self.keep_to_schedule();
        self.schedule();
        Ok(())
    }

    /// What a video stream offers (qualities, sound tracks), for choosing
    /// before adding it. Uses the proxy and site logins from the settings,
    /// and the browser's cookies if given. A video site's page (YouTube),
    /// or a page that isn't a stream, is asked of yt-dlp
    /// ([`StreamKind::Site`]); without it (or Deno) the answer is [`NEEDS_YTDLP`].
    pub async fn media_info(
        &self,
        url: &str,
        browser: Option<&BrowserContext>,
    ) -> Result<MediaInfo, String> {
        let url = url.trim();
        if unsupported_site(url).is_some() {
            return self.site_info(url, browser).await;
        }
        let settings = self.settings();
        let client = match browser.filter(|b| !b.is_empty()) {
            Some(b) => client_for(&settings, Some(b))?,
            None => self.lock().client.clone()?,
        };
        match relay_engine::media_info(&client, &with_login(url, &settings.logins)).await {
            Ok(info) => Ok(info),
            // A page (even one that turned this away): perhaps a video
            // yt-dlp knows how to get.
            Err(e) if !is_stream_url(url) => {
                let page = matches!(&e, relay_engine::Error::Media(m) if m.contains("isn't a video stream"));
                if page || self.ytdlp().is_some() {
                    self.site_info(url, browser).await
                } else {
                    Err(e.in_words(None))
                }
            }
            Err(e) => Err(e.in_words(None)),
        }
    }

    /// Where Relay keeps programs it fetched (yt-dlp, Deno).
    pub fn tools_dir(&self) -> PathBuf {
        self.inner.data_dir.join("tools")
    }

    /// yt-dlp: the one set in the settings, the copy Relay fetched, or one
    /// beside the program or on the `PATH`.
    pub fn ytdlp(&self) -> Option<PathBuf> {
        self.settings()
            .ytdlp
            .filter(|p| p.is_file())
            .or_else(|| relay_engine::media::find_ytdlp(Some(&self.tools_dir())))
    }

    /// Deno (yt-dlp runs YouTube's player code in it): the copy Relay
    /// fetched, or one beside the program or on the `PATH`.
    pub fn deno(&self) -> Option<PathBuf> {
        relay_engine::media::find_deno(Some(&self.tools_dir()))
    }

    /// ffmpeg: the one set in the settings, the copy Relay fetched, or one
    /// beside the program or on the `PATH`.
    pub fn ffmpeg(&self) -> Option<PathBuf> {
        self.settings()
            .ffmpeg
            .filter(|p| p.is_file())
            .or_else(|| relay_engine::media::find_ffmpeg_in(&self.tools_dir()))
    }

    /// Fetch ffmpeg for this computer into [`Self::tools_dir`], checked
    /// against its published checksum, even if there's another copy
    /// elsewhere. `progress` gets the bytes there, and all of them. Callers
    /// at the same time share one fetch.
    pub async fn get_ffmpeg(&self, progress: impl Fn(u64, Option<u64>)) -> Result<PathBuf, String> {
        let _one_at_a_time = self.inner.ffmpeg.lock().await;
        let dir = self.tools_dir();
        if let Some(own) = relay_engine::media::find_ffmpeg_in(&dir).filter(|p| p.starts_with(&dir))
        {
            return Ok(own);
        }
        let client = self.lock().client.clone()?;
        relay_engine::media::get_ffmpeg(&client, &dir, progress)
            .await
            .map_err(|e| format!("Couldn't get ffmpeg: {}", e.in_words(None)))
    }

    /// Whether yt-dlp and Deno are both there.
    pub fn video_helpers_ready(&self) -> bool {
        self.ytdlp().is_some() && self.deno().is_some()
    }

    /// Whether yt-dlp and Deno are there, and Relay's own yt-dlp (if it's
    /// the one used) is the build Relay fetches now: one fetched by an
    /// earlier version starts more slowly, and [`Self::get_video_helpers`]
    /// replaces it.
    pub fn video_helpers_current(&self) -> bool {
        self.video_helpers_ready() && !self.old_own_ytdlp()
    }

    /// Relay's own yt-dlp, fetched by an earlier version (the one-file build).
    fn old_own_ytdlp(&self) -> bool {
        let dir = self.tools_dir();
        self.ytdlp().is_some_and(|p| {
            p.starts_with(&dir) && !relay_engine::media::is_current_ytdlp(&dir, &p)
        })
    }

    /// Fetch yt-dlp and Deno ([`Self::get_video_helpers`]) by itself when
    /// a site's video needs them, instead of answering [`NEEDS_YTDLP`].
    /// Off until turned on: a program using the manager decides whether it
    /// may fetch programs.
    pub fn fetch_video_helpers_when_needed(&self, yes: bool) {
        self.inner
            .auto_helpers
            .store(yes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Fetch what's missing of the official yt-dlp and Deno for this
    /// computer into [`Self::tools_dir`] (each checked against its
    /// release's checksums). Callers at the same time share one fetch.
    pub async fn get_video_helpers(&self) -> Result<(), String> {
        let _one_at_a_time = self.inner.helpers.lock().await;
        let client = self.lock().client.clone()?;
        let dir = self.tools_dir();
        let (ytdlp, deno) = (
            self.ytdlp().is_none() || self.old_own_ytdlp(),
            self.deno().is_none(),
        );
        let get_ytdlp = async {
            if ytdlp {
                relay_engine::media::get_ytdlp(&client, &dir)
                    .await
                    .map_err(|e| format!("Couldn't get yt-dlp: {e}"))?;
                let _ = std::fs::write(dir.join(YTDLP_STAMP), b"");
            }
            Ok::<_, String>(())
        };
        let get_deno = async {
            if deno {
                relay_engine::media::get_deno(&client, &dir)
                    .await
                    .map_err(|e| format!("Couldn't get Deno: {e}"))?;
            }
            Ok::<_, String>(())
        };
        let (a, b) = tokio::join!(get_ytdlp, get_deno);
        a.and(b)
    }

    /// What a site's page offers, through yt-dlp.
    pub async fn site_info(
        &self,
        url: &str,
        browser: Option<&BrowserContext>,
    ) -> Result<MediaInfo, String> {
        let opts = self.ready_site_options(&self.settings(), browser).await?;
        self.site_info_with(url.trim(), &opts)
            .await
            .map_err(|e| e.in_words(None))
    }

    fn site_options(
        &self,
        settings: &Settings,
        browser: Option<&BrowserContext>,
    ) -> Result<relay_engine::media::SiteOptions, String> {
        Ok(relay_engine::media::SiteOptions {
            ytdlp: self.ytdlp().ok_or(NEEDS_YTDLP)?,
            deno: Some(self.deno().ok_or(NEEDS_YTDLP)?),
            ffmpeg: self.ffmpeg(),
            browser: browser.filter(|b| !b.is_empty()).cloned(),
            proxy: settings.proxy.clone().filter(|p| !p.trim().is_empty()),
        })
    }

    /// [`Self::site_options`], fetching yt-dlp and Deno first if they're
    /// missing and that's allowed.
    async fn ready_site_options(
        &self,
        settings: &Settings,
        browser: Option<&BrowserContext>,
    ) -> Result<relay_engine::media::SiteOptions, String> {
        match self.site_options(settings, browser) {
            Err(e)
                if e == NEEDS_YTDLP
                    && self
                        .inner
                        .auto_helpers
                        .load(std::sync::atomic::Ordering::Relaxed) =>
            {
                self.get_video_helpers().await?;
                self.site_options(settings, browser)
            }
            r => r,
        }
    }

    /// What yt-dlp makes of a page: read lately (or being read now), or
    /// read now.
    async fn site_info_with(
        &self,
        url: &str,
        opts: &relay_engine::media::SiteOptions,
    ) -> relay_engine::Result<MediaInfo> {
        let read = {
            let mut reads = self.inner.site_reads.lock().unwrap();
            reads.retain(|_, (at, _)| at.elapsed() < SITE_READ_KEPT);
            reads
                .entry(url.to_owned())
                .or_insert_with(|| (Instant::now(), Arc::default()))
                .1
                .clone()
        };
        let result = read
            .get_or_init(|| async {
                let _turn = self.inner.site_readers.acquire().await;
                self.read_site(url, opts)
                    .await
                    .map_err(|e| e.in_words(None))
            })
            .await
            .clone();
        if result.is_err() {
            // Not kept: the next try asks again.
            let mut reads = self.inner.site_reads.lock().unwrap();
            if reads.get(url).is_some_and(|(_, r)| Arc::ptr_eq(r, &read)) {
                reads.remove(url);
            }
        }
        result.map_err(relay_engine::Error::Media)
    }

    /// Sites change and yt-dlp follows them: Relay's own copy is brought up
    /// to date once a week, and again (at most hourly) when it fails.
    async fn read_site(
        &self,
        url: &str,
        opts: &relay_engine::media::SiteOptions,
    ) -> relay_engine::Result<MediaInfo> {
        match relay_engine::media::site_info(url, opts).await {
            Ok(info) => {
                // The weekly look for a new yt-dlp, after the read (not
                // to keep it waiting).
                let (manager, ytdlp) = (self.clone(), opts.ytdlp.clone());
                self.inner.rt.spawn(async move {
                    manager
                        .update_own_ytdlp(&ytdlp, Duration::from_secs(7 * 86_400))
                        .await;
                });
                Ok(info)
            }
            Err(e) => {
                match self
                    .update_own_ytdlp(&opts.ytdlp, Duration::from_secs(3600))
                    .await
                {
                    Some(ytdlp) => {
                        let opts = relay_engine::media::SiteOptions {
                            ytdlp,
                            ..opts.clone()
                        };
                        relay_engine::media::site_info(url, &opts).await
                    }
                    None => Err(e),
                }
            }
        }
    }

    /// Update yt-dlp if it's Relay's own copy and wasn't updated in `age`
    /// (a look at the latest release's checksums; it's fetched only when it
    /// changed); the new copy's path, if it was.
    async fn update_own_ytdlp(&self, path: &Path, age: Duration) -> Option<PathBuf> {
        let dir = self.tools_dir();
        if !path.starts_with(&dir) {
            return None;
        }
        let stamp = dir.join(YTDLP_STAMP);
        let recent = std::fs::metadata(&stamp)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|e| e < age);
        if recent {
            return None;
        }
        let _ = std::fs::write(&stamp, b"");
        let client = self.lock().client.clone().ok()?;
        let _one_at_a_time = self.inner.helpers.lock().await;
        relay_engine::media::get_ytdlp(&client, &dir)
            .await
            .ok()
            .filter(|p| p != path)
    }

    /// What a link is: a file, or a web page and what's on it to download
    /// (with the proxy, site logins and the browser's cookies, as a download
    /// of it would be fetched).
    pub async fn inspect(
        &self,
        url: &str,
        browser: Option<&BrowserContext>,
    ) -> Result<Inspection, String> {
        let settings = self.settings();
        let client = match browser.filter(|b| !b.is_empty()) {
            Some(b) => client_for(&settings, Some(b))?,
            None => self.lock().client.clone()?,
        };
        relay_engine::inspect(&client, &with_login(url.trim(), &settings.logins))
            .await
            .map_err(|e| e.in_words(None))
    }

    /// Follow a site's links from `start` and list the files its pages offer,
    /// by `rules` (see [`relay_engine::grab`]), with the browser's sign-in
    /// when it handed the site over. `stop` ends it early with what was
    /// found until then.
    pub async fn grab(
        &self,
        start: &str,
        rules: &GrabRules,
        browser: Option<&BrowserContext>,
        progress: &(dyn Fn(GrabProgress) + Send + Sync),
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<Grabbed, String> {
        let settings = self.settings();
        let client = match browser.filter(|b| !b.is_empty()) {
            Some(b) => client_for(&settings, Some(b))?,
            None => self.lock().client.clone()?,
        };
        relay_engine::grab(
            &client,
            &with_login(start.trim(), &settings.logins),
            rules,
            progress,
            stop,
        )
        .await
        .map(|mut grabbed| {
            // The site's login goes back in when each file is downloaded:
            // it isn't shown or kept in the list.
            let redact = relay_engine::redact;
            grabbed.start = redact(&grabbed.start);
            for f in &mut grabbed.files {
                f.page = redact(&f.page);
                f.found.url = redact(&f.found.url);
                for v in &mut f.found.versions {
                    v.url = redact(&v.url);
                }
            }
            grabbed
        })
        .map_err(|e| e.in_words(None))
    }

    /// What a link is, from its headers alone (nothing is downloaded).
    pub async fn peek(&self, url: &str, browser: Option<&BrowserContext>) -> Result<Peek, String> {
        let settings = self.settings();
        let client = match browser.filter(|b| !b.is_empty()) {
            Some(b) => client_for(&settings, Some(b))?,
            None => self.lock().client.clone()?,
        };
        relay_engine::peek(&client, &with_login(url.trim(), &settings.logins))
            .await
            .map_err(|e| e.in_words(None))
    }

    /// A small file, such as a thumbnail; refused when larger than `max`.
    pub async fn fetch_small(
        &self,
        url: &str,
        browser: Option<&BrowserContext>,
        max: usize,
    ) -> Result<Vec<u8>, String> {
        let settings = self.settings();
        let client = match browser.filter(|b| !b.is_empty()) {
            Some(b) => client_for(&settings, Some(b))?,
            None => self.lock().client.clone()?,
        };
        relay_engine::fetch_small(&client, &with_login(url.trim(), &settings.logins), max)
            .await
            .map_err(|e| e.in_words(None))
    }

    /// Whether a link is a web page rather than a file (its headers only).
    pub async fn is_web_page(
        &self,
        url: &str,
        browser: Option<&BrowserContext>,
    ) -> Result<bool, String> {
        let settings = self.settings();
        let client = match browser.filter(|b| !b.is_empty()) {
            Some(b) => client_for(&settings, Some(b))?,
            None => self.lock().client.clone()?,
        };
        relay_engine::is_web_page(&client, &with_login(url.trim(), &settings.logins))
            .await
            .map_err(|e| e.in_words(None))
    }

    /// The HTTP client downloads use (with the proxy from the settings), for
    /// a front end's own requests, such as checking for updates.
    pub fn client(&self) -> Result<Client, String> {
        self.lock().client.clone()
    }

    /// Give a stopped download a new link to its file (or stream), as when
    /// the old one expired, with the browser's cookies for it. The link
    /// must lead to the same file (the same size, once that's known); the
    /// download then goes on from where it stopped.
    pub async fn use_new_link(
        &self,
        id: JobId,
        url: &str,
        browser: Option<BrowserContext>,
    ) -> Result<(), String> {
        let url = url.trim();
        let job = self.job(id).ok_or("that download is gone")?;
        if self.lock().running.contains_key(&id) {
            return Err("pause it first".into());
        }
        if job.kind == Kind::Torrent {
            return Err("a torrent has no link to change".into());
        }
        let file = check_new_link(self, &job, url, browser.as_ref()).await?;
        if !self.take_new_link(id, url, browser, &file) {
            return Err("that download is gone".into());
        }
        {
            let mut st = self.lock();
            if st.awaiting_link.is_some_and(|(a, _)| a == id) {
                st.awaiting_link = None;
            }
            if let Some(j) = st.jobs.iter_mut().find(|j| j.id == id && !j.removing) {
                if matches!(j.status, Status::Paused | Status::Failed) {
                    j.status = Status::Queued;
                    j.retries = 0;
                    j.retry_at = None;
                }
            }
            st.dirty = true;
        }
        self.notify();
        self.schedule();
        Ok(())
    }

    /// Put a checked new link in place; false if the download is gone.
    fn take_new_link(
        &self,
        id: JobId,
        url: &str,
        browser: Option<BrowserContext>,
        file: &NewLink,
    ) -> bool {
        let mut st = self.lock();
        let Some(j) = st.jobs.iter_mut().find(|j| j.id == id && !j.removing) else {
            return false;
        };
        if let (NewLink::File(file), Some(path)) = (file, &j.path) {
            if let Some(size) = file.size {
                // Its progress, kept for the new link (the server may tag
                // the file differently there).
                let _ = relay_engine::keep_progress_for_new_link(
                    path,
                    &file.url,
                    size,
                    &file.validator,
                );
            }
        }
        j.sources = vec![url.to_owned()];
        if let Some(b) = browser {
            j.browser = Some(b);
        }
        j.link_expired = false;
        j.error = None;
        st.dirty = true;
        true
    }

    /// The next link the browser hands over, whatever its name, is tried as
    /// download `id`'s new link (for the next ten minutes): the user opens
    /// its page and clicks its link again. See [`Manager::download_for_new_link`].
    pub fn wait_for_new_link(&self, id: JobId) {
        self.lock().awaiting_link = Some((id, Instant::now()));
        self.notify();
    }

    /// Stop waiting for a new link from the browser.
    pub fn stop_waiting_for_new_link(&self) {
        self.lock().awaiting_link = None;
    }

    /// The download waiting for its new link from the browser, if any.
    pub fn waiting_for_new_link(&self) -> Option<JobId> {
        let st = self.lock();
        let (id, since) = st.awaiting_link?;
        let job = st.jobs.iter().find(|j| j.id == id && !j.removing)?;
        (since.elapsed() < NEW_LINK_WAIT
            && !st.running.contains_key(&id)
            && job.status != Status::Completed)
            .then_some(id)
    }

    /// A stopped download that a link handed over from the browser may be a
    /// new link for: the one waiting for it, or one whose link expired with
    /// a file of the same name. Then try [`Manager::use_new_link`], and add
    /// it as a new download only if that fails.
    pub fn download_for_new_link(&self, req: &AddRequest) -> Option<JobId> {
        let first = req.sources.first()?.trim();
        if req.sources.len() != 1 || is_torrent(first) {
            return None;
        }
        if !first.starts_with("http://") && !first.starts_with("https://") {
            return None;
        }
        // A stream for a video stream, a file for a file.
        let stream = req.media.is_some() || is_stream_url(first);
        if let Some(id) = self.waiting_for_new_link() {
            let kind = self.job(id)?.kind;
            return ((kind == Kind::Media) == stream).then_some(id);
        }
        if stream {
            return None;
        }
        let name = req
            .name
            .as_deref()
            .and_then(safe_name)
            .or_else(|| guess_name(Kind::Http, first))?
            .to_lowercase();
        let st = self.lock();
        st.jobs
            .iter()
            .rev()
            .filter(|j| j.kind == Kind::Http && j.link_expired && !j.removing)
            .filter(|j| matches!(j.status, Status::Failed | Status::Paused))
            .filter(|j| !st.running.contains_key(&j.id))
            .find(|j| {
                [j.name.as_deref(), j.file_name.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|n| n.to_lowercase() == name)
            })
            .map(|j| j.id)
    }

    /// Start a download now, whatever the schedule and however many are
    /// running.
    pub fn start_now(&self, id: JobId) {
        {
            let mut st = self.lock();
            if let Some(j) = st.jobs.iter_mut().find(|j| j.id == id && !j.removing) {
                j.forced = true;
                if matches!(j.status, Status::Paused | Status::Failed | Status::Queued) {
                    j.status = Status::Queued;
                    j.retry_at = None;
                    j.retries = 0;
                    st.dirty = true;
                }
            }
        }
        self.notify();
        self.schedule();
    }

    /// The folder a download added now without one would go into: when
    /// sorting by type, a guess from the link (or the name asked for),
    /// made again once the file's real name is known. A torrent's is chosen
    /// from its file list, so this is only a guess from its name.
    pub fn folder_for_new(&self, req: &AddRequest) -> PathBuf {
        let sources: Vec<&str> = req.sources.iter().map(|s| s.trim()).collect();
        let first = sources.first().copied().unwrap_or("");
        let kind = if is_torrent(first) {
            Kind::Torrent
        } else if req.media.is_some() || is_stream_url(first) || unsupported_site(first).is_some() {
            Kind::Media
        } else {
            Kind::Http
        };
        let name = req
            .name
            .as_deref()
            .and_then(safe_name)
            .or_else(|| guess_name(kind, first));
        first_folder(&self.settings(), kind, name.as_deref(), req.media.as_ref())
    }

    /// Add a download; it starts when a slot is free (unless added paused).
    pub fn add(&self, req: AddRequest) -> Result<JobId, String> {
        let sources: Vec<String> = req
            .sources
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if sources.is_empty() {
            return Err("Enter a link to download.".into());
        }
        let torrents = sources.iter().filter(|s| is_torrent(s)).count();
        let stream = req.media.is_some()
            || sources
                .iter()
                .any(|s| is_stream_url(s) || unsupported_site(s).is_some());
        let kind = match torrents {
            0 if stream && sources.len() == 1 => Kind::Media,
            0 if stream => {
                return Err("Add one video stream at a time, without other links.".into())
            }
            0 => Kind::Http,
            1 if sources.len() == 1 => Kind::Torrent,
            _ => return Err("Add one torrent at a time, without other links.".into()),
        };
        if kind != Kind::Torrent {
            for s in &sources {
                let lower = s.to_ascii_lowercase();
                let web = lower.starts_with("http://") || lower.starts_with("https://");
                let metalink = kind == Kind::Http
                    && (lower.ends_with(".meta4") || lower.ends_with(".metalink"));
                if !web && !metalink {
                    return Err(format!("Not a web link: {s}"));
                }
            }
        }
        let checksum = req
            .checksum
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(|c| c.parse::<Checksum>().map(|_| c.to_owned()))
            .transpose()?;
        let id = {
            let mut st = self.lock();
            if let Some(j) = st.jobs.iter().find(|j| {
                !j.removing
                    && j.status != Status::Completed
                    && same_download(j, &sources, req.media.as_ref())
            }) {
                return Err(format!(
                    "This download is already in the list ({}).",
                    j.name.as_deref().unwrap_or(&j.sources[0])
                ));
            }
            let id = st.next_id;
            st.next_id += 1;
            let name = req
                .name
                .as_deref()
                .and_then(safe_name)
                .or_else(|| guess_name(kind, &sources[0]));
            // Sorted by type: a first guess at the folder from the link, made
            // again once the file's name is known.
            let sort = req.dir.is_none() && st.settings.sort_by_type;
            let dir = match req.dir {
                Some(dir) => dir,
                None => first_folder(&st.settings, kind, name.as_deref(), req.media.as_ref()),
            };
            let file_name = name
                .clone()
                .filter(|_| kind == Kind::Http && req.name.is_some());
            let queue = st.settings.queue_of(req.queue);
            st.jobs.push(Job {
                id,
                kind,
                name,
                file_name,
                sources,
                checksum,
                browser: req
                    .browser
                    .filter(|b| kind != Kind::Torrent && !b.is_empty()),
                dir,
                sort,
                category: None,
                mark: None,
                path: None,
                files: Vec::new(),
                torrent_files: req.torrent_files,
                torrent: None,
                begun: Vec::new(),
                media: (kind == Kind::Media).then(|| req.media.unwrap_or_default()),
                image: req.image.filter(|i| usable_image(i)),
                status: if req.paused {
                    Status::Paused
                } else {
                    Status::Queued
                },
                queue,
                error: None,
                link_expired: false,
                retry_at: None,
                retries: 0,
                total: None,
                downloaded: 0,
                uploaded: 0,
                added: now_secs(),
                finished: None,
                live: Live::default(),
                removing: false,
                forced: false,
            });
            st.dirty = true;
            id
        };
        self.notify();
        self.schedule();
        Ok(id)
    }

    /// Pause a download (a seeding torrent stops seeding).
    pub fn pause(&self, id: JobId) {
        {
            let mut st = self.lock();
            if let Some(r) = st.running.get_mut(&id) {
                if r.after == After::Requeue {
                    r.after = After::Pause;
                }
                r.cancel.cancel();
            } else if let Some(j) = st.jobs.iter_mut().find(|j| j.id == id) {
                if j.status == Status::Queued {
                    j.status = Status::Paused;
                    j.retry_at = None;
                    st.dirty = true;
                }
            }
        }
        self.notify();
        self.schedule();
    }

    /// Queue a paused or failed download again. One waiting to be tried
    /// again by itself is tried now. (Its last error stays until it
    /// completes.)
    pub fn resume(&self, id: JobId) {
        {
            let mut st = self.lock();
            if let Some(j) = st.jobs.iter_mut().find(|j| j.id == id && !j.removing) {
                if matches!(j.status, Status::Paused | Status::Failed) {
                    j.status = Status::Queued;
                    j.retries = 0;
                    st.dirty = true;
                } else if j.status == Status::Queued && j.retry_at.is_some() {
                    j.retry_at = None;
                    st.dirty = true;
                }
            }
        }
        self.notify();
        self.schedule();
    }

    /// Fetch a finished download again, into the same place: for one whose
    /// file was deleted or moved. A torrent fetches only what's missing.
    pub fn download_again(&self, id: JobId) {
        {
            let mut st = self.lock();
            let Some(j) = st
                .jobs
                .iter_mut()
                .find(|j| j.id == id && !j.removing && j.status == Status::Completed)
                .filter(|j| j.live.moving.is_none())
            else {
                return;
            };
            j.mark = None;
            match j.kind {
                Kind::Http => {
                    // Another file has its name by now: that one stays.
                    if j.path.as_ref().is_some_and(|p| p.exists()) {
                        j.path = None;
                    }
                }
                // Its ending is added once it's known what's inside.
                Kind::Media => {
                    if let Some(p) = j.path.take() {
                        j.name = p.file_stem().map(|n| n.to_string_lossy().into_owned());
                    }
                    j.files.clear();
                }
                Kind::Torrent => {}
            }
            j.status = Status::Queued;
            j.finished = None;
            j.downloaded = 0;
            j.total = None;
            st.dirty = true;
        }
        self.notify();
        self.schedule();
    }

    /// Where a finished download's file (or a torrent's folder) is now. One
    /// that was moved or renamed is followed, and the list updated. Can take
    /// a few seconds: not for a thread that mustn't wait.
    pub fn find_file(&self, id: JobId) -> Whereabouts {
        let Some((path, mark)) = self.job(id).and_then(|j| Some((j.path?, j.mark))) else {
            return Whereabouts::Gone;
        };
        let there = path.exists();
        if there && mark.as_ref().is_none_or(|m| m.is_at(&path)) {
            // Edited since: other programs' copies of it look like that now.
            if mark.is_none_or(|m| !m.is_unchanged(&path)) {
                self.mark(id);
            }
            return Whereabouts::There(path);
        }
        let folders: Vec<PathBuf> = {
            let st = self.lock();
            let mut dirs = vec![st.settings.download_dir.clone()];
            dirs.extend(st.jobs.iter().map(|j| j.dir.clone()));
            let mut seen = HashSet::new();
            dirs.retain(|d| seen.insert(d.clone()));
            dirs
        };
        let found = mark.and_then(|m| m.follow(&path, &folders));
        if there {
            // Another file with its name: ours was moved away and this one
            // came later, or this is ours, saved anew by a program that
            // writes a new file each time (and may keep the old one beside
            // it).
            return match found {
                Some(p) if p.parent() != path.parent() && !track::in_trash(&p) => {
                    self.file_is_at(id, &p);
                    Whereabouts::Moved(p)
                }
                _ => {
                    self.mark(id);
                    Whereabouts::There(path)
                }
            };
        }
        match found {
            Some(p) if track::in_trash(&p) => Whereabouts::InTrash,
            Some(p) => {
                self.file_is_at(id, &p);
                Whereabouts::Moved(p)
            }
            None => Whereabouts::Gone,
        }
    }

    /// A finished download's file is here now: the user showed where, or it
    /// was followed. Reads the disk.
    pub fn file_is_at(&self, id: JobId, path: &Path) {
        self.edit(id, |j| relocate(j, path));
        self.lock().dirty = true;
        self.mark(id);
    }

    /// Note what a finished download's file can be known by later.
    fn mark(&self, id: JobId) {
        let Some(j) = self.job(id) else { return };
        let Some(path) = j.path.filter(|_| j.status == Status::Completed) else {
            return;
        };
        // Not a folder that other things are in too.
        if path == j.dir || path == self.settings().download_dir {
            return;
        }
        let mark = track::Mark::of(&path);
        if mark.is_some() && mark != j.mark {
            let mut st = self.lock();
            if let Some(j) = st.jobs.iter_mut().find(|j| j.id == id) {
                if j.path.as_ref() == Some(&path) {
                    j.mark = mark;
                    st.dirty = true;
                }
            }
        }
    }

    /// Mark the finished downloads that aren't yet, in the background.
    fn mark_finished(&self) {
        let ids: Vec<JobId> = self
            .lock()
            .jobs
            .iter()
            .filter(|j| j.status == Status::Completed && j.mark.is_none() && j.path.is_some())
            .map(|j| j.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        self.inner.rt.spawn_blocking(move || {
            for id in ids {
                let Some(inner) = weak.upgrade() else { return };
                Manager { inner }.mark(id);
            }
        });
    }

    /// Move a finished download's files to another folder. To another drive
    /// they're copied, with how far in [`Live::moving`], and deleted only
    /// once the copy is complete.
    pub async fn move_file(&self, id: JobId, dir: PathBuf) -> Result<Moved, String> {
        let m = self.clone();
        self.inner
            .rt
            .spawn_blocking(move || m.move_file_now(id, &dir))
            .await
            .map_err(|e| format!("internal error: {e}"))?
    }

    fn move_file_now(&self, id: JobId, dir: &Path) -> Result<Moved, String> {
        let from = match self.find_file(id) {
            Whereabouts::There(p) | Whereabouts::Moved(p) => p,
            Whereabouts::InTrash => return Err("it's been deleted".into()),
            Whereabouts::Gone => return Err("it isn't there any more".into()),
        };
        let name = from
            .file_name()
            .ok_or("it has no name")?
            .to_string_lossy()
            .into_owned();
        if from.parent() == Some(dir) {
            return Ok(Moved { left_behind: false });
        }
        std::fs::create_dir_all(dir).map_err(|e| {
            format!(
                "can't create the folder {}: {}",
                dir.display(),
                io_in_words(&e)
            )
        })?;
        // The real folders: one can have several names.
        let inside = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a.starts_with(b),
            _ => a.starts_with(b),
        };
        if inside(dir, &from) {
            return Err("a folder can't be moved into itself".into());
        }
        let (to, others) = {
            let mut st = self.lock();
            let taken: Vec<PathBuf> = st
                .jobs
                .iter()
                .filter(|j| j.id != id)
                .filter_map(|j| j.path.clone())
                .collect();
            let shared = from == st.settings.download_dir;
            let j = st
                .jobs
                .iter_mut()
                .find(|j| j.id == id && !j.removing)
                .ok_or("it was removed from the list")?;
            if j.status != Status::Completed || shared || from == j.dir {
                return Err("only a finished download can be moved".into());
            }
            if j.live.moving.is_some() {
                return Err("it's being moved already".into());
            }
            j.live.moving = Some(0.0);
            // The sound of a video, when it's a file of its own.
            let others = match j.kind {
                Kind::Media => j.files.clone(),
                _ => Vec::new(),
            };
            (unique_path(dir, &name, &taken), others)
        };
        self.notify();

        // Stops when the app closes, or the download leaves the list.
        let mut shown = Instant::now();
        let mut progress = |done: u64, total: u64| {
            let mut st = self.lock();
            if st.stopping {
                return false;
            }
            let Some(j) = st.jobs.iter_mut().find(|j| j.id == id) else {
                return false;
            };
            j.live.moving = Some(done as f64 / total.max(1) as f64);
            drop(st);
            if shown.elapsed() > Duration::from_millis(200) {
                shown = Instant::now();
                self.notify();
            }
            true
        };
        let mut result = moving::move_path(&from, &to, &mut progress);
        if result.is_ok() {
            self.edit(id, |j| relocate(j, &to));
        }
        for old in others.iter().filter(|o| o.exists()) {
            let Some(name) = old.file_name().filter(|_| result.is_ok()) else {
                break;
            };
            let new = unique_path(dir, &name.to_string_lossy(), &[]);
            let gone = moving::move_path(old, &new, &mut progress);
            if gone.is_ok() {
                self.edit(id, |j| {
                    for f in j.files.iter_mut().filter(|f| *f == old) {
                        f.clone_from(&new);
                    }
                });
            }
            result = gone.map(|g| g && *result.as_ref().unwrap_or(&true));
        }
        self.edit(id, |j| j.live.moving = None);
        self.lock().dirty = true;
        self.mark(id);
        result
            .map(|all_gone| Moved {
                left_behind: !all_gone,
            })
            .map_err(|e| io_in_words(&e))
    }

    /// Put downloads in a named queue (`None`: the main queue). Those
    /// running go back in line (keeping what they have), to start again as
    /// the new queue's hours, number and speed allow; those started by hand
    /// carry on.
    pub fn move_to_queue(&self, ids: &[JobId], queue: Option<u32>) -> Result<(), String> {
        {
            let mut st = self.lock();
            if queue.is_some() && st.settings.queue_of(queue).is_none() {
                return Err("That queue is gone.".into());
            }
            let State {
                jobs,
                running,
                settings,
                ..
            } = &mut *st;
            for j in jobs.iter_mut().filter(|j| ids.contains(&j.id)) {
                if settings.queue_of(j.queue) == queue {
                    continue;
                }
                j.queue = queue;
                if j.status.is_active() && !j.forced {
                    if let Some(r) = running.get_mut(&j.id) {
                        if r.after == After::Pause {
                            r.after = After::Requeue;
                        }
                        r.cancel.cancel();
                    }
                }
            }
            st.dirty = true;
        }
        self.notify();
        self.schedule();
        Ok(())
    }

    /// A new named queue, empty, with the usual limits (one download at a
    /// time, any hour); its id.
    pub fn add_queue(&self, name: &str) -> Result<u32, String> {
        let mut settings = self.settings();
        let id = settings.new_queue_id();
        settings.queues.push(Queue {
            id,
            name: name.trim().to_owned(),
            ..Queue::default()
        });
        self.set_settings(settings)?;
        Ok(id)
    }

    /// The downloads in a queue (`None`: the main one).
    fn in_queue(&self, queue: Option<u32>, keep: impl Fn(&Job) -> bool) -> Vec<JobId> {
        let st = self.lock();
        st.jobs
            .iter()
            .filter(|j| !j.removing && st.settings.queue_of(j.queue) == queue && keep(j))
            .map(|j| j.id)
            .collect()
    }

    /// Queue again a queue's paused and failed downloads: they start as its
    /// hours and limits allow.
    pub fn start_queue(&self, queue: Option<u32>) {
        for id in self.in_queue(queue, |j| {
            matches!(j.status, Status::Paused | Status::Failed)
        }) {
            self.resume(id);
        }
    }

    /// Pause a queue's downloads, running or waiting.
    pub fn stop_queue(&self, queue: Option<u32>) {
        for id in self.in_queue(queue, |j| {
            j.status.is_running() || j.status == Status::Queued
        }) {
            self.pause(id);
        }
    }

    pub fn pause_all(&self) {
        let ids: Vec<JobId> = self
            .lock()
            .jobs
            .iter()
            .filter(|j| j.status.is_running() || j.status == Status::Queued)
            .map(|j| j.id)
            .collect();
        for id in ids {
            self.pause(id);
        }
    }

    pub fn resume_all(&self) {
        let ids: Vec<JobId> = self
            .lock()
            .jobs
            .iter()
            .filter(|j| matches!(j.status, Status::Paused | Status::Failed))
            .map(|j| j.id)
            .collect();
        for id in ids {
            self.resume(id);
        }
    }

    /// Remove a download from the list, and its files if `delete_files`.
    /// (Without it, a finished file stays; an unfinished one keeps its
    /// `.part` file.)
    pub fn remove(&self, id: JobId, delete_files: bool) {
        let doomed = {
            let mut st = self.lock();
            st.dirty = true;
            if let Some(r) = st.running.get_mut(&id) {
                r.after = After::Remove { delete_files };
                r.cancel.cancel();
                if let Some(j) = st.jobs.iter_mut().find(|j| j.id == id) {
                    j.removing = true;
                }
                None
            } else {
                st.jobs
                    .iter()
                    .position(|j| j.id == id)
                    .map(|i| st.jobs.remove(i))
            }
        };
        if let (Some(job), true) = (doomed, delete_files) {
            self.delete_files_of(&job);
        }
        self.notify();
        self.schedule();
    }

    /// Delete a removed download's files. One that can't be yet (on Windows,
    /// while a virus scanner or the program that wrote it has it open) is
    /// tried again for a while.
    fn delete_files_of(&self, job: &Job) {
        if delete_files_of(job) {
            return;
        }
        let Some(path) = job.path.clone() else { return };
        self.lock().deleting.push(path.clone());
        let (manager, job) = (self.clone(), job.clone());
        std::thread::spawn(move || {
            for _ in 0..40 {
                std::thread::sleep(Duration::from_millis(250));
                if delete_files_of(&job) {
                    break;
                }
            }
            let mut st = manager.lock();
            if let Some(i) = st.deleting.iter().position(|p| *p == path) {
                st.deleting.swap_remove(i);
            }
        });
    }

    /// Remove every finished download from the list (files stay).
    pub fn clear_completed(&self) {
        {
            let mut st = self.lock();
            st.jobs
                .retain(|j| j.status != Status::Completed || j.live.moving.is_some());
            st.dirty = true;
        }
        self.notify();
    }

    /// Change which of a torrent's files to download (`None`: all), once
    /// its file list is known. A running torrent carries on with the new
    /// choice; a finished one goes back in the queue if files were added.
    /// Files already downloaded and then left out stay on disk.
    pub fn set_torrent_files(&self, id: JobId, choice: Option<Vec<usize>>) -> Result<(), String> {
        {
            let mut st = self.lock();
            let running = st.running.get(&id).and_then(|r| r.file_choice.clone());
            let j = st
                .jobs
                .iter_mut()
                .find(|j| j.id == id && !j.removing)
                .ok_or("That download is gone.")?;
            if j.live.moving.is_some() {
                return Err("Its files are being moved. Try again once that's done.".into());
            }
            let meta = j
                .torrent
                .as_ref()
                .ok_or("The torrent's files aren't known yet.")?;
            let choice = match choice {
                Some(mut c) => {
                    c.sort_unstable();
                    c.dedup();
                    if c.is_empty() {
                        return Err("Choose at least one file.".into());
                    }
                    if let Some(bad) = c
                        .iter()
                        .find(|&&i| !meta.files.iter().any(|f| f.index == i))
                    {
                        return Err(format!("The torrent has no file number {bad}."));
                    }
                    (c.len() < meta.files.len()).then_some(c)
                }
                None => None,
            };
            if choice == j.torrent_files {
                return Ok(());
            }
            let more = meta.files.iter().any(|f| {
                TorrentMeta::is_chosen(&choice, f.index)
                    && !TorrentMeta::is_chosen(&j.torrent_files, f.index)
                    && (f.done < f.size || !meta.folder.join(&f.path).exists())
            });
            j.torrent_files = choice.clone();
            apply_choice(j);
            match running {
                Some(tx) => {
                    let _ = tx.send(choice);
                }
                None if more && j.status == Status::Completed => {
                    j.status = Status::Queued;
                    j.finished = None;
                }
                None => {}
            }
            st.dirty = true;
        }
        self.notify();
        self.schedule();
        Ok(())
    }

    /// Read a torrent's file list (for choosing files before adding it).
    /// For a magnet link this asks peers, which can take a while.
    #[cfg(feature = "torrent")]
    pub async fn torrent_info(
        &self,
        source: &str,
        dir: Option<PathBuf>,
        cancel: CancellationToken,
    ) -> Result<TorrentInfo, String> {
        let settings = self.settings();
        let mut opts = torrent_options(&settings);
        opts.out_dir = dir.unwrap_or(settings.download_dir);
        relay_engine::torrent_info(source, &opts, cancel)
            .await
            .map_err(|e| e.in_words(None))
    }

    /// Stop everything, keeping running downloads queued for the next start,
    /// and save. Waits up to `wait` for downloads to stop.
    pub async fn shutdown(&self, wait: Duration) {
        let tasks: Vec<JoinHandle<()>> = {
            let mut st = self.lock();
            st.stopping = true;
            st.running
                .values_mut()
                .filter_map(|r| {
                    if r.after == After::Pause {
                        r.after = After::Requeue;
                    }
                    r.cancel.cancel();
                    r.task.take()
                })
                .collect()
        };
        let _ = tokio::time::timeout(wait, futures_join(tasks)).await;
        // Copies to another drive stop, and clean up after themselves.
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.lock().jobs.iter().any(|j| j.live.moving.is_some()) && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.save_now();
    }

    /// Passwords go to the vault in the background; the file is written
    /// once they're there, so it never misses one the vault refused.
    fn write_vault(&self, settings: Settings) {
        let Some(w) = &self.inner.vault else { return };
        {
            let mut q = w.lock();
            q.next = Some(settings);
            if q.busy {
                return;
            }
            q.busy = true;
        }
        let weak = Arc::downgrade(&self.inner);
        self.inner.rt.spawn_blocking(move || loop {
            let Some(inner) = weak.upgrade() else { return };
            let w = inner.vault.as_ref().expect("a vault to write to");
            let (old, new) = {
                let mut q = w.lock();
                match q.next.take() {
                    Some(new) => (q.written.clone(), new),
                    None => {
                        q.busy = false;
                        w.idle.notify_all();
                        return;
                    }
                }
            };
            let held = inner
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .vaulted
                .clone();
            let held = vault::sync(&old, &new, &held, w.vault.as_ref());
            w.lock().written = new;
            let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.vaulted = held;
            st.dirty = true;
        });
    }

    /// Write the list and settings now (after any passwords on their way
    /// to the vault).
    pub fn save_now(&self) {
        self.save();
    }

    fn save(&self) -> Option<store::Texts> {
        if let Some(w) = &self.inner.vault {
            w.wait();
        }
        let texts = {
            let mut st = self.lock();
            st.dirty = false;
            st.progress_dirty = false;
            let settings = vault::strip(&st.settings, &st.vaulted);
            store::Texts::new(&st.jobs, st.next_id, &settings)?
        };
        texts.save(&self.inner.data_dir);
        Some(texts)
    }

    fn spawn_saver(&self) {
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        self.inner.rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            let mut last_progress_save = Instant::now();
            // What the second copies don't have yet, and when they were
            // written.
            let mut newer = None;
            let mut last_backup: Option<Instant> = None;
            loop {
                tick.tick().await;
                let Some(inner) = weak.upgrade() else { break };
                let m = Manager { inner };
                let (dirty, progress, window, retry) = {
                    let mut st = m.lock();
                    let now = windows(&st.settings);
                    let changed = now != st.in_window;
                    st.in_window = now;
                    // Downloads whose time to try again has come.
                    let secs = now_secs();
                    let mut retry = false;
                    for j in &mut st.jobs {
                        if j.retry_at.is_some_and(|t| t <= secs) {
                            j.retry_at = None;
                            retry = true;
                        }
                    }
                    st.dirty |= retry;
                    (st.dirty, st.progress_dirty, changed, retry)
                };
                if retry {
                    m.notify();
                    m.schedule();
                }
                if window {
                    m.keep_to_schedule();
                    m.schedule();
                }
                // Not while passwords are on their way to the vault.
                let vault_busy = m.inner.vault.as_ref().is_some_and(VaultWriter::busy);
                if !vault_busy
                    && (dirty
                        || (progress && last_progress_save.elapsed() >= Duration::from_secs(5)))
                {
                    newer = m.save();
                    last_progress_save = Instant::now();
                }
                if last_backup.is_none_or(|at| at.elapsed() >= BACKUP_EVERY) {
                    if let Some(texts) = newer.take() {
                        last_backup = Some(Instant::now());
                        let dir = m.inner.data_dir.clone();
                        tokio::task::spawn_blocking(move || texts.back_up(&dir));
                    }
                }
            }
        });
    }

    /// Outside a queue's hours, send its running downloads back to the
    /// queue (except those started by hand); they go on when it allows.
    fn keep_to_schedule(&self) {
        let mut st = self.lock();
        if st.stopping {
            return;
        }
        let State {
            jobs,
            running,
            settings,
            in_window,
            ..
        } = &mut *st;
        let closed = |j: &Job| {
            !in_window
                .get(&settings.queue_of(j.queue))
                .copied()
                .unwrap_or(true)
        };
        for j in jobs
            .iter()
            .filter(|j| j.status.is_active() && !j.forced && closed(j))
        {
            if let Some(r) = running.get_mut(&j.id) {
                if r.after == After::Pause {
                    r.after = After::Requeue;
                }
                r.cancel.cancel();
            }
        }
    }

    /// Start queued downloads while their queue has free slots (and its
    /// schedule allows); downloads started by hand go first, whatever the
    /// limits.
    fn schedule(&self) {
        let mut st = self.lock();
        if st.stopping {
            return;
        }
        // Downloads running in each queue.
        let mut active: HashMap<Option<u32>, usize> = HashMap::new();
        for j in st
            .jobs
            .iter()
            .filter(|j| !j.removing && j.status.is_active())
        {
            *active.entry(st.settings.queue_of(j.queue)).or_default() += 1;
        }
        loop {
            let next = st
                .jobs
                .iter()
                .position(|j| j.status == Status::Queued && !j.removing && j.forced)
                .or_else(|| {
                    st.jobs.iter().position(|j| {
                        let q = st.settings.queue_of(j.queue);
                        j.status == Status::Queued
                            && !j.removing
                            && j.retry_at.is_none()
                            && st.in_window.get(&q).copied().unwrap_or(true)
                            && active.get(&q).copied().unwrap_or(0) < st.settings.max_active_in(q)
                    })
                });
            let Some(i) = next else {
                break;
            };
            let q = st.settings.queue_of(st.jobs[i].queue);
            let j = &mut st.jobs[i];
            j.status = Status::Starting;
            j.retry_at = None;
            j.link_expired = false;
            j.live = Live::default();
            let (id, kind) = (j.id, j.kind);
            let cancel = CancellationToken::new();
            let m = self.clone();
            let token = cancel.clone();
            let task = self.inner.rt.spawn(async move {
                let ended = match kind {
                    Kind::Http => run_http(&m, id, &token).await,
                    Kind::Torrent => run_torrent(&m, id, &token).await,
                    Kind::Media => run_media(&m, id, &token).await,
                };
                m.finish(id, ended);
            });
            st.running.insert(
                id,
                Running {
                    cancel,
                    task: Some(task),
                    after: After::Pause,
                    file_choice: None,
                    early: Early::new(),
                },
            );
            st.dirty = true;
            *active.entry(q).or_default() += 1;
        }
        // The queue has run out: nothing running or waiting to start.
        let done = st.finished_any
            && !st
                .jobs
                .iter()
                .any(|j| !j.removing && (j.status.is_active() || j.status == Status::Queued));
        if done {
            st.finished_any = false;
        }
        drop(st);
        self.notify();
        if done {
            self.inner
                .queue_done
                .send_modify(|v| *v = v.wrapping_add(1));
        }
    }

    fn finish(&self, id: JobId, ended: Ended) {
        let doomed = {
            let mut st = self.lock();
            let after = st.running.remove(&id).map_or(After::Pause, |r| r.after);
            st.dirty = true;
            let Some(i) = st.jobs.iter().position(|j| j.id == id) else {
                return;
            };
            if let After::Remove { delete_files } = after {
                let job = st.jobs.remove(i);
                delete_files.then_some(job)
            } else {
                let j = &mut st.jobs[i];
                j.live.speed = 0.0;
                j.live.upload_speed = 0.0;
                j.live.connections = 0;
                j.live.peers = 0;
                j.live.seeders = 0;
                j.live.known_peers = 0;
                j.live.web_seeds = 0;
                j.live.peer_list.clear();
                j.live.detail.clear();
                j.live.waiting = None;
                j.forced = false;
                let auto_retries = st.settings.auto_retries;
                let j = &mut st.jobs[i];
                let ended = match ended {
                    // Not when quitting: it starts again with the app.
                    Ended::Network(_) if after == After::Requeue => Ended::Stopped,
                    Ended::Network(e) if j.retries < auto_retries => {
                        j.status = Status::Queued;
                        j.retry_at = Some(now_secs() + retry_delay(j.retries));
                        j.retries += 1;
                        j.error = Some(e);
                        Ended::Stopped
                    }
                    Ended::Network(e) => Ended::Failed(e),
                    other => other,
                };
                if matches!(
                    ended,
                    Ended::Completed | Ended::Failed(_) | Ended::Expired(_)
                ) {
                    st.finished_any = true;
                }
                let j = &mut st.jobs[i];
                match ended {
                    Ended::Completed => {
                        j.status = Status::Completed;
                        j.error = None;
                        j.link_expired = false;
                        j.retries = 0;
                        j.finished = Some(now_secs());
                        if let Some(b) = &mut j.browser {
                            b.cookies.clear();
                        }
                        if let Some(t) = j.total {
                            j.downloaded = t;
                        }
                    }
                    Ended::Stopped if j.retry_at.is_some() => {}
                    Ended::Stopped if after == After::Requeue => j.status = Status::Queued,
                    Ended::Stopped => j.status = Status::Paused,
                    Ended::Failed(e) | Ended::Network(e) => {
                        j.status = Status::Failed;
                        j.error = Some(e);
                    }
                    Ended::Expired(e) => {
                        j.status = Status::Failed;
                        j.error = Some(e);
                        j.link_expired = true;
                    }
                }
                None
            }
        };
        if let Some(job) = doomed {
            self.delete_files_of(&job);
        }
        self.mark_finished();
        self.notify();
        self.schedule();
    }

    /// The client for a job: its own when it carries the browser's cookies,
    /// otherwise the shared one.
    fn client_for(&self, job: &Job, settings: &Settings) -> Result<Client, String> {
        match &job.browser {
            Some(b) => client_for(settings, Some(b)),
            None => self.lock().client.clone(),
        }
    }

    /// Change a job; returns `None` if it is gone. Reschedules when it stops
    /// counting as active (e.g. a torrent that starts seeding).
    fn edit<R>(&self, id: JobId, f: impl FnOnce(&mut Job) -> R) -> Option<R> {
        let (result, freed) = {
            let mut st = self.lock();
            let j = st.jobs.iter_mut().find(|j| j.id == id)?;
            let was_active = j.status.is_active();
            let result = f(j);
            let freed = was_active && !j.status.is_active();
            st.progress_dirty = true;
            (result, freed)
        };
        self.notify();
        if freed {
            self.schedule();
        }
        Some(result)
    }
}

async fn futures_join(tasks: Vec<JoinHandle<()>>) {
    for t in tasks {
        let _ = t.await;
    }
}

/// Where a new download without a folder goes, until its name is known.
fn first_folder(
    settings: &Settings,
    kind: Kind,
    name: Option<&str>,
    media: Option<&MediaPick>,
) -> PathBuf {
    if !settings.sort_by_type {
        return settings.download_dir.clone();
    }
    let guess = match kind {
        Kind::Media if media.is_some_and(|m| m.sound_only) => Category::Music,
        Kind::Media => media_category(&media.cloned().unwrap_or_default().choice),
        _ => name.map_or(Category::Other, Category::of_name),
    };
    settings.folder_for(guess)
}

/// The same links, and for a video the same quality and sound: another
/// quality of a video already in the list is a download of its own.
fn same_download(job: &Job, sources: &[String], media: Option<&MediaPick>) -> bool {
    if job.sources != sources {
        return false;
    }
    let Some(had) = &job.media else {
        return true;
    };
    let new = media.cloned().unwrap_or_default();
    (&had.choice, &had.quality, &had.language, had.sound_only)
        == (&new.choice, &new.quality, &new.language, new.sound_only)
}

/// A video stream's type: Music when only its sound is downloaded.
fn media_category(choice: &relay_engine::MediaChoice) -> Category {
    if choice.video.is_none() && choice.audio.is_some() {
        Category::Music
    } else {
        Category::Video
    }
}

/// A torrent's type, from the files being downloaded.
#[cfg(feature = "torrent")]
fn torrent_category(files: &[TorrentFile]) -> Category {
    Category::of_files(
        files
            .iter()
            .map(|f| (f.path.to_str().unwrap_or(""), f.size)),
    )
}

/// A name to show before the real one is known.
fn guess_name(kind: Kind, source: &str) -> Option<String> {
    let decode = |s: &str| percent_decode_str(s).decode_utf8_lossy().into_owned();
    match kind {
        Kind::Torrent => source
            .split(['?', '&'])
            .find_map(|p| p.strip_prefix("dn="))
            .map(|n| decode(&n.replace('+', " "))),
        Kind::Media => Some(relay_engine::stream_name(source)),
        Kind::Http => {
            let path = source.split(['?', '#']).next()?;
            let (_, rest) = path.split_once("://")?;
            let (_, path) = rest.split_once('/')?; // after the host
            let last = path.rsplit('/').find(|s| !s.is_empty())?;
            Some(decode(last))
        }
    }
}

/// A picture for a download: a web address, or a small still the browser
/// took from the video (`data:image/…;base64,`).
fn usable_image(image: &str) -> bool {
    let lower = image.get(..32).unwrap_or(image).to_ascii_lowercase();
    lower.starts_with("https://")
        || lower.starts_with("http://")
        || ([
            "data:image/jpeg;base64,",
            "data:image/png;base64,",
            "data:image/webp;base64,",
        ]
        .iter()
        .any(|p| lower.starts_with(p))
            && image.len() <= 200_000)
}

/// A name given for a file, made safe ("AC/DC: Live" → "AC-DC Live").
fn safe_name(name: &str) -> Option<String> {
    relay_engine::sanitize_filename(&name.replace(['/', '\\'], "-"))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// `dir/name`, or `dir/name (2).ext`… if that is taken by a file or by
/// another download.
fn unique_path(dir: &Path, name: &str, taken: &[PathBuf]) -> PathBuf {
    let free = |p: &Path| {
        !p.exists()
            && !with_suffix(p, ".part").exists()
            && !with_suffix(p, ".moving").exists()
            && !taken.iter().any(|t| t == p)
    };
    let first = dir.join(name);
    if free(&first) {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| free(p))
        .expect("some name is free")
}

/// A finished download's file (or folder) is now `new`: so are the files in
/// it.
fn relocate(j: &mut Job, new: &Path) {
    let Some(old) = j.path.replace(new.to_owned()) else {
        return;
    };
    let moved = |p: &Path| match p.strip_prefix(&old) {
        Ok(rest) if rest.as_os_str().is_empty() => Some(new.to_owned()),
        Ok(rest) => Some(new.join(rest)),
        Err(_) => None,
    };
    for f in &mut j.files {
        if let Some(p) = moved(f) {
            *f = p;
        }
    }
    if let Some(dir) = new.parent() {
        j.dir = dir.to_owned();
    }
    let name = new.file_name().map(|n| n.to_string_lossy().into_owned());
    match &mut j.torrent {
        Some(t) => match moved(&t.folder) {
            Some(folder) => t.folder = folder,
            // A single file, in the download folder itself.
            None => {
                t.folder.clone_from(&j.dir);
                if let (Some(f), Some(name)) = (t.files.first_mut(), &name) {
                    f.path = name.into();
                }
            }
        },
        None => j.name = name,
    }
}

/// Where a finished download's file is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Whereabouts {
    /// Where it was saved.
    There(PathBuf),
    /// The user moved or renamed it; the list has the new place.
    Moved(PathBuf),
    /// In the Recycle Bin (the Trash).
    InTrash,
    Gone,
}

/// The outcome of [`Manager::move_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moved {
    /// The files are in the new folder, but the old ones couldn't all be
    /// deleted.
    pub left_behind: bool,
}

/// Delete a download's files, unfinished ones too; false if one of them is
/// still there.
fn delete_files_of(job: &Job) -> bool {
    let delete = |f: &Path| match std::fs::remove_file(f) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    let mut gone = true;
    if let Some(p) = &job.path {
        let endings: &[&str] = match job.kind {
            Kind::Http => &[".part", ".dmstate"],
            Kind::Media => &[
                ".video.part",
                ".video2.part",
                ".audio.part",
                ".media.dmstate",
            ],
            Kind::Torrent => &[],
        };
        // A torrent's is a folder, which may have other files in it.
        if job.kind != Kind::Torrent {
            gone &= delete(p);
        }
        for e in endings {
            gone &= delete(&with_suffix(p, e));
        }
        if job.kind == Kind::Media && job.status != Status::Completed {
            for f in relay_engine::media::site_pieces(p, &job.begun) {
                gone &= delete(&f);
            }
        }
    }
    if job.kind == Kind::Http {
        return gone;
    }
    for f in &job.files {
        gone &= delete(f);
        if job.kind == Kind::Torrent {
            let mut dir = f.parent();
            while let Some(d) = dir {
                if d == job.dir || !d.starts_with(&job.dir) || std::fs::remove_dir(d).is_err() {
                    break;
                }
                dir = d.parent();
            }
        }
    }
    gone
}

/// A web download. If its link has expired, a new one from the page it
/// came from (with the same file at it) is tried before giving up.
async fn run_http(m: &Manager, id: JobId, cancel: &CancellationToken) -> Ended {
    let ended = run_http_once(m, id, cancel).await;
    let Ended::Expired(why) = ended else {
        return ended;
    };
    m.edit(id, |j| {
        j.live.detail = "Looking for a new link on its page".into();
        j.live.waiting = None;
    });
    let found = tokio::select! {
        f = new_link_on_page(m, id) => f,
        _ = cancel.cancelled() => return Ended::Stopped,
    };
    match found {
        Some((url, file)) if m.take_new_link(id, &url, None, &file) => {
            m.edit(id, |j| j.live.notes.push(RELINKED.into()));
            run_http_once(m, id, cancel).await
        }
        _ => Ended::Expired(why),
    }
}

/// What a new link for a download leads to, once checked.
enum NewLink {
    File(relay_engine::RemoteFile),
    Stream,
}

/// Check that `url` leads to the file download `job` is of (or to a
/// stream, for a video stream): not a web page, and the same size once the
/// size is known.
async fn check_new_link(
    m: &Manager,
    job: &Job,
    url: &str,
    browser: Option<&BrowserContext>,
) -> Result<NewLink, String> {
    if Url::parse(url).map_or(true, |u| !matches!(u.scheme(), "http" | "https")) {
        return Err("that isn't a web link".into());
    }
    let settings = m.settings();
    let client = match browser.or(job.browser.as_ref()) {
        Some(b) => client_for(&settings, Some(b))?,
        None => m.client()?,
    };
    let url = with_login(url, &settings.logins);
    let timeout = Duration::from_secs(settings.timeout_secs.max(1));
    if job.kind == Kind::Media {
        return match tokio::time::timeout(timeout * 2, relay_engine::media_info(&client, &url))
            .await
        {
            Ok(Ok(_)) => Ok(NewLink::Stream),
            Ok(Err(e)) => Err(format!("that link doesn't work: {e}")),
            Err(_) => Err("that link doesn't answer".into()),
        };
    }
    let file = match tokio::time::timeout(timeout, relay_engine::probe(&client, &url)).await {
        Ok(Ok(f)) => f,
        Ok(Err(e)) if e.is_link_dead() => {
            return Err(format!("that link doesn't work either: {}", dead_link(&e)))
        }
        Ok(Err(e)) => return Err(format!("that link doesn't work: {}", e.brief())),
        Err(_) => return Err("that link doesn't answer".into()),
    };
    if is_page_type(file.content_type.as_deref()) && expects_file(job) {
        return Err("that link leads to a web page, not the file".into());
    }
    match job.total {
        Some(t) if file.size != Some(t) => Err(format!(
            "that link is to another file: {} instead of {}",
            file.size
                .map_or("an unknown size".into(), relay_engine::media::bytes),
            relay_engine::media::bytes(t)
        )),
        _ => Ok(NewLink::File(file)),
    }
}

/// Look on the page a download came from for a new link to its file: one
/// with the same name and size.
async fn new_link_on_page(m: &Manager, id: JobId) -> Option<(String, NewLink)> {
    let job = m.job(id)?;
    let page = job.browser.as_ref()?.referrer.clone()?;
    let old = job.sources.first()?.clone();
    if old == page {
        return None;
    }
    let settings = m.settings();
    let client = m.client_for(&job, &settings).ok()?;
    let page = with_login(&page, &settings.logins);
    let read = relay_engine::inspect(&client, &page);
    let Inspection::Page(found) = tokio::time::timeout(Duration::from_secs(30), read)
        .await
        .ok()?
        .ok()?
    else {
        return None;
    };
    let names: Vec<String> = [
        job.name.clone(),
        job.file_name.clone(),
        guess_name(Kind::Http, &old),
    ]
    .into_iter()
    .flatten()
    .map(|n| n.to_lowercase())
    .collect();
    let same_name = |f: &Found| {
        [Some(f.name.clone()), guess_name(Kind::Http, &f.url)]
            .into_iter()
            .flatten()
            .any(|n| names.contains(&n.to_lowercase()))
    };
    for f in found
        .found
        .iter()
        .filter(|f| f.url != old && same_name(f))
        .take(5)
    {
        if let Ok(file) = check_new_link(m, &job, &f.url, None).await {
            return Some((f.url.clone(), file));
        }
    }
    None
}

/// Why the file at a download's link isn't the one it began (or was
/// added) with: another size, or a web page where a file was expected, as
/// an expired link often leads to a sign-in page.
fn changed_file(job: &Job, file: &relay_engine::RemoteFile) -> Option<String> {
    if let Some(t) = job.total.filter(|_| job.downloaded > 0) {
        if file.size != Some(t) {
            return Some(format!(
                "the link now leads to another file ({} instead of {}); it may have expired",
                file.size
                    .map_or("an unknown size".into(), relay_engine::media::bytes),
                relay_engine::media::bytes(t)
            ));
        }
    }
    (is_page_type(file.content_type.as_deref()) && expects_file(job))
        .then(|| "the link now leads to a web page, not the file; it may have expired".into())
}

fn is_page_type(mime: Option<&str>) -> bool {
    matches!(mime, Some("text/html" | "application/xhtml+xml"))
}

/// The download is of a file that isn't a web page, by its name.
fn expects_file(job: &Job) -> bool {
    let name = job
        .file_name
        .clone()
        .or_else(|| job.name.clone())
        .or_else(|| guess_name(Kind::Http, job.sources.first()?));
    name.is_some_and(|n| {
        let n = n.to_lowercase();
        let page = [".htm", ".html", ".xhtml", ".php", ".asp", ".aspx", ".jsp"]
            .iter()
            .any(|e| n.ends_with(e));
        !page && Category::of_name(&n) != Category::Other
    })
}

async fn run_http_once(m: &Manager, id: JobId, cancel: &CancellationToken) -> Ended {
    let Some(job) = m.job(id) else {
        return Ended::Stopped;
    };
    let settings = m.settings();
    let timeout = Duration::from_secs(settings.timeout_secs.max(1));
    let checksum = match job
        .checksum
        .as_deref()
        .map(str::parse::<Checksum>)
        .transpose()
    {
        Ok(c) => c,
        Err(e) => return Ended::Failed(e),
    };
    m.edit(id, |j| {
        j.live.detail = if j.sources.len() > 1 {
            format!("Checking {} sources", j.sources.len())
        } else {
            "Connecting".into()
        }
    });
    let request = Request {
        urls: job
            .sources
            .iter()
            .map(|u| with_login(u, &settings.logins))
            .collect(),
        metalink: None,
        checksum,
        discover: settings.discover_mirrors,
        timeout,
    };
    let client = match m.client_for(&job, &settings) {
        Ok(c) => c,
        Err(e) => return Ended::Failed(e),
    };
    // Not while others use all the connections the server takes: it might
    // refuse, or block us for it.
    let servers = &m.inner.servers;
    let first = request.urls.first().cloned().unwrap_or_default();
    if servers.full(&first) {
        m.edit(id, |j| {
            j.live.detail = "Waiting for other downloads from this server".into()
        });
    }
    let room = tokio::select! {
        room = servers.make_room(&first) => room,
        _ = cancel.cancelled() => return Ended::Stopped,
    };
    let plan = tokio::select! {
        r = plan(&client, &request) => match r {
            Ok(p) => p,
            Err(e) => return e.into(),
        },
        _ = cancel.cancelled() => return Ended::Stopped,
    };
    // Not a different file (or a sign-in page) in place of the one begun.
    if let Some(why) = changed_file(&job, &plan.target.file) {
        return Ended::Expired(why);
    }
    let category = Category::of_file(
        job.file_name.as_deref().unwrap_or(&plan.name),
        plan.target.file.content_type.as_deref(),
    );
    // Choose the file name (and the folder, when sorting by type) once; a
    // resumed download keeps it.
    let path = {
        let mut st = m.lock();
        let folder = st.settings.folder_for(category);
        let taken: Vec<PathBuf> = st
            .jobs
            .iter()
            .filter(|j| j.id != id)
            .filter_map(|j| j.path.clone())
            .chain(st.deleting.iter().cloned())
            .collect();
        let Some(j) = st.jobs.iter_mut().find(|j| j.id == id) else {
            return Ended::Stopped;
        };
        if j.sort && j.path.is_none() {
            j.dir = folder;
        }
        j.sort = false;
        j.category = Some(category);
        let path = j
            .path
            .get_or_insert_with(|| {
                let name = j.file_name.as_deref().unwrap_or(&plan.name);
                unique_path(&j.dir, name, &taken)
            })
            .clone();
        j.name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        j.total = plan.target.file.size;
        let relinked = j.live.notes.iter().any(|n| n == RELINKED);
        j.live.notes = plan.notes.clone();
        if relinked {
            j.live.notes.insert(0, RELINKED.into());
        }
        j.live.notes.extend(
            plan.rejected
                .iter()
                .map(|r| format!("Not used: {} ({})", r.url, r.reason)),
        );
        j.live.detail.clear();
        st.dirty = true;
        path
    };
    m.notify();
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return Ended::Failed(format!(
                "can't create the folder {}: {}",
                dir.display(),
                io_in_words(&e)
            ));
        }
    }

    let opts = Options {
        connections: settings
            .connections
            .unwrap_or(Options::default().connections)
            .max(1),
        auto_connections: settings.connections.is_none(),
        max_per_source: settings.max_per_server.max(1),
        max_connections: settings.max_connections.max(1),
        read_timeout: timeout,
        limit: Some(m.limit_for(job.queue)),
        servers: Some(m.inner.servers.clone()),
        early: m.early(id),
        ..Options::default()
    };
    let (tx, rx) = watch::channel(Progress::default());
    drop(room);
    let mut task = {
        let (target, cancel) = (plan.target, cancel.clone());
        let path = path.clone();
        m.inner
            .rt
            .spawn(async move { download(&client, &target, &path, &opts, cancel, tx).await })
    };
    let mut meter = Meter::default();
    let apply = |meter: &mut Meter| {
        let p = rx.borrow().clone();
        m.edit(id, |j| {
            if p.total.is_some() || p.downloaded > 0 {
                j.status = Status::Downloading;
            }
            j.downloaded = p.downloaded;
            j.total = p.total.or(j.total);
            j.live.speed = meter.update(p.downloaded.saturating_sub(p.resumed_from));
            j.live.connections = p.active_connections;
            j.live.sources = p.sources;
            j.live.pieces_verified = p.pieces_verified;
            j.live.pieces_total = p.pieces_total;
            j.live.pieces_repaired = p.pieces_repaired;
            j.live.waiting = p.retrying;
        });
    };
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let result = loop {
        tokio::select! {
            r = &mut task => break r,
            _ = tick.tick() => apply(&mut meter),
        }
    };
    apply(&mut meter);
    match result {
        Ok(Ok(Outcome::Completed(_))) => Ended::Completed,
        Ok(Ok(Outcome::Paused { .. })) => Ended::Stopped,
        Ok(Err(e)) => e.into(),
        Err(e) => Ended::Failed(format!("internal error: {e}")),
    }
}

async fn run_media(m: &Manager, id: JobId, cancel: &CancellationToken) -> Ended {
    use relay_engine::{download_media, MediaOptions, MediaOutcome, MediaProgress, MediaStage};

    let Some(job) = m.job(id) else {
        return Ended::Stopped;
    };
    let settings = m.settings();
    let timeout = Duration::from_secs(settings.timeout_secs.max(1));
    let client = match m.client_for(&job, &settings) {
        Ok(c) => c,
        Err(e) => return Ended::Failed(e),
    };
    // A video on a site's page, through yt-dlp.
    let site =
        job.media.as_ref().is_some_and(|p| p.site) || unsupported_site(&job.sources[0]).is_some();
    let site_opts = if site {
        if !m.video_helpers_ready() {
            m.edit(id, |j| {
                j.live.detail = "Getting yt-dlp and Deno (once)".into()
            });
        }
        let ready = m.ready_site_options(&settings, job.browser.as_ref());
        let opts = tokio::select! {
            r = ready => r,
            _ = cancel.cancelled() => return Ended::Stopped,
        };
        match opts {
            Ok(o) => Some(o),
            Err(e) => return Ended::Failed(e),
        }
    } else {
        None
    };
    m.edit(id, |j| {
        j.live.detail = if site {
            "Asking the site".into()
        } else {
            "Reading the stream".into()
        }
    });
    let read = async {
        match &site_opts {
            Some(o) => m.site_info_with(&job.sources[0], o).await,
            None => {
                let url = with_login(&job.sources[0], &settings.logins);
                relay_engine::media_info(&client, &url).await
            }
        }
    };
    let info = tokio::select! {
        r = read => match r {
            Ok(i) => i,
            Err(e) => return e.into(),
        },
        _ = cancel.cancelled() => return Ended::Stopped,
    };
    let pick = job.media.clone().unwrap_or_default();
    let choice = choose(&info, &pick, &settings);
    let category = media_category(&choice);
    // The base of the file names (the extension comes from what is inside)
    // and the folder; chosen once, so a resumed download finds its parts.
    let out = {
        let mut st = m.lock();
        let folder = st.settings.folder_for(category);
        let taken: Vec<PathBuf> = st
            .jobs
            .iter()
            .filter(|j| j.id != id)
            .filter_map(|j| j.path.clone())
            .chain(st.deleting.iter().cloned())
            .collect();
        let Some(j) = st.jobs.iter_mut().find(|j| j.id == id) else {
            return Ended::Stopped;
        };
        if j.sort && j.path.is_none() {
            j.dir = folder;
        }
        j.sort = false;
        j.category = Some(category);
        // The site's title names it better than its address.
        let guessed = j.name.is_none()
            || j.name.as_deref() == Some(relay_engine::stream_name(&j.sources[0]).as_str());
        if site && guessed && j.path.is_none() {
            if let Some(title) = info.title.as_deref().and_then(safe_name) {
                j.name = Some(title);
            }
        }
        // The site's thumbnail beats a still the browser took.
        if let Some(image) = info.image.clone().filter(|i| usable_image(i)) {
            if site || j.image.is_none() {
                j.image = Some(image);
            }
        }
        let stem = j
            .name
            .clone()
            .unwrap_or_else(|| relay_engine::stream_name(&j.sources[0]));
        let out = j
            .path
            .get_or_insert_with(|| unique_path(&j.dir, &stem, &taken))
            .clone();
        if site {
            for f in [&choice.video, &choice.audio].into_iter().flatten() {
                if !j.begun.contains(f) {
                    j.begun.push(f.clone());
                }
            }
        }
        j.total = (!info.live).then(|| info.estimate(&choice)).flatten();
        j.live.notes = describe(&info, &choice);
        j.live.detail.clear();
        st.dirty = true;
        out
    };
    m.notify();
    if let Some(dir) = out.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return Ended::Failed(format!(
                "can't create the folder {}: {}",
                dir.display(),
                io_in_words(&e)
            ));
        }
    }

    let opts = MediaOptions {
        connections: settings
            .connections
            .unwrap_or(MediaOptions::default().connections)
            .clamp(1, settings.max_connections.max(1)),
        read_timeout: timeout,
        limit: Some(m.limit_for(job.queue)),
        ffmpeg: m.ffmpeg(),
        ytdlp: site_opts.as_ref().map(|o| o.ytdlp.clone()),
        browser: site_opts.as_ref().and_then(|o| o.browser.clone()),
        proxy: site_opts.as_ref().and_then(|o| o.proxy.clone()),
        deno: site_opts.as_ref().and_then(|o| o.deno.clone()),
        early: m.early(id),
        ..MediaOptions::default()
    };
    let (tx, rx) = watch::channel(MediaProgress::default());
    let mut task = {
        let (cancel, out) = (cancel.clone(), out.clone());
        m.inner.rt.spawn(async move {
            download_media(&client, &info, &choice, &out, &opts, cancel, tx).await
        })
    };
    let mut meter = Meter::default();
    let apply = |meter: &mut Meter| {
        let p = rx.borrow().clone();
        m.edit(id, |j| {
            j.downloaded = p.downloaded;
            j.live.speed = meter.update(p.downloaded.saturating_sub(p.resumed_from));
            let (status, detail) = match p.stage {
                MediaStage::Starting => (Status::Starting, String::new()),
                MediaStage::Downloading => (Status::Downloading, String::new()),
                MediaStage::Recording => (
                    Status::Downloading,
                    format!("Recording live: {}", clock(p.seconds_done)),
                ),
                MediaStage::Joining => (Status::Downloading, "Joining video and sound".into()),
            };
            j.status = status;
            j.live.detail = detail;
            // Sizes are estimates until the end: from the stream's
            // bandwidth, then from how much of its length is in.
            if p.stage != MediaStage::Recording {
                j.total = match p.fraction() {
                    Some(f) if f > 0.02 => {
                        Some(((p.downloaded as f64 / f) as u64).max(p.downloaded))
                    }
                    _ => p.estimated_total.or(j.total),
                };
            }
        });
    };
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let result = loop {
        tokio::select! {
            r = &mut task => break r,
            _ = tick.tick() => apply(&mut meter),
        }
    };
    apply(&mut meter);
    match result {
        Ok(Ok(MediaOutcome::Completed(mut s))) => {
            if let Some(joined) = join_with_ffmpeg(m, id, &s, cancel).await {
                s.size = std::fs::metadata(&joined).map_or(s.size, |f| f.len());
                s.path = joined;
                s.other_files.clear();
            }
            m.edit(id, |j| {
                // Pieces of a quality it was begun in and then not finished.
                for f in relay_engine::media::site_pieces(&out, &std::mem::take(&mut j.begun)) {
                    let _ = std::fs::remove_file(f);
                }
                j.name = s.path.file_name().map(|n| n.to_string_lossy().into_owned());
                j.path = Some(s.path.clone());
                j.files = s.other_files.clone();
                j.total = Some(s.size);
                j.downloaded = s.size;
                if !s.other_files.is_empty() {
                    j.live.notes.push(
                        "Video and sound are separate files: ffmpeg is needed to join them.".into(),
                    );
                }
            });
            Ended::Completed
        }
        Ok(Ok(MediaOutcome::Paused)) => Ended::Stopped,
        Ok(Err(e)) => e.into(),
        Err(e) => Ended::Failed(format!("internal error: {e}")),
    }
}

/// A video and its sound that couldn't be joined without ffmpeg: fetch it
/// (once), and join them. `None` if there's nothing to join, or it can't be
/// done: then they stay two files.
async fn join_with_ffmpeg(
    m: &Manager,
    id: u64,
    s: &relay_engine::media::MediaSummary,
    cancel: &CancellationToken,
) -> Option<PathBuf> {
    let [sound] = &s.other_files[..] else {
        return None;
    };
    let allowed = &m.inner.auto_helpers;
    if m.ffmpeg().is_some() || !allowed.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let say = |detail: String| m.edit(id, |j| j.live.detail = detail.clone());
    say("Getting ffmpeg, to join the sound (once)".into());
    let said = std::sync::atomic::AtomicU64::new(0);
    let get = m.get_ffmpeg(|done, all| {
        let percent = done * 100 / all.unwrap_or(0).max(1);
        if all.is_some() && said.swap(percent, std::sync::atomic::Ordering::Relaxed) != percent {
            say(format!(
                "Getting ffmpeg, to join the sound (once): {percent}%"
            ));
        }
    });
    let ffmpeg = tokio::select! {
        r = get => r.ok()?,
        _ = cancel.cancelled() => return None,
    };
    say("Joining video and sound".into());
    relay_engine::media::join_separate(&s.path, sound, &ffmpeg)
        .await
        .ok()
}

/// The quality and sound to download: the ones picked, if the stream still
/// has them, else by quality and language.
fn choose(info: &MediaInfo, pick: &MediaPick, settings: &Settings) -> MediaChoice {
    let quality = pick
        .quality
        .as_deref()
        .unwrap_or(&settings.video_quality)
        .parse()
        .unwrap_or(relay_engine::Quality::Best);
    let language = pick
        .language
        .as_deref()
        .or(settings.audio_language.as_deref());
    let auto = info.choose(quality, language);
    let has_video = |id: &String| info.variants.iter().any(|v| &v.id == id);
    let has_audio = |id: &String| info.audio.iter().any(|a| &a.id == id);
    match (&pick.choice.video, &pick.choice.audio) {
        (Some(v), a) if has_video(v) => MediaChoice {
            video: Some(v.clone()),
            audio: match a {
                Some(a) if has_audio(a) => Some(a.clone()),
                _ => auto.audio,
            },
        },
        // Only the sound.
        (None, Some(a)) if has_audio(a) => MediaChoice {
            video: None,
            audio: Some(a.clone()),
        },
        (None, _) if pick.sound_only && !info.audio.is_empty() => MediaChoice {
            video: None,
            audio: info.choose_sound(language),
        },
        _ => auto,
    }
}

/// Lines for the details: what was chosen.
fn describe(info: &MediaInfo, choice: &MediaChoice) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(v) = choice
        .video
        .as_ref()
        .and_then(|id| info.variants.iter().find(|v| &v.id == id))
    {
        notes.push(format!("Video: {}", v.label()));
    }
    if let Some(a) = choice
        .audio
        .as_ref()
        .and_then(|id| info.audio.iter().find(|a| &a.id == id))
    {
        notes.push(format!("Sound: {}", a.label()));
    }
    if info.live {
        notes.push("Live stream: recorded until paused".into());
    }
    notes
}

/// Whether each queue's schedule allows downloads now (`None`: the main
/// queue).
fn windows(settings: &Settings) -> HashMap<Option<u32>, bool> {
    std::iter::once(None)
        .chain(settings.queues.iter().map(|q| Some(q.id)))
        .map(|q| (q, settings.schedule_of(q).allows_now()))
        .collect()
}

/// Seconds as "1:02:03" or "2:03".
fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(feature = "torrent")]
fn torrent_options(s: &Settings) -> relay_engine::TorrentOptions {
    relay_engine::TorrentOptions {
        out_dir: s.download_dir.clone(),
        seed_ratio: s.seed_ratio,
        listen_port: s.torrent_port,
        upnp: s.upnp,
        dht: s.dht,
        interface: s.torrent_interface.clone(),
        download_limit: s
            .torrent_down_limit
            .or(s.speed_limit.map(|l| l.clamp(1, u32::MAX as u64) as u32)),
        upload_limit: s.torrent_up_limit,
        proxy: s.proxy.clone().filter(|p| !p.trim().is_empty()),
        ..Default::default()
    }
}

/// A torrent's files, size and progress from its chosen files.
fn apply_choice(j: &mut Job) {
    let Some(meta) = &j.torrent else {
        return;
    };
    let chosen = || {
        meta.files
            .iter()
            .filter(|f| TorrentMeta::is_chosen(&j.torrent_files, f.index))
    };
    j.files = chosen().map(|f| meta.folder.join(&f.path)).collect();
    j.total = Some(chosen().map(|f| f.size).sum());
    j.downloaded = chosen().map(|f| f.done.min(f.size)).sum();
    j.path = Some(if meta.files.len() == 1 && meta.folder == j.dir {
        meta.folder.join(&meta.files[0].path)
    } else {
        meta.folder.clone()
    });
}

/// Keep what the torrent says about itself, and each file's progress.
#[cfg(feature = "torrent")]
fn keep_torrent_meta(j: &mut Job, info: &TorrentInfo, progress: &[u64]) {
    let known = j
        .torrent
        .as_ref()
        .is_some_and(|t| t.info_hash == info.info_hash);
    if !known {
        j.torrent = Some(TorrentMeta {
            info_hash: info.info_hash.clone(),
            files: info
                .files
                .iter()
                .map(|f| TorrentEntry {
                    index: f.index,
                    path: f.path.clone(),
                    size: f.size,
                    done: 0,
                })
                .collect(),
            folder: info.folder.clone(),
            piece_size: info.piece_size,
            pieces: info.pieces,
            private: info.private,
            trackers: info.trackers.clone(),
            comment: info.comment.clone(),
            created_by: info.created_by.clone(),
            created: info.created,
        });
    }
    let mut elsewhere = false;
    if let Some(t) = &mut j.torrent {
        // The user had renamed it, and it's downloading again under its own
        // name.
        elsewhere = t.folder != info.folder
            || (info.files.len() == 1
                && t.files
                    .first()
                    .is_some_and(|f| f.path != info.files[0].path));
        if elsewhere {
            t.folder.clone_from(&info.folder);
            for (f, i) in t.files.iter_mut().zip(&info.files) {
                f.path.clone_from(&i.path);
            }
        }
        for f in &mut t.files {
            if let Some(&b) = progress.get(f.index) {
                f.done = b.min(f.size);
            }
        }
    }
    if known && !elsewhere && !j.files.is_empty() {
        // Only the progress moved (the file list is redone when the
        // choice changes): a torrent can have thousands of files.
        if let Some(t) = &j.torrent {
            j.downloaded = t
                .files
                .iter()
                .filter(|f| TorrentMeta::is_chosen(&j.torrent_files, f.index))
                .map(|f| f.done)
                .sum();
        }
    } else {
        apply_choice(j);
    }
}

#[cfg(feature = "torrent")]
fn peer_of(p: &relay_engine::PeerInfo) -> Peer {
    Peer {
        addr: p.addr.to_string(),
        client: p.client.clone(),
        connection: p.connection.map(|c| match c {
            relay_engine::PeerConnection::Tcp => "TCP",
            relay_engine::PeerConnection::Utp => "uTP",
            relay_engine::PeerConnection::Proxy => "Proxy",
        }),
        downloaded: p.downloaded,
        uploaded: p.uploaded,
        download_speed: p.download_speed,
        upload_speed: p.upload_speed,
    }
}

#[cfg(feature = "torrent")]
async fn run_torrent(m: &Manager, id: JobId, cancel: &CancellationToken) -> Ended {
    use relay_engine::{download_torrent, TorrentOutcome, TorrentProgress, TorrentState};

    let Some(job) = m.job(id) else {
        return Ended::Stopped;
    };
    let settings = m.settings();
    let mut opts = torrent_options(&settings);
    opts.out_dir = job.dir.clone();
    opts.only_files = job.torrent_files.clone();
    opts.early = m.early(id);
    // Sorting by type: the folder is chosen once the file list is known.
    let sorted_into: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    if job.sort && job.path.is_none() {
        let slot = sorted_into.clone();
        opts.out_dir = settings.download_dir.clone();
        opts.choose_folder = Some(relay_engine::ChooseFolder(Arc::new(move |files| {
            let dir = settings.folder_for(torrent_category(files));
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
            dir
        })));
    }
    let (choose, choice) = watch::channel(job.torrent_files.clone());
    opts.file_choice = Some(choice);
    if let Some(r) = m.lock().running.get_mut(&id) {
        r.file_choice = Some(choose);
    }
    let magnet = !job.sources[0].to_ascii_lowercase().ends_with(".torrent");
    let (tx, rx) = watch::channel(TorrentProgress::default());
    let mut task = {
        let (source, cancel) = (job.sources[0].clone(), cancel.clone());
        m.inner
            .rt
            .spawn(async move { download_torrent(&source, &opts, cancel, tx).await })
    };
    let apply = || {
        let p = rx.borrow().clone();
        m.edit(id, |j| {
            if let Some(name) = &p.name {
                j.name = Some(name.clone());
            }
            if let Some(info) = &p.info {
                if let Some(dir) = sorted_into.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    j.dir = dir;
                    j.sort = false;
                }
                if j.category.is_none() {
                    let chosen: Vec<TorrentFile> = info
                        .files
                        .iter()
                        .filter(|f| TorrentMeta::is_chosen(&j.torrent_files, f.index))
                        .cloned()
                        .collect();
                    j.category = Some(torrent_category(&chosen));
                }
                keep_torrent_meta(j, info, &p.file_progress);
            } else {
                j.downloaded = j.total.map_or(p.downloaded, |t| p.downloaded.min(t));
            }
            j.uploaded = p.uploaded;
            j.live.speed = p.download_speed as f64;
            j.live.upload_speed = p.upload_speed as f64;
            j.live.peers = p.peers;
            j.live.seeders = p.seeders;
            j.live.known_peers = p.known_peers;
            j.live.web_seeds = p.web_seeds;
            j.live.peer_list = p.peer_list.iter().map(peer_of).collect();
            let (status, detail) = match p.state {
                TorrentState::Metadata if magnet => (
                    Status::Starting,
                    format!("Getting metadata from peers ({} known)", p.known_peers),
                ),
                TorrentState::Metadata => (Status::Starting, "Reading the torrent".into()),
                TorrentState::Checking => (Status::Starting, "Checking files on disk".into()),
                TorrentState::Downloading | TorrentState::Paused => {
                    (Status::Downloading, String::new())
                }
                TorrentState::Seeding => (Status::Seeding, String::new()),
            };
            j.status = status;
            j.live.detail = detail;
        });
    };
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let result = loop {
        tokio::select! {
            r = &mut task => break r,
            _ = tick.tick() => apply(),
        }
    };
    apply();
    match result {
        Ok(Ok(TorrentOutcome::Completed(s))) => {
            m.edit(id, |j| j.uploaded = s.uploaded);
            Ended::Completed
        }
        Ok(Ok(TorrentOutcome::Paused)) => Ended::Stopped,
        Ok(Err(e)) => Ended::Failed(e.in_words(None)),
        Err(e) => Ended::Failed(format!("internal error: {e}")),
    }
}

#[cfg(not(feature = "torrent"))]
async fn run_torrent(_: &Manager, _: JobId, _: &CancellationToken) -> Ended {
    Ended::Failed("this build has no BitTorrent support".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_qualities_are_other_downloads() {
        let link = vec!["https://www.youtube.com/watch?v=x".to_owned()];
        let pick = |q: &str| MediaPick {
            quality: Some(q.into()),
            ..Default::default()
        };
        let job: Job = serde_json::from_value(serde_json::json!({
            "id": 1, "kind": "Media", "sources": link, "dir": "/tmp",
            "status": "Downloading", "added": 0,
        }))
        .map(|mut j: Job| {
            j.media = Some(pick("360p"));
            j
        })
        .unwrap();
        assert!(same_download(&job, &link, Some(&pick("360p"))));
        assert!(!same_download(&job, &link, Some(&pick("720p"))));
        let sound = MediaPick {
            sound_only: true,
            ..Default::default()
        };
        assert!(!same_download(&job, &link, Some(&sound)));
        assert!(!same_download(
            &job,
            &["https://other".to_owned()],
            Some(&pick("360p"))
        ));
    }

    #[test]
    fn picks_described_without_ids() {
        let info: MediaInfo = serde_json::from_value(serde_json::json!({
            "url": "https://example.com/watch?v=x", "kind": "Site", "live": false,
            "duration": 60.0, "protected": false,
            "variants": [
                {"id": "137", "height": 1080, "bandwidth": 4000000},
                {"id": "22", "height": 720, "bandwidth": 2000000},
            ],
            "audio": [
                {"id": "140-0", "language": "en", "bandwidth": 128000, "default": true},
                {"id": "140-1", "language": "pl", "bandwidth": 128000, "default": false},
            ],
        }))
        .unwrap();
        let settings = Settings::default();
        let pick = |q: Option<&str>, l: Option<&str>, sound_only| MediaPick {
            quality: q.map(Into::into),
            language: l.map(Into::into),
            sound_only,
            ..Default::default()
        };
        let c = choose(&info, &pick(Some("720p"), Some("pl"), false), &settings);
        assert_eq!(
            (c.video.as_deref(), c.audio.as_deref()),
            (Some("22"), Some("140-1"))
        );
        let c = choose(&info, &pick(None, Some("pl"), true), &settings);
        assert_eq!(
            (c.video.as_deref(), c.audio.as_deref()),
            (None, Some("140-1"))
        );
        let c = choose(&info, &pick(None, None, true), &settings);
        assert_eq!(
            (c.video.as_deref(), c.audio.as_deref()),
            (None, Some("140-0"))
        );
        let sorted = Settings {
            sort_by_type: true,
            ..Default::default()
        };
        assert_eq!(
            first_folder(&sorted, Kind::Media, None, Some(&pick(None, None, true))),
            sorted.folder_for(Category::Music)
        );
    }

    #[test]
    fn pictures_for_downloads() {
        assert!(usable_image("https://example.com/a.jpg"));
        assert!(usable_image("data:image/jpeg;base64,/9j/4AAQ"));
        assert!(!usable_image("data:text/html;base64,PGh0bWw+"));
        assert!(!usable_image("file:///etc/passwd"));
        assert!(!usable_image(&format!(
            "data:image/png;base64,{}",
            "A".repeat(300_000)
        )));
    }

    #[test]
    fn names_before_the_server_answers() {
        assert_eq!(
            guess_name(Kind::Http, "https://x.org/a/b%20c.iso?x=1").as_deref(),
            Some("b c.iso")
        );
        assert_eq!(guess_name(Kind::Http, "https://x.org/"), None);
        assert_eq!(guess_name(Kind::Http, "https://x.org"), None);
        assert_eq!(
            guess_name(
                Kind::Torrent,
                "magnet:?xt=urn:btih:abc&dn=Some+Linux%20ISO&tr=x"
            )
            .as_deref(),
            Some("Some Linux ISO")
        );
    }

    #[test]
    fn free_names() {
        let dir = std::env::temp_dir().join(format!("relay-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(unique_path(&dir, "a.iso", &[]), dir.join("a.iso"));
        std::fs::write(dir.join("a.iso"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "a.iso", &[]), dir.join("a (2).iso"));
        std::fs::write(dir.join("a (2).iso.part"), b"x").unwrap();
        let taken = [dir.join("a (3).iso")];
        assert_eq!(unique_path(&dir, "a.iso", &taken), dir.join("a (4).iso"));
        assert_eq!(unique_path(&dir, "README", &[]), dir.join("README"));
        std::fs::write(dir.join("README"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "README", &[]), dir.join("README (2)"));
        assert_eq!(unique_path(&dir, ".bashrc", &[]), dir.join(".bashrc"));
    }
}
