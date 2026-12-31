//! ffmpeg: finding it, and fetching it once where there's none.

use super::site::{fetch_bytes, find_program, hex, install_file, sha256_in};
use crate::error::{Error, Result};
use reqwest::{header, Client, StatusCode};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

const FFMPEG: &str = if cfg!(windows) {
    "ffmpeg.exe"
} else {
    "ffmpeg"
};

/// ffmpeg next to this program, or on the `PATH`.
pub fn find_ffmpeg() -> Option<PathBuf> {
    find_program(FFMPEG, None)
}

/// ffmpeg, found the way [`super::find_ytdlp`] finds yt-dlp: first in
/// `dir`, where [`get_ffmpeg`] puts it.
pub fn find_ffmpeg_in(dir: &Path) -> Option<PathBuf> {
    find_program(FFMPEG, Some(dir))
}

/// The newest release for this computer: from the builds ffmpeg.org links
/// to, each with its SHA-256 sum beside it.
fn build() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        // On ARM too, where Windows runs programs for x86-64.
        ("windows", "x86_64" | "aarch64") => {
            Some("https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip")
        }
        ("macos", "aarch64") => {
            Some("https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/release/ffmpeg.zip")
        }
        ("macos", "x86_64") => {
            Some("https://ffmpeg.martin-riedl.de/redirect/latest/macos/amd64/release/ffmpeg.zip")
        }
        ("linux", "aarch64") => {
            Some("https://ffmpeg.martin-riedl.de/redirect/latest/linux/arm64/release/ffmpeg.zip")
        }
        ("linux", "x86_64") => {
            Some("https://ffmpeg.martin-riedl.de/redirect/latest/linux/amd64/release/ffmpeg.zip")
        }
        _ => None,
    }
}

/// How often a broken connection is picked up again.
const TRIES: u32 = 5;

/// Fetch ffmpeg for this computer into `dir` (30 to 120 MB), checked against
/// the SHA-256 sum published beside it. `progress` gets the bytes there and
/// all of them, where that's known. What's there of an earlier try that
/// didn't finish is used. Returns its path.
pub async fn get_ffmpeg(
    client: &Client,
    dir: &Path,
    progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf> {
    let url = build()
        .ok_or_else(|| Error::Media("ffmpeg has no ready-made build for this computer".into()))?;
    get_from(client, url, dir, progress).await
}

async fn get_from(
    client: &Client,
    url: &str,
    dir: &Path,
    progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf> {
    // The address of the version itself, so that the sum and the file are of
    // the same one.
    let resp = client.head(url).send().await?;
    if !resp.status().is_success() {
        return Err(Error::Status(resp.status().as_u16()));
    }
    let url = resp.url().clone();
    let sum = fetch_bytes(client, &format!("{url}.sha256")).await?;
    let want = sha256_in(&String::from_utf8_lossy(&sum))
        .ok_or_else(|| Error::Media("the ffmpeg download has no checksum".into()))?;
    std::fs::create_dir_all(dir)?;
    let archive = dir.join(format!("ffmpeg-{}.part", &want[..16]));
    clear_other_parts(dir, &archive);
    let mut tries = 0;
    loop {
        let before = std::fs::metadata(&archive).map_or(0, |m| m.len());
        match fetch_rest(client, url.as_str(), &archive, before, &progress).await {
            Ok(()) => break,
            Err(e) => {
                let now = std::fs::metadata(&archive).map_or(0, |m| m.len());
                tries = if now > before { 0 } else { tries + 1 };
                if tries >= TRIES || matches!(e, Error::Status(_) | Error::Io(_)) {
                    return Err(e);
                }
                tokio::time::sleep(std::time::Duration::from_secs(1 << tries)).await;
            }
        }
    }
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let put = unpack(&archive, &want, &dir);
        let _ = std::fs::remove_file(&archive);
        put
    })
    .await
    .map_err(|e| Error::Internal(e.to_string()))?
}

/// What's missing of `archive`, which has its first `have` bytes.
async fn fetch_rest(
    client: &Client,
    url: &str,
    archive: &Path,
    have: u64,
    progress: &impl Fn(u64, Option<u64>),
) -> Result<()> {
    let mut req = client.get(url);
    if have > 0 {
        req = req.header(header::RANGE, format!("bytes={have}-"));
    }
    let mut resp = req.send().await?;
    let mut done = match resp.status() {
        // All of it is there.
        StatusCode::RANGE_NOT_SATISFIABLE if have > 0 => return Ok(()),
        StatusCode::PARTIAL_CONTENT => have,
        s if s.is_success() => 0,
        s => return Err(Error::Status(s.as_u16())),
    };
    let total = resp.content_length().map(|l| l + done);
    let mut file = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(archive)?;
    file.set_len(done)?;
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(done))?;
    progress(done, total);
    while let Some(bytes) = resp.chunk().await? {
        file.write_all(&bytes)?;
        done += bytes.len() as u64;
        progress(done, total);
    }
    match total {
        Some(t) if done < t => Err(Error::Media("the connection was cut".into())),
        _ => Ok(()),
    }
}

fn unpack(archive: &Path, want: &str, dir: &Path) -> Result<PathBuf> {
    let mut hash = <sha2::Sha256 as sha2::Digest>::new();
    std::io::copy(&mut File::open(archive)?, &mut Hasher(&mut hash))?;
    if hex(&sha2::Digest::finalize(hash)) != want {
        return Err(Error::Media(
            "the ffmpeg download didn't match its checksum".into(),
        ));
    }
    let bad = |e: zip::result::ZipError| Error::Media(format!("couldn't unpack ffmpeg: {e}"));
    let mut zip = zip::ZipArchive::new(File::open(archive)?).map_err(bad)?;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i).map_err(bad)?;
        let full = file.name().map_err(bad)?.into_owned();
        if file.is_file() && full.rsplit(['/', '\\']).next() == Some(FFMPEG) {
            return install_file(dir, FFMPEG, &mut file);
        }
    }
    Err(Error::Media("the ffmpeg download has no program".into()))
}

/// Bytes written to it are hashed.
struct Hasher<'a>(&'a mut sha2::Sha256);

impl Write for Hasher<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        sha2::Digest::update(self.0, buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Parts of earlier versions.
fn clear_other_parts(dir: &Path, keep: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("ffmpeg-") && name.ends_with(".part") && entry.path() != keep {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves `/latest` (which moves to `/v1.zip`), the archive, and its
    /// sum. The first request for the archive is cut off in the middle.
    async fn server(archive: Vec<u8>, sum: String) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let asked = seen.clone();
        tokio::spawn(async move {
            let mut cut = false;
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(s.read_u8().await.unwrap());
                }
                let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
                let line = head.lines().next().unwrap().to_owned();
                let range = head
                    .lines()
                    .find_map(|l| l.strip_prefix("range: bytes="))
                    .and_then(|r| r.trim_end_matches('-').parse::<usize>().ok());
                asked.lock().unwrap().push(format!("{line} {range:?}"));
                let (status, body) = if line.contains("/latest") {
                    ("302 Found\r\nlocation: /v1.zip", Vec::new())
                } else if line.contains(".sha256") {
                    ("200 OK", sum.clone().into_bytes())
                } else {
                    match range {
                        Some(from) => ("206 Partial Content", archive[from..].to_vec()),
                        None => ("200 OK", archive.clone()),
                    }
                };
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                s.write_all(answer.as_bytes()).await.unwrap();
                if line.starts_with("get /v1.zip ") && !cut {
                    cut = true;
                    s.write_all(&body[..body.len() / 2]).await.unwrap();
                } else if !line.starts_with("head") {
                    s.write_all(&body).await.unwrap();
                }
                let _ = s.shutdown().await;
            }
        });
        (base, seen)
    }

    fn zipped(program: &[u8]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let how = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("ffmpeg-9/README.txt", how).unwrap();
        zip.write_all(b"words").unwrap();
        zip.start_file(format!("ffmpeg-9/bin/{FFMPEG}"), how)
            .unwrap();
        zip.write_all(program).unwrap();
        zip.finish().unwrap().into_inner()
    }

    #[tokio::test]
    async fn fetched_checked_and_put_in_place() {
        let dir = std::env::temp_dir().join(format!("relay-ffmpeg-{}", std::process::id()));
        let program = vec![7u8; 200_000];
        let archive = zipped(&program);
        let sum = hex(&sha2::Digest::finalize(sha2::Digest::chain_update(
            <sha2::Sha256 as sha2::Digest>::new(),
            &archive,
        )));
        let client = Client::builder().no_proxy().build().unwrap();
        let (base, seen) = server(archive.clone(), format!("{sum}  ffmpeg.zip\n")).await;
        let last = Mutex::new((0, None));
        let path = get_from(&client, &format!("{base}/latest"), &dir, |a, b| {
            *last.lock().unwrap() = (a, b)
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), program);
        assert_eq!(find_ffmpeg_in(&dir), Some(path.clone()));
        let all = archive.len() as u64;
        assert_eq!(*last.lock().unwrap(), (all, Some(all)));
        // Cut off in the middle, and the rest fetched.
        let asked = seen.lock().unwrap().clone();
        let zips: Vec<_> = asked
            .iter()
            .filter(|a| a.starts_with("get /v1.zip "))
            .collect();
        assert_eq!(zips.len(), 2, "{asked:?}");
        assert!(zips[1].contains("Some("), "{asked:?}");
        // Nothing left over.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        // Not what it should be: nothing is put in place.
        std::fs::remove_file(&path).unwrap();
        let (base, _) = server(archive, "0".repeat(64)).await;
        let r = get_from(&client, &format!("{base}/latest"), &dir, |_, _| ()).await;
        assert!(r.unwrap_err().to_string().contains("checksum"));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "fetches 30 to 120 MB"]
    async fn fetches_ffmpeg() {
        let dir = std::env::temp_dir().join(format!("relay-ffmpeg-real-{}", std::process::id()));
        let path = get_ffmpeg(&Client::new(), &dir, |_, _| ()).await.unwrap();
        let out = std::process::Command::new(&path)
            .arg("-version")
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("ffmpeg version"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
