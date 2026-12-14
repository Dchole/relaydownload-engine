//! HLS playlists (RFC 8216): master playlists list the qualities, media
//! playlists list the segments of one.

use super::{AudioTrack, Seg, Variant};
use reqwest::Url;
use std::collections::HashMap;

/// A master playlist.
#[derive(Debug, Default)]
pub struct Master {
    pub variants: Vec<(Variant, String)>,
    pub audio: Vec<(AudioTrack, Option<String>)>,
}

/// A media playlist.
#[derive(Debug, Default)]
pub struct Media {
    pub init: Option<Seg>,
    pub segments: Vec<Seg>,
    /// No `#EXT-X-ENDLIST`: a live stream that grows.
    pub live: bool,
    pub target_duration: f64,
    /// Encrypted with something other than plain AES-128 (DRM).
    pub protected: bool,
    /// The sequence number of the first segment.
    pub first_seq: u64,
}

pub fn is_master(text: &str) -> bool {
    text.lines().any(|l| l.starts_with("#EXT-X-STREAM-INF"))
}

pub fn parse_master(text: &str, base: &Url) -> Result<Master, String> {
    check_header(text)?;
    let mut out = Master::default();
    let mut pending: Option<HashMap<String, String>> = None;
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(attributes(rest));
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = attributes(rest);
            if a.get("TYPE").map(String::as_str) != Some("AUDIO") {
                continue;
            }
            let uri = a.get("URI").and_then(|u| join(base, u));
            let n = out.audio.len();
            out.audio.push((
                AudioTrack {
                    id: format!("a{n}"),
                    group: a.get("GROUP-ID").cloned(),
                    language: a.get("LANGUAGE").cloned(),
                    name: a.get("NAME").cloned(),
                    bandwidth: 0,
                    codecs: None,
                    default: a.get("DEFAULT").is_some_and(|d| d == "YES"),
                    size: None,
                },
                uri,
            ));
        } else if !line.is_empty() && !line.starts_with('#') {
            if let Some(a) = pending.take() {
                let Some(url) = join(base, line) else {
                    continue;
                };
                let (width, height) = a
                    .get("RESOLUTION")
                    .and_then(|r| r.split_once(['x', 'X']))
                    .map(|(w, h)| (w.parse().ok(), h.parse().ok()))
                    .unwrap_or((None, None));
                let n = out.variants.len();
                out.variants.push((
                    Variant {
                        id: format!("v{n}"),
                        width,
                        height,
                        bandwidth: a
                            .get("AVERAGE-BANDWIDTH")
                            .or_else(|| a.get("BANDWIDTH"))
                            .and_then(|b| b.parse().ok())
                            .unwrap_or(0),
                        codecs: a.get("CODECS").cloned(),
                        frame_rate: a.get("FRAME-RATE").and_then(|f| f.parse().ok()),
                        audio_group: a.get("AUDIO").cloned(),
                        has_audio: false,
                        size: None,
                    },
                    url,
                ));
            }
        }
    }
    if out.variants.is_empty() {
        return Err("the playlist lists no streams".into());
    }
    // The same stream listed twice (e.g. once per audio group with no
    // difference otherwise) is offered once.
    let mut seen = std::collections::HashSet::new();
    out.variants
        .retain(|(v, url)| seen.insert((url.clone(), v.audio_group.clone())));
    Ok(out)
}

pub fn parse_media(text: &str, base: &Url) -> Result<Media, String> {
    check_header(text)?;
    let mut out = Media {
        live: !text.contains("#EXT-X-ENDLIST"),
        ..Media::default()
    };
    if text.contains("#EXT-X-PLAYLIST-TYPE:VOD") {
        out.live = false;
    }
    let mut seq = 0u64;
    let mut duration = 0.0;
    let mut range: Option<(u64, Option<u64>)> = None;
    // Where the last byte range of each URI ended, for ranges without "@".
    let mut range_end: HashMap<String, u64> = HashMap::new();
    let mut key: Option<super::Key> = None;
    let mut seen_segment = false;
    for line in text.lines().map(str::trim) {
        if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = v.trim().parse().unwrap_or(0);
            out.first_seq = seq;
        } else if let Some(v) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            out.target_duration = v.trim().parse().unwrap_or(0.0);
        } else if let Some(v) = line.strip_prefix("#EXTINF:") {
            duration = v
                .split(',')
                .next()
                .and_then(|d| d.trim().parse().ok())
                .unwrap_or(0.0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = parse_byterange(v);
        } else if let Some(v) = line.strip_prefix("#EXT-X-KEY:") {
            let a = attributes(v);
            let method = a.get("METHOD").map(String::as_str).unwrap_or("NONE");
            let format = a.get("KEYFORMAT").map(String::as_str).unwrap_or("identity");
            key = match method {
                "NONE" => None,
                "AES-128" if format == "identity" => {
                    let uri = a
                        .get("URI")
                        .and_then(|u| join(base, u))
                        .ok_or("an encryption key has no address")?;
                    Some(super::Key {
                        uri,
                        iv: a.get("IV").and_then(|iv| parse_iv(iv)),
                    })
                }
                _ => {
                    // SAMPLE-AES, or a DRM system's key format. A playlist
                    // may offer several systems; any of them means DRM.
                    out.protected = true;
                    None
                }
            };
        } else if let Some(v) = line.strip_prefix("#EXT-X-MAP:") {
            // Only the first one: a stream that switches init segments
            // midway can't be joined into one file this way.
            if out.init.is_none() && !seen_segment {
                let a = attributes(v);
                let url = a
                    .get("URI")
                    .and_then(|u| join(base, u))
                    .ok_or("an init segment has no address")?;
                let range = a.get("BYTERANGE").and_then(|r| parse_byterange(r));
                out.init = Some(Seg {
                    range: range.map(|(len, off)| (off.unwrap_or(0), len)),
                    url,
                    key: key.clone(),
                    seq: 0,
                    duration: 0.0,
                });
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            let Some(url) = join(base, line) else {
                continue;
            };
            let range = range.take().map(|(len, off)| {
                let start = off.unwrap_or_else(|| range_end.get(&url).copied().unwrap_or(0));
                range_end.insert(url.clone(), start + len);
                (start, len)
            });
            seen_segment = true;
            out.segments.push(Seg {
                url,
                range,
                key: key.clone(),
                seq,
                duration,
            });
            seq += 1;
            duration = 0.0;
        }
    }
    if out.segments.is_empty() && !out.live {
        return Err("the playlist has no segments".into());
    }
    Ok(out)
}

fn check_header(text: &str) -> Result<(), String> {
    let first = text.trim_start_matches('\u{feff}').trim_start();
    if first.starts_with("#EXTM3U") {
        Ok(())
    } else {
        Err("not an HLS playlist (no #EXTM3U)".into())
    }
}

/// `n[@o]`: length and optional offset.
fn parse_byterange(v: &str) -> Option<(u64, Option<u64>)> {
    let v = v.trim().trim_matches('"');
    let (len, off) = match v.split_once('@') {
        Some((l, o)) => (l, Some(o.trim().parse().ok()?)),
        None => (v, None),
    };
    Some((len.trim().parse().ok()?, off))
}

fn parse_iv(v: &str) -> Option<[u8; 16]> {
    let hex = v
        .trim()
        .strip_prefix("0x")
        .or_else(|| v.trim().strip_prefix("0X"))?;
    let hex = format!("{hex:0>32}");
    if hex.len() != 32 {
        return None;
    }
    let mut iv = [0u8; 16];
    for (i, b) in iv.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(iv)
}

/// `KEY=value,KEY="quoted, value"` → map.
pub fn attributes(s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut rest = s.trim();
    while !rest.is_empty() {
        let Some((key, after)) = rest.split_once('=') else {
            break;
        };
        let key = key.trim().to_owned();
        let (value, after) = if let Some(q) = after.strip_prefix('"') {
            match q.split_once('"') {
                Some((v, a)) => (v.to_owned(), a),
                None => (q.to_owned(), ""),
            }
        } else {
            match after.split_once(',') {
                Some((v, a)) => (v.trim().to_owned(), a),
                None => (after.trim().to_owned(), ""),
            }
        };
        out.insert(key, value);
        rest = after.trim_start_matches(',').trim_start();
    }
    out
}

fn join(base: &Url, rel: &str) -> Option<String> {
    let mut u = base.join(rel.trim()).ok()?;
    // Keep a login and query (signed CDNs) only as the base had them.
    if u.host_str() == base.host_str() && u.username().is_empty() {
        let _ = u.set_username(base.username());
        let _ = u.set_password(base.password());
    }
    Some(u.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.example.com/v/master.m3u8?token=1").unwrap()
    }

    #[test]
    fn master_playlists() {
        let text = "#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"a/en.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Deutsch\",LANGUAGE=\"de\",URI=\"a/de.m3u8\"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"en\",URI=\"s.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"aud\"
360/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5000000,AVERAGE-BANDWIDTH=4500000,RESOLUTION=1920x1080,FRAME-RATE=29.970,AUDIO=\"aud\"
https://other.example.org/1080/index.m3u8
";
        let m = parse_master(text, &base()).unwrap();
        assert_eq!(m.variants.len(), 2);
        let (v, url) = &m.variants[1];
        assert_eq!(
            (v.width, v.height, v.bandwidth),
            (Some(1920), Some(1080), 4_500_000)
        );
        assert_eq!(v.frame_rate, Some(29.97));
        assert_eq!(url, "https://other.example.org/1080/index.m3u8");
        assert_eq!(m.variants[0].1, "https://cdn.example.com/v/360/index.m3u8");
        assert_eq!(m.audio.len(), 2);
        assert_eq!(m.audio[0].0.language.as_deref(), Some("en"));
        assert!(m.audio[0].0.default);
        assert_eq!(
            m.audio[1].1.as_deref(),
            Some("https://cdn.example.com/v/a/de.m3u8")
        );
    }

    #[test]
    fn media_playlists() {
        let text = "#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"
#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x1
#EXTINF:6.0,
#EXT-X-BYTERANGE:1000@720
media.mp4
#EXTINF:5.5,
#EXT-X-BYTERANGE:500
media.mp4
#EXT-X-KEY:METHOD=NONE
#EXTINF:2,
seg3.ts
#EXT-X-ENDLIST
";
        let m = parse_media(text, &base()).unwrap();
        assert!(!m.live && !m.protected);
        assert_eq!(m.init.as_ref().unwrap().range, Some((0, 720)));
        assert_eq!(m.segments.len(), 3);
        assert_eq!(m.segments[0].range, Some((720, 1000)));
        assert_eq!(m.segments[1].range, Some((1720, 500)));
        assert_eq!(m.segments[0].seq, 7);
        let key = m.segments[0].key.as_ref().unwrap();
        assert_eq!(key.uri, "https://cdn.example.com/v/key.bin");
        assert_eq!(key.iv.unwrap()[15], 1);
        assert!(m.segments[2].key.is_none());
        assert_eq!(m.segments[1].duration, 5.5);
    }

    #[test]
    fn drm_and_live() {
        let text = "#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\",KEYFORMAT=\"com.apple.streamingkeydelivery\"
#EXTINF:4,
a.ts
";
        let m = parse_media(text, &base()).unwrap();
        assert!(m.protected && m.live);
        assert!(parse_media("<html>", &base()).is_err());
    }

    #[test]
    fn attribute_lists() {
        let a = attributes("A=1,B=\"x, y\",C=0x2F,RESOLUTION=1x2");
        assert_eq!(a["B"], "x, y");
        assert_eq!(a["C"], "0x2F");
        assert_eq!(a["RESOLUTION"], "1x2");
    }
}
