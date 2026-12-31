//! Turning the fetched tracks into the final file.

use super::{mp4, Role};
use crate::error::{Error, Result};
use std::path::{Path, PathBuf};

/// What a fetched track is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// Fragmented MP4 (CMAF).
    Mp4,
    /// MPEG transport stream.
    Ts,
    WebM,
    /// Raw AAC (ADTS), HLS "packed audio".
    Aac,
    Other,
}

/// How the tracks became one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Joined {
    /// There was only one track.
    Single,
    /// Merged here (fragmented MP4).
    Native,
    /// Joined by ffmpeg.
    Ffmpeg,
    /// One track, turned from a transport stream into MP4 by ffmpeg.
    Converted,
    /// Couldn't be joined: left as separate files.
    Separate,
}

pub(crate) struct Part {
    pub role: Role,
    pub path: PathBuf,
    pub container: Container,
}

/// Tell the container from the first bytes (and the manifest's MIME type).
pub(crate) fn sniff(head: &[u8], mime: Option<&str>) -> Container {
    // Transport stream packets are 188 bytes, each starting with 0x47.
    if head.first() == Some(&0x47) && head.get(188).is_none_or(|b| *b == 0x47) {
        return Container::Ts;
    }
    if head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Container::WebM;
    }
    if mp4::looks_like_mp4(head) {
        return Container::Mp4;
    }
    // Packed audio may start with an ID3 tag holding the timestamp.
    let mut h = head;
    if h.starts_with(b"ID3") && h.len() >= 10 {
        let size = h[6..10]
            .iter()
            .fold(0usize, |a, b| (a << 7) | (*b as usize & 0x7f));
        h = h.get(10 + size..).unwrap_or(&[]);
    }
    if h.len() >= 2 && h[0] == 0xff && h[1] & 0xf6 == 0xf0 {
        return Container::Aac;
    }
    match mime {
        Some(m) if m.contains("webm") => Container::WebM,
        Some(m) if m.contains("mp4") => Container::Mp4,
        Some(m) if m.contains("mp2t") => Container::Ts,
        _ => Container::Other,
    }
}

fn extension(c: Container, role: Role) -> &'static str {
    match (c, role) {
        (Container::Mp4, Role::Audio) => "m4a",
        (Container::Mp4, _) => "mp4",
        (Container::Ts, _) => "ts",
        (Container::WebM, _) => "webm",
        (Container::Aac, _) => "aac",
        (Container::Other, _) => "bin",
    }
}

/// `out` with this extension, made unique if a file is already there.
fn final_path(out: &Path, ext: &str, suffix: &str) -> PathBuf {
    let stem = match out.extension().and_then(|e| e.to_str()) {
        Some(e)
            if [
                "mp4", "m4a", "ts", "webm", "aac", "mkv", "bin", "m3u8", "mpd",
            ]
            .contains(&e.to_ascii_lowercase().as_str()) =>
        {
            out.with_extension("")
        }
        _ => out.to_path_buf(),
    };
    let base = format!(
        "{}{suffix}",
        stem.file_name().unwrap_or_default().to_string_lossy()
    );
    let dir = stem.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut path = dir.join(format!("{base}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{base} ({n}).{ext}"));
        n += 1;
    }
    path
}

/// Join the parts into the final file. Returns its path, how, and any
/// files left separate.
pub(crate) async fn finish(
    mut parts: Vec<Part>,
    out: &Path,
    ffmpeg: Option<&Path>,
) -> Result<(PathBuf, Joined, Vec<PathBuf>)> {
    // Video first.
    parts.sort_by_key(|p| p.role != Role::Video);
    if parts.len() == 1 {
        let p = parts.pop().unwrap();
        if p.container == Container::Ts {
            if let Some(ff) = ffmpeg {
                // A transport stream plays in fewer places than MP4: remux
                // (sound alone is an .m4a).
                let ext = if p.role == Role::Audio { "m4a" } else { "mp4" };
                let dest = final_path(out, ext, "");
                if run_ffmpeg(ff, &[&p.path], &dest, true).await.is_ok() {
                    let _ = std::fs::remove_file(&p.path);
                    return Ok((dest, Joined::Converted, Vec::new()));
                }
            }
        }
        let dest = final_path(out, extension(p.container, p.role), "");
        if p.container == Container::Mp4 {
            // In pieces, as streams come, it plays in fewer places.
            let (from, to) = (p.path.clone(), dest.clone());
            let made = tokio::task::spawn_blocking(move || mp4::plain(&from, &to)).await;
            if matches!(made, Ok(Ok(()))) {
                let _ = std::fs::remove_file(&p.path);
                return Ok((dest, Joined::Single, Vec::new()));
            }
        }
        std::fs::rename(&p.path, &dest)?;
        return Ok((dest, Joined::Single, Vec::new()));
    }
    if let Some((dest, joined)) = join(&parts, out, ffmpeg).await? {
        remove_parts(&parts);
        return Ok((dest, joined, Vec::new()));
    }
    let (v, a) = (&parts[0], &parts[1]);
    // Keep both, named so they're found together.
    let video = final_path(out, extension(v.container, v.role), "");
    std::fs::rename(&v.path, &video)?;
    let audio = final_path(out, extension(a.container, a.role), ".audio");
    std::fs::rename(&a.path, &audio)?;
    Ok((video, Joined::Separate, vec![audio]))
}

/// Join a video (first) and its sound into a new file; `None` if there's no
/// way to.
async fn join(
    parts: &[Part],
    out: &Path,
    ffmpeg: Option<&Path>,
) -> Result<Option<(PathBuf, Joined)>> {
    let (v, a) = (&parts[0], &parts[1]);
    if v.container == Container::Mp4 && a.container == Container::Mp4 {
        let dest = final_path(out, "mp4", "");
        let (vp, ap, d) = (v.path.clone(), a.path.clone(), dest.clone());
        let merged = tokio::task::spawn_blocking(move || mp4::merge(&vp, &ap, &d))
            .await
            .map_err(|e| Error::Internal(e.to_string()))?;
        if merged.is_ok() {
            return Ok(Some((dest, Joined::Native)));
        }
    }
    if let Some(ff) = ffmpeg {
        let webm = |c| c == Container::WebM;
        let ext = match (webm(v.container), webm(a.container)) {
            (true, true) => "webm",
            (false, false) => "mp4",
            _ => "mkv",
        };
        let dest = final_path(out, ext, "");
        let adts = [v.container, a.container]
            .iter()
            .any(|c| matches!(c, Container::Ts | Container::Aac));
        if run_ffmpeg(ff, &[&v.path, &a.path], &dest, adts)
            .await
            .is_ok()
        {
            return Ok(Some((dest, Joined::Ffmpeg)));
        }
        // An MP4 can't hold every codec; Matroska can.
        if ext == "mp4" {
            let mkv = final_path(out, "mkv", "");
            if run_ffmpeg(ff, &[&v.path, &a.path], &mkv, false)
                .await
                .is_ok()
            {
                return Ok(Some((mkv, Joined::Ffmpeg)));
            }
        }
    }
    Ok(None)
}

fn remove_parts(parts: &[Part]) {
    for p in parts {
        let _ = std::fs::remove_file(&p.path);
    }
}

async fn run_ffmpeg(ffmpeg: &Path, inputs: &[&Path], dest: &Path, adts: bool) -> Result<()> {
    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
    for i in inputs {
        cmd.arg("-i").arg(i);
    }
    // Only video and sound: streams also carry tags (timed ID3) and the
    // like, which MP4 can't hold.
    for n in 0..inputs.len() {
        cmd.args(["-map", &format!("{n}:v?"), "-map", &format!("{n}:a?")]);
    }
    cmd.args(["-c", "copy"]);
    if adts {
        cmd.args(["-bsf:a", "aac_adtstoasc"]);
    }
    if dest.extension().is_some_and(|e| e == "mp4") {
        cmd.args(["-movflags", "+faststart"]);
    }
    let tmp = dest.with_extension(format!(
        "joining.{}",
        dest.extension().and_then(|e| e.to_str()).unwrap_or("mp4")
    ));
    cmd.arg(&tmp);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // No console window flashing up from the desktop app.
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().await?;
    if out.status.success() && tmp.exists() {
        std::fs::rename(&tmp, dest)?;
        Ok(())
    } else {
        let _ = std::fs::remove_file(&tmp);
        Err(Error::Media(format!(
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("")
        )))
    }
}

/// Join a video and its sound that were left as separate files
/// ([`Joined::Separate`]), and take those away. Returns the joined file.
pub async fn join_separate(video: &Path, audio: &Path, ffmpeg: &Path) -> Result<PathBuf> {
    let part = |role, path: &Path| -> Result<Part> {
        use std::io::Read;
        let mut head = Vec::new();
        std::fs::File::open(path)?
            .take(512)
            .read_to_end(&mut head)?;
        Ok(Part {
            role,
            path: path.to_path_buf(),
            container: sniff(&head, None),
        })
    };
    let parts = vec![part(Role::Video, video)?, part(Role::Audio, audio)?];
    // Kept as they are if it doesn't work.
    let (joined, _) = join(&parts, video, Some(ffmpeg))
        .await?
        .ok_or_else(|| Error::Media("the video and sound couldn't be joined".into()))?;
    remove_parts(&parts);
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containers() {
        let mut ts = vec![0u8; 376];
        ts[0] = 0x47;
        ts[188] = 0x47;
        assert_eq!(sniff(&ts, None), Container::Ts);
        assert_eq!(sniff(b"\0\0\0\x18ftypiso6", None), Container::Mp4);
        assert_eq!(sniff(&[0x1a, 0x45, 0xdf, 0xa3, 1], None), Container::WebM);
        assert_eq!(sniff(&[0xff, 0xf1, 0x50], None), Container::Aac);
        let mut id3 = b"ID3\x04\0\0\0\0\0\x02xx".to_vec();
        id3.extend([0xff, 0xf1]);
        assert_eq!(sniff(&id3, None), Container::Aac);
        assert_eq!(sniff(b"????", Some("video/webm")), Container::WebM);
    }

    #[test]
    fn output_names() {
        let dir = std::env::temp_dir().join(format!("relay-out-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            final_path(&dir.join("show.mp4"), "ts", ""),
            dir.join("show.ts")
        );
        assert_eq!(
            final_path(&dir.join("show"), "mp4", ".audio"),
            dir.join("show.audio.mp4")
        );
        assert_eq!(
            final_path(&dir.join("v1.2 final"), "mp4", ""),
            dir.join("v1.2 final.mp4")
        );
        std::fs::write(dir.join("show.mp4"), b"").unwrap();
        assert_eq!(
            final_path(&dir.join("show"), "mp4", ""),
            dir.join("show (2).mp4")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
