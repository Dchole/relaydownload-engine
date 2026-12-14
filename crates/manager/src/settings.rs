use crate::schedule::Schedule;
use crate::sort::Category;
use relay_engine::Login;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Where downloads go unless chosen otherwise.
    pub download_dir: PathBuf,
    /// Put each download in the folder for its type (see [`Settings::folder_for`])
    /// when no folder was chosen for it.
    pub sort_by_type: bool,
    /// Folders for types, in place of the usual ones (a folder named after
    /// the type in `download_dir`). A relative one is in `download_dir`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub type_folders: BTreeMap<Category, PathBuf>,
    /// Downloads running at once; others wait in the queue.
    pub max_active: usize,
    /// Connections per server; `None` tunes them automatically.
    pub connections: Option<usize>,
    /// Most connections to one server when tuning.
    pub max_per_server: usize,
    /// Most connections per download, over all its servers.
    pub max_connections: usize,
    /// Use mirrors and Metalinks that servers advertise.
    pub discover_mirrors: bool,
    /// Seconds without data before a connection is retried.
    pub timeout_secs: u64,
    /// Times to try again by itself a download that failed because of the
    /// network (after 1, 5, then 15 minutes), before leaving it Failed.
    pub auto_retries: u32,
    /// Keep sharing a finished torrent until this many times its size is
    /// uploaded. `None`: stop when complete. On by default, at 1.0 (give
    /// back as much as was taken), as torrent clients do.
    pub seed_ratio: Option<f64>,
    /// Port for incoming torrent connections, `None` for any.
    pub torrent_port: Option<u16>,
    pub dht: bool,
    pub upnp: bool,
    /// Bytes per second per torrent, `None` for no limit.
    pub torrent_down_limit: Option<u32>,
    pub torrent_up_limit: Option<u32>,
    /// Only use this network interface for torrents (e.g. a VPN's).
    pub torrent_interface: Option<String>,
    /// Bytes per second over all web and video downloads together, `None`
    /// for no limit. Changes apply at once, to running downloads too.
    /// Torrents without a limit of their own get it as theirs.
    pub speed_limit: Option<u64>,
    /// Proxy for every connection: `http://host:port`, `https://…` or
    /// `socks5://…` (with an optional `user:password@`); "direct" for none.
    /// `None`: the system's proxy settings. Torrents can only use SOCKS5, and connect directly otherwise.
    pub proxy: Option<String>,
    /// User names and passwords for sites that ask for them.
    pub logins: Vec<Login>,
    /// Hours and days when downloads may run.
    pub schedule: Schedule,
    /// Quality of video streams when not chosen: "best", "worst" or a
    /// height such as "720p".
    pub video_quality: String,
    /// Language of the sound to prefer in videos that have several, such
    /// as "en"; `None` for the stream's default.
    pub audio_language: Option<String>,
    /// ffmpeg, for joining what can't be joined natively; `None` looks
    /// beside the program, then on the `PATH`.
    pub ffmpeg: Option<PathBuf>,
    /// yt-dlp, for videos on sites' pages; `None` uses the copy Relay
    /// fetched, then looks beside the program and on the `PATH`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ytdlp: Option<PathBuf>,
}

impl Settings {
    /// Where a download of this type goes when sorting by type: its folder
    /// in the download folder (or the one chosen for it); `Other` stays in
    /// the download folder itself.
    pub fn folder_for(&self, category: Category) -> PathBuf {
        if category == Category::Other {
            return self.download_dir.clone();
        }
        match self.type_folders.get(&category) {
            Some(dir) => self.download_dir.join(dir), // as it is if absolute
            None => self.download_dir.join(category.name()),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            download_dir: PathBuf::from("."),
            sort_by_type: true,
            type_folders: BTreeMap::new(),
            max_active: 3,
            connections: None,
            max_per_server: 16,
            max_connections: 32,
            discover_mirrors: true,
            timeout_secs: 30,
            auto_retries: 3,
            seed_ratio: Some(1.0),
            torrent_port: None,
            dht: true,
            upnp: true,
            torrent_down_limit: None,
            torrent_up_limit: None,
            torrent_interface: None,
            speed_limit: None,
            proxy: None,
            logins: Vec::new(),
            schedule: Schedule::default(),
            video_quality: "best".into(),
            audio_language: None,
            ffmpeg: None,
            ytdlp: None,
        }
    }
}
