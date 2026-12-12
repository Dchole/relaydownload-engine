use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Where downloads go unless chosen otherwise.
    pub download_dir: PathBuf,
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
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            download_dir: PathBuf::from("."),
            max_active: 3,
            connections: None,
            max_per_server: 16,
            max_connections: 32,
            discover_mirrors: true,
            timeout_secs: 30,
            seed_ratio: Some(1.0),
            torrent_port: None,
            dht: true,
            upnp: true,
            torrent_down_limit: None,
            torrent_up_limit: None,
            torrent_interface: None,
        }
    }
}
