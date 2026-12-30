//! Playing a video or sound that is still being downloaded, to see whether
//! it's the right one. A player opens an address on this computer; what it
//! asks for is sent as it arrives, and fetched before the rest.

use crate::{Category, Early, Job, JobId, Kind, Manager, Status, TorrentMeta};
use relay_engine::EarlyReader;
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// How long a player is kept waiting for a download that isn't running.
const PATIENCE: Duration = Duration::from_secs(10 * 60);
/// How often to look whether it runs again.
const LOOK: Duration = Duration::from_millis(200);
const CHUNK: usize = 256 * 1024;
const MAX_HEAD: usize = 16 * 1024;

/// Where a download can be played from while it isn't complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playback {
    /// The file itself, for a player. Works as long as this program runs.
    pub url: String,
    /// A page that plays it, for a browser.
    pub page: String,
    /// The file's name.
    pub name: String,
}

impl Job {
    /// Whether it's a video or sound that can be played while it's being
    /// downloaded ([`Manager::play`]).
    pub fn can_play(&self) -> bool {
        self.status.is_active() && self.playable().is_some()
    }

    /// Its video or sound: the name, and for a torrent, which file.
    fn playable(&self) -> Option<(String, usize)> {
        match self.kind {
            Kind::Http => {
                let name = self.name.as_ref()?;
                let kind = Category::of_name(name);
                let kind = match kind {
                    Category::Other => self.category.unwrap_or(kind),
                    _ => kind,
                };
                plays(kind).then(|| (name.clone(), 0))
            }
            Kind::Media => Some((self.name.clone()?, 0)),
            // The largest of those that are being downloaded.
            Kind::Torrent => {
                let files = self.torrent.as_ref()?.files.iter();
                let file = files
                    .filter(|f| TorrentMeta::is_chosen(&self.torrent_files, f.index))
                    .filter(|f| plays(Category::of_name(&f.path.to_string_lossy())))
                    .max_by_key(|f| f.size)?;
                let name = file.path.file_name()?.to_string_lossy().into_owned();
                Some((name, file.index))
            }
        }
    }
}

fn plays(kind: Category) -> bool {
    matches!(kind, Category::Video | Category::Music)
}

pub(crate) struct Server {
    port: u16,
    /// By the secret part of their addresses.
    shown: Arc<Mutex<HashMap<String, Arc<Shown>>>>,
}

/// One download's file, as given to a player.
struct Shown {
    id: JobId,
    /// For a torrent, which of its files.
    file: usize,
    name: String,
    /// What the player was told, once it was: it must not get another file
    /// under the same address (a video that was joined with its sound).
    size: Mutex<Option<u64>>,
}

impl Shown {
    /// Whether a file of `size` is the one the player knows. From the
    /// beginning, it may get to know another.
    fn goes_on(&self, size: Option<u64>, further: bool) -> bool {
        let mut told = self.size.lock().unwrap_or_else(|e| e.into_inner());
        if further && told.is_some() && *told != size {
            return false;
        }
        *told = size;
        true
    }
}

impl Manager {
    /// Play a video or sound that is being downloaded: gives an address for
    /// a player. The beginning is fetched first, and wherever the player
    /// goes from there. `None` if it's nothing to play ([`Job::can_play`]).
    pub async fn play(&self, id: JobId) -> io::Result<Option<Playback>> {
        let Some((name, file)) = self.job(id).and_then(|j| j.playable()) else {
            return Ok(None);
        };
        let server = self
            .inner
            .player
            .get_or_try_init(|| Server::start(self.clone()))
            .await?;
        let mut shown = server.shown.lock().unwrap_or_else(|e| e.into_inner());
        let known = shown.iter().find(|(_, s)| s.id == id && s.file == file);
        let secret = match known {
            Some((secret, _)) => secret.clone(),
            None => {
                let secret = secret();
                let entry = Shown {
                    id,
                    file,
                    name: name.clone(),
                    size: Mutex::default(),
                };
                shown.insert(secret.clone(), Arc::new(entry));
                secret
            }
        };
        let at = format!("http://127.0.0.1:{}/{secret}", server.port);
        let file_name =
            percent_encoding::utf8_percent_encode(&name, percent_encoding::NON_ALPHANUMERIC);
        Ok(Some(Playback {
            url: format!("{at}/{file_name}").replace("%2E", "."),
            page: format!("{at}/"),
            name,
        }))
    }

    pub(crate) fn early(&self, id: JobId) -> Option<Arc<Early>> {
        Some(self.lock().running.get(&id)?.early.clone())
    }

    /// The complete file, if it is.
    fn complete_file(&self, job: &Job, file: usize) -> Option<PathBuf> {
        match (job.kind, job.status) {
            (Kind::Torrent, Status::Completed | Status::Seeding) => {
                let meta = job.torrent.as_ref()?;
                let entry = meta.files.iter().find(|f| f.index == file)?;
                Some(meta.folder.join(&entry.path))
            }
            (Kind::Http | Kind::Media, Status::Completed) => job.path.clone(),
            _ => None,
        }
    }
}

/// 128 bits nobody else can guess.
fn secret() -> String {
    let random = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", random(), random())
}

impl Server {
    async fn start(m: Manager) -> io::Result<Server> {
        // Only programs on this computer can reach it.
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let shown: Arc<Mutex<HashMap<String, Arc<Shown>>>> = Arc::default();
        let all = shown.clone();
        let inner = Arc::downgrade(&m.inner);
        m.inner.rt.spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    tokio::time::sleep(LOOK).await;
                    continue;
                };
                let Some(inner) = inner.upgrade() else {
                    break;
                };
                let all = all.clone();
                tokio::spawn(async move {
                    // The player leaving is no trouble.
                    let _ = serve(&Manager { inner }, sock, port, &all).await;
                });
            }
        });
        Ok(Server { port, shown })
    }
}

struct Request {
    method: String,
    path: String,
    host: String,
    range: Option<String>,
}

async fn read_request(sock: &mut TcpStream) -> io::Result<Option<Request>> {
    let mut head = Vec::new();
    let mut buf = [0; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = sock.read(&mut buf).await?;
        if n == 0 || head.len() + n > MAX_HEAD {
            return Ok(None);
        }
        head.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(path)) = (first.next(), first.next()) else {
        return Ok(None);
    };
    let mut request = Request {
        method: method.to_owned(),
        path: path.to_owned(),
        host: String::new(),
        range: None,
    };
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("host") {
            request.host = value.trim().to_owned();
        } else if name.eq_ignore_ascii_case("range") {
            request.range = Some(value.trim().to_owned());
        }
    }
    Ok(Some(request))
}

async fn answer(sock: &mut TcpStream, status: &str, more: &str, body: &str) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\n{more}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body.as_bytes()).await?;
    sock.shutdown().await
}

async fn serve(
    m: &Manager,
    mut sock: TcpStream,
    port: u16,
    all: &Mutex<HashMap<String, Arc<Shown>>>,
) -> io::Result<()> {
    let request = tokio::time::timeout(Duration::from_secs(10), read_request(&mut sock)).await;
    let Ok(Some(request)) = request.map_err(|_| io::ErrorKind::TimedOut)? else {
        return Ok(());
    };
    let mut path = request.path.trim_start_matches('/').splitn(2, '/');
    let (secret, name) = (path.next().unwrap_or(""), path.next());
    let shown = all
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(secret)
        .cloned();
    // A web page that has its own name lead here gets nothing.
    let host = [format!("127.0.0.1:{port}"), format!("localhost:{port}")].contains(&request.host);
    let Some(shown) = shown.filter(|_| host) else {
        return answer(&mut sock, "404 Not Found", "", "").await;
    };
    if request.method != "GET" && request.method != "HEAD" {
        return answer(
            &mut sock,
            "405 Method Not Allowed",
            "Allow: GET, HEAD\r\n",
            "",
        )
        .await;
    }
    match name {
        None | Some("") => {
            let silent = m
                .early(shown.id)
                .and_then(|e| e.file())
                .is_some_and(|f| f.silent);
            let more = "Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\n\
                        Content-Security-Policy: default-src 'none'; media-src 'self'; \
                        style-src 'unsafe-inline'; script-src 'unsafe-inline'\r\n\
                        Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n";
            answer(&mut sock, "200 OK", more, &page(&shown.name, silent)).await
        }
        Some(_) => send_file(m, sock, &request, &shown).await,
    }
}

/// The part of the file a player asks for: from a byte, to one it stops
/// before. None: it can't be had.
fn part(range: Option<&str>, size: u64) -> Option<(u64, u64)> {
    let Some(range) = range.and_then(|r| r.strip_prefix("bytes=")) else {
        return Some((0, size));
    };
    let (from, to) = range.split_once('-')?;
    let (from, to) = (from.trim(), to.trim());
    let part = if from.is_empty() {
        (size.saturating_sub(to.parse().ok()?), size)
    } else {
        let end = match to {
            "" => size,
            to => to.parse::<u64>().ok()?.saturating_add(1).min(size),
        };
        (from.parse().ok()?, end)
    };
    (part.0 < part.1).then_some(part)
}

/// Where the next bytes come from.
enum Source {
    Early(EarlyReader),
    Complete(tokio::fs::File),
}

/// Wait until there is something to read at `pos`: now, or once the download
/// goes on. None if it won't.
async fn open(m: &Manager, shown: &Shown, pos: u64) -> Option<(Source, Option<u64>)> {
    let since = std::time::Instant::now();
    while since.elapsed() < PATIENCE {
        let job = m.job(shown.id)?;
        if let Some(path) = m.complete_file(&job, shown.file) {
            use tokio::io::AsyncSeekExt;
            let mut file = tokio::fs::File::open(path).await.ok()?;
            let size = file.metadata().await.ok()?.len();
            file.seek(io::SeekFrom::Start(pos)).await.ok()?;
            return Some((Source::Complete(file), Some(size)));
        }
        if let Some(early) = m.early(shown.id) {
            let size = early.file().and_then(|f| f.size).or_else(|| {
                let meta = job.torrent.as_ref()?;
                Some(meta.files.iter().find(|f| f.index == shown.file)?.size)
            });
            if let Some(Ok(reader)) = early.read_from(shown.file, pos).await {
                return Some((Source::Early(reader), size));
            }
        }
        tokio::time::sleep(LOOK).await;
    }
    None
}

/// `work`, unless the player hangs up meanwhile: what it waited for must not
/// be fetched first any more.
async fn unless_gone<T>(sock: &TcpStream, work: impl std::future::Future<Output = T>) -> Option<T> {
    let gone = async {
        let mut byte = [0];
        loop {
            match sock.peek(&mut byte).await {
                Ok(0) | Err(_) => return,
                // More from it before this is done: it isn't listened to.
                Ok(_) => std::future::pending().await,
            }
        }
    };
    tokio::select! {
        r = work => Some(r),
        _ = gone => None,
    }
}

async fn send_file(
    m: &Manager,
    mut sock: TcpStream,
    request: &Request,
    shown: &Shown,
) -> io::Result<()> {
    let head_only = request.method == "HEAD";
    let Some(opened) = unless_gone(&sock, open(m, shown, 0)).await else {
        return Ok(());
    };
    let Some((mut source, size)) = opened else {
        return answer(&mut sock, "410 Gone", "", "").await;
    };
    let further = request
        .range
        .as_ref()
        .is_some_and(|r| !r.starts_with("bytes=0-"));
    if !shown.goes_on(size, further) {
        return answer(&mut sock, "410 Gone", "", "").await;
    }
    let (mut pos, end) = match size {
        None => (0, u64::MAX),
        Some(size) => match part(request.range.as_deref(), size) {
            Some(part) => part,
            None => {
                let more = format!("Content-Range: bytes */{size}\r\n");
                return answer(&mut sock, "416 Range Not Satisfiable", &more, "").await;
            }
        },
    };
    // What it is comes from its first bytes: a video taken from a page may
    // not be what its name will say.
    let Some(kind) = unless_gone(&sock, content_type(&mut source, &shown.name)).await else {
        return Ok(());
    };
    let mut head = String::from("HTTP/1.1 ");
    match size {
        Some(size) => {
            if request.range.is_some() {
                let _ = write!(
                    head,
                    "206 Partial Content\r\nContent-Range: bytes {pos}-{}/{size}\r\n",
                    end - 1
                );
            } else {
                head.push_str("200 OK\r\n");
            }
            let _ = write!(
                head,
                "Accept-Ranges: bytes\r\nContent-Length: {}\r\n",
                end - pos
            );
        }
        None => head.push_str("200 OK\r\n"),
    }
    let _ = write!(
        head,
        "Content-Type: {kind}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
    );
    sock.write_all(head.as_bytes()).await?;
    if head_only {
        return sock.shutdown().await;
    }
    let mut source = None;
    while pos < end {
        let next = unless_gone(&sock, async {
            loop {
                let from = match &mut source {
                    Some(s) => s,
                    None => {
                        let (s, now) = open(m, shown, pos).await?;
                        if now != size {
                            return None; // another file by now
                        }
                        source.insert(s)
                    }
                };
                match read(from, CHUNK.min((end - pos) as usize)).await {
                    Ok(data) => return Some(data),
                    // Paused, or begun anew: on from here when it goes on.
                    Err(_) => {
                        source = None;
                        tokio::time::sleep(LOOK).await;
                    }
                }
            }
        })
        .await;
        match next {
            Some(Some(data)) if !data.is_empty() => {
                sock.write_all(&data).await?;
                pos += data.len() as u64;
            }
            _ => break,
        }
    }
    sock.shutdown().await
}

async fn read(source: &mut Source, max: usize) -> io::Result<Vec<u8>> {
    match source {
        Source::Early(r) => r.next(max).await,
        Source::Complete(f) => {
            let mut buf = vec![0; max];
            let n = f.read(&mut buf).await?;
            buf.truncate(n);
            Ok(buf)
        }
    }
}

/// From the file's first bytes, else from its name. `source` is at its
/// beginning.
async fn content_type(source: &mut Source, name: &str) -> &'static str {
    let head = read(source, 512).await.unwrap_or_default();
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e).to_lowercase();
    let sound = Category::of_name(name) == Category::Music;
    match &head[..] {
        [_, _, _, _, b'f', b't', b'y', b'p', ..] if sound => "audio/mp4",
        [_, _, _, _, b'f', b't', b'y', b'p', b'q', b't', ..] => "video/quicktime",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "video/mp4",
        // WebM and Matroska begin alike, and say which soon after.
        [0x1a, 0x45, 0xdf, 0xa3, rest @ ..] => {
            match (rest.windows(4).any(|w| w == b"webm"), sound) {
                (true, true) => "audio/webm",
                (true, false) => "video/webm",
                (false, true) => "audio/x-matroska",
                (false, false) => "video/x-matroska",
            }
        }
        [b'O', b'g', b'g', b'S', ..] if sound => "audio/ogg",
        [b'O', b'g', b'g', b'S', ..] => "video/ogg",
        [b'f', b'L', b'a', b'C', ..] => "audio/flac",
        [b'I', b'D', b'3', ..] if ext != "aac" => "audio/mpeg",
        [0x47, ..] if !sound => "video/mp2t",
        _ => match ext.as_str() {
            "mp4" | "m4v" => "video/mp4",
            "mkv" => "video/x-matroska",
            "webm" => "video/webm",
            "mov" => "video/quicktime",
            "avi" => "video/x-msvideo",
            "wmv" => "video/x-ms-wmv",
            "flv" => "video/x-flv",
            "ts" | "m2ts" => "video/mp2t",
            "mpg" | "mpeg" | "vob" => "video/mpeg",
            "3gp" => "video/3gpp",
            "mp3" => "audio/mpeg",
            "m4a" | "alac" => "audio/mp4",
            "aac" => "audio/aac",
            "flac" => "audio/flac",
            "wav" => "audio/wav",
            "ogg" | "oga" | "opus" => "audio/ogg",
            _ if sound => "application/octet-stream",
            _ => "video/mp4",
        },
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn page(name: &str, silent: bool) -> String {
    let src = percent_encoding::utf8_percent_encode(name, percent_encoding::NON_ALPHANUMERIC);
    let name = escape(name);
    let note = if silent {
        "No sound yet: this video's sound is fetched separately and joined at the end."
    } else {
        ""
    };
    format!(
        r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width">
<title>{name}</title>
<style>
html {{ height: 100%; background: #111; color: #ddd; font: 14px system-ui, sans-serif }}
body {{ height: 100%; margin: 0; display: flex; flex-direction: column }}
h1 {{ font-size: 14px; font-weight: 600; margin: 12px 16px; overflow-wrap: anywhere }}
video {{ flex: 1; min-height: 0; width: 100%; background: #000 }}
p {{ margin: 12px 16px }}
p:empty {{ display: none }}
</style>
<h1>{name}</h1>
<video controls autoplay src="{src}"></video>
<p role="status">{note}</p>
<script>
const video = document.querySelector("video"), says = document.querySelector("p");
video.addEventListener("error", () => {{
  says.textContent = video.error.code === 4
    ? "The browser can't play this kind of file. A player such as VLC can: once one is installed, Preview uses it."
    : "The download stopped, so there is no more to play.";
}});
// Nothing to see: only sound can be played here.
video.addEventListener("loadedmetadata", () => {{
  if (!video.videoWidth && {is_video}) {{
    says.textContent = "The browser plays only this file's sound. A player such as VLC shows its picture.";
  }}
}});
</script>
"#,
        is_video = Category::of_name(&name) == Category::Video
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_asked_for() {
        assert_eq!(part(None, 10), Some((0, 10)));
        assert_eq!(part(Some("bytes=0-"), 10), Some((0, 10)));
        assert_eq!(part(Some("bytes=3-5"), 10), Some((3, 6)));
        assert_eq!(part(Some("bytes=3-99"), 10), Some((3, 10)));
        assert_eq!(part(Some("bytes=-4"), 10), Some((6, 10)));
        assert_eq!(part(Some("bytes=10-"), 10), None);
        assert_eq!(part(Some("bytes=x-"), 10), None);
        assert_eq!(part(Some("bytes=5-3"), 10), None);
    }

    #[test]
    fn a_name_cannot_add_to_the_page() {
        let page = page("</title><script>alert(1)</script>\".mp4", true);
        assert!(!page.contains("<script>alert"));
        assert!(page.contains("No sound yet"));
    }
}
