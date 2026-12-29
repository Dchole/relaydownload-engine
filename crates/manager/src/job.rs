//! What the manager keeps about each download.

use crate::sort::Category;
use relay_engine::{BrowserContext, MediaChoice, SourceStatus};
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
    /// The quality and audio track by id, as [`relay_engine::MediaInfo`]
    /// lists them. If the stream no longer has them (or none are given),
    /// `quality` and `language` choose. Only a sound track: just the sound.
    pub choice: MediaChoice,
    /// "best", "worst" or a height such as "720p"; `None` for the setting.
    pub quality: Option<String>,
    /// Sound language to prefer, such as "en"; `None` for the setting.
    pub language: Option<String>,
    /// Only the sound (in `language`), when no track is chosen by id: as a
    /// browser's menu asks before the video's formats are read.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sound_only: bool,
    /// A video on a site's page, fetched through yt-dlp
    /// ([`relay_engine::StreamKind::Site`]), not a playlist or manifest.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub site: bool,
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
    /// The folder is chosen by the file's type once that's known (until
    /// then `dir` is a guess from the link).
    #[serde(default, skip_serializing_if = "is_false")]
    pub sort: bool,
    /// The file's type, once its name is known (for web downloads, with
    /// what the server says it is).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<Category>,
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
    /// To find `path` again after the user moved or renamed it, once
    /// complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mark: Option<crate::track::Mark>,
    /// A torrent's files that are being downloaded.
    #[serde(default)]
    pub files: Vec<PathBuf>,
    /// A torrent's chosen files (indexes), `None` for all.
    #[serde(default)]
    pub torrent_files: Option<Vec<usize>>,
    /// What a torrent says about itself, and how far each file got, once
    /// the torrent has been read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentMeta>,
    /// A video stream's chosen quality and sound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaPick>,
    /// The formats of a site's video that were begun (yt-dlp's ids), to
    /// know their pieces on the disk by.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) begun: Vec<String>,
    /// A picture standing for it, from [`AddRequest::image`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    pub status: Status,
    /// The named queue it waits in ([`crate::Queue::id`]); `None` for the
    /// main queue (as is one whose queue was removed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<u32>,
    /// Why it failed. Kept when it's tried again, until it completes.
    #[serde(default)]
    pub error: Option<String>,
    /// It failed because its link no longer leads to the file (expired,
    /// most likely): a new link to the same file lets it go on
    /// ([`crate::Manager::use_new_link`]).
    #[serde(default, skip_serializing_if = "is_false")]
    pub link_expired: bool,
    /// Queued to be tried again by itself at this time (Unix seconds),
    /// after a network failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<u64>,
    /// Times it was tried again by itself since it last ran well.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retries: u32,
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
        if self.live.moving.is_some() {
            return self.live.moving;
        }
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
    /// Peers found so far, connected or not.
    pub known_peers: u32,
    /// Web servers a torrent is downloading from now.
    pub web_seeds: u32,
    /// A torrent's connected peers, fastest first.
    pub peer_list: Vec<Peer>,
    /// Remarks from planning: where mirrors and checksums came from, sources
    /// that were rejected.
    pub notes: Vec<String>,
    /// Its finished files are being copied to another drive: how far, 0.0
    /// to 1.0.
    pub moving: Option<f64>,
    /// Nothing has arrived for a while and it keeps trying: the network
    /// error it is waiting out.
    pub waiting: Option<String>,
}

/// A torrent's details, kept with the download.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentMeta {
    /// Hex.
    pub info_hash: String,
    /// Every file in the torrent, chosen or not.
    pub files: Vec<TorrentEntry>,
    /// Where the files go: the download folder, or a sub-folder of it.
    pub folder: PathBuf,
    /// Bytes per piece, and how many pieces.
    pub piece_size: u32,
    pub pieces: u32,
    /// Peers come only from its trackers (no DHT).
    pub private: bool,
    pub trackers: Vec<String>,
    pub comment: Option<String>,
    /// The program that made the torrent.
    pub created_by: Option<String>,
    /// When it was made, Unix seconds.
    pub created: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentEntry {
    /// The file's number in the torrent (what `torrent_files` lists).
    pub index: usize,
    /// Path inside the torrent's folder.
    pub path: PathBuf,
    pub size: u64,
    /// Bytes on disk and checked, as last seen.
    pub done: u64,
}

impl TorrentMeta {
    pub fn is_chosen(choice: &Option<Vec<usize>>, index: usize) -> bool {
        choice.as_ref().is_none_or(|c| c.contains(&index))
    }
}

/// A peer a torrent is connected to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// IP address and port.
    pub addr: String,
    /// The program it runs, if it said.
    pub client: Option<String>,
    /// "TCP", "uTP" or "Proxy".
    pub connection: Option<&'static str>,
    /// Bytes received from it and sent to it.
    pub downloaded: u64,
    pub uploaded: u64,
    /// Bytes per second.
    pub download_speed: u64,
    pub upload_speed: u64,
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
    /// The named queue to put it in ([`crate::Queue::id`]); `None` for
    /// the main queue.
    pub queue: Option<u32>,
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
    /// A picture standing for the download, such as the cover of the page
    /// it came from, a video's poster (a web address) or a still from it (`data:`).
    pub image: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}
