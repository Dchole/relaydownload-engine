//! Videos on sites' pages (YouTube and the many others it knows) through
//! yt-dlp, a separate program: it finds the formats a page offers and
//! fetches the chosen ones; they're joined here as any stream's tracks are.
//!
//! [`site_info`] lists the qualities and sound tracks in the same
//! [`MediaInfo`] a playlist gives ([`StreamKind::Site`]), so choosing works
//! the same; [`download_media`](super::download_media) hands such a choice
//! to [`download_site`]. [`find_ytdlp`] looks for the program and
//! [`get_ytdlp`] fetches the official build from yt-dlp's releases;
//! [`get_deno`] fetches Deno, which YouTube's links need.

use super::fetch::{MediaOptions, MediaOutcome, MediaProgress, MediaStage, MediaSummary};
use super::output::{self, Part};
use super::{AudioTrack, MediaChoice, MediaInfo, Role, StreamKind, Variant};
use crate::browser::BrowserContext;
use crate::error::{Error, Result};
use reqwest::Client;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// The program's file name.
pub const YTDLP: &str = if cfg!(windows) {
    "yt-dlp.exe"
} else {
    "yt-dlp"
};

/// Deno's file name. yt-dlp runs YouTube's player code in it to work out
/// the links to the video (without it YouTube refuses most of them).
pub const DENO: &str = if cfg!(windows) { "deno.exe" } else { "deno" };

/// yt-dlp in `dir` (where Relay keeps the copy it fetched), next to this
/// program, or on the `PATH`.
pub fn find_ytdlp(dir: Option<&Path>) -> Option<PathBuf> {
    dir.and_then(ytdlp_folder_build)
        .or_else(|| find_program(YTDLP, dir))
}

/// Where [`get_ytdlp`] records which folder holds the yt-dlp it put in a
/// directory ("yt-dlp-<sum>/yt-dlp.exe").
const YTDLP_CURRENT: &str = "yt-dlp.current";

/// The folder build of yt-dlp that [`get_ytdlp`] put in `dir`.
fn ytdlp_folder_build(dir: &Path) -> Option<PathBuf> {
    let at = std::fs::read_to_string(dir.join(YTDLP_CURRENT)).ok()?;
    let path = dir.join(at.trim());
    path.is_file().then_some(path)
}

/// Whether `path` is a yt-dlp that [`get_ytdlp`] put in `dir` as it does
/// now (the folder build). An older copy (one file) is replaced by the next
/// [`get_ytdlp`].
pub fn is_current_ytdlp(dir: &Path, path: &Path) -> bool {
    ytdlp_folder_build(dir).is_some_and(|p| p == path)
}

/// Deno, found the way [`find_ytdlp`] finds yt-dlp.
pub fn find_deno(dir: Option<&Path>) -> Option<PathBuf> {
    find_program(DENO, dir)
}

pub(super) fn find_program(name: &str, dir: Option<&Path>) -> Option<PathBuf> {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join(name)));
    let on_path = std::env::var_os("PATH")
        .map(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join(name))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    dir.map(|d| d.join(name))
        .into_iter()
        .chain(beside)
        .chain(on_path)
        .find(|p| p.is_file())
}

/// The release file for this computer, as yt-dlp names them: the folder
/// build (a zip of the program and its `_internal` folder). The one-file
/// build unpacks itself into a temporary folder every time it runs, which
/// takes a second or more on Windows (where the antivirus looks at every
/// file it unpacks); the folder build starts at once.
fn release_asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("yt-dlp_win.zip"),
        ("windows", "aarch64") => Some("yt-dlp_win_arm64.zip"),
        ("windows", "x86") => Some("yt-dlp_win_x86.zip"),
        ("macos", _) => Some("yt-dlp_macos.zip"),
        ("linux", "x86_64") => Some("yt-dlp_linux.zip"),
        ("linux", "aarch64") => Some("yt-dlp_linux_aarch64.zip"),
        _ => None,
    }
}

const RELEASES: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download";

/// Fetch the latest official yt-dlp for this computer into `dir`, checked
/// against the release's SHA-256 sums, unless the copy there is the latest
/// already (then only the list of sums is fetched): this is how it's kept
/// up to date too, since the folder build doesn't update itself. Returns
/// its path.
pub async fn get_ytdlp(client: &Client, dir: &Path) -> Result<PathBuf> {
    let asset = release_asset()
        .ok_or_else(|| Error::Media("yt-dlp has no ready-made build for this computer".into()))?;
    let sums = fetch_bytes(client, &format!("{RELEASES}/SHA2-256SUMS")).await?;
    let sums = String::from_utf8_lossy(&sums);
    let want = sums
        .lines()
        .filter_map(|l| l.split_once(char::is_whitespace))
        .find(|(_, name)| name.trim().trim_start_matches('*') == asset)
        .map(|(sum, _)| sum.trim().to_ascii_lowercase())
        .ok_or_else(|| Error::Media(format!("the release lists no {asset}")))?;
    let folder = format!("yt-dlp-{}", &want[..want.len().min(16)]);
    if let Some(path) = ytdlp_folder_build(dir).filter(|p| p.starts_with(dir.join(&folder))) {
        return Ok(path);
    }
    let body = fetch_bytes(client, &format!("{RELEASES}/{asset}")).await?;
    if sha256(&body) != want {
        return Err(Error::Media(
            "the yt-dlp download didn't match its checksum".into(),
        ));
    }
    std::fs::create_dir_all(dir)?;
    install_folder(dir, &folder, &body)
}

/// Unpack the folder build into `dir/folder`, point [`YTDLP_CURRENT`] at
/// its program, then clear away older copies, all but the one it replaces,
/// which may still be running (a long download), and goes next time.
fn install_folder(dir: &Path, folder: &str, archive: &[u8]) -> Result<PathBuf> {
    let bad = |e: zip::result::ZipError| Error::Media(format!("couldn't unpack yt-dlp: {e}"));
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive)).map_err(bad)?;
    // The program: the one file at the top, beside `_internal`.
    let program = zip
        .file_names()
        .filter_map(|n| n.ok())
        .find(|n| !n.contains(['/', '\\']) && n.starts_with("yt-dlp"))
        .map(|n| n.into_owned())
        .ok_or_else(|| Error::Media("the yt-dlp download has no program in it".into()))?;
    let unpacking = dir.join(format!("{folder}.unpacking"));
    let _ = std::fs::remove_dir_all(&unpacking);
    zip.extract(&unpacking).map_err(bad)?;
    let previous = std::fs::read_to_string(dir.join(YTDLP_CURRENT))
        .ok()
        .and_then(|at| at.split(['/', '\\']).next().map(str::to_owned));
    let dest = dir.join(folder);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&unpacking, &dest)?;
    let at = format!("{folder}/{program}");
    let tmp = dir.join(format!("{YTDLP_CURRENT}.new"));
    std::fs::write(&tmp, &at)?;
    std::fs::rename(&tmp, dir.join(YTDLP_CURRENT))?;
    // The one-file copy of earlier versions, and older folders.
    let _ = std::fs::remove_file(dir.join(YTDLP));
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let keep = name == folder || previous.as_deref() == Some(name.as_str());
            if name.starts_with("yt-dlp-") && !keep && entry.path().is_dir() {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(dir.join(at))
}

/// Deno's release file for this computer.
fn deno_asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("deno-x86_64-pc-windows-msvc.zip"),
        ("windows", "aarch64") => Some("deno-aarch64-pc-windows-msvc.zip"),
        ("macos", "x86_64") => Some("deno-x86_64-apple-darwin.zip"),
        ("macos", "aarch64") => Some("deno-aarch64-apple-darwin.zip"),
        ("linux", "x86_64") => Some("deno-x86_64-unknown-linux-gnu.zip"),
        ("linux", "aarch64") => Some("deno-aarch64-unknown-linux-gnu.zip"),
        _ => None,
    }
}

const DENO_RELEASES: &str = "https://github.com/denoland/deno/releases/latest/download";

/// Fetch the latest official Deno for this computer into `dir`, checked
/// against the SHA-256 sum published beside it. Returns its path.
pub async fn get_deno(client: &Client, dir: &Path) -> Result<PathBuf> {
    let asset = deno_asset()
        .ok_or_else(|| Error::Media("Deno has no ready-made build for this computer".into()))?;
    let sum = fetch_bytes(client, &format!("{DENO_RELEASES}/{asset}.sha256sum")).await?;
    let want = sha256_in(&String::from_utf8_lossy(&sum))
        .ok_or_else(|| Error::Media(format!("the release has no checksum for {asset}")))?;
    let body = fetch_bytes(client, &format!("{DENO_RELEASES}/{asset}")).await?;
    if sha256(&body) != want {
        return Err(Error::Media(
            "the Deno download didn't match its checksum".into(),
        ));
    }
    let program = unzip_one(&body, DENO)?;
    std::fs::create_dir_all(dir)?;
    install(dir, DENO, &program)
}

/// The first SHA-256 sum (64 hex digits) in a checksum file, whatever its
/// layout ("<sum>  <name>", or PowerShell's "Hash : <SUM>").
pub(super) fn sha256_in(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_ascii_hexdigit())
        .find(|w| w.len() == 64)
        .map(str::to_ascii_lowercase)
}

/// The file called `name` in a zip archive, wherever it is in it.
fn unzip_one(archive: &[u8], name: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let bad = |e: zip::result::ZipError| Error::Media(format!("couldn't unpack the download: {e}"));
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive)).map_err(bad)?;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i).map_err(bad)?;
        let full = file.name().map_err(bad)?.into_owned();
        let base = full.rsplit(['/', '\\']).next().unwrap_or("");
        if file.is_file() && base == name {
            let mut out = Vec::with_capacity(file.size() as usize);
            file.read_to_end(&mut out)?;
            return Ok(out);
        }
    }
    Err(Error::Media(format!("the download has no {name}")))
}

pub(super) async fn fetch_bytes(client: &Client, url: &str) -> Result<Vec<u8>> {
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        return Err(Error::Status(resp.status().as_u16()));
    }
    Ok(resp.bytes().await?.to_vec())
}

fn sha256(body: &[u8]) -> String {
    hex(&sha2::Digest::finalize(sha2::Digest::chain_update(
        <sha2::Sha256 as sha2::Digest>::new(),
        body,
    )))
}

/// Put a program in place: written beside, made runnable, then moved over
/// any older copy.
fn install(dir: &Path, name: &str, mut body: &[u8]) -> Result<PathBuf> {
    install_file(dir, name, &mut body)
}

pub(super) fn install_file(
    dir: &Path,
    name: &str,
    body: &mut impl std::io::Read,
) -> Result<PathBuf> {
    let dest = dir.join(name);
    let tmp = dir.join(format!("{name}.download"));
    std::io::copy(body, &mut std::fs::File::create(&tmp)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&tmp, &dest)?;
    Ok(dest)
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// yt-dlp's version ("2026.12.12").
pub async fn ytdlp_version(ytdlp: &Path) -> Result<String> {
    let out = quiet(Command::new(ytdlp)).arg("--version").output().await?;
    let v = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if out.status.success() && !v.is_empty() {
        Ok(v)
    } else {
        Err(Error::Media("yt-dlp didn't start".into()))
    }
}

/// Bring yt-dlp up to date (sites change, and it follows them). Only for a
/// copy fetched with [`get_ytdlp`]: one installed otherwise is updated the
/// way it was installed.
pub async fn update_ytdlp(ytdlp: &Path) -> Result<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(300),
        quiet(Command::new(ytdlp))
            .args(["--ignore-config", "--update"])
            .output(),
    )
    .await
    .map_err(|_| Error::Media("updating yt-dlp took too long".into()))??;
    let text = String::from_utf8_lossy(&out.stdout);
    if out.status.success() {
        Ok(text.lines().last().unwrap_or("").trim().to_owned())
    } else {
        Err(Error::Media(trouble(&String::from_utf8_lossy(&out.stderr))))
    }
}

/// No console window from the desktop app; gone if dropped.
fn quiet(mut cmd: Command) -> Command {
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// How to run yt-dlp for a page.
#[derive(Debug, Clone, Default)]
pub struct SiteOptions {
    pub ytdlp: PathBuf,
    /// To join video and sound (`None`: joined here when both are MP4).
    pub ffmpeg: Option<PathBuf>,
    /// The browser's cookies, page and user agent, so the site sees the
    /// same visitor (signed in, past its checks).
    pub browser: Option<BrowserContext>,
    pub proxy: Option<String>,
    /// Deno, for YouTube's player code (`None`: yt-dlp looks on the `PATH`).
    pub deno: Option<PathBuf>,
}

/// The browser's cookies in the file format yt-dlp reads, removed when
/// dropped. Only the user can read it.
struct CookieFile(Option<PathBuf>);

impl CookieFile {
    fn new(browser: Option<&BrowserContext>) -> Result<CookieFile> {
        let Some(cookies) = browser.map(|b| &b.cookies).filter(|c| !c.is_empty()) else {
            return Ok(CookieFile(None));
        };
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "relay-cookies-{}-{}.txt",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        // Session cookies get an expiry a day away: some readers drop
        // cookies without one.
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() + 86_400);
        let mut text = String::from("# Netscape HTTP Cookie File\n");
        for c in cookies {
            let clean = |s: &str| s.replace(['\t', '\n', '\r'], "");
            let domain = clean(c.domain.trim_start_matches('.'));
            if domain.is_empty() {
                continue;
            }
            let (domain, subdomains) = if c.host_only {
                (domain, "FALSE")
            } else {
                (format!(".{domain}"), "TRUE")
            };
            text.push_str(&format!(
                "{domain}\t{subdomains}\t{}\t{}\t{expires}\t{}\t{}\n",
                clean(&c.path),
                if c.secure { "TRUE" } else { "FALSE" },
                clean(&c.name),
                clean(&c.value),
            ));
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write;
        options.open(&path)?.write_all(text.as_bytes())?;
        Ok(CookieFile(Some(path)))
    }
}

impl Drop for CookieFile {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn command(opts: &SiteOptions, cookies: &CookieFile) -> Command {
    let mut cmd = quiet(Command::new(&opts.ytdlp));
    // What it prints in UTF-8, whatever the system's code page: on
    // Windows it would otherwise be the ANSI one, and a title with “ or —
    // makes the file it names unreadable.
    cmd.env("PYTHONIOENCODING", "utf-8").env("PYTHONUTF8", "1");
    cmd.args(["--ignore-config", "--no-playlist", "--no-colors"]);
    if let Some(p) = &cookies.0 {
        cmd.arg("--cookies").arg(p);
    }
    if let Some(b) = &opts.browser {
        if let Some(ua) = b.user_agent.as_deref().filter(|u| !u.is_empty()) {
            cmd.args(["--user-agent", ua]);
        }
        if let Some(r) = b.referrer.as_deref().filter(|r| !r.is_empty()) {
            cmd.args(["--referer", r]);
        }
    }
    if let Some(p) = opts.proxy.as_deref().filter(|p| !p.trim().is_empty()) {
        cmd.args(["--proxy", p.trim()]);
    }
    if let Some(f) = &opts.ffmpeg {
        cmd.arg("--ffmpeg-location").arg(f);
    }
    if let Some(d) = &opts.deno {
        let mut runtime = std::ffi::OsString::from("deno:");
        runtime.push(d);
        cmd.arg("--js-runtimes").arg(runtime);
    }
    cmd
}

/// What yt-dlp said went wrong, put plainly.
fn trouble(stderr: &str) -> String {
    let line = stderr
        .lines()
        .rev()
        .find(|l| l.starts_with("ERROR:"))
        .or_else(|| stderr.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("yt-dlp stopped without saying why")
        .trim();
    let msg = line.trim_start_matches("ERROR:").trim();
    // "[youtube] abc123: Video unavailable" → "Video unavailable".
    let msg = match msg.strip_prefix('[') {
        Some(rest) => rest
            .split_once("] ")
            .map(|(_, m)| m.split_once(": ").map_or(m, |(_, m)| m))
            .unwrap_or(msg),
        None => msg,
    };
    let lower = msg.to_ascii_lowercase();
    if lower.contains("not a bot") || lower.contains("sign in to confirm") {
        "The site wants to be sure you're not a bot. Play the video in your browser and send it \
         with Relay's button there, so your browser's sign-in comes along."
            .into()
    } else if lower.contains("unsupported url") {
        "No video that Relay can get was found on this page.".into()
    } else if lower.contains("drm") {
        "This video is protected with DRM and can't be downloaded.".into()
    } else {
        // Advice for the command line ("use --cookies…") means nothing here.
        let cut = msg
            .find(". Use --")
            .or_else(|| msg.find(". See  http"))
            .or_else(|| msg.find(". See http"))
            .map_or(msg, |i| &msg[..i + 1]);
        cut.to_owned()
    }
}

/// What a site's page offers, as yt-dlp sees it.
pub async fn site_info(url: &str, opts: &SiteOptions) -> Result<MediaInfo> {
    let cookies = CookieFile::new(opts.browser.as_ref())?;
    let mut cmd = command(opts, &cookies);
    cmd.args(["--dump-single-json", "--no-warnings", "--"])
        .arg(url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(120), cmd.output())
        .await
        .map_err(|_| Error::Media("the site took too long to answer".into()))?
        .map_err(|e| Error::Media(format!("yt-dlp didn't start: {e}")))?;
    if !out.status.success() {
        return Err(Error::Media(trouble(&String::from_utf8_lossy(&out.stderr))));
    }
    let json: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| Error::Media(format!("yt-dlp's answer couldn't be read: {e}")))?;
    let mut info = info_from_json(&json, opts.ffmpeg.is_some())?;
    info.url = url.to_owned();
    Ok(info)
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "none")
        .map(str::to_owned)
}

fn number(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64).filter(|n| *n > 0.0)
}

/// One of yt-dlp's formats, as needed here.
#[derive(Debug, Clone)]
struct Format {
    id: String,
    ext: String,
    video: Option<String>,
    audio: Option<String>,
    has_video: bool,
    has_sound: bool,
    height: Option<u32>,
    width: Option<u32>,
    fps: Option<f64>,
    /// Kilobits per second.
    tbr: f64,
    size: Option<u64>,
    hdr: bool,
    language: Option<String>,
    note: String,
    preference: i64,
}

impl Format {
    fn read(f: &Value) -> Option<Format> {
        if f.get("has_drm").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let ext = text(f, "ext").unwrap_or_default();
        let protocol = text(f, "protocol").unwrap_or_default();
        // Storyboards (thumbnail sheets), and web pages (a player's page
        // that yt-dlp couldn't see into), not video.
        if ext == "mhtml" || protocol == "mhtml" {
            return None;
        }
        if matches!(
            ext.as_str(),
            "html" | "htm" | "xhtml" | "php" | "asp" | "aspx"
        ) {
            return None;
        }
        // "none" means there's none; a missing codec means unknown.
        let codec = |k: &str| f.get(k).and_then(Value::as_str).map(str::trim);
        let (vc, ac) = (codec("vcodec"), codec("acodec"));
        let height = number(f, "height");
        let has_video = match vc {
            Some("none") => false,
            Some(_) => true,
            // Sound alone says so, or is in a file that is only for sound;
            // else a height means a picture.
            None => {
                height.is_some()
                    || match ac {
                        Some(a) => a == "none",
                        None => !matches!(
                            ext.as_str(),
                            "m4a"
                                | "mp3"
                                | "aac"
                                | "ogg"
                                | "oga"
                                | "opus"
                                | "flac"
                                | "wav"
                                | "weba"
                        ),
                    }
            }
        };
        let has_sound = match ac {
            Some("none") => false,
            Some(_) => true,
            // Video with an unknown codec for sound: likely a whole file;
            // no video at all: the sound.
            None => true,
        };
        if !has_video && !has_sound {
            return None;
        }
        let named = |c: Option<&str>| {
            c.filter(|c| *c != "none" && !c.is_empty())
                .map(str::to_owned)
        };
        let (video, audio) = (named(vc), named(ac));
        Some(Format {
            id: text(f, "format_id")?,
            ext,
            video,
            audio,
            has_video,
            has_sound,
            height: height.map(|h| h as u32),
            width: number(f, "width").map(|w| w as u32),
            fps: number(f, "fps"),
            tbr: number(f, "tbr")
                .or_else(|| Some(number(f, "vbr")? + number(f, "abr").unwrap_or(0.0)))
                .or_else(|| number(f, "abr"))
                .unwrap_or(0.0),
            size: number(f, "filesize")
                .or_else(|| number(f, "filesize_approx"))
                .map(|s| s as u64),
            hdr: text(f, "dynamic_range").is_some_and(|d| d != "SDR"),
            language: text(f, "language"),
            note: text(f, "format_note").unwrap_or_default(),
            preference: f
                .get("language_preference")
                .and_then(Value::as_i64)
                .unwrap_or(-1),
        })
    }

    fn is_video(&self) -> bool {
        self.has_video
    }

    fn has_audio(&self) -> bool {
        self.has_sound
    }

    /// Plays nearly everywhere: H.264 over VP9 over AV1.
    fn codec_rank(&self) -> u8 {
        let v = self.video.as_deref().unwrap_or("").to_ascii_lowercase();
        if v.starts_with("avc") || v.starts_with("h264") {
            3
        } else if v.starts_with("vp9") || v.starts_with("vp09") {
            2
        } else if v.starts_with("av01") {
            1
        } else {
            0
        }
    }

    /// Sound that many computers can't play: the video would be silent.
    fn dolby(&self) -> bool {
        let a = self.audio.as_deref().unwrap_or("").to_ascii_lowercase();
        ["ac-3", "ec-3", "ac-4", "ac3", "eac3", "dts"]
            .iter()
            .any(|c| a.starts_with(c))
    }

    fn mp4(&self) -> bool {
        matches!(self.ext.as_str(), "mp4" | "m4a" | "m4v")
    }
}

/// yt-dlp's description of a page, as qualities and sound tracks: one
/// quality per height (and frame rate), the one that plays most widely;
/// one sound track per language. Without ffmpeg only what can be joined
/// here is offered (MP4 video with separate sound).
fn info_from_json(json: &Value, ffmpeg: bool) -> Result<MediaInfo> {
    // A playlist even so (a channel, say): its first video.
    let json = match json.get("entries").and_then(Value::as_array) {
        Some(entries) if json.get("formats").is_none() => entries
            .iter()
            .find(|e| e.get("formats").is_some() || e.get("url").is_some())
            .ok_or_else(|| Error::Media("this is a playlist with no videos".into()))?,
        _ => json,
    };
    let mut formats: Vec<Format> = match json.get("formats").and_then(Value::as_array) {
        Some(list) => list.iter().filter_map(Format::read).collect(),
        // A page with just one file.
        None => Format::read(json).into_iter().collect(),
    };
    let protected = formats.is_empty()
        && json
            .get("formats")
            .and_then(Value::as_array)
            .is_some_and(|l| {
                l.iter()
                    .any(|f| f.get("has_drm").and_then(Value::as_bool) == Some(true))
            });
    if formats.is_empty() && !protected {
        return Err(Error::Media(
            "No video that Relay can get was found on this page.".into(),
        ));
    }
    let audio_only: Vec<Format> = formats
        .iter()
        .filter(|f| !f.is_video() && f.has_audio())
        .cloned()
        .collect();
    // Without ffmpeg, video without sound is only useful as MP4 with MP4
    // sound (joined here).
    if !ffmpeg && audio_only.iter().any(Format::mp4) {
        formats.retain(|f| f.has_audio() || f.mp4());
    }
    let mut best: HashMap<(u32, u32, bool), Format> = HashMap::new();
    for f in formats.iter().filter(|f| f.is_video()) {
        let separate = !f.has_audio() && !audio_only.is_empty();
        let key = (
            f.height.unwrap_or(0),
            f.fps.map_or(0, |r| r.round() as u32),
            // A whole file and video for separate sound are told apart only
            // when there's no other choice at that height.
            separate,
        );
        let rank = |f: &Format| (!f.hdr, f.codec_rank(), f.mp4(), f.tbr as u64);
        match best.get(&key) {
            Some(b) if rank(b) >= rank(f) => {}
            _ => {
                best.insert(key, f.clone());
            }
        }
    }
    // Video for separate sound beats a whole file at the same height.
    let picked: Vec<Format> = best
        .iter()
        .filter(|((h, fps, separate), _)| *separate || !best.contains_key(&(*h, *fps, true)))
        .map(|(_, f)| f.clone())
        .collect();
    let mut variants: Vec<Variant> = picked
        .into_iter()
        .map(|f| Variant {
            id: f.id.clone(),
            width: f.width,
            height: f.height,
            bandwidth: (f.tbr * 1000.0) as u64,
            codecs: f.video.clone(),
            frame_rate: f.fps,
            audio_group: None,
            has_audio: f.has_audio(),
            size: f.size,
        })
        .collect();
    super::sort_variants(&mut variants);
    // Without a height the list order is the site's (worst first).
    if variants.iter().all(|v| v.height.is_none()) {
        variants.sort_by_key(|v| std::cmp::Reverse(v.size.unwrap_or(v.bandwidth)));
    }

    let mut by_language: HashMap<String, Format> = HashMap::new();
    for f in &audio_only {
        let key = f.language.clone().unwrap_or_default();
        // MP4 sound plays (and joins) most widely; then the better one.
        let drc = |f: &Format| f.note.to_ascii_lowercase().contains("drc") || f.id.contains("drc");
        // Without bitrates, the site's own words.
        let word = |f: &Format| {
            let n = f.note.to_ascii_lowercase();
            ["ultralow", "low", "medium", "high"]
                .iter()
                .rposition(|w| n.split(|c: char| !c.is_alphanumeric()).any(|x| x == *w))
                .map_or(0, |i| i + 1)
        };
        let rank = |f: &Format| {
            (
                // Without ffmpeg, only this can be joined.
                ffmpeg || f.mp4(),
                !f.dolby(),
                f.mp4(),
                !drc(f),
                f.tbr as u64,
                word(f),
            )
        };
        match by_language.get(&key) {
            Some(b) if rank(b) >= rank(f) => {}
            _ => {
                by_language.insert(key, f.clone());
            }
        }
    }
    // The video's own language. YouTube's "default" follows where the
    // request comes from and can be a dubbed one, so it counts only when
    // no track is marked original.
    let original =
        |f: &Format| f.preference >= 10 || f.note.to_ascii_lowercase().contains("original");
    let any_original = by_language.values().any(original);
    let mut audio: Vec<AudioTrack> = by_language
        .into_values()
        .map(|f| {
            let lower = f.note.to_ascii_lowercase();
            AudioTrack {
                id: f.id.clone(),
                group: None,
                language: f.language.clone(),
                // "English (US) original (default), medium" → "English (US)".
                name: f
                    .note
                    .split([',', '('])
                    .next()
                    .map(str::trim)
                    .filter(|n| {
                        f.language.is_some()
                            && !n.is_empty()
                            && !["low", "medium", "high", "ultralow"].contains(n)
                    })
                    .map(|n| {
                        f.note
                            .split(',')
                            .next()
                            .unwrap_or(n)
                            .replace("original", "")
                            .replace("(default)", "")
                            .trim()
                            .to_owned()
                    }),
                bandwidth: (f.tbr * 1000.0) as u64,
                codecs: f.audio.clone(),
                default: original(&f) || (!any_original && lower.contains("default")),
                size: f.size,
            }
        })
        .collect();
    audio.sort_by(|a, b| {
        (b.default, b.bandwidth, &a.language).cmp(&(a.default, a.bandwidth, &b.language))
    });

    Ok(MediaInfo {
        url: text(json, "webpage_url").unwrap_or_default(),
        kind: StreamKind::Site,
        live: json.get("is_live").and_then(Value::as_bool) == Some(true),
        duration: number(json, "duration"),
        variants,
        audio,
        protected,
        title: text(json, "title").or_else(|| text(json, "fulltitle")),
        image: text(json, "thumbnail").filter(|t| t.starts_with("http")),
        site: text(json, "extractor_key")
            .map(|k| site_name(&k))
            .filter(|k| !k.is_empty()),
    })
}

/// The name people know a site by, from yt-dlp's extractor key
/// ("TedTalk" → "TED", "TwitchVod" → "Twitch"). Empty for the generic one.
fn site_name(key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    let known = [
        ("youtube", "YouTube"),
        ("ted", "TED"),
        ("twitter", "X"),
        ("twitch", "Twitch"),
        ("reddit", "Reddit"),
        ("instagram", "Instagram"),
        ("facebook", "Facebook"),
        ("tiktok", "TikTok"),
        ("vimeo", "Vimeo"),
        ("dailymotion", "Dailymotion"),
        ("bilibili", "Bilibili"),
        ("soundcloud", "SoundCloud"),
        ("streamable", "Streamable"),
        ("bluesky", "Bluesky"),
        ("linkedin", "LinkedIn"),
        ("ninegag", "9GAG"),
        ("imgur", "Imgur"),
        ("rumble", "Rumble"),
        ("kick", "Kick"),
        ("threads", "Threads"),
        ("bandcamp", "Bandcamp"),
        ("pinterest", "Pinterest"),
        ("tumblr", "Tumblr"),
        ("vk", "VK"),
        ("bbc", "BBC"),
        ("cnn", "CNN"),
        ("nbc", "NBC"),
        ("cbs", "CBS"),
    ];
    if lower == "generic" {
        return String::new();
    }
    known
        .iter()
        .find(|(k, _)| lower.starts_with(k))
        .map(|(_, name)| (*name).to_owned())
        .unwrap_or_else(|| key.to_owned())
}

/// Progress lines asked of yt-dlp.
const PROGRESS: &str = "download:RELAY|%(info.format_id)s|%(progress.status)s|\
%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s";
const DONE: &str = "after_move:RELAYFILE|%(format_id)s|%(filepath)s";

/// Fetch `choice` from the page `info` describes into `out` (its extension
/// is replaced by what the content is). Cancel to pause; calling again
/// resumes what yt-dlp had fetched.
pub async fn download_site(
    info: &MediaInfo,
    choice: &MediaChoice,
    out: &Path,
    media: &MediaOptions,
    opts: &SiteOptions,
    cancel: CancellationToken,
    progress: watch::Sender<MediaProgress>,
) -> Result<MediaOutcome> {
    let started = Instant::now();
    if info.protected {
        return Err(Error::Media(
            "This video is protected with DRM and can't be downloaded.".into(),
        ));
    }
    let mut wanted: Vec<(Role, String, Option<u64>)> = Vec::new();
    if let Some(v) = &choice.video {
        let size = info
            .variants
            .iter()
            .find(|x| &x.id == v)
            .and_then(|x| x.size);
        wanted.push((Role::Video, v.clone(), size));
    }
    if let Some(a) = &choice.audio {
        let size = info.audio.iter().find(|x| &x.id == a).and_then(|x| x.size);
        wanted.push((Role::Audio, a.clone(), size));
    }
    if wanted.is_empty() {
        return Err(Error::Media("nothing chosen to download".into()));
    }
    let dir = out.parent().map(Path::to_path_buf).unwrap_or_default();
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(&dir)?;
    }
    let out_name = out
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let stem = out_name.replace('%', "%%");
    // Each track in its own file, joined afterwards; the names stay the
    // same so a later run picks up where this one stopped.
    let template = dir.join(format!("{stem}.part-%(format_id)s.%(ext)s"));
    let formats = wanted
        .iter()
        .map(|(_, id, _)| id.as_str())
        .collect::<Vec<_>>()
        .join(",");

    let cookies = CookieFile::new(opts.browser.as_ref())?;
    let mut cmd = command(opts, &cookies);
    cmd.args(["--newline", "--progress", "--no-mtime", "--fixup", "never"])
        .args(["--progress-template", PROGRESS, "--print", DONE])
        .args(["-N", &media.connections.clamp(1, 16).to_string()])
        .args(["-f", &formats])
        .arg("-o")
        .arg(&template);
    if let Some(rate) = media.limit.as_ref().map(|l| l.rate()).filter(|r| *r > 0) {
        cmd.args(["--limit-rate", &rate.to_string()]);
    }
    cmd.arg("--")
        .arg(&info.url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::Media(format!("yt-dlp didn't start: {e}")))?;
    let stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let errors = tokio::spawn(async move {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s).await;
        s
    });

    // To watch meanwhile: the first track, once yt-dlp has made its file.
    let early = media.early.as_ref();
    if let Some(early) = early {
        early.set_silent(wanted.len() > 1);
    }
    let first = wanted[0].1.clone();
    let mut shown = None;

    // Per format: bytes in, bytes expected, bytes there at the start.
    let mut seen: HashMap<String, (u64, Option<u64>, u64)> = HashMap::new();
    let mut files: HashMap<String, PathBuf> = HashMap::new();
    // Read as bytes: a line that isn't UTF-8 must not end the reading.
    let mut lines = BufReader::new(stdout).split(b'\n');
    let publish = |seen: &HashMap<String, (u64, Option<u64>, u64)>, stage| {
        let downloaded: u64 = seen.values().map(|s| s.0).sum();
        let resumed_from: u64 = seen.values().map(|s| s.2).sum();
        let total: Option<u64> = wanted
            .iter()
            .map(|(_, id, size)| seen.get(id).and_then(|s| s.1).or(*size))
            .sum();
        let total = total.map(|t| t.max(downloaded));
        progress.send_replace(MediaProgress {
            stage,
            downloaded,
            estimated_total: total,
            resumed_from,
            done: if info.live {
                None
            } else {
                total
                    .filter(|t| *t > 0)
                    .map(|t| downloaded as f64 / t as f64)
            },
            ..MediaProgress::default()
        });
    };
    publish(&seen, MediaStage::Starting);
    let stopped = loop {
        tokio::select! {
            line = lines.next_segment() => match line {
                Ok(Some(line)) => {
                    let line = String::from_utf8_lossy(&line);
                    let line = line.trim_end_matches('\r');
                    let mut parts = line.splitn(6, '|');
                    match parts.next() {
                        Some("RELAY") => {
                            let (Some(id), Some(_status), Some(done), Some(total), Some(estimate)) =
                                (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
                            else {
                                continue;
                            };
                            let n = |s: &str| s.parse::<f64>().ok().filter(|v| *v >= 0.0).map(|v| v as u64);
                            let entry = seen.entry(id.to_owned()).or_insert((0, None, n(done).unwrap_or(0)));
                            entry.0 = n(done).unwrap_or(entry.0);
                            entry.1 = n(total).or(n(estimate)).or(entry.1);
                            if let (Some(early), None, true) = (early, &shown, id == first) {
                                shown = unfinished_part(&dir, &out_name, id)
                                    .map(|path| early.show_growing(path, None));
                            }
                            publish(&seen, MediaStage::Downloading);
                        }
                        Some("RELAYFILE") => {
                            if let (Some(id), Some(path)) = (parts.next(), parts.next()) {
                                let path = PathBuf::from(path);
                                if !path.is_file() {
                                    // Its name didn't come through; found by its
                                    // pattern after the download.
                                    continue;
                                }
                                if let Ok(meta) = std::fs::metadata(&path) {
                                    let entry = seen.entry(id.to_owned()).or_insert((0, None, meta.len()));
                                    entry.0 = meta.len();
                                    entry.1 = Some(meta.len());
                                }
                                if let Some(shown) = shown.take_if(|_| id == first) {
                                    shown.complete(&path);
                                }
                                files.insert(id.to_owned(), path);
                                publish(&seen, MediaStage::Downloading);
                            }
                        }
                        _ => {}
                    }
                }
                _ => break false,
            },
            _ = cancel.cancelled() => break true,
        }
    };
    if stopped {
        stop(&mut child).await;
        let _ = errors.await;
        return Ok(MediaOutcome::Paused);
    }
    let status = child.wait().await?;
    let stderr = errors.await.unwrap_or_default();
    if !status.success() {
        return Err(Error::Media(trouble(&stderr)));
    }

    publish(&seen, MediaStage::Joining);
    let mut parts = Vec::new();
    for (role, id, _) in &wanted {
        let path = files
            .get(id)
            .cloned()
            .or_else(|| saved_part(&dir, &out_name, id))
            .ok_or_else(|| Error::Media(format!("yt-dlp didn't save format {id}")))?;
        let mut head = vec![0u8; 512];
        let n = {
            use std::io::Read;
            std::fs::File::open(&path)?.read(&mut head)?
        };
        head.truncate(n);
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let mime = match ext {
            "webm" => Some("video/webm"),
            "mp4" | "m4a" => Some("video/mp4"),
            _ => None,
        };
        parts.push(Part {
            role: *role,
            container: output::sniff(&head, mime),
            path,
        });
    }
    let size_of = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
    let (path, joined, other_files) = output::finish(parts, out, opts.ffmpeg.as_deref()).await?;
    let size = size_of(&path) + other_files.iter().map(|p| size_of(p)).sum::<u64>();
    let resumed_from: u64 = seen.values().map(|s| s.2).sum();
    Ok(MediaOutcome::Completed(MediaSummary {
        path,
        transferred: size.saturating_sub(resumed_from),
        size,
        elapsed: started.elapsed(),
        joined,
        other_files,
        resumed_from,
    }))
}

/// The finished file of format `id` in `dir`, from the name pattern the
/// download used ("{name}.part-{id}.{ext}"), for when yt-dlp's report of
/// it didn't come through.
fn saved_part(dir: &Path, name: &str, id: &str) -> Option<PathBuf> {
    track_file(dir, name, id, "")
}

/// The one yt-dlp is still writing, from its beginning to its end.
fn unfinished_part(dir: &Path, name: &str, id: &str) -> Option<PathBuf> {
    track_file(dir, name, id, ".part")
}

/// "{name}.part-{id}.{ext}{end}".
fn track_file(dir: &Path, name: &str, id: &str, end: &str) -> Option<PathBuf> {
    let start = format!("{name}.part-{id}.");
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .find(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let ext = n.strip_prefix(&start).and_then(|n| n.strip_suffix(end));
            ext.is_some_and(|ext| {
                !ext.is_empty() && !ext.contains('.') && !ext.contains("-Frag") && ext != "ytdl"
            }) && e.path().is_file()
        })
        .map(|e| e.path())
}

/// The files an unfinished download to `out` has made in its folder:
/// "{name}.part-{id}.{ext}" and yt-dlp's own beside it (".part", ".ytdl",
/// ".part-Frag7", ".part-Frag7.part"). They're told from someone's own
/// "Film.part-2.mp4" by the format: one of `ids`, or one that has files
/// only yt-dlp makes.
pub fn site_pieces(out: &Path, ids: &[String]) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (out.parent(), out.file_name()) else {
        return Vec::new();
    };
    let start = format!("{}.part-", name.to_string_lossy());
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    // What follows "{name}.part-", and the file.
    let near: Vec<(String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            Some((name.strip_prefix(&start)?.to_owned(), e.path()))
        })
        .collect();
    let mut ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    ids.extend(near.iter().filter_map(|(rest, _)| fragment_of(rest)));
    near.iter()
        .filter(|(rest, _)| ids.iter().any(|id| is_piece(rest, id)))
        .map(|(_, path)| path.clone())
        .collect()
}

/// The format in "{id}.{ext}.ytdl" or "{id}.{ext}.part-Frag7(.part)", names
/// that only yt-dlp gives.
fn fragment_of(rest: &str) -> Option<&str> {
    let track = match rest.strip_suffix(".ytdl") {
        Some(track) => track,
        None => {
            let whole = rest.strip_suffix(".part").unwrap_or(rest);
            let (track, n) = whole.rsplit_once(".part-Frag")?;
            if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            track
        }
    };
    let (id, ext) = track.rsplit_once('.')?;
    (!id.is_empty() && !ext.is_empty()).then_some(id)
}

/// Whether what follows "{name}.part-" is format `id`'s track, whole or
/// not, or a fragment of it.
fn is_piece(rest: &str, id: &str) -> bool {
    if fragment_of(rest) == Some(id) {
        return true;
    }
    let track = rest.strip_suffix(".part").unwrap_or(rest);
    track
        .strip_prefix(id)
        .and_then(|r| r.strip_prefix('.'))
        .is_some_and(|ext| !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Stop yt-dlp and what it started, so the files it was writing are left
/// as they are for the next run to continue.
async fn stop(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // Its own process group: the program and whatever it runs.
        let _ = Command::new("kill")
            .args(["-TERM", "--", &format!("-{pid}")])
            .status()
            .await;
        if tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .is_ok()
        {
            return;
        }
    }
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        // The Windows build runs as two processes: end both.
        let mut kill = Command::new("taskkill");
        kill.args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000);
        let _ = kill.status().await;
    }
    let _ = child.kill().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fmt(id: &str, ext: &str, v: &str, a: &str, h: Option<u32>, tbr: f64) -> Value {
        json!({"format_id": id, "ext": ext, "vcodec": v, "acodec": a, "height": h, "tbr": tbr,
               "protocol": "https", "filesize": (tbr * 125.0 * 100.0) as u64})
    }

    fn page() -> Value {
        json!({
            "title": "A talk", "duration": 100.0, "extractor_key": "Youtube",
            "thumbnail": "https://i.example/t.jpg", "webpage_url": "https://www.youtube.com/watch?v=x",
            "formats": [
                {"format_id": "sb0", "ext": "mhtml", "protocol": "mhtml", "vcodec": "none", "acodec": "none"},
                fmt("139", "m4a", "none", "mp4a.40.5", None, 48.0),
                fmt("140", "m4a", "none", "mp4a.40.2", None, 129.0),
                fmt("251", "webm", "none", "opus", None, 160.0),
                fmt("18", "mp4", "avc1.42001E", "mp4a.40.2", Some(360), 500.0),
                fmt("134", "mp4", "avc1.4d401e", "none", Some(360), 300.0),
                fmt("243", "webm", "vp9", "none", Some(360), 250.0),
                fmt("137", "mp4", "avc1.640028", "none", Some(1080), 4000.0),
                fmt("248", "webm", "vp9", "none", Some(1080), 2500.0),
                fmt("399", "mp4", "av01.0.08M.08", "none", Some(1080), 2000.0),
                fmt("313", "webm", "vp9", "none", Some(2160), 15000.0),
                fmt("401", "mp4", "av01.0.12M.08", "none", Some(2160), 12000.0),
                {"format_id": "x", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 720, "has_drm": true},
            ]
        })
    }

    #[test]
    fn site_formats_become_qualities() {
        let info = info_from_json(&page(), true).unwrap();
        assert_eq!(info.kind, StreamKind::Site);
        assert_eq!(info.title.as_deref(), Some("A talk"));
        assert_eq!(info.site.as_deref(), Some("YouTube"));
        assert_eq!(site_name("TedTalk"), "TED");
        assert_eq!(site_name("TwitchVod"), "Twitch");
        assert_eq!(site_name("Generic"), "");
        assert_eq!(site_name("Odysee"), "Odysee");
        let ids: Vec<&str> = info.variants.iter().map(|v| v.id.as_str()).collect();
        // One per height: H.264 where there is one, VP9 above that; the
        // DRM format is left out, and video for separate sound beats the
        // whole 360p file.
        assert_eq!(ids, ["313", "137", "134"]);
        assert!(info.variants.iter().all(|v| !v.has_audio));
        // One sound track (no languages): the MP4 one.
        assert_eq!(info.audio.len(), 1);
        assert_eq!(info.audio[0].id, "140");
        let c = info.choose(super::super::Quality::Best, None);
        assert_eq!(
            (c.video.as_deref(), c.audio.as_deref()),
            (Some("313"), Some("140"))
        );
        assert_eq!(info.estimate(&c), Some(15_000 * 12_500 + 129 * 12_500));
    }

    #[test]
    fn without_ffmpeg_only_what_joins_here() {
        let info = info_from_json(&page(), false).unwrap();
        let ids: Vec<&str> = info.variants.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["401", "137", "134"]);
    }

    #[test]
    fn dolby_sound_only_when_theres_nothing_else() {
        let picture = fmt("137", "mp4", "avc1", "none", Some(1080), 4000.0);
        let dolby = fmt("328", "m4a", "none", "ec-3", None, 384.0);
        let aac = fmt("140", "m4a", "none", "mp4a.40.2", None, 129.0);
        let opus = fmt("251", "webm", "none", "opus", None, 130.0);
        let sound = |formats: &[&Value], ffmpeg| {
            let info = info_from_json(&json!({ "formats": formats }), ffmpeg).unwrap();
            assert_eq!(info.audio.len(), 1);
            info.audio[0].id.clone()
        };
        let all = [&picture, &dolby, &opus, &aac];
        assert_eq!(sound(&all, true), "140");
        assert_eq!(sound(&all, false), "140");
        assert_eq!(sound(&[&picture, &dolby, &opus], true), "251");
        // Opus can't be joined here without ffmpeg: it'd be a file apart.
        assert_eq!(sound(&[&picture, &dolby, &opus], false), "328");
    }

    #[test]
    fn whole_files_only() {
        let json = json!({"title": "Bunny", "formats": [
            {"format_id": "0", "ext": "ogv", "height": 300, "filesize": 100},
            {"format_id": "1", "ext": "mp4", "height": 360, "filesize": 200},
        ]});
        let info = info_from_json(&json, false).unwrap();
        assert_eq!(info.variants[0].id, "1");
        assert!(info.variants[0].has_audio);
        assert!(info.audio.is_empty());
        let c = info.choose(super::super::Quality::Best, None);
        assert_eq!(c.audio, None);
        assert_eq!(info.estimate(&c), Some(200));
    }

    #[test]
    fn codecs_left_blank() {
        // TED: HLS sound with no codec given, video for it, and one whole
        // file with nothing said at all.
        let json = json!({"formats": [
            {"format_id": "hls-audio0-low", "ext": "mp4", "vcodec": "none", "language": "en", "format_note": "low"},
            {"format_id": "hls-audio0-medium", "ext": "mp4", "vcodec": "none", "language": "en", "format_note": "medium"},
            {"format_id": "h264-1200k", "ext": "mp4", "tbr": 1200.0, "filesize": 1000},
            {"format_id": "hls-851", "ext": "mp4", "vcodec": "avc1.64001f", "acodec": "none", "height": 360},
        ]});
        let info = info_from_json(&json, true).unwrap();
        assert_eq!(info.audio.len(), 1);
        assert_eq!(info.audio[0].id, "hls-audio0-medium");
        let ids: Vec<(&str, bool)> = info
            .variants
            .iter()
            .map(|v| (v.id.as_str(), v.has_audio))
            .collect();
        assert_eq!(ids, [("hls-851", false), ("h264-1200k", true)]);

        // YouTube: sound in a file for sound, with nothing else said.
        let sound = json!({"format_id": "773", "ext": "m4a", "audio_channels": 6});
        let sound = Format::read(&sound).unwrap();
        assert!(!sound.is_video() && sound.has_audio());
    }

    #[test]
    fn languages() {
        let mut a = fmt("140-0", "m4a", "none", "mp4a.40.2", None, 129.0);
        a["language"] = json!("en");
        a["format_note"] = json!("English original (default), medium");
        let mut b = fmt("140-1", "m4a", "none", "mp4a.40.2", None, 129.0);
        b["language"] = json!("de");
        b["format_note"] = json!("German, medium");
        let json =
            json!({"formats": [a, b, fmt("137", "mp4", "avc1", "none", Some(1080), 4000.0)]});
        let info = info_from_json(&json, false).unwrap();
        assert_eq!(info.audio.len(), 2);
        assert_eq!(info.audio[0].language.as_deref(), Some("en"));
        assert!(info.audio[0].default);
        assert_eq!(info.audio[0].name.as_deref(), Some("English"));
        assert_eq!(info.audio[1].name.as_deref(), Some("German"));
        let c = info.choose(super::super::Quality::Best, Some("de"));
        assert_eq!(c.audio.as_deref(), Some("140-1"));
    }

    #[test]
    fn original_sound_over_default() {
        // YouTube's "default" can be a dub, from where the request came.
        let mut a = fmt("140-14", "m4a", "none", "mp4a.40.2", None, 129.0);
        a["language"] = json!("pl");
        a["format_note"] = json!("Polish (default), medium");
        let mut b = fmt("140-0", "m4a", "none", "mp4a.40.2", None, 129.0);
        b["language"] = json!("en");
        b["format_note"] = json!("English original, medium");
        b["language_preference"] = json!(10);
        let json =
            json!({"formats": [a, b, fmt("137", "mp4", "avc1", "none", Some(1080), 4000.0)]});
        let info = info_from_json(&json, false).unwrap();
        assert_eq!(info.audio[0].id, "140-0");
        assert!(info.audio[0].default && !info.audio[1].default);
        let c = info.choose(super::super::Quality::Best, None);
        assert_eq!(c.audio.as_deref(), Some("140-0"));
    }

    fn folder_build(program: &str) -> Vec<u8> {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .unix_permissions(0o755);
        zip.add_directory("_internal/", opts).unwrap();
        zip.start_file("_internal/base_library.zip", opts).unwrap();
        zip.write_all(b"lib").unwrap();
        zip.start_file(program, opts).unwrap();
        zip.write_all(b"program").unwrap();
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn folder_build_put_in_place() {
        let dir = std::env::temp_dir().join(format!("relay-ytdlp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // An earlier version's one-file copy, and an older folder.
        std::fs::write(dir.join(YTDLP), b"old").unwrap();
        std::fs::create_dir_all(dir.join("yt-dlp-0000")).unwrap();
        let old = dir.join(YTDLP);
        assert_eq!(find_ytdlp(Some(&dir)), Some(old.clone()));
        assert!(!is_current_ytdlp(&dir, &old));

        let first = install_folder(&dir, "yt-dlp-aaaa", &folder_build("yt-dlp.exe")).unwrap();
        assert_eq!(first, dir.join("yt-dlp-aaaa").join("yt-dlp.exe"));
        assert!(dir.join("yt-dlp-aaaa/_internal/base_library.zip").is_file());
        assert_eq!(find_ytdlp(Some(&dir)), Some(first.clone()));
        assert!(is_current_ytdlp(&dir, &first));
        assert!(!old.exists() && !dir.join("yt-dlp-0000").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&first).unwrap().permissions().mode();
            assert!(mode & 0o111 != 0, "runnable");
        }

        // The next one keeps the copy it replaces (it may be running).
        let second = install_folder(&dir, "yt-dlp-bbbb", &folder_build("yt-dlp.exe")).unwrap();
        assert_eq!(find_ytdlp(Some(&dir)), Some(second.clone()));
        assert!(!is_current_ytdlp(&dir, &first));
        assert!(first.exists());
        install_folder(&dir, "yt-dlp-cccc", &folder_build("yt-dlp.exe")).unwrap();
        assert!(!first.exists() && second.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parts_found_by_name() {
        let dir = std::env::temp_dir().join(format!("relay-parts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = "Says “Free Will”—Then.m4a";
        for f in [
            ".part-140-14.m4a.part",
            ".part-140-14.m4a.ytdl",
            ".part-140-1.m4a",
        ] {
            std::fs::write(dir.join(format!("{name}{f}")), b"x").unwrap();
        }
        assert_eq!(saved_part(&dir, name, "140-14"), None);
        std::fs::write(dir.join(format!("{name}.part-140-14.m4a")), b"x").unwrap();
        assert_eq!(
            saved_part(&dir, name, "140-14"),
            Some(dir.join(format!("{name}.part-140-14.m4a")))
        );
        assert_eq!(
            unfinished_part(&dir, name, "140-14"),
            Some(dir.join(format!("{name}.part-140-14.m4a.part")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pieces_told_from_other_files() {
        let dir = std::env::temp_dir().join(format!("relay-pieces-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ours = [
            "Film.part-137.mp4",
            "Film.part-137.mp4.part",
            "Film.part-140-1.m4a.part-Frag0",
            "Film.part-140-1.m4a.part-Frag12.part",
            "Film.part-140-1.m4a.ytdl",
            // Another quality, tried before: known by its fragment.
            "Film.part-248.webm",
            "Film.part-248.webm.part",
            "Film.part-248.webm.part-Frag3",
        ];
        let others = [
            "Film.part-1.mp4",
            "Film.part-137.mp4.bak",
            "Film.part-1370.mp4.part",
            "Film.part-2.mp4.part",
            "Film.part-3.mp4.part-Fragment",
            "Film.part-two.notes",
            "Film 2.part-137.mp4",
            "Film.mp4",
        ];
        for f in ours.iter().chain(&others) {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let mut found: Vec<String> = site_pieces(&dir.join("Film"), &["137".into()])
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        found.sort();
        assert_eq!(found, ours);
        assert!(site_pieces(&dir.join("gone/Film"), &["137".into()]).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_errors() {
        assert_eq!(
            trouble("WARNING: x\nERROR: [youtube] abc: Video unavailable. This video is private\n"),
            "Video unavailable. This video is private"
        );
        assert!(trouble(
            "ERROR: [youtube] abc: Sign in to confirm you're not a bot. Use --cookies"
        )
        .contains("not a bot"));
        assert_eq!(
            trouble("ERROR: [vimeo] 1: The web client only works when logged-in. Use --cookies, --cookies-from-browser"),
            "The web client only works when logged-in."
        );
        assert!(trouble("ERROR: Unsupported URL: https://x").contains("No video"));
    }

    #[test]
    fn cookie_file() {
        let b = BrowserContext {
            cookies: vec![
                crate::Cookie {
                    name: "SID".into(),
                    value: "a\tb".into(),
                    domain: ".youtube.com".into(),
                    host_only: false,
                    path: "/".into(),
                    secure: true,
                },
                crate::Cookie {
                    name: "h".into(),
                    value: "1".into(),
                    domain: "www.youtube.com".into(),
                    host_only: true,
                    path: "/".into(),
                    secure: false,
                },
            ],
            ..Default::default()
        };
        let f = CookieFile::new(Some(&b)).unwrap();
        let path = f.0.clone().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "# Netscape HTTP Cookie File");
        assert!(lines[1].starts_with(".youtube.com\tTRUE\t/\tTRUE\t"));
        assert!(lines[1].ends_with("\tSID\tab"));
        assert!(lines[2].starts_with("www.youtube.com\tFALSE\t/\tFALSE\t"));
        drop(f);
        assert!(!path.exists());
        assert!(CookieFile::new(None).unwrap().0.is_none());
    }

    /// Fetches the real thing from GitHub: run with `--ignored`.
    #[tokio::test]
    #[ignore]
    async fn fetches_the_official_build() {
        let dir = std::env::temp_dir().join(format!("relay-ytdlp-get-{}", std::process::id()));
        let client = Client::new();
        let path = get_ytdlp(&client, &dir).await.unwrap();
        assert!(is_current_ytdlp(&dir, &path));
        assert_eq!(find_ytdlp(Some(&dir)), Some(path.clone()));
        let started = Instant::now();
        let version = ytdlp_version(&path).await.unwrap();
        assert!(version.starts_with("20"), "{version}");
        eprintln!("yt-dlp {version} answered in {:?}", started.elapsed());
        // The latest already: only the sums are fetched.
        let started = Instant::now();
        assert_eq!(get_ytdlp(&client, &dir).await.unwrap(), path);
        eprintln!("checked for a newer one in {:?}", started.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Deno from its releases: run with `--ignored`.
    #[tokio::test]
    #[ignore]
    async fn fetches_deno() {
        let dir = std::env::temp_dir().join(format!("relay-deno-{}", std::process::id()));
        let path = get_deno(&Client::new(), &dir).await.unwrap();
        assert_eq!(find_deno(Some(&dir)), Some(path.clone()));
        let out = std::process::Command::new(&path)
            .arg("--version")
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("deno "));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checksums_in_either_layout() {
        let sum = "09a92f9c78ae8f6215631156dd5585f038aa81f9e20d185d6f8a7dcfe925e17f";
        assert_eq!(
            sha256_in(&format!("{sum}  deno.zip\n")).as_deref(),
            Some(sum)
        );
        let windows = format!(
            "Algorithm : SHA256\r\nHash      : {}\r\nPath      : C:\\a\\deno.zip\r\n",
            sum.to_ascii_uppercase()
        );
        assert_eq!(sha256_in(&windows).as_deref(), Some(sum));
        assert_eq!(sha256_in("no sum here"), None);
    }

    #[test]
    fn one_file_from_a_zip() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let stored = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            w.start_file("README", stored).unwrap();
            w.write_all(b"read me").unwrap();
            w.start_file("bin/deno", stored).unwrap();
            w.write_all(b"the program").unwrap();
            w.finish().unwrap();
        }
        let zip = buf.into_inner();
        assert_eq!(unzip_one(&zip, "deno").unwrap(), b"the program");
        assert!(unzip_one(&zip, "deno.exe").is_err());
        assert!(unzip_one(b"not a zip", "deno").is_err());
    }

    #[test]
    fn deno_goes_to_ytdlp() {
        let opts = SiteOptions {
            ytdlp: "yt-dlp".into(),
            deno: Some("/tools/deno".into()),
            ..Default::default()
        };
        let cmd = command(&opts, &CookieFile(None));
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.iter().position(|a| a == "--js-runtimes").unwrap();
        assert_eq!(args[at + 1], "deno:/tools/deno");
    }
}
