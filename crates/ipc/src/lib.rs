//! The running app's local API: how a second launch, the browser extension's
//! native host and other programs reach the one running instance.
//!
//! The transport is a local socket that only the user can open: a named pipe
//! on Windows (its ACL grants only the owner and SYSTEM), a socket file on
//! Unix (mode 0600, normally in the app's data folder). Each message is one
//! line of JSON; a connection may send several requests, each answered in
//! order.
//!
//! ```text
//! → {"cmd":"add","sources":["https://example.com/a.zip"],"ask":true}
//! ← {"ok":true}
//! → {"cmd":"list"}
//! ← {"ok":true,"jobs":[{"id":3,"name":"a.zip","status":"downloading",…}]}
//! → {"cmd":"add","sources":["https://example.com/b.iso"],"queue":"Tonight"}
//! ← {"ok":true,"id":4}
//! ```

mod launch;

pub use launch::{allow_foreground, find_app, start_app};

use interprocess::local_socket::tokio::{prelude::*, Stream};
use interprocess::local_socket::{GenericFilePath, GenericNamespaced, ListenerOptions, Name};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// The longest request line accepted, so a bad client can't fill memory.
const MAX_LINE: usize = 1 << 20;

/// A request to the running app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    /// Is it running? Answers with its version and process id.
    Ping,
    /// Bring the window to the front.
    Show,
    /// Add a download.
    Add(AddLinks),
    /// The qualities and sound tracks a video offers, to choose one before
    /// adding it (with `video` and `audio`). `sources` holds the link: a
    /// video site's page or a stream; the browser's cookies, page and user
    /// agent are used as for `add`, and the other fields are ignored. Can
    /// take a while: the site is asked.
    Formats(AddLinks),
    /// Open the site grabber with a page to start from (the first of
    /// `sources`), to collect the files of it and the pages it links to.
    /// The user chooses how far to go and what to take; the browser's
    /// cookies and user agent are used to read the pages. The other fields
    /// are ignored.
    Grab(AddLinks),
    /// The downloads, newest first.
    List,
    Pause {
        id: u64,
    },
    Resume {
        id: u64,
    },
    Remove {
        id: u64,
        #[serde(default)]
        delete_files: bool,
    },
    /// The queues, the main one first.
    Queues,
    /// Put a download in a queue (by name; "Main queue" for the main one).
    Move {
        id: u64,
        queue: String,
    },
    /// Queue again a queue's paused and failed downloads.
    StartQueue {
        queue: String,
    },
    /// Pause a queue's downloads.
    StopQueue {
        queue: String,
    },
    /// Quit the app (pausing what is running; it resumes on the next start).
    Quit,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AddLinks {
    /// Links to one file (several are mirrors), or one torrent.
    pub sources: Vec<String>,
    /// Folder; the default download folder if not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// Add it paused.
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    /// The queue to put it in, by name; the main queue if not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
    /// Open the add dialog with these links for the user to confirm,
    /// instead of adding right away.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ask: bool,
    /// The page the links came from, sent as `Referer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referrer: Option<String>,
    /// The browser's `User-Agent`, for servers that check it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// The browser's cookies for the links, so downloads that need a
    /// sign-in work. Each is sent only to the hosts its domain allows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cookies: Vec<Cookie>,
    /// Each link is a download of its own (from "download all links", a
    /// list or a batch pattern), not mirrors of one file. With `ask`, the
    /// user picks which.
    #[serde(default, skip_serializing_if = "is_false")]
    pub separate: bool,
    /// The link is a video stream (HLS or DASH), as the browser saw from
    /// its type. Links ending in `.m3u8` or `.mpd` are anyway. With `ask`,
    /// the user picks the quality.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stream: bool,
    /// A picture standing for the download: the video's poster, or the
    /// page's sharing image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// For a stream: "best", "worst" or a height such as "720p" (the
    /// app's setting if not given).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    /// A name for the file, such as the page's title for a video (without
    /// an extension for a stream: it depends on what is inside).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// For a video: this quality, by the id `formats` gave (the sound then
    /// goes with it, in the preferred language).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<String>,
    /// For a video: this sound track, by the id `formats` gave. Without
    /// `video`: just the sound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
    /// The link is a video site's page, read by yt-dlp (as `formats` said),
    /// not a stream.
    #[serde(default, skip_serializing_if = "is_false")]
    pub site: bool,
    /// For a video without `video` and `audio`: the sound language to
    /// prefer ("pl", "en-US"), as a browser's menu that read the page
    /// itself chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// For a video without `video` and `audio`: only the sound (in
    /// `language`, else the original).
    #[serde(default, skip_serializing_if = "is_false")]
    pub sound_only: bool,
}

/// A cookie as the browser holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    /// `example.com`, or `.example.com` for one shared with subdomains.
    pub domain: String,
    /// Sent only to `domain` itself, not its subdomains.
    #[serde(default)]
    pub host_only: bool,
    #[serde(default = "root_path")]
    pub path: String,
    /// Sent only over HTTPS.
    #[serde(default)]
    pub secure: bool,
}

fn root_path() -> String {
    "/".into()
}

fn is_false(b: &bool) -> bool {
    !b
}

/// The answer to a request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For `ping`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// For `add` without `ask`: the new download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    /// For `add` of `separate` links without `ask`: the new downloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ids: Option<Vec<u64>>,
    /// For `list`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<Vec<JobInfo>>,
    /// For `formats`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formats: Option<Formats>,
    /// For `queues`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queues: Option<Vec<QueueInfo>>,
}

/// A queue, as `queues` reports it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueInfo {
    pub name: String,
    /// Downloads in it running at once.
    pub max_active: usize,
    /// Bytes per second over its downloads, when it has a limit of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_limit: Option<u64>,
    /// When its downloads may run ("02:00–08:00, Mon–Fri"), when it keeps
    /// to hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hours: Option<String>,
    /// Its downloads running, and waiting to.
    pub running: usize,
    pub waiting: usize,
}

/// What a video offers, as `formats` reports it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Formats {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The site, as people know it ("YouTube").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// Seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Read by yt-dlp: pass `site` back with `add`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub from_site: bool,
    /// Best first: each quality, then each sound track alone.
    pub options: Vec<FormatOption>,
}

/// One thing to download from a video.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FormatOption {
    /// "1080p · 120 MB", "Sound only · English · 3.2 MB".
    pub label: String,
    /// For `add`'s `video` (`None`: sound only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<String>,
    /// For `add`'s `audio`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
}

impl Response {
    pub fn ok() -> Response {
        Response {
            ok: true,
            ..Response::default()
        }
    }

    pub fn error(message: impl Into<String>) -> Response {
        Response {
            ok: false,
            error: Some(message.into()),
            ..Response::default()
        }
    }
}

/// A download, as `list` reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobInfo {
    pub id: u64,
    pub name: String,
    /// queued, starting, downloading, seeding, paused, completed, failed
    pub status: String,
    /// Bytes, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    pub downloaded: u64,
    /// Bytes per second.
    pub speed: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The queue it's in, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
}

/// Where the running instance listens. Derived from the data folder, so
/// each data folder (`RELAY_DATA_DIR`) has its own instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// A named pipe, `\\.\pipe\<name>` (Windows).
    Pipe(String),
    /// A socket file (Unix).
    Socket(PathBuf),
}

/// The app's data folder: `RELAY_DATA_DIR`, or `Relay` in the system's
/// data folder.
///
/// Relay was called Download Manager before: its folder is moved over the
/// first time. If that can't be done yet (a file in it is open), the old
/// folder is used until it can.
pub fn data_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RELAY_DATA_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let base = dirs::data_dir()?;
    Some(move_old_data(
        &base.join("DownloadManager"),
        base.join("Relay"),
    ))
}

/// The file in a data folder with what is known about servers' connection
/// limits, shared by the app and the command line.
pub const SERVERS: &str = "servers.json";

/// That file in the app's data folder.
pub fn servers_file() -> Option<PathBuf> {
    Some(data_dir()?.join(SERVERS))
}

/// Move `old` to `new` if only `old` exists; the folder to use.
fn move_old_data(old: &Path, new: PathBuf) -> PathBuf {
    if !new.exists() && old.is_dir() && std::fs::rename(old, &new).is_err() {
        return old.to_owned();
    }
    new
}

impl Endpoint {
    pub fn for_data_dir(data_dir: &Path) -> Endpoint {
        let key = fnv(data_dir.to_string_lossy().as_bytes());
        if cfg!(windows) {
            let user: String = std::env::var("USERNAME")
                .unwrap_or_default()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            Endpoint::Pipe(format!("Relay-{user}-{key:016x}"))
        } else {
            let path = data_dir.join("relay.sock");
            // Socket paths are limited to about 100 bytes.
            if path.as_os_str().len() < 100 {
                Endpoint::Socket(path)
            } else {
                Endpoint::Socket(std::env::temp_dir().join(format!("relay-{key:016x}.sock")))
            }
        }
    }

    fn name(&self) -> io::Result<Name<'_>> {
        match self {
            Endpoint::Pipe(n) => n.as_str().to_ns_name::<GenericNamespaced>(),
            Endpoint::Socket(p) => p.as_path().to_fs_name::<GenericFilePath>(),
        }
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// A connection to the running instance.
pub struct Client {
    stream: BufReader<Stream>,
}

impl Client {
    /// Connect to the running instance; fails if there is none.
    pub async fn connect(endpoint: &Endpoint) -> io::Result<Client> {
        let stream =
            tokio::time::timeout(Duration::from_secs(2), Stream::connect(endpoint.name()?))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connecting timed out"))??;
        Ok(Client {
            stream: BufReader::new(stream),
        })
    }

    /// Send a request and wait for its answer.
    pub async fn send(&mut self, request: &Request) -> io::Result<Response> {
        let mut line = serde_json::to_string(request).map_err(io::Error::other)?;
        line.push('\n');
        self.stream.write_all(line.as_bytes()).await?;
        self.stream.flush().await?;
        let mut answer = String::new();
        // Asking a site for its formats can take a while (and the first
        // time, fetching what's needed to ask it).
        let wait = match request {
            Request::Formats(_) => Duration::from_secs(300),
            _ => Duration::from_secs(10),
        };
        let read = tokio::time::timeout(wait, self.stream.read_line(&mut answer))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer"))??;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        serde_json::from_str(&answer).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

/// Listen on `endpoint` and answer requests with `handler` until the
/// returned task is dropped or the runtime stops. Call this only after
/// [`Client::connect`] found no running instance: on Unix a leftover socket
/// file (from a crash) is replaced.
pub fn serve<F, Fut>(endpoint: &Endpoint, handler: F) -> io::Result<tokio::task::JoinHandle<()>>
where
    F: Fn(Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
{
    let options = ListenerOptions::new()
        .name(endpoint.name()?)
        .try_overwrite(true);
    #[cfg(windows)]
    let options = {
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        use interprocess::os::windows::security_descriptor::SecurityDescriptor;
        // Only the pipe's owner (this user) and SYSTEM may open it.
        let sddl: Vec<u16> = "D:P(A;;GA;;;OW)(A;;GA;;;SY)"
            .encode_utf16()
            .chain([0])
            .collect();
        let sddl = widestring::U16CStr::from_slice(&sddl).map_err(io::Error::other)?;
        options.security_descriptor(SecurityDescriptor::deserialize(sddl)?)
    };
    let listener = options.create_tokio()?;
    #[cfg(unix)]
    if let Endpoint::Socket(path) = endpoint {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }

    let handler = Arc::new(handler);
    Ok(tokio::spawn(async move {
        loop {
            let stream = match listener.accept().await {
                Ok(s) => s,
                Err(_) => {
                    // E.g. too many open files: wait instead of spinning.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let handler = handler.clone();
            tokio::spawn(async move {
                let _ = answer(stream, &*handler).await;
            });
        }
    }))
}

async fn answer<F, Fut>(stream: Stream, handler: &F) -> io::Result<()>
where
    F: Fn(Request) -> Fut,
    Fut: Future<Output = Response>,
{
    let mut stream = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut stream)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if read == 0 {
            return Ok(());
        }
        if line.len() > MAX_LINE {
            let _ = write_line(&mut stream, &Response::error("request too long")).await;
            return Ok(());
        }
        let response = match serde_json::from_slice::<Request>(&line) {
            Ok(request) => handler(request).await,
            Err(e) => Response::error(format!("bad request: {e}")),
        };
        write_line(&mut stream, &response).await?;
    }
}

async fn write_line(send: &mut BufReader<Stream>, response: &Response) -> io::Result<()> {
    let mut text = serde_json::to_string(response).map_err(io::Error::other)?;
    text.push('\n');
    send.write_all(text.as_bytes()).await?;
    send.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_data_folder_moves_over_once() {
        let base = std::env::temp_dir().join(format!("relay-move-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (old, new) = (base.join("DownloadManager"), base.join("Relay"));
        // Nothing yet: the new folder, not created here.
        assert_eq!(move_old_data(&old, new.clone()), new);
        assert!(!new.exists());
        // Only the old one: it moves, with its files.
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("jobs.json"), "[]").unwrap();
        assert_eq!(move_old_data(&old, new.clone()), new);
        assert!(!old.exists());
        assert_eq!(
            std::fs::read_to_string(new.join("jobs.json")).unwrap(),
            "[]"
        );
        // Both: the new one wins, the old one is left alone.
        std::fs::create_dir_all(&old).unwrap();
        assert_eq!(move_old_data(&old, new.clone()), new);
        assert!(old.exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn wire_format() {
        let r: Request =
            serde_json::from_str(r#"{"cmd":"add","sources":["https://x.org/a"],"ask":true}"#)
                .unwrap();
        assert_eq!(
            r,
            Request::Add(AddLinks {
                sources: vec!["https://x.org/a".into()],
                ask: true,
                ..AddLinks::default()
            })
        );
        assert_eq!(
            serde_json::to_string(&Request::Remove {
                id: 4,
                delete_files: false
            })
            .unwrap(),
            r#"{"cmd":"remove","id":4,"delete_files":false}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::ok()).unwrap(),
            r#"{"ok":true}"#
        );
        assert!(serde_json::from_str::<Request>(r#"{"cmd":"format_disk"}"#).is_err());
        // A video's formats, then one of them added.
        let r: Request = serde_json::from_str(
            r#"{"cmd":"formats","sources":["https://youtube.com/watch?v=x"]}"#,
        )
        .unwrap();
        assert!(matches!(r, Request::Formats(f) if f.sources.len() == 1));
        let r: Request = serde_json::from_str(
            r#"{"cmd":"grab","sources":["https://example.com/course/"],"cookies":[]}"#,
        )
        .unwrap();
        assert!(matches!(r, Request::Grab(g) if g.sources[0].ends_with("/course/")));
        let r: Request = serde_json::from_str(
            r#"{"cmd":"add","sources":["https://youtube.com/watch?v=x"],"video":"137","site":true}"#,
        )
        .unwrap();
        let Request::Add(add) = r else { panic!() };
        assert_eq!(add.video.as_deref(), Some("137"));
        assert!(add.site && add.audio.is_none());
        let answer = Response {
            ok: true,
            formats: Some(Formats {
                title: Some("Talk".into()),
                options: vec![FormatOption {
                    label: "Sound only".into(),
                    audio: Some("140".into()),
                    ..FormatOption::default()
                }],
                ..Formats::default()
            }),
            ..Response::default()
        };
        assert_eq!(
            serde_json::to_string(&answer).unwrap(),
            r#"{"ok":true,"formats":{"title":"Talk","options":[{"label":"Sound only","audio":"140"}]}}"#
        );
        // A video from the browser, and every link of a page.
        let r: Request = serde_json::from_str(
            r#"{"cmd":"add","sources":["https://x.org/v"],"stream":true,"name":"Talk","ask":true}"#,
        )
        .unwrap();
        let Request::Add(add) = r else { panic!() };
        assert!(add.stream && !add.separate);
        assert_eq!(add.name.as_deref(), Some("Talk"));
        let all = AddLinks {
            sources: vec!["https://x.org/1".into(), "https://x.org/2".into()],
            separate: true,
            ..AddLinks::default()
        };
        assert_eq!(
            serde_json::to_string(&Request::Add(all)).unwrap(),
            r#"{"cmd":"add","sources":["https://x.org/1","https://x.org/2"],"separate":true}"#
        );
        // Queues.
        let r: Request = serde_json::from_str(
            r#"{"cmd":"add","sources":["https://x.org/a"],"queue":"Tonight"}"#,
        )
        .unwrap();
        let Request::Add(add) = r else { panic!() };
        assert_eq!(add.queue.as_deref(), Some("Tonight"));
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"cmd":"move","id":3,"queue":"Main queue"}"#)
                .unwrap(),
            Request::Move {
                id: 3,
                queue: "Main queue".into()
            }
        );
        assert_eq!(
            serde_json::to_string(&Request::StartQueue {
                queue: "Tonight".into()
            })
            .unwrap(),
            r#"{"cmd":"start_queue","queue":"Tonight"}"#
        );
        assert!(matches!(
            serde_json::from_str::<Request>(r#"{"cmd":"queues"}"#).unwrap(),
            Request::Queues
        ));
    }

    #[test]
    fn endpoints_differ_by_data_dir() {
        let a = Endpoint::for_data_dir(Path::new("/home/a/.local/share/Relay"));
        let b = Endpoint::for_data_dir(Path::new("/home/b/.local/share/Relay"));
        assert_ne!(a, b);
        if cfg!(unix) {
            let long = Path::new("/x").join("y".repeat(120));
            let Endpoint::Socket(p) = Endpoint::for_data_dir(&long) else {
                panic!()
            };
            assert!(p.as_os_str().len() < 100, "{}", p.display());
        }
    }
}
