//! Streaming video: HLS (`.m3u8`) and DASH (`.mpd`).
//!
//! [`media_info`] reads a playlist or manifest and lists its qualities and
//! audio tracks; [`download_media`] fetches the chosen ones, many segments
//! at a time, and joins them into one file: video and audio tracks in
//! fragmented MP4 are merged here, anything else through ffmpeg when it is
//! installed. Standard HLS AES-128 encryption is decrypted; DRM-protected
//! streams (Widevine, PlayReady, FairPlay) are refused.

mod dash;
mod fetch;
mod ffmpeg;
mod hls;
mod mp4;
mod output;
mod site;

pub use fetch::{
    download_media, MediaOptions, MediaOutcome, MediaProgress, MediaStage, MediaSummary,
};
pub use ffmpeg::{find_ffmpeg, find_ffmpeg_in, get_ffmpeg};
pub use output::{join_separate, Joined};
pub use site::{
    download_site, find_deno, find_ytdlp, get_deno, get_ytdlp, is_current_ytdlp, site_info,
    site_pieces, update_ytdlp, ytdlp_version, SiteOptions, DENO, YTDLP,
};

use crate::error::{Error, Result};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamKind {
    Hls,
    Dash,
    /// A video on a site's page (YouTube and the like), through yt-dlp.
    Site,
}

/// What a stream offers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaInfo {
    pub url: String,
    pub kind: StreamKind,
    /// A live stream: it's recorded until stopped.
    pub live: bool,
    /// Seconds, if known.
    pub duration: Option<f64>,
    /// Video qualities (with or without their own sound), best first.
    pub variants: Vec<Variant>,
    /// Audio tracks that come separately from the video.
    pub audio: Vec<AudioTrack>,
    /// Protected with DRM: it can't be downloaded.
    pub protected: bool,
    /// The video's title, when the site gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// A picture for it (the site's thumbnail).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The site's name ("YouTube").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Variant {
    pub id: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Bits per second.
    pub bandwidth: u64,
    pub codecs: Option<String>,
    pub frame_rate: Option<f64>,
    /// HLS: the group of audio tracks that goes with it.
    pub audio_group: Option<String>,
    /// Has its own sound, so no audio track goes with it.
    #[serde(default)]
    pub has_audio: bool,
    /// Bytes, when the site says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

impl Variant {
    /// "1080p · 5.0 Mb/s".
    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        if let Some(h) = self.height {
            let fps = self.frame_rate.filter(|f| *f > 31.0);
            parts.push(match fps {
                Some(f) => format!("{h}p{}", f.round()),
                None => format!("{h}p"),
            });
        } else if self.size.is_some() || self.bandwidth > 0 {
            // A file the site doesn't give the picture size of.
            parts.push("Other quality".into());
        }
        if let Some(size) = self.size {
            parts.push(bytes(size));
        } else if self.bandwidth > 0 {
            parts.push(bitrate(self.bandwidth));
        }
        if parts.is_empty() {
            // Nothing known of it (yt-dlp's reading of a page's player).
            parts.push("Video".into());
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioTrack {
    pub id: String,
    pub group: Option<String>,
    pub language: Option<String>,
    pub name: Option<String>,
    pub bandwidth: u64,
    pub codecs: Option<String>,
    pub default: bool,
    /// Bytes, when the site says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

impl AudioTrack {
    /// "English (en) · 128 kb/s".
    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        match (&self.name, &self.language) {
            (Some(n), Some(l)) if !n.eq_ignore_ascii_case(l) => parts.push(format!("{n} ({l})")),
            (Some(n), _) => parts.push(n.clone()),
            (None, Some(l)) => parts.push(language_name(l).unwrap_or_else(|| l.clone())),
            (None, None) => {}
        }
        if let Some(size) = self.size {
            parts.push(bytes(size));
        } else if self.bandwidth > 0 {
            parts.push(bitrate(self.bandwidth));
        }
        if parts.is_empty() {
            parts.push(self.id.clone());
        }
        parts.join(" · ")
    }
}

/// "en" and "en-US" (either way round, any case) name the same language.
fn same_language(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    a == b || a.starts_with(&format!("{b}-")) || b.starts_with(&format!("{a}-"))
}

/// "245 MB", "1.2 GB".
/// "English" for "en", "Portuguese (BR)" for "pt-BR"; None for codes this
/// doesn't know.
pub fn language_name(code: &str) -> Option<String> {
    let mut parts = code.split(['-', '_']);
    let main = parts.next()?.to_ascii_lowercase();
    let name = match main.as_str() {
        "en" | "eng" => "English",
        "es" | "spa" => "Spanish",
        "fr" | "fra" | "fre" => "French",
        "de" | "deu" | "ger" => "German",
        "it" | "ita" => "Italian",
        "pt" | "por" => "Portuguese",
        "nl" | "nld" | "dut" => "Dutch",
        "ru" | "rus" => "Russian",
        "uk" | "ukr" => "Ukrainian",
        "pl" | "pol" => "Polish",
        "cs" | "ces" | "cze" => "Czech",
        "sv" | "swe" => "Swedish",
        "no" | "nb" | "nor" | "nob" => "Norwegian",
        "da" | "dan" => "Danish",
        "fi" | "fin" => "Finnish",
        "el" | "ell" | "gre" => "Greek",
        "tr" | "tur" => "Turkish",
        "ar" | "ara" => "Arabic",
        "he" | "heb" => "Hebrew",
        "fa" | "fas" | "per" => "Persian",
        "hi" | "hin" => "Hindi",
        "bn" | "ben" => "Bengali",
        "ur" | "urd" => "Urdu",
        "ta" | "tam" => "Tamil",
        "te" | "tel" => "Telugu",
        "th" | "tha" => "Thai",
        "vi" | "vie" => "Vietnamese",
        "id" | "ind" => "Indonesian",
        "ms" | "msa" | "may" => "Malay",
        "fil" | "tl" => "Filipino",
        "zh" | "zho" | "chi" => "Chinese",
        "ja" | "jpn" => "Japanese",
        "ko" | "kor" => "Korean",
        "hu" | "hun" => "Hungarian",
        "ro" | "ron" | "rum" => "Romanian",
        "sw" | "swa" => "Swahili",
        "yo" | "yor" => "Yoruba",
        "ha" | "hau" => "Hausa",
        "ig" | "ibo" => "Igbo",
        "am" | "amh" => "Amharic",
        "zu" | "zul" => "Zulu",
        "af" | "afr" => "Afrikaans",
        "ak" | "aka" | "tw" | "twi" => "Akan",
        _ => return None,
    };
    Some(match parts.next() {
        Some(region) if !region.is_empty() => format!("{name} ({})", region.to_ascii_uppercase()),
        _ => name.to_owned(),
    })
}

/// In powers of 1024, as the app's list and file managers count.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut v = n as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if v >= 100.0 || unit == 0 {
        format!("{} {}", v.round(), UNITS[unit])
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

fn bitrate(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.1} Mb/s", bps as f64 / 1e6)
    } else {
        format!("{} kb/s", (bps as f64 / 1e3).round())
    }
}

/// What to download: a quality and an audio track, by id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaChoice {
    pub video: Option<String>,
    pub audio: Option<String>,
}

/// Which quality to pick when not choosing by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Best,
    Worst,
    /// The best with at most this many lines (720 for "720p").
    AtMost(u32),
}

impl std::str::FromStr for Quality {
    type Err = String;
    fn from_str(s: &str) -> Result<Quality, String> {
        let s = s.trim().to_ascii_lowercase();
        match s.as_str() {
            "best" | "high" | "highest" => Ok(Quality::Best),
            "worst" | "low" | "lowest" => Ok(Quality::Worst),
            _ => s
                .trim_end_matches('p')
                .parse()
                .map(Quality::AtMost)
                .map_err(|_| format!("use best, worst or a height like 720p (got {s:?})")),
        }
    }
}

impl MediaInfo {
    /// The sound track to download alone: in `language` if there's one,
    /// else the default (the original language, on a site), else the best.
    pub fn choose_sound(&self, language: Option<&str>) -> Option<String> {
        let lang_ok = |a: &&AudioTrack| {
            language.is_some_and(|l| a.language.as_deref().is_some_and(|al| same_language(al, l)))
        };
        self.audio
            .iter()
            .find(lang_ok)
            .or_else(|| self.audio.iter().find(|a| a.default))
            .or_else(|| self.audio.iter().max_by_key(|a| a.bandwidth))
            .map(|a| a.id.clone())
    }

    /// The quality and audio track to download for `quality`, preferring
    /// `language` for the audio (e.g. "en").
    pub fn choose(&self, quality: Quality, language: Option<&str>) -> MediaChoice {
        let video = match quality {
            Quality::Best => self.variants.first(),
            Quality::Worst => self.variants.last(),
            Quality::AtMost(h) => self
                .variants
                .iter()
                .find(|v| v.height.is_none_or(|vh| vh <= h))
                .or(self.variants.last()),
        };
        MediaChoice {
            video: video.map(|v| v.id.clone()),
            audio: self.sound_for(video, language),
        }
    }

    /// The audio tracks that can go with `video` (any, for sound only):
    /// none when it has its own sound, else those of its HLS group.
    pub fn sounds_for(&self, video: Option<&Variant>) -> Vec<&AudioTrack> {
        if video.is_some_and(|v| v.has_audio) {
            return Vec::new();
        }
        let group = video.and_then(|v| v.audio_group.as_ref());
        self.audio
            .iter()
            .filter(|a| group.is_none() || a.group.as_ref() == group)
            .collect()
    }

    /// The audio track to take with `video`: in `language` if there's one,
    /// else the default, else the best.
    pub fn sound_for(&self, video: Option<&Variant>, language: Option<&str>) -> Option<String> {
        let candidates = self.sounds_for(video);
        let lang_ok = |a: &&&AudioTrack| {
            language.is_some_and(|l| a.language.as_deref().is_some_and(|al| same_language(al, l)))
        };
        candidates
            .iter()
            .find(lang_ok)
            .or_else(|| candidates.iter().find(|a| a.default))
            .or_else(|| candidates.iter().max_by_key(|a| a.bandwidth))
            .map(|a| a.id.clone())
    }

    /// Bytes to expect for this choice, from the bandwidths and the length.
    pub fn estimate(&self, choice: &MediaChoice) -> Option<u64> {
        let v = choice
            .video
            .as_ref()
            .and_then(|id| self.variants.iter().find(|v| &v.id == id));
        let a = choice
            .audio
            .as_ref()
            .and_then(|id| self.audio.iter().find(|a| &a.id == id));
        if v.is_some_and(|v| v.size.is_some()) || a.is_some_and(|a| a.size.is_some()) {
            let both = v.and_then(|v| v.size).unwrap_or(0) + a.and_then(|a| a.size).unwrap_or(0);
            return (both > 0).then_some(both);
        }
        let secs = self.duration?;
        let v = choice
            .video
            .as_ref()
            .and_then(|id| self.variants.iter().find(|v| &v.id == id))
            .map_or(0, |v| v.bandwidth);
        let a = choice
            .audio
            .as_ref()
            .and_then(|id| self.audio.iter().find(|a| &a.id == id))
            .map_or(0, |a| a.bandwidth);
        let bits = (v + a) as f64 * secs;
        (bits > 0.0).then(|| (bits / 8.0) as u64)
    }
}

/// A file name from the stream's address: "show" from
/// ".../show/master.m3u8", "lecture-3" from ".../lecture-3.mpd".
pub fn stream_name(url: &str) -> String {
    const GENERIC: [&str; 10] = [
        "master",
        "index",
        "playlist",
        "manifest",
        "chunklist",
        "prog_index",
        "video",
        "stream",
        "main",
        "mpd",
    ];
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let path = path.split_once("://").map_or(path, |(_, p)| p);
    let segments: Vec<&str> = path.split('/').skip(1).filter(|s| !s.is_empty()).collect();
    for seg in segments.iter().rev() {
        let stem = seg.rsplit_once('.').map_or(*seg, |(s, _)| s);
        let decoded = percent_decode(stem);
        let clean: String = decoded
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || " -_.()".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let clean = clean.trim_matches(['.', ' ', '_']).to_owned();
        if !clean.is_empty()
            && !GENERIC.contains(&clean.to_ascii_lowercase().as_str())
            && clean.len() <= 120
        {
            return clean;
        }
    }
    "video".into()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 3 <= bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Does this look like a stream (by its address)?
pub fn is_stream_url(url: &str) -> bool {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    path.ends_with(".m3u8") || path.ends_with(".mpd")
}

/// Is this reply (by its content type) a playlist or manifest?
pub fn is_stream_type(content_type: &str) -> Option<StreamKind> {
    let ct = content_type.split(';').next()?.trim().to_ascii_lowercase();
    match ct.as_str() {
        "application/vnd.apple.mpegurl"
        | "application/x-mpegurl"
        | "audio/mpegurl"
        | "audio/x-mpegurl" => Some(StreamKind::Hls),
        "application/dash+xml" => Some(StreamKind::Dash),
        _ => None,
    }
}

/// Read a stream's playlist or manifest and list what it offers.
pub async fn media_info(client: &Client, url: &str) -> Result<MediaInfo> {
    let (text, final_url, kind) = fetch_text(client, url).await?;
    let mut info = match kind {
        StreamKind::Hls => hls_info(client, &text, &final_url).await?,
        StreamKind::Dash => dash_info(&text, &final_url)?,
        StreamKind::Site => unreachable!("only playlists and manifests are read here"),
    };
    info.url = url.to_owned();
    sort_variants(&mut info.variants);
    Ok(info)
}

fn sort_variants(v: &mut [Variant]) {
    v.sort_by(|a, b| {
        (b.height.unwrap_or(0), b.bandwidth).cmp(&(a.height.unwrap_or(0), a.bandwidth))
    });
}

async fn fetch_text(client: &Client, url: &str) -> Result<(String, Url, StreamKind)> {
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        return Err(Error::Status(resp.status().as_u16()));
    }
    let mut final_url = resp.url().clone();
    crate::auth::carry_login(url, &mut final_url);
    let by_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(is_stream_type);
    let bytes = resp.bytes().await?;
    if bytes.len() > 64 << 20 {
        return Err(Error::Media("the playlist is too big".into()));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let head = text.trim_start_matches('\u{feff}').trim_start();
    let kind = if head.starts_with("#EXTM3U") {
        StreamKind::Hls
    } else if head.starts_with('<') && text.contains("<MPD") {
        StreamKind::Dash
    } else if let Some(k) = by_type {
        k
    } else {
        return Err(Error::Media(
            "this link isn't a video stream (no HLS playlist or DASH manifest)".into(),
        ));
    };
    Ok((text, final_url, kind))
}

async fn hls_info(client: &Client, text: &str, url: &Url) -> Result<MediaInfo> {
    if hls::is_master(text) {
        let m = hls::parse_master(text, url).map_err(Error::Media)?;
        // The length and protection come from one media playlist.
        let first_url = &m.variants[0].1;
        let (media_text, media_url, _) = fetch_text(client, first_url).await?;
        let media = hls::parse_media(&media_text, &media_url).map_err(Error::Media)?;
        Ok(MediaInfo {
            url: String::new(),
            kind: StreamKind::Hls,
            live: media.live,
            duration: (!media.live).then(|| media.segments.iter().map(|s| s.duration).sum()),
            variants: m.variants.into_iter().map(|(v, _)| v).collect(),
            audio: m
                .audio
                .into_iter()
                .filter(|(_, uri)| uri.is_some())
                .map(|(a, _)| a)
                .collect(),
            protected: media.protected,
            title: None,
            image: None,
            site: None,
        })
    } else {
        let media = hls::parse_media(text, url).map_err(Error::Media)?;
        Ok(MediaInfo {
            url: String::new(),
            kind: StreamKind::Hls,
            live: media.live,
            duration: (!media.live).then(|| media.segments.iter().map(|s| s.duration).sum()),
            variants: vec![Variant {
                id: "v0".into(),
                width: None,
                height: None,
                bandwidth: 0,
                codecs: None,
                frame_rate: None,
                audio_group: None,
                has_audio: false,
                size: None,
            }],
            audio: Vec::new(),
            protected: media.protected,
            title: None,
            image: None,
            site: None,
        })
    }
}

fn dash_info(text: &str, url: &Url) -> Result<MediaInfo> {
    let mpd = dash::parse(text, url).map_err(Error::Media)?;
    let first = &mpd.periods[0];
    let mut variants = Vec::new();
    let mut audio = Vec::new();
    let mut protected = false;
    for set in &first.sets {
        if set.protected && set.kind != dash::SetKind::Other {
            protected = true;
        }
        for r in &set.reps {
            match set.kind {
                dash::SetKind::Video => variants.push(Variant {
                    id: r.id.clone(),
                    width: r.width,
                    height: r.height,
                    bandwidth: r.bandwidth,
                    codecs: r.codecs.clone(),
                    frame_rate: r.frame_rate,
                    audio_group: None,
                    has_audio: false,
                    size: None,
                }),
                dash::SetKind::Audio => audio.push(AudioTrack {
                    id: r.id.clone(),
                    group: None,
                    language: set.lang.clone(),
                    name: set.label.clone(),
                    bandwidth: r.bandwidth,
                    codecs: r.codecs.clone(),
                    default: false,
                    size: None,
                }),
                dash::SetKind::Other => {}
            }
        }
    }
    // Only unprotected tracks are offered when some are clear.
    if protected {
        let clear = |kind| {
            first
                .sets
                .iter()
                .any(|s| s.kind == kind && !s.protected && !s.reps.is_empty())
        };
        protected = !clear(dash::SetKind::Video) && !clear(dash::SetKind::Audio);
    }
    if variants.is_empty() && audio.is_empty() {
        return Err(Error::Media("the manifest has no video or audio".into()));
    }
    let protected_ids: Vec<String> = first
        .sets
        .iter()
        .filter(|s| s.protected)
        .flat_map(|s| s.reps.iter().map(|r| r.id.clone()))
        .collect();
    if !protected {
        variants.retain(|v| !protected_ids.contains(&v.id));
        audio.retain(|a| !protected_ids.contains(&a.id));
    }
    Ok(MediaInfo {
        url: String::new(),
        kind: StreamKind::Dash,
        live: mpd.live,
        duration: mpd.duration,
        variants,
        audio,
        protected,
        title: None,
        image: None,
        site: None,
    })
}

/// One segment to fetch.
#[derive(Debug, Clone)]
pub(crate) struct Seg {
    pub url: String,
    /// Start and length.
    pub range: Option<(u64, u64)>,
    pub key: Option<Key>,
    pub seq: u64,
    /// Seconds.
    pub duration: f64,
}

/// HLS AES-128: where the key is, and the IV if not the sequence number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Key {
    pub uri: String,
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// Video, possibly with its sound in it.
    Video,
    Audio,
}

/// How one track is fetched.
#[derive(Debug, Clone)]
pub(crate) enum Source {
    Segments {
        init: Option<Seg>,
        segs: Vec<Seg>,
        /// A live HLS playlist to keep reading for new segments.
        live: Option<String>,
    },
    /// One whole file (DASH `SegmentBase`).
    Whole(String),
}

#[derive(Debug, Clone)]
pub(crate) struct TrackPlan {
    pub role: Role,
    pub source: Source,
    /// From the manifest: "video/webm" etc.
    pub mime: Option<String>,
}

/// The tracks to fetch for `choice`.
pub(crate) async fn resolve(
    client: &Client,
    info: &MediaInfo,
    choice: &MediaChoice,
) -> Result<Vec<TrackPlan>> {
    if info.protected {
        return Err(drm());
    }
    let (text, url, kind) = fetch_text(client, &info.url).await?;
    match kind {
        StreamKind::Hls => resolve_hls(client, &text, &url, choice).await,
        StreamKind::Dash => resolve_dash(&text, &url, choice),
        StreamKind::Site => Err(Error::Media("a site's video is fetched by yt-dlp".into())),
    }
}

fn drm() -> Error {
    Error::Media("this video is protected with DRM and can't be downloaded".into())
}

async fn hls_track(client: &Client, url: &str, role: Role) -> Result<TrackPlan> {
    let (text, final_url, _) = fetch_text(client, url).await?;
    let media = hls::parse_media(&text, &final_url).map_err(Error::Media)?;
    if media.protected {
        return Err(drm());
    }
    Ok(TrackPlan {
        role,
        source: Source::Segments {
            init: media.init,
            segs: media.segments,
            live: media.live.then(|| url.to_owned()),
        },
        mime: None,
    })
}

async fn resolve_hls(
    client: &Client,
    text: &str,
    url: &Url,
    choice: &MediaChoice,
) -> Result<Vec<TrackPlan>> {
    if !hls::is_master(text) {
        return Ok(vec![hls_track(client, url.as_str(), Role::Video).await?]);
    }
    let m = hls::parse_master(text, url).map_err(Error::Media)?;
    let mut tracks = Vec::new();
    let video = match &choice.video {
        Some(id) => m.variants.iter().find(|(v, _)| &v.id == id),
        None => None,
    };
    if let Some((_, vurl)) = video {
        tracks.push(hls_track(client, vurl, Role::Video).await?);
    }
    if let Some(id) = &choice.audio {
        if let Some((_, Some(aurl))) = m.audio.iter().find(|(a, _)| &a.id == id) {
            tracks.push(hls_track(client, aurl, Role::Audio).await?);
        }
    }
    if tracks.is_empty() {
        return Err(Error::Media(
            "the chosen quality isn't in the playlist any more".into(),
        ));
    }
    Ok(tracks)
}

fn resolve_dash(text: &str, url: &Url, choice: &MediaChoice) -> Result<Vec<TrackPlan>> {
    let mpd = dash::parse(text, url).map_err(Error::Media)?;
    if mpd.live {
        return Err(Error::Media(
            "live DASH streams aren't supported yet".into(),
        ));
    }
    let mut tracks = Vec::new();
    for (role, kind, id) in [
        (Role::Video, dash::SetKind::Video, &choice.video),
        (Role::Audio, dash::SetKind::Audio, &choice.audio),
    ] {
        let Some(id) = id else { continue };
        // Its bandwidth, to find the same quality in later periods.
        let first = mpd.periods[0]
            .sets
            .iter()
            .filter(|s| s.kind == kind)
            .flat_map(|s| &s.reps)
            .find(|r| &r.id == id)
            .ok_or_else(|| {
                Error::Media("the chosen quality isn't in the manifest any more".into())
            })?;
        let (bandwidth, mime) = (first.bandwidth, first.mime.clone());
        let mut init = None;
        let mut segs = Vec::new();
        let mut whole = None;
        for (pi, period) in mpd.periods.iter().enumerate() {
            let reps: Vec<&dash::Rep> = period
                .sets
                .iter()
                .filter(|s| s.kind == kind && !s.protected)
                .flat_map(|s| &s.reps)
                .collect();
            // Ids are only unique within a period: in later ones, match by
            // id, else by the nearest bandwidth.
            let rep = reps
                .iter()
                .find(|r| &r.id == id)
                .or_else(|| reps.iter().min_by_key(|r| r.bandwidth.abs_diff(bandwidth)));
            let Some(rep) = rep else { continue };
            match &rep.segs {
                dash::Segs::List { init: i, segs: s } => {
                    if pi == 0 {
                        init = i.clone();
                    }
                    segs.extend(s.iter().cloned());
                }
                dash::Segs::Whole(u) if mpd.periods.len() == 1 => whole = Some(u.clone()),
                dash::Segs::Whole(_) => {
                    return Err(Error::Media(
                        "this manifest's layout (one file per period) isn't supported".into(),
                    ))
                }
            }
        }
        let source = match whole {
            Some(u) => Source::Whole(u),
            None => Source::Segments {
                init,
                segs,
                live: None,
            },
        };
        tracks.push(TrackPlan { role, source, mime });
    }
    if tracks.is_empty() {
        return Err(Error::Media("nothing chosen to download".into()));
    }
    Ok(tracks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> MediaInfo {
        let v = |id: &str, h, bw| Variant {
            id: id.into(),
            width: None,
            height: Some(h),
            bandwidth: bw,
            codecs: None,
            frame_rate: None,
            audio_group: Some("aud".into()),
            has_audio: false,
            size: None,
        };
        let a = |id: &str, lang: &str, default| AudioTrack {
            id: id.into(),
            group: Some("aud".into()),
            language: Some(lang.into()),
            name: None,
            bandwidth: 128_000,
            codecs: None,
            default,
            size: None,
        };
        let mut variants = vec![
            v("v0", 360, 800_000),
            v("v1", 1080, 5_000_000),
            v("v2", 720, 3_000_000),
        ];
        sort_variants(&mut variants);
        MediaInfo {
            url: String::new(),
            kind: StreamKind::Hls,
            live: false,
            duration: Some(100.0),
            variants,
            audio: vec![a("a0", "en", true), a("a1", "de-DE", false)],
            protected: false,
            title: None,
            image: None,
            site: None,
        }
    }

    #[test]
    fn choosing_qualities() {
        let i = info();
        assert_eq!(i.variants[0].id, "v1");
        let c = i.choose(Quality::Best, None);
        assert_eq!(
            (c.video.as_deref(), c.audio.as_deref()),
            (Some("v1"), Some("a0"))
        );
        assert_eq!(i.choose(Quality::Worst, None).video.as_deref(), Some("v0"));
        assert_eq!(
            i.choose(Quality::AtMost(720), None).video.as_deref(),
            Some("v2")
        );
        assert_eq!(
            i.choose(Quality::AtMost(100), None).video.as_deref(),
            Some("v0")
        );
        assert_eq!(
            i.choose(Quality::Best, Some("de")).audio.as_deref(),
            Some("a1")
        );
        assert_eq!(i.choose_sound(Some("de")).as_deref(), Some("a1"));
        assert_eq!(i.choose_sound(Some("DE-de")).as_deref(), Some("a1"));
        assert_eq!(i.choose_sound(Some("pl")).as_deref(), Some("a0"));
        assert_eq!(i.choose_sound(Some("en-GB")).as_deref(), Some("a0"));
        assert!(same_language("en", "EN-us") && !same_language("en", "eo"));
        assert_eq!(i.choose_sound(None).as_deref(), Some("a0"));
        // (5 Mb/s + 128 kb/s) × 100 s.
        assert_eq!(i.estimate(&i.choose(Quality::Best, None)), Some(64_100_000));
        assert_eq!("720p".parse::<Quality>(), Ok(Quality::AtMost(720)));
        assert!("huge".parse::<Quality>().is_err());
        assert_eq!(i.variants[0].label(), "1080p · 5.0 Mb/s");
        assert_eq!(i.audio[0].label(), "English · 128 kb/s");
        assert_eq!(bytes(3_449_447), "3.3 MB");
        assert_eq!(bytes(132_000_000), "126 MB");
        assert_eq!(language_name("pt-br").as_deref(), Some("Portuguese (BR)"));
        assert_eq!(language_name("xx"), None);
    }

    #[test]
    fn stream_addresses() {
        assert!(is_stream_url("https://x/a/master.m3u8?t=1"));
        assert!(is_stream_url("https://x/a/manifest.MPD"));
        assert!(!is_stream_url("https://x/a/video.mp4"));
        assert_eq!(
            is_stream_type("application/vnd.apple.mpegurl; charset=utf-8"),
            Some(StreamKind::Hls)
        );
        assert_eq!(
            is_stream_type("application/dash+xml"),
            Some(StreamKind::Dash)
        );
        assert_eq!(is_stream_type("video/mp4"), None);
    }

    #[test]
    fn names_from_addresses() {
        assert_eq!(
            stream_name("https://cdn.x/shows/my-show/master.m3u8?t=1"),
            "my-show"
        );
        assert_eq!(stream_name("https://cdn.x/lecture-3.mpd"), "lecture-3");
        assert_eq!(stream_name("https://cdn.x/a%20b/index.m3u8"), "a b");
        assert_eq!(stream_name("https://cdn.x/master.m3u8"), "video");
    }
}
