//! What the manager keeps about each download.

use dm_engine::{BrowserContext, MediaChoice, SourceStatus};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

pub type JobId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Http,
    Torrent,
    /// A video stream (HLS or DASH), saved as one file.
    Media,
}

/// Which quality and sound of a video stream to download.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaPick {
    /// The quality and audio track by id, as [`dm_engine::MediaInfo`]
    /// lists them. If the stream no longer has them (or none are given),
    /// `quality` and `language` choose. Only a sound track: just the sound.
    pub choice: MediaChoice,
    /// "best", "worst" or a height such as "720p"; `None` for the setting.
    pub quality: Option<String>,
    /// Sound language to prefer, such as "en"; `None` for the setting.
    pub language: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    /// Waiting for a free slot.
    Queued,
    /// Checking sources, or getting a torrent's metadata.
    Starting,
    Downloading,
    /// Complete, still uploading to other peers.
    Seeding,
    Paused,
    Completed,
    Failed,
}

impl Status {
    /// Counts against the limit on downloads at once.
    pub fn is_active(self) -> bool {
        matches!(self, Status::Starting | Status::Downloading)
    }

    pub fn is_running(self) -> bool {
        matches!(
            self,
            Status::Starting | Status::Downloading | Status::Seeding
        )
    }
}

/// One download, as saved between runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: JobId,
    pub kind: Kind,
    /// URLs (mirrors of one file, or a Metalink), or one torrent source.
    pub sources: Vec<String>,
    /// Expected hash of the file, `ALGO=HEX`.
    #[serde(default)]
    pub checksum: Option<String>,
    /// Cookies, referrer and user agent from the browser that handed the
    /// download over. The cookies are dropped once it's complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserContext>,
    /// Folder it goes into.
    pub dir: PathBuf,
    /// Display name, once known.
    #[serde(default)]
    pub name: Option<String>,
    /// The file name asked for when it was added, instead of the server's
    /// (web downloads; a stream's name is in `name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// The file (or a torrent's folder) once known. A resumed download keeps
    /// writing to the same place.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// A torrent's files that are being downloaded.
    #[serde(default)]
    pub files: Vec<PathBuf>,
    /// A torrent's chosen files (indexes), `None` for all.
    #[serde(default)]
    pub torrent_files: Option<Vec<usize>>,
    /// A video stream's chosen quality and sound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaPick>,
    pub status: Status,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub total: Option<u64>,
    #[serde(default)]
    pub downloaded: u64,
    #[serde(default)]
    pub uploaded: u64,
    /// Unix seconds.
    pub added: u64,
    #[serde(default)]
    pub finished: Option<u64>,
    /// Live figures while it runs; not saved.
    #[serde(skip)]
    pub live: Live,
    /// Being removed; hidden from lists.
    #[serde(skip)]
    pub(crate) removing: bool,
    /// Started by hand: runs outside the schedule and beyond the limit on
    /// downloads at once.
    #[serde(skip)]
    pub forced: bool,
}

impl Job {
    /// 0.0 to 1.0, if the size is known.
    pub fn fraction(&self) -> Option<f64> {
        match self.total {
            Some(t) if t > 0 => Some((self.downloaded as f64 / t as f64).min(1.0)),
            Some(_) if self.status == Status::Completed => Some(1.0),
            _ => None,
        }
    }

    /// Seconds left at the current speed.
    pub fn eta(&self) -> Option<Duration> {
        let left = self.total?.saturating_sub(self.downloaded);
        (self.live.speed > 1.0 && self.status == Status::Downloading)
            .then(|| Duration::from_secs_f64(left as f64 / self.live.speed))
    }
}

/// Figures that only exist while a download runs.
#[derive(Debug, Clone, Default)]
pub struct Live {
    /// Bytes per second, averaged over the last few seconds.
    pub speed: f64,
    pub upload_speed: f64,
    /// What it is doing, when that isn't obvious from the status
    /// ("Checking 3 sources", "Getting metadata from peers"…).
    pub detail: String,
    pub connections: usize,
    pub sources: Vec<SourceStatus>,
    pub pieces_verified: usize,
    pub pieces_total: usize,
    pub pieces_repaired: usize,
    pub peers: u32,
    pub seeders: u32,
    /// Remarks from planning: where mirrors and checksums came from, sources
    /// that were rejected.
    pub notes: Vec<String>,
}

/// What to download.
#[derive(Debug, Clone, Default)]
pub struct AddRequest {
    /// URLs of one file (several are mirrors), a Metalink, or one torrent
    /// (magnet link, `.torrent` file or URL, info hash).
    pub sources: Vec<String>,
    /// Folder (default: the download folder from the settings).
    pub dir: Option<PathBuf>,
    /// `ALGO=HEX`.
    pub checksum: Option<String>,
    /// A torrent's files to download (indexes), `None` for all.
    pub torrent_files: Option<Vec<usize>>,
    /// Add it paused instead of queued.
    pub paused: bool,
    /// Cookies, referrer and user agent to send (web downloads and video
    /// streams).
    pub browser: Option<BrowserContext>,
    /// The file's name, instead of the one the server gives (for a video
    /// stream, without the extension: it depends on what is inside).
    pub name: Option<String>,
    /// Download a video stream (HLS or DASH) with this quality and sound.
    /// Links ending in `.m3u8` or `.mpd` are streams anyway; this is for
    /// streams detected otherwise, and for choosing the quality.
    pub media: Option<MediaPick>,
}
