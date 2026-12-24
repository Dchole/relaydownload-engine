//! What earlier downloads learned about servers: how many connections each
//! one takes. A server tells only by refusing one too many, and some block
//! an address after a few of those, so it's worth finding out only once.

use crate::error::Result;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DAY: u64 = 24 * 60 * 60;
/// How long a limit is trusted (seconds) when it was found once: servers
/// change, and it may have been a bad moment.
const KEPT: u64 = DAY;
/// The same when it was found again after that.
const KEPT_CONFIRMED: u64 = 7 * DAY;
/// Finding a limit again confirms it only this long after the last time.
const APART: u64 = DAY / 2;
/// Entries this old are deleted. Until then they can still be confirmed.
const DELETED: u64 = 30 * DAY;

/// How often to look whether a connection is free, and how long to wait for a
/// download to give one up: one with a fixed number of them never does.
const LOOK_AGAIN: Duration = Duration::from_millis(50);
const GIVE_UP_ONE: Duration = Duration::from_secs(5);
/// A server may count a connection for this long after it was closed.
pub(crate) const STILL_COUNTED: Duration = Duration::from_millis(250);

/// The connection limits of servers, shared by all downloads that hold it.
/// Downloads from the same server at the same time divide its connections
/// among them, and wait when there are more of them than connections.
///
/// Give it to downloads with [`Options::servers`](crate::Options::servers).
#[derive(Debug, Default)]
pub struct ServerLimits {
    file: Option<PathBuf>,
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    known: BTreeMap<String, Known>,
    /// Servers whose entry isn't in the file yet, or is to go from it.
    unsaved: BTreeSet<String>,
    now: HashMap<String, Now>,
    next_id: u64,
}

/// One server's entry in the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Known {
    /// Connections it takes at once.
    limit: usize,
    /// One more was refused by itself, too. Otherwise the refusals may have
    /// been about how fast the requests came.
    sure: bool,
    /// When it was found, in seconds since 1970, and how many times.
    found: u64,
    times: u32,
    /// It limits how many requests it gets, too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    rationed: bool,
}

/// The downloads using a server at this moment.
#[derive(Debug, Default)]
struct Now {
    /// In the order they came.
    downloads: Vec<u64>,
    /// Connections receiving data, over all of them.
    streaming: usize,
    /// When there were more than now, and how many.
    before: Vec<(Instant, usize)>,
}

impl Now {
    /// Connections the server may be counting.
    fn counted(&self) -> usize {
        self.before
            .iter()
            .filter(|(until, _)| until.elapsed() < STILL_COUNTED)
            .map(|(_, streaming)| *streaming)
            .fold(self.streaming, usize::max)
    }

    fn set_streaming(&mut self, streaming: usize) {
        if streaming < self.streaming {
            self.before.retain(|(t, _)| t.elapsed() < STILL_COUNTED);
            self.before.push((Instant::now(), self.streaming));
        }
        self.streaming = streaming;
    }
}

/// How many connections a download may have to a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Share {
    /// 0: others use all of them.
    pub connections: usize,
    pub sure: bool,
    /// The server limits how many requests it gets, too.
    pub rationed: bool,
}

impl Known {
    fn trusted(&self, now: u64) -> bool {
        let kept = if self.times > 1 { KEPT_CONFIRMED } else { KEPT };
        // A date in the future comes from a clock that was wrong.
        self.limit > 0 && self.found <= now + DAY && now < self.found + kept
    }
}

impl ServerLimits {
    /// Remember them only as long as this value lives.
    pub fn in_memory() -> Arc<ServerLimits> {
        Arc::default()
    }

    /// Remember them in `file`, which several programs can use at once. One
    /// that is missing or damaged counts as empty.
    pub fn open(file: &Path) -> Arc<ServerLimits> {
        Arc::new(ServerLimits {
            file: Some(file.to_owned()),
            inner: Mutex::default(),
        })
    }

    /// The most connections the server of `url` takes, if that is known.
    pub fn get(&self, url: &str) -> Option<usize> {
        let server = server(url)?;
        self.reload();
        let inner = self.inner.lock().unwrap();
        let known = inner.known.get(&server)?;
        known.trusted(seconds()).then_some(known.limit)
    }

    /// Forget all of them.
    pub fn clear(&self) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.known.clear();
        inner.unsaved.clear();
        match self.file.as_ref().map(fs::remove_file) {
            Some(Err(e)) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// A download is going to use the server of `url`, until the place is
    /// dropped.
    pub(crate) fn enter(self: &Arc<Self>, url: &str) -> Option<Place> {
        let server = server(url)?;
        self.reload();
        let mut inner = self.inner.lock().unwrap();
        inner.next_id += 1;
        let id = inner.next_id;
        inner
            .now
            .retain(|_, now| !now.downloads.is_empty() || now.counted() > 0);
        inner
            .now
            .entry(server.clone())
            .or_default()
            .downloads
            .push(id);
        Some(Place {
            limits: self.clone(),
            server,
            id,
        })
    }

    /// Before asking a server about a file ([`plan`](crate::plan) or
    /// [`probe`](crate::probe)): wait until one of its connections is free.
    /// Downloads that use all of them give one up for it. Drop the result
    /// right before the download starts.
    pub async fn make_room(self: &Arc<Self>, url: &str) -> Room {
        self.make_room_for(url, 1).await
    }

    /// The same for up to `most` connections, but not more than its share.
    pub(crate) async fn make_room_for(self: &Arc<Self>, url: &str, most: usize) -> Room {
        let place = self.enter(url);
        let since = Instant::now();
        while let Some(place) = &place {
            let waiting = match place.share() {
                None => false,
                Some(s) if s.sure && s.connections == 0 => true,
                Some(s) => {
                    let wanted = s.connections.clamp(1, most);
                    place.free() < wanted && since.elapsed() < GIVE_UP_ONE
                }
            };
            if !waiting {
                break;
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
        Room { _place: place }
    }

    /// Other downloads use all the connections the server of `url` takes,
    /// so that one more has to wait for its turn.
    pub fn full(self: &Arc<Self>, url: &str) -> bool {
        self.enter(url)
            .and_then(|place| place.share())
            .is_some_and(|s| s.sure && s.connections == 0)
    }

    /// Take over what other programs wrote to the file.
    fn reload(&self) {
        let Some(file) = &self.file else { return };
        let mut saved = read(file);
        let mut inner = self.inner.lock().unwrap();
        for server in &inner.unsaved {
            match inner.known.get(server) {
                Some(k) => saved.insert(server.clone(), k.clone()),
                None => saved.remove(server),
            };
        }
        inner.known = saved;
    }

    /// Write what is new to the file. A failure only means finding out again.
    pub(crate) fn save(&self) {
        let Some(file) = &self.file else { return };
        if self.inner.lock().unwrap().unsaved.is_empty() {
            return;
        }
        self.reload();
        let mut inner = self.inner.lock().unwrap();
        let now = seconds();
        inner.known.retain(|_, k| now < k.found + DELETED);
        if write(file, &inner.known).is_ok() {
            inner.unsaved.clear();
        }
    }

    fn learn(&self, server: &str, limit: usize, sure: bool, now: u64) {
        let mut inner = self.inner.lock().unwrap();
        let before = inner.known.get(server);
        // A bad moment proves nothing against a limit that is certain.
        if limit == 0 || (!sure && before.is_some_and(|k| k.sure && k.trusted(now))) {
            return;
        }
        let times = match before {
            Some(k) if k.limit == limit && k.sure == sure => {
                k.times + u32::from(now >= k.found + APART)
            }
            _ => 1,
        };
        let known = Known {
            limit,
            sure,
            found: now,
            times,
            rationed: before.is_some_and(|k| k.rationed && k.trusted(now)),
        };
        inner.known.insert(server.to_owned(), known);
        inner.unsaved.insert(server.to_owned());
    }

    fn share(&self, server: &str, id: u64, now: u64) -> Option<Share> {
        let inner = self.inner.lock().unwrap();
        let known = inner.known.get(server).filter(|k| k.trusted(now))?;
        let downloads = &inner.now.get(server)?.downloads;
        let place = downloads.iter().position(|&d| d == id)?;
        let served = downloads.len().min(known.limit);
        let connections = if place < served {
            known.limit / served + usize::from(place < known.limit % served)
        } else {
            0
        };
        Some(Share {
            connections,
            sure: known.sure,
            rationed: known.rationed,
        })
    }
}

/// Room for one connection to a server: see [`ServerLimits::make_room`].
#[derive(Debug)]
pub struct Room {
    _place: Option<Place>,
}

/// A download's place among those using a server.
#[derive(Debug)]
pub(crate) struct Place {
    limits: Arc<ServerLimits>,
    server: String,
    id: u64,
}

impl Place {
    /// Its part of the connections the server takes, if that is known.
    pub fn share(&self) -> Option<Share> {
        self.limits.share(&self.server, self.id, seconds())
    }

    /// How many more connections the server takes at this moment.
    pub fn free(&self) -> usize {
        let inner = self.limits.inner.lock().unwrap();
        let counted = inner.now.get(&self.server).map_or(0, Now::counted);
        let known = inner.known.get(&self.server);
        known.map_or(usize::MAX, |k| k.limit.saturating_sub(counted))
    }

    /// The server refused more than `own` connections to this download, of
    /// which `streaming` receive data now.
    pub fn learn(&self, own: usize, streaming: usize, sure: bool) {
        let all = self.now(|now| now.streaming);
        let others = all.saturating_sub(streaming);
        self.limits
            .learn(&self.server, own + others, sure, seconds());
    }

    /// The server limits requests, not only connections. Its limit has to be
    /// known already.
    pub fn counts_requests(&self) {
        let mut inner = self.limits.inner.lock().unwrap();
        if let Some(known) = inner.known.get_mut(&self.server) {
            if !std::mem::replace(&mut known.rationed, true) {
                inner.unsaved.insert(self.server.clone());
            }
        }
    }

    /// The server has no limit after all.
    pub fn forget(&self) {
        let mut inner = self.limits.inner.lock().unwrap();
        if inner.known.remove(&self.server).is_some() {
            inner.unsaved.insert(self.server.clone());
        }
    }

    /// A connection started to receive data, or stopped.
    pub fn streaming(&self, more: bool) {
        self.now(|now| {
            now.set_streaming(if more {
                now.streaming + 1
            } else {
                now.streaming.saturating_sub(1)
            });
        });
    }

    fn now<T>(&self, f: impl FnOnce(&mut Now) -> T) -> T {
        let mut inner = self.limits.inner.lock().unwrap();
        f(inner.now.entry(self.server.clone()).or_default())
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.limits.inner.lock() {
            if let Some(now) = inner.now.get_mut(&self.server) {
                now.downloads.retain(|&d| d != self.id);
            }
        }
    }
}

/// The server of a link: `example.com`, or `example.com:8080`.
fn server(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

fn seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read(file: &Path) -> BTreeMap<String, Known> {
    fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write(file: &Path, known: &BTreeMap<String, Known>) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = crate::download::with_suffix(file, &format!(".{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    // It says which servers were used: only the user may read it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(&tmp)?;
    let written = serde_json::to_writer_pretty(&mut out, known).map_err(Into::into);
    drop(out);
    written
        .and_then(|()| fs::rename(&tmp, file))
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://example.com/a.zip";
    const T: u64 = 1_800_000_000;

    fn share(connections: usize) -> Option<Share> {
        Some(Share {
            connections,
            sure: true,
            rationed: false,
        })
    }

    #[test]
    fn a_limit_is_trusted_for_a_day_and_a_week_once_confirmed() {
        let l = ServerLimits::in_memory();
        let trusted = |now| l.inner.lock().unwrap().known["s"].trusted(now);
        l.learn("s", 3, true, T);
        assert!(trusted(T + KEPT - 1));
        assert!(!trusted(T + KEPT));
        // Found again at once: that's the same event.
        l.learn("s", 3, true, T + 60);
        assert!(!trusted(T + 60 + KEPT));
        // Found again the next day.
        l.learn("s", 3, true, T + 2 * DAY);
        assert!(trusted(T + 8 * DAY));
        assert!(!trusted(T + 9 * DAY));
        // Another number starts afresh.
        l.learn("s", 4, true, T + 8 * DAY);
        assert!(!trusted(T + 9 * DAY));
        // So does a clock that was far ahead.
        l.learn("s", 4, true, T + 400 * DAY);
        assert!(!trusted(T + 9 * DAY));
    }

    #[test]
    fn a_guess_doesnt_replace_a_certain_limit() {
        let l = ServerLimits::in_memory();
        let limit = || l.inner.lock().unwrap().known["s"].limit;
        l.learn("s", 5, false, T);
        l.learn("s", 3, true, T);
        l.learn("s", 1, false, T + 1);
        assert_eq!(limit(), 3);
        l.learn("s", 2, true, T + 2);
        assert_eq!(limit(), 2);
        l.learn("s", 6, false, T + 2 * DAY);
        assert_eq!(limit(), 6);
    }

    #[test]
    fn downloads_divide_the_connections() {
        let l = ServerLimits::in_memory();
        let a = l.enter(URL).unwrap();
        assert_eq!(a.share(), None);
        for _ in 0..3 {
            a.streaming(true);
        }
        // The second one gets nothing at all: the first has all there are.
        let b = l.enter("https://example.com/b.zip").unwrap();
        b.learn(0, 0, true);
        assert_eq!((a.share(), b.share()), (share(2), share(1)));
        let c = l.enter(URL).unwrap();
        let d = l.enter(URL).unwrap();
        let other = l.enter("https://example.com:8080/").unwrap();
        assert_eq!(other.share(), None);
        assert_eq!((c.share(), d.share()), (share(1), share(0)));
        drop(a);
        assert_eq!((b.share(), d.share()), (share(1), share(1)));
        drop((b, c));
        assert_eq!(d.share(), share(3));
        d.forget();
        assert_eq!(d.share(), None);
    }

    #[test]
    fn programs_share_the_file() {
        let dir = std::env::temp_dir().join(format!("relay-servers-{}", std::process::id()));
        let file = dir.join("new folder").join("servers.json");
        let (one, two) = (ServerLimits::open(&file), ServerLimits::open(&file));
        assert_eq!(one.get(URL), None);
        one.enter(URL).unwrap().learn(3, 0, true);
        one.save();
        two.enter("http://other.org:81/x")
            .unwrap()
            .learn(5, 0, false);
        two.save();
        for l in [&one, &two, &ServerLimits::open(&file)] {
            assert_eq!(l.get(URL), Some(3));
            assert_eq!(l.get("https://other.org:81"), Some(5));
        }
        two.enter(URL).unwrap().forget();
        two.save();
        assert_eq!(one.get(URL), None);
        one.clear().unwrap();
        one.clear().unwrap();
        assert_eq!(two.get("https://other.org:81"), None);
        fs::write(&file, "damaged").unwrap();
        assert_eq!(one.get(URL), None);
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A connection that was closed may still count for the server.
    #[tokio::test]
    async fn closed_connections_count_for_a_moment() {
        let limits = ServerLimits::in_memory();
        let url = "https://example.com/a";
        limits.learn("example.com", 2, true, seconds());
        let first = limits.enter(url).unwrap();
        first.streaming(true);
        first.streaming(true);
        assert_eq!(first.free(), 0);
        first.streaming(false);
        assert_eq!(first.free(), 0);
        let since = Instant::now();
        let room = limits.make_room(url).await;
        assert!(since.elapsed() >= STILL_COUNTED);
        assert!(since.elapsed() < GIVE_UP_ONE);
        assert_eq!(first.free(), 1);
        drop(room);

        // Also when nothing uses the server any more.
        first.streaming(false);
        drop(first);
        let next = limits.enter(url).unwrap();
        assert_eq!(next.free(), 1);
        tokio::time::sleep(STILL_COUNTED).await;
        assert_eq!(next.free(), 2);
        assert!(!limits.full(url));
    }
}
