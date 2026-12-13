//! BitTorrent: magnet links and `.torrent` files, through librqbit.
//!
//! Every download gets its own session: it finds peers (trackers, DHT, local
//! discovery, peers given by hand), fetches the metadata if it starts from a
//! magnet link, checks that every file name is safe on every OS, then
//! downloads. Pieces are checked against their hashes as they arrive.
//! Running the same download again resumes: pieces already on disk are
//! checked and kept.

use crate::error::{Error, Result};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ListOnlyResponse, ListenerOptions, Session,
    SessionOptions, TorrentStats, TorrentStatsState,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct TorrentOptions {
    /// Folder to download into. A torrent with several files gets a
    /// sub-folder named after it.
    pub out_dir: PathBuf,
    /// Download only these files (indexes from [`torrent_info`]).
    pub only_files: Option<Vec<usize>>,
    /// After downloading, keep uploading until this many times the size has
    /// been uploaded (or until cancelled). `None`: stop when complete.
    pub seed_ratio: Option<f64>,
    /// Port for incoming peer connections (`None`: any free port).
    pub listen_port: Option<u16>,
    /// Address to listen on (`None`: all interfaces).
    pub listen_ip: Option<IpAddr>,
    /// Ask the router to forward the port (UPnP).
    pub upnp: bool,
    /// Find peers through the DHT.
    pub dht: bool,
    /// Ask the torrent's trackers for peers.
    pub trackers: bool,
    /// Find peers on the local network.
    pub local_discovery: bool,
    /// Peers to connect to directly.
    pub peers: Vec<SocketAddr>,
    /// Only use this network interface, e.g. a VPN's (Linux, macOS).
    pub interface: Option<String>,
    /// Most peers to connect to at once.
    pub max_peers: Option<usize>,
    /// Bytes per second, `None` for no limit.
    pub download_limit: Option<u32>,
    pub upload_limit: Option<u32>,
    /// Connect to peers through this SOCKS5 proxy (`socks5://host:port`).
    /// HTTP proxies can't carry peer connections and are ignored here.
    pub proxy: Option<String>,
}

impl Default for TorrentOptions {
    fn default() -> Self {
        TorrentOptions {
            out_dir: PathBuf::from("."),
            only_files: None,
            seed_ratio: None,
            listen_port: None,
            listen_ip: None,
            upnp: true,
            dht: true,
            trackers: true,
            local_discovery: true,
            peers: Vec::new(),
            interface: None,
            max_peers: None,
            download_limit: None,
            upload_limit: None,
            proxy: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TorrentState {
    /// Getting the torrent's metadata (from peers, for a magnet link).
    #[default]
    Metadata,
    /// Checking pieces already on disk.
    Checking,
    Downloading,
    Seeding,
    Paused,
}

/// A snapshot published a few times a second.
#[derive(Debug, Clone, Default)]
pub struct TorrentProgress {
    pub name: Option<String>,
    pub state: TorrentState,
    /// Bytes of the selected files.
    pub total: u64,
    /// Bytes on disk and checked.
    pub downloaded: u64,
    pub uploaded: u64,
    /// Bytes per second.
    pub download_speed: u64,
    pub upload_speed: u64,
    /// Connected peers, how many of them have the whole torrent, and peers
    /// known in total.
    pub peers: u32,
    pub seeders: u32,
    pub known_peers: u32,
    /// The torrent's files and where they go, once known.
    pub info: Option<Arc<TorrentInfo>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFile {
    pub index: usize,
    /// Path inside the torrent.
    pub path: PathBuf,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct TorrentInfo {
    pub name: Option<String>,
    /// Hex.
    pub info_hash: String,
    pub files: Vec<TorrentFile>,
    /// Where the files go: the output folder, or a sub-folder of it.
    pub folder: PathBuf,
}

impl TorrentInfo {
    pub fn size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

#[derive(Debug)]
pub struct TorrentSummary {
    pub info: TorrentInfo,
    /// The files written (the selected ones).
    pub files: Vec<PathBuf>,
    /// Bytes received in this session.
    pub transferred: u64,
    pub uploaded: u64,
    /// Bytes of the selected files.
    pub size: u64,
    /// Time to download (seeding not included).
    pub elapsed: Duration,
    /// It kept uploading after completing, until the seed ratio was reached
    /// or it was cancelled.
    pub seeded: bool,
}

#[derive(Debug)]
pub enum TorrentOutcome {
    Completed(TorrentSummary),
    /// Cancelled before completing; running it again resumes.
    Paused,
}

/// `[::]` (IPv6 and IPv4) where the machine has IPv6, else `0.0.0.0`.
fn any_address() -> IpAddr {
    let v6 = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
    if std::net::TcpListener::bind((v6, 0)).is_ok() {
        v6
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    }
}

fn torrent_error(e: impl std::fmt::Display) -> Error {
    Error::Torrent(format!("{e:#}"))
}

async fn new_session(opts: &TorrentOptions, cancel: &CancellationToken) -> Result<Arc<Session>> {
    std::fs::create_dir_all(&opts.out_dir)?;
    let ip = opts.listen_ip.unwrap_or_else(any_address);
    let session_opts = SessionOptions {
        dht: opts.dht.then(Default::default),
        disable_trackers: !opts.trackers,
        disable_local_service_discovery: !opts.local_discovery,
        bind_device_name: opts.interface.clone(),
        listen: Some(ListenerOptions {
            listen_addr: SocketAddr::new(ip, opts.listen_port.unwrap_or(0)),
            enable_upnp_port_forwarding: opts.upnp,
            ipv4_only: ip.is_ipv4(),
            ..Default::default()
        }),
        ipv4_only: ip.is_ipv4(),
        peer_limit: opts.max_peers,
        ratelimits: librqbit::limits::LimitsConfig {
            download_bps: opts.download_limit.and_then(NonZeroU32::new),
            upload_bps: opts.upload_limit.and_then(NonZeroU32::new),
        },
        connect: socks_proxy(opts.proxy.as_deref()).map(|url| librqbit::ConnectionOptions {
            proxy_url: Some(url),
            ..Default::default()
        }),
        cancellation_token: Some(cancel.child_token()),
        client_name_and_version: Some(concat!("dm/", env!("CARGO_PKG_VERSION")).to_owned()),
        ..Default::default()
    };
    Session::new_with_opts(opts.out_dir.clone(), session_opts)
        .await
        .map_err(torrent_error)
}

/// A SOCKS5 proxy setting as librqbit takes it (`socks5h` is the same to it).
fn socks_proxy(proxy: Option<&str>) -> Option<String> {
    let p = proxy?.trim();
    let lower = p.to_ascii_lowercase();
    if lower.starts_with("socks5h://") {
        return Some(format!("socks5://{}", &p["socks5h://".len()..]));
    }
    lower.starts_with("socks5://").then(|| p.to_owned())
}

/// The source as librqbit takes it: magnet links and URLs as they are,
/// files read from disk.
fn add_source(source: &str) -> Result<AddTorrent<'static>> {
    let s = source.trim();
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("magnet:") || lower.starts_with("http://") || lower.starts_with("https://")
    {
        return Ok(AddTorrent::from_url(s.to_owned()));
    }
    if Path::new(s).exists() {
        return Ok(AddTorrent::from_bytes(std::fs::read(s)?));
    }
    if s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(AddTorrent::from_url(format!("magnet:?xt=urn:btih:{s}")));
    }
    Err(Error::Torrent(format!("{s}: no such file")))
}

/// Get the metadata (from peers, for a magnet link) without downloading.
async fn resolve(
    session: &Arc<Session>,
    source: &str,
    opts: &TorrentOptions,
) -> Result<ListOnlyResponse> {
    let mut peers = opts.peers.clone();
    peers.extend(magnet_peers(source));
    let add = AddTorrentOptions {
        list_only: true,
        initial_peers: Some(peers),
        disable_trackers: !opts.trackers,
        ..Default::default()
    };
    match session
        .add_torrent(add_source(source)?, Some(add))
        .await
        .map_err(torrent_error)?
    {
        AddTorrentResponse::ListOnly(list) => Ok(list),
        _ => Err(Error::Internal("expected a file list".into())),
    }
}

/// Peer addresses in a magnet link (`x.pe=IP:PORT`, BEP 9).
fn magnet_peers(source: &str) -> Vec<SocketAddr> {
    if !source.trim().to_ascii_lowercase().starts_with("magnet:") {
        return Vec::new();
    }
    let query = source.split_once('?').map_or("", |(_, q)| q);
    query
        .split('&')
        .filter_map(|p| p.strip_prefix("x.pe="))
        .filter_map(|v| {
            percent_encoding::percent_decode_str(v)
                .decode_utf8()
                .ok()?
                .parse()
                .ok()
        })
        .collect()
}

/// Is `component` usable as a file or folder name on Windows, macOS and
/// Linux, as it is? (librqbit already refuses `..` and separators.)
fn safe_component(c: &str) -> bool {
    let reserved = {
        let stem = c.split('.').next().unwrap_or("").to_ascii_uppercase();
        matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit())
    };
    !c.is_empty()
        && c != "."
        && c != ".."
        && !c.ends_with(['.', ' '])
        && !reserved
        && !c.chars().any(|ch| {
            ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\')
        })
}

fn safe_relative_path(p: &Path) -> bool {
    p.components().all(|c| match c {
        Component::Normal(s) => s.to_str().is_some_and(safe_component),
        _ => false,
    })
}

/// File list and folder, refusing names that are unsafe on any OS.
fn info_of(list: &ListOnlyResponse, out_dir: &Path, only: Option<&[usize]>) -> Result<TorrentInfo> {
    let mut files = Vec::new();
    for (index, d) in list.info.iter_file_details().enumerate() {
        if d.attrs().padding {
            continue;
        }
        let path = d.filename.to_pathbuf();
        let selected = only.is_none_or(|o| o.contains(&index));
        if selected && !safe_relative_path(&path) {
            return Err(Error::Torrent(format!(
                "unsafe file name in torrent: {:?} (leave it out with the file selection)",
                path
            )));
        }
        files.push(TorrentFile {
            index,
            path,
            size: d.len,
        });
    }
    let folder = list.output_folder.clone();
    let sub = folder.strip_prefix(out_dir).unwrap_or(Path::new(""));
    if !sub.as_os_str().is_empty() && !safe_relative_path(sub) {
        return Err(Error::Torrent(format!(
            "unsafe folder name in torrent: {sub:?}"
        )));
    }
    if let Some(only) = only {
        if let Some(bad) = only.iter().find(|&&i| !files.iter().any(|f| f.index == i)) {
            return Err(Error::Torrent(format!(
                "the torrent has no file number {bad}"
            )));
        }
    }
    Ok(TorrentInfo {
        name: list.info.name().map(|n| n.into_owned()),
        info_hash: list.info_hash.as_string(),
        files,
        folder,
    })
}

/// Read a torrent's file list without downloading anything. For a magnet
/// link this asks peers for the metadata, which can take a while.
pub async fn torrent_info(
    source: &str,
    opts: &TorrentOptions,
    cancel: CancellationToken,
) -> Result<TorrentInfo> {
    let session = new_session(opts, &cancel).await?;
    let result = tokio::select! {
        r = resolve(&session, source, opts) => r.and_then(|l| info_of(&l, &opts.out_dir, None)),
        _ = cancel.cancelled() => Err(Error::Torrent("cancelled".into())),
    };
    session.stop().await;
    result
}

/// Download a torrent. Cancel `cancel` to pause (or to stop seeding);
/// progress goes to `progress`.
pub async fn download_torrent(
    source: &str,
    opts: &TorrentOptions,
    cancel: CancellationToken,
    progress: watch::Sender<TorrentProgress>,
) -> Result<TorrentOutcome> {
    let session = new_session(opts, &cancel).await?;
    let mut created = Vec::new();
    let result = run(&session, source, opts, &cancel, &progress, &mut created).await;
    session.stop().await;
    drop(session); // close the files before removing any (Windows)
    remove_unselected(&created);
    result
}

/// Files that weren't selected still get the edges of pieces shared with
/// selected ones. Remove those this run created (and folders left empty);
/// files that were already there are left alone.
fn remove_unselected(created: &[(PathBuf, PathBuf)]) {
    for (folder, file) in created {
        if std::fs::remove_file(file).is_err() {
            continue;
        }
        let mut dir = file.parent();
        while let Some(d) = dir {
            if d == folder || !d.starts_with(folder) || std::fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
    }
}

fn snapshot(info: &Arc<TorrentInfo>, s: &TorrentStats) -> TorrentProgress {
    let state = match s.state {
        TorrentStatsState::Initializing { .. } => TorrentState::Checking,
        TorrentStatsState::Paused => TorrentState::Paused,
        _ if s.finished => TorrentState::Seeding,
        _ => TorrentState::Downloading,
    };
    let (down, up, peers) = s.live.as_ref().map_or((0, 0, None), |l| {
        (
            l.download_speed.as_bytes(),
            l.upload_speed.as_bytes(),
            Some(&l.snapshot.peer_stats),
        )
    });
    TorrentProgress {
        name: info.name.clone(),
        info: Some(info.clone()),
        state,
        total: s.total_bytes,
        downloaded: s.progress_bytes,
        uploaded: s.uploaded_bytes,
        download_speed: down,
        upload_speed: up,
        peers: peers.map_or(0, |p| p.live),
        seeders: peers.map_or(0, |p| p.live_seeders),
        known_peers: peers.map_or(0, |p| p.seen),
    }
}

async fn run(
    session: &Arc<Session>,
    source: &str,
    opts: &TorrentOptions,
    cancel: &CancellationToken,
    progress: &watch::Sender<TorrentProgress>,
    created: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<TorrentOutcome> {
    let started = Instant::now();
    let list = tokio::select! {
        r = resolve(session, source, opts) => r?,
        _ = cancel.cancelled() => return Ok(TorrentOutcome::Paused),
    };
    let info = info_of(&list, &opts.out_dir, opts.only_files.as_deref())?;
    let selected = |f: &TorrentFile| {
        opts.only_files
            .as_ref()
            .is_none_or(|o| o.contains(&f.index))
    };
    created.extend(
        info.files
            .iter()
            .filter(|f| !selected(f))
            .map(|f| (info.folder.clone(), info.folder.join(&f.path)))
            .filter(|(_, p)| !p.exists()),
    );
    let shared = Arc::new(info.clone());
    progress.send_modify(|p| {
        p.name = info.name.clone();
        p.info = Some(shared.clone());
        p.state = TorrentState::Checking;
    });

    let mut peers = opts.peers.clone();
    peers.extend(magnet_peers(source));
    peers.extend(list.seen_peers.iter().copied());
    let add = AddTorrentOptions {
        // Reuse what is on disk: that is how a paused download resumes.
        overwrite: true,
        only_files: opts.only_files.clone(),
        initial_peers: Some(peers),
        disable_trackers: !opts.trackers,
        ..Default::default()
    };
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(list.torrent_bytes.clone()),
            Some(add),
        )
        .await
        .map_err(torrent_error)?
        .into_handle()
        .ok_or_else(|| Error::Internal("torrent was not added".into()))?;

    let publish = |s: &TorrentStats, seeding: bool| {
        let mut p = snapshot(&shared, s);
        if p.state == TorrentState::Seeding && !seeding {
            p.state = TorrentState::Downloading; // complete, not yet seeding
        }
        progress.send_replace(p);
    };
    let check = |s: &TorrentStats| match &s.error {
        Some(e) => Err(Error::Torrent(e.clone())),
        None => Ok(()),
    };
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    {
        let completed = handle.wait_until_completed();
        tokio::pin!(completed);
        loop {
            tokio::select! {
                r = &mut completed => { r.map_err(torrent_error)?; break; }
                _ = tick.tick() => {
                    let s = handle.stats();
                    check(&s)?;
                    publish(&s, false);
                }
                _ = cancel.cancelled() => {
                    publish(&handle.stats(), false);
                    return Ok(TorrentOutcome::Paused);
                }
            }
        }
    }

    let elapsed = started.elapsed();
    // Seed until the ratio is reached, or until cancelled.
    let size: u64 = info
        .files
        .iter()
        .filter(|f| selected(f))
        .map(|f| f.size)
        .sum();
    let mut seeded = false;
    if let Some(ratio) = opts.seed_ratio {
        seeded = true;
        let goal = (ratio.max(0.0) * size as f64) as u64;
        loop {
            let s = handle.stats();
            check(&s)?;
            publish(&s, true);
            if s.uploaded_bytes >= goal {
                break;
            }
            tokio::select! {
                _ = tick.tick() => {}
                _ = cancel.cancelled() => break,
            }
        }
    }

    let s = handle.stats();
    publish(&s, seeded);
    let transferred = s.live.as_ref().map_or(0, |l| l.snapshot.fetched_bytes);
    let files = info
        .files
        .iter()
        .filter(|f| selected(f))
        .map(|f| info.folder.join(&f.path))
        .collect();
    Ok(TorrentOutcome::Completed(TorrentSummary {
        info,
        files,
        transferred,
        uploaded: s.uploaded_bytes,
        size,
        elapsed,
        seeded,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_in_magnet_links() {
        assert_eq!(
            magnet_peers("magnet:?xt=urn:btih:ab&x.pe=1.2.3.4:6881&x.pe=%5B::1%5D:7000&x.pe=bad"),
            [
                "1.2.3.4:6881".parse::<SocketAddr>().unwrap(),
                "[::1]:7000".parse().unwrap()
            ]
        );
        assert!(magnet_peers("x.torrent").is_empty());
    }

    #[test]
    fn file_names_safe_everywhere() {
        for good in ["a.txt", ".hidden", "Season 1", "naïve.mkv", "x.y.z"] {
            assert!(safe_component(good), "{good}");
        }
        for bad in [
            "C:",
            "a:b",
            "CON",
            "com1.txt",
            "trailing.",
            "trailing ",
            "a|b",
            "",
            "..",
            "a\u{1}",
        ] {
            assert!(!safe_component(bad), "{bad:?}");
        }
        assert!(safe_relative_path(Path::new("dir/sub/file.bin")));
        assert!(!safe_relative_path(Path::new("../x")));
        assert!(!safe_relative_path(Path::new("/etc/x")));
    }
}
