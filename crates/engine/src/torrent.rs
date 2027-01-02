//! BitTorrent: magnet links and `.torrent` files, through librqbit.
//!
//! Every download gets its own session: it finds peers (trackers, DHT, local
//! discovery, peers given by hand), fetches the metadata if it starts from a
//! magnet link, checks that every file name is safe on every OS, then
//! downloads. Pieces are checked against their hashes as they arrive.
//! Running the same download again resumes: pieces already on disk are
//! checked and kept.

use crate::error::{Error, Result};
use crate::space::{on_disk, Claim};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ListOnlyResponse, ListenerMode,
    ListenerOptions, ManagedTorrent, Session, SessionOptions, TorrentStats, TorrentStatsState,
};
use std::collections::{HashMap, HashSet};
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
    /// Change the chosen files while it runs: send `Some(indexes)`, or
    /// `None` for all of them. Files with names that aren't safe are left
    /// out. Choosing more files after it completed goes back to
    /// downloading (while seeding; otherwise run it again).
    pub file_choice: Option<watch::Receiver<Option<Vec<usize>>>>,
    /// Choose the folder to download into once the file list is known, in
    /// place of `out_dir` (which is still where the session keeps its own
    /// things). Given the files that will be downloaded.
    pub choose_folder: Option<ChooseFolder>,
    /// Lets its files be read while they're downloaded, by their indexes;
    /// what is waited for there is fetched first.
    pub early: Option<Arc<crate::Early>>,
}

/// Picks a folder from a torrent's files.
pub type FolderPicker = dyn Fn(&[TorrentFile]) -> PathBuf + Send + Sync;

/// See [`TorrentOptions::choose_folder`].
#[derive(Clone)]
pub struct ChooseFolder(pub Arc<FolderPicker>);

impl std::fmt::Debug for ChooseFolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChooseFolder")
    }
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
            file_choice: None,
            choose_folder: None,
            early: None,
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
    /// Web servers sending data now (web seeds, BEP 19).
    pub web_seeds: u32,
    /// The torrent's files and where they go, once known.
    pub info: Option<Arc<TorrentInfo>>,
    /// Bytes on disk and checked for each file, by index (as in
    /// [`TorrentInfo::files`]), once known.
    pub file_progress: Vec<u64>,
    /// Connected peers, fastest first. Refreshed about once a second.
    pub peer_list: Vec<PeerInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerConnection {
    Tcp,
    /// uTP, BitTorrent's own protocol over UDP.
    Utp,
    /// Through the SOCKS5 proxy.
    Proxy,
}

/// A connected peer.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerInfo {
    pub addr: SocketAddr,
    /// The program it runs, as it says ("qBittorrent 4.6.2"…), if it said.
    pub client: Option<String>,
    pub connection: Option<PeerConnection>,
    /// Bytes received from it and sent to it since it was first found.
    pub downloaded: u64,
    pub uploaded: u64,
    /// Bytes per second.
    pub download_speed: u64,
    pub upload_speed: u64,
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
    /// Bytes per piece (the last one can be shorter), and how many pieces.
    pub piece_size: u32,
    pub pieces: u32,
    /// A private torrent: peers come only from its trackers (no DHT).
    pub private: bool,
    /// Tracker URLs, from the torrent or the magnet link.
    pub trackers: Vec<String>,
    pub comment: Option<String>,
    /// The program that made the torrent.
    pub created_by: Option<String>,
    /// When it was made, Unix seconds.
    pub created: Option<u64>,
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

// Returned once per download: its size doesn't matter.
#[allow(clippy::large_enum_variant)]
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

/// Peers to be connected (or connecting) to at once.
const DEFAULT_MAX_PEERS: usize = 200;

fn torrent_error(e: impl std::fmt::Display) -> Error {
    Error::Torrent(format!("{e:#}"))
}

async fn new_session(opts: &TorrentOptions, cancel: &CancellationToken) -> Result<Arc<Session>> {
    std::fs::create_dir_all(&opts.out_dir)?;
    let ip = opts.listen_ip.unwrap_or_else(any_address);
    let proxy = socks_proxy(opts.proxy.as_deref());
    // uTP reaches peers behind home routers, which can't take TCP connections.
    // It can't go through a SOCKS proxy, and must not go around it.
    let mode = match proxy {
        None => ListenerMode::TcpAndUtp,
        Some(_) => ListenerMode::TcpOnly,
    };
    let session_opts = SessionOptions {
        dht: None,
        shared_dht: match opts.dht {
            true => shared_dht(opts.interface.as_deref(), ip.is_ipv4()).await,
            false => {
                stop_shared_dht().await;
                None
            }
        },
        web_seed_client: Some(web_seed_client(opts)?),
        disable_trackers: !opts.trackers,
        disable_local_service_discovery: !opts.local_discovery,
        bind_device_name: opts.interface.clone(),
        listen: Some(ListenerOptions {
            mode,
            listen_addr: SocketAddr::new(ip, opts.listen_port.unwrap_or(0)),
            enable_upnp_port_forwarding: opts.upnp,
            ipv4_only: ip.is_ipv4(),
            ..Default::default()
        }),
        ipv4_only: ip.is_ipv4(),
        peer_limit: Some(opts.max_peers.unwrap_or(DEFAULT_MAX_PEERS)),
        ratelimits: librqbit::limits::LimitsConfig {
            download_bps: opts.download_limit.and_then(NonZeroU32::new),
            upload_bps: opts.upload_limit.and_then(NonZeroU32::new),
        },
        connect: proxy.map(|url| librqbit::ConnectionOptions {
            proxy_url: Some(url),
            ..Default::default()
        }),
        cancellation_token: Some(cancel.child_token()),
        client_name_and_version: Some(concat!("Relay/", env!("CARGO_PKG_VERSION")).to_owned()),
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

/// The DHT node, shared by all torrents of this program: it takes a while to
/// get to know the network, and there's one port for it.
struct SharedDht {
    dht: librqbit::dht::Dht,
    stop: CancellationToken,
    /// What it was made for: the network interface, IPv4 only, and the
    /// runtime its tasks run on.
    key: DhtKey,
}

type DhtKey = (Option<String>, bool, tokio::runtime::Id);

static DHT: tokio::sync::Mutex<Option<SharedDht>> = tokio::sync::Mutex::const_new(None);

/// Where a DHT node that knows no others asks first. One of them can be down for a
/// while, and then it would find no peers.
const DHT_START: [&str; 5] = [
    "dht.transmissionbt.com:6881",
    "dht.libtorrent.org:25401",
    "router.bittorrent.com:6881",
    "router.utorrent.com:6881",
    "dht.aelitis.com:6881",
];

/// The shared DHT node, started if needed. Without one torrents still work,
/// through trackers and peers, so failing to start it is no error.
async fn shared_dht(interface: Option<&str>, ipv4_only: bool) -> Option<librqbit::dht::Dht> {
    use librqbit::dht::{DhtConfig, DhtState, PersistentDht};

    let key: DhtKey = (
        interface.map(str::to_owned),
        ipv4_only,
        tokio::runtime::Handle::current().id(),
    );
    let mut shared = DHT.lock().await;
    if let Some(s) = shared.as_ref().filter(|s| s.key == key) {
        return Some(s.dht.clone());
    }
    let device = match interface.map(librqbit::BindDevice::new_from_name) {
        Some(Err(_)) => return None,
        Some(Ok(d)) => Some(d),
        None => None,
    };
    let stop = CancellationToken::new();
    let start: Vec<String> = DHT_START.iter().map(|s| s.to_string()).collect();
    let saved = PersistentDht::create(
        Default::default(),
        None,
        ipv4_only,
        Some(start.clone()),
        Some(stop.clone()),
        device.as_ref(),
    );
    let dht = match saved.await {
        Ok(dht) => dht,
        // Another program (relay's CLI beside the app) has its port, or the
        // cache folder can't be written to.
        Err(_) => DhtState::with_config(DhtConfig {
            listen_addr: Some(librqbit::dht::dht_listen_addr(None, None, ipv4_only)),
            bootstrap_addrs: Some(start),
            cancellation_token: Some(stop.clone()),
            bind_device: device.as_ref(),
            ..Default::default()
        })
        .await
        .ok()?,
    };
    if let Some(old) = shared.replace(SharedDht {
        dht: dht.clone(),
        stop,
        key,
    }) {
        old.stop.cancel();
    }
    Some(dht)
}

/// DHT was turned off: leave its network.
async fn stop_shared_dht() {
    if let Some(old) = DHT.lock().await.take() {
        old.stop.cancel();
    }
}

/// The HTTP client for web seeds.
fn web_seed_client(opts: &TorrentOptions) -> Result<reqwest::Client> {
    let client = crate::client_builder_with(&crate::ClientOptions {
        connect_timeout: Duration::from_secs(15),
        proxy: opts.proxy.clone(),
        ..Default::default()
    })?
    // A torrent comes from anyone: it must not reach into the local network
    // through a redirect.
    .redirect(reqwest::redirect::Policy::custom(|r| {
        let from_outside = r.previous().last().is_some_and(|u| !is_local(u));
        if from_outside && is_local(r.url()) {
            r.error("redirect to a local address")
        } else {
            reqwest::redirect::Policy::default().redirect(r)
        }
    }));
    #[cfg(not(windows))]
    let client = match &opts.interface {
        Some(i) => client.interface(i),
        None => client,
    };
    client.build().map_err(Error::no_client)
}

/// Is this an address on this computer or the local network?
fn is_local(url: &reqwest::Url) -> bool {
    let v4 =
        |a: Ipv4Addr| a.is_loopback() || a.is_private() || a.is_link_local() || a.is_unspecified();
    let Some(host) = url.host_str() else {
        return true;
    };
    match host.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(IpAddr::V4(a)) => v4(a),
        Ok(IpAddr::V6(a)) => {
            a.is_loopback()
                || a.is_unspecified()
                || a.is_unique_local()
                || a.is_unicast_link_local()
                || a.to_ipv4_mapped().is_some_and(v4)
        }
        Err(_) => host == "localhost" || host.ends_with(".localhost"),
    }
}

/// Web servers that have the torrent's files (BEP 19): `url-list` in the
/// torrent, `ws=` in a magnet link.
fn web_seeds_of(torrent: &[u8], source: &str) -> Vec<reqwest::Url> {
    let mut out: Vec<reqwest::Url> = Vec::new();
    for u in url_list(torrent)
        .into_iter()
        .chain(magnet_params(source, "ws"))
    {
        if let Ok(url) = reqwest::Url::parse(u.trim()) {
            // A local one with a query could make some device here do things.
            let harmless = !is_local(&url) || url.query().is_none();
            if matches!(url.scheme(), "http" | "https") && harmless && !out.contains(&url) {
                out.push(url);
            }
        }
    }
    out
}

/// `url-list` of a `.torrent` file: one address or a list of them.
fn url_list(torrent: &[u8]) -> Vec<String> {
    /// A string at the start of `b`, and the rest.
    fn string(b: &[u8]) -> Option<(&[u8], &[u8])> {
        let colon = b.iter().take(20).position(|&c| c == b':')?;
        let len: usize = std::str::from_utf8(&b[..colon]).ok()?.parse().ok()?;
        b[colon + 1..].split_at_checked(len)
    }
    /// What follows the value at the start of `b`.
    fn skip(mut b: &[u8]) -> Option<&[u8]> {
        let mut depth = 0;
        loop {
            b = match b.first()? {
                b'i' => &b[b.iter().position(|&c| c == b'e')? + 1..],
                b'l' | b'd' => {
                    depth += 1;
                    &b[1..]
                }
                b'e' => {
                    depth -= 1;
                    &b[1..]
                }
                _ => string(b)?.1,
            };
            if depth <= 0 {
                return Some(b);
            }
        }
    }
    fn find(torrent: &[u8]) -> Option<Vec<String>> {
        let mut b = torrent.strip_prefix(b"d")?;
        while b.first()? != &b'e' {
            let (key, value) = string(b)?;
            if key != b"url-list" {
                b = skip(value)?;
                continue;
            }
            let text = |s: &[u8]| String::from_utf8(s.to_vec()).ok();
            let Some(mut items) = value.strip_prefix(b"l") else {
                return Some(text(string(value)?.0).into_iter().collect());
            };
            let mut out = Vec::new();
            while items.first()? != &b'e' {
                let (item, rest) = string(items)?;
                out.extend(text(item));
                items = rest;
            }
            return Some(out);
        }
        None
    }
    find(torrent).unwrap_or_default()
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

/// A torrent at a glance, for showing it before it's added.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TorrentGlance {
    pub name: Option<String>,
    /// All its files together.
    pub size: Option<u64>,
    /// How many files; `None` when not known yet (a magnet link).
    pub files: Option<usize>,
    /// Their paths and sizes, when known.
    pub list: Vec<(String, u64)>,
}

/// What a magnet link says about its torrent (`dn`, `xl`), without asking
/// any peer.
pub fn magnet_glance(link: &str) -> TorrentGlance {
    TorrentGlance {
        name: magnet_params(link, "dn")
            .into_iter()
            .map(|n| n.trim().to_owned())
            .find(|n| !n.is_empty()),
        size: magnet_params(link, "xl")
            .iter()
            .find_map(|v| v.trim().parse().ok()),
        files: None,
        list: Vec::new(),
    }
}

/// A `.torrent` file's name, size and files.
pub fn torrent_glance(bytes: &[u8]) -> Result<TorrentGlance> {
    let t = librqbit::torrent_from_bytes(bytes)
        .map_err(|e| Error::Torrent(format!("not a torrent file: {e}")))?;
    let info = &t.info.data;
    let padding =
        |attr: Option<&librqbit::ByteBuf<'_>>| attr.is_some_and(|a| a.as_ref().contains(&b'p'));
    let name = text_field(info.name.as_ref());
    let list: Vec<(String, u64)> = match &info.files {
        Some(files) => files
            .iter()
            .filter(|f| !padding(f.attr.as_ref()))
            .map(|f| {
                let parts = f.path.iter().map(|p| String::from_utf8_lossy(p.as_ref()));
                (parts.collect::<Vec<_>>().join("/"), f.length)
            })
            .collect(),
        None => vec![(name.clone().unwrap_or_default(), info.length.unwrap_or(0))],
    };
    Ok(TorrentGlance {
        name,
        size: Some(list.iter().map(|(_, size)| size).sum()),
        files: Some(list.len()),
        list,
    })
}

/// Values of one parameter of a magnet link, decoded.
fn magnet_params(source: &str, key: &str) -> Vec<String> {
    if !source.trim().to_ascii_lowercase().starts_with("magnet:") {
        return Vec::new();
    }
    let query = source.split_once('?').map_or("", |(_, q)| q);
    let prefix = format!("{key}=");
    query
        .split('&')
        .filter_map(|p| p.strip_prefix(prefix.as_str()))
        .filter_map(|v| {
            percent_encoding::percent_decode_str(&v.replace('+', " "))
                .decode_utf8()
                .ok()
                .map(|v| v.into_owned())
        })
        .collect()
}

/// Peer addresses in a magnet link (`x.pe=IP:PORT`, BEP 9).
fn magnet_peers(source: &str) -> Vec<SocketAddr> {
    magnet_params(source, "x.pe")
        .iter()
        .filter_map(|v| v.parse().ok())
        .collect()
}

/// Tracker URLs from the torrent, then any more from the magnet link.
fn trackers_of(
    torrent: Option<&librqbit::TorrentMetaV1<librqbit::ByteBuf<'_>>>,
    source: &str,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let from_torrent = torrent
        .into_iter()
        .flat_map(|t| t.iter_announce())
        .map(|b| String::from_utf8_lossy(b.as_ref()).into_owned());
    for t in from_torrent.chain(magnet_params(source, "tr")) {
        let t = t.trim().to_owned();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// A text field of the torrent file, if it's there and not empty.
fn text_field(b: Option<&librqbit::ByteBuf<'_>>) -> Option<String> {
    let t = String::from_utf8_lossy(b?.as_ref()).trim().to_owned();
    (!t.is_empty()).then_some(t)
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

/// File list, folder and the rest of what the torrent says, refusing names
/// that are unsafe on any OS.
fn info_of(
    list: &ListOnlyResponse,
    source: &str,
    out_dir: &Path,
    only: Option<&[usize]>,
) -> Result<TorrentInfo> {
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
    let torrent = librqbit::torrent_from_bytes(&list.torrent_bytes).ok();
    let lengths = list.info.lengths();
    Ok(TorrentInfo {
        name: list.info.name().map(|n| n.into_owned()),
        info_hash: list.info_hash.as_string(),
        files,
        folder,
        piece_size: lengths.default_piece_length(),
        pieces: lengths.total_pieces(),
        private: list.info.info().private,
        trackers: trackers_of(torrent.as_ref(), source),
        comment: torrent
            .as_ref()
            .and_then(|t| text_field(t.comment.as_ref())),
        created_by: torrent
            .as_ref()
            .and_then(|t| text_field(t.created_by.as_ref())),
        created: torrent
            .as_ref()
            .and_then(|t| t.creation_date)
            .map(|d| d as u64)
            .filter(|&d| d > 0),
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
        r = resolve(&session, source, opts) => r.and_then(|l| info_of(&l, source, &opts.out_dir, None)),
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
    let mut left = Leftovers::default();
    let result = run(&session, source, opts, &cancel, &progress, &mut left).await;
    session.stop().await;
    drop(session); // close the files before removing any (Windows)
    left.remove();
    result
}

/// Files this run created, to remove those that end up not chosen.
#[derive(Default)]
struct Leftovers {
    /// File index, the torrent's folder, the file.
    created: Vec<(usize, PathBuf, PathBuf)>,
    chosen: Option<Vec<usize>>,
}

impl Leftovers {
    /// Files that weren't chosen still get the edges of pieces shared with
    /// chosen ones. Remove those this run created (and folders left empty);
    /// files that were already there are left alone.
    fn remove(&self) {
        let chosen = |i: usize| self.chosen.as_ref().is_none_or(|c| c.contains(&i));
        for (_, folder, file) in self.created.iter().filter(|(i, ..)| !chosen(*i)) {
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
}

fn state_of(s: &TorrentStats) -> TorrentState {
    match s.state {
        TorrentStatsState::Initializing { .. } => TorrentState::Checking,
        TorrentStatsState::Paused => TorrentState::Paused,
        _ if s.finished => TorrentState::Seeding,
        _ => TorrentState::Downloading,
    }
}

/// Speeds of each peer, from how its byte counts grow.
#[derive(Default)]
struct PeerSpeeds {
    last: Option<Instant>,
    /// Address → bytes down, bytes up, speed down, speed up.
    seen: HashMap<String, (u64, u64, f64, f64)>,
    list: Vec<PeerInfo>,
}

impl PeerSpeeds {
    /// Refresh the list, at most once a second.
    fn update(&mut self, handle: &ManagedTorrent) {
        let now = Instant::now();
        let secs = match self.last {
            Some(t) if now - t < Duration::from_millis(950) => return,
            Some(t) => (now - t).as_secs_f64(),
            None => 0.0,
        };
        self.last = Some(now);
        let Some(live) = handle.live() else {
            self.list.clear();
            self.seen.clear();
            return;
        };
        let snapshot = live.per_peer_stats_snapshot(Default::default());
        let mut seen = HashMap::with_capacity(snapshot.peers.len());
        let mut list = Vec::with_capacity(snapshot.peers.len());
        for (addr, p) in snapshot.peers {
            let (down, up) = (p.counters.fetched_bytes, p.counters.uploaded_bytes);
            let (down_speed, up_speed) = match self.seen.get(&addr) {
                Some(&(d0, u0, ds, us)) if secs > 0.0 => {
                    // Smooth a little: pieces arrive in bursts.
                    let rate = |now: u64, before: u64| now.saturating_sub(before) as f64 / secs;
                    (
                        ds * 0.4 + rate(down, d0) * 0.6,
                        us * 0.4 + rate(up, u0) * 0.6,
                    )
                }
                _ => (0.0, 0.0),
            };
            if let Ok(socket) = addr.parse() {
                list.push(PeerInfo {
                    addr: socket,
                    client: p.client_name.filter(|c| !c.trim().is_empty()),
                    // librqbit's type for it isn't public; its names are.
                    connection: p.conn_kind.map(|k| match format!("{k:?}").as_str() {
                        "Utp" => PeerConnection::Utp,
                        "Socks" => PeerConnection::Proxy,
                        _ => PeerConnection::Tcp,
                    }),
                    downloaded: down,
                    uploaded: up,
                    download_speed: down_speed as u64,
                    upload_speed: up_speed as u64,
                });
            }
            seen.insert(addr, (down, up, down_speed, up_speed));
        }
        list.sort_by(|a, b| {
            (b.download_speed + b.upload_speed)
                .cmp(&(a.download_speed + a.upload_speed))
                .then(b.downloaded.cmp(&a.downloaded))
                .then(a.addr.cmp(&b.addr))
        });
        self.seen = seen;
        self.list = list;
    }
}

fn snapshot(info: &Arc<TorrentInfo>, s: &TorrentStats, peers: &PeerSpeeds) -> TorrentProgress {
    let (down, up, stats) = s.live.as_ref().map_or((0, 0, None), |l| {
        (
            l.download_speed.as_bytes(),
            l.upload_speed.as_bytes(),
            Some(&l.snapshot.peer_stats),
        )
    });
    TorrentProgress {
        name: info.name.clone(),
        info: Some(info.clone()),
        state: state_of(s),
        total: s.total_bytes,
        downloaded: s.progress_bytes,
        uploaded: s.uploaded_bytes,
        download_speed: down,
        upload_speed: up,
        peers: stats.map_or(0, |p| p.live),
        seeders: stats.map_or(0, |p| p.live_seeders),
        known_peers: stats.map_or(0, |p| p.seen),
        file_progress: s.file_progress.clone(),
        peer_list: peers.list.clone(),
        web_seeds: 0,
    }
}

/// The files to download from a new choice: those that exist and have safe
/// names (`None`, all of them, stays `None` when every name is safe).
fn usable_choice(info: &TorrentInfo, choice: Option<Vec<usize>>) -> Option<Vec<usize>> {
    let usable = |i: usize| {
        info.files
            .iter()
            .any(|f| f.index == i && safe_relative_path(&f.path))
    };
    match choice {
        Some(c) => Some(c.into_iter().filter(|&i| usable(i)).collect()),
        None if info.files.iter().all(|f| safe_relative_path(&f.path)) => None,
        None => Some(
            info.files
                .iter()
                .map(|f| f.index)
                .filter(|&i| usable(i))
                .collect(),
        ),
    }
}

/// Is there a new file choice? (A closed channel never has one.)
async fn choice_changed(
    rx: &mut Option<watch::Receiver<Option<Vec<usize>>>>,
) -> Option<Vec<usize>> {
    let Some(r) = rx else {
        return std::future::pending().await;
    };
    if r.changed().await.is_err() {
        *rx = None;
        return std::future::pending().await;
    }
    r.borrow_and_update().clone()
}

async fn run(
    session: &Arc<Session>,
    source: &str,
    opts: &TorrentOptions,
    cancel: &CancellationToken,
    progress: &watch::Sender<TorrentProgress>,
    left: &mut Leftovers,
) -> Result<TorrentOutcome> {
    let started = Instant::now();
    let mut choice_rx = opts.file_choice.clone();
    // A choice made before the metadata arrived wins over the options'.
    let mut only = match &mut choice_rx {
        Some(r) if r.has_changed().unwrap_or(false) => r.borrow_and_update().clone(),
        _ => opts.only_files.clone(),
    };
    let mut list = tokio::select! {
        r = resolve(session, source, opts) => r?,
        _ = cancel.cancelled() => return Ok(TorrentOutcome::Paused),
    };
    let mut out_dir = opts.out_dir.clone();
    let mut output_folder = None;
    if let Some(choose) = &opts.choose_folder {
        let files = info_of(&list, source, &out_dir, only.as_deref())?.files;
        let chosen: Vec<TorrentFile> = files
            .into_iter()
            .filter(|f| only.as_deref().is_none_or(|o| o.contains(&f.index)))
            .collect();
        let dir = (choose.0)(&chosen);
        // A torrent with several files keeps its sub-folder.
        let sub = list
            .output_folder
            .strip_prefix(&out_dir)
            .map(Path::to_path_buf)
            .unwrap_or_default();
        std::fs::create_dir_all(&dir)?;
        list.output_folder = dir.join(sub);
        output_folder = Some(list.output_folder.to_string_lossy().into_owned());
        out_dir = dir;
    }
    let info = info_of(&list, source, &out_dir, only.as_deref())?;
    left.created.extend(
        info.files
            .iter()
            .map(|f| (f.index, info.folder.clone(), info.folder.join(&f.path)))
            .filter(|(_, _, p)| !p.exists()),
    );
    left.chosen = only.clone();
    let shared = Arc::new(info.clone());
    progress.send_modify(|p| {
        p.name = info.name.clone();
        p.info = Some(shared.clone());
        p.state = TorrentState::Checking;
    });

    // Room for what the chosen files don't have on the disk yet.
    let make_room = |only: &Option<Vec<usize>>| -> Result<Claim> {
        let chosen = info.files.iter();
        let chosen = chosen.filter(|f| only.as_ref().is_none_or(|o| o.contains(&f.index)));
        let need = |f: &TorrentFile| f.size.saturating_sub(on_disk(&info.folder.join(&f.path)));
        Claim::new(&info.folder, chosen.map(need).sum())
    };
    let mut claim = Some(make_room(&only)?);

    let mut peers = opts.peers.clone();
    peers.extend(magnet_peers(source));
    peers.extend(list.seen_peers.iter().copied());
    let add = AddTorrentOptions {
        // Reuse what is on disk: that is how a paused download resumes.
        overwrite: true,
        only_files: only.clone(),
        output_folder,
        initial_peers: Some(peers),
        web_seeds: web_seeds_of(&list.torrent_bytes, source),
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

    let _shown = opts.early.as_ref().map(|early| early.show_torrent(&handle));

    let mut speeds = PeerSpeeds::default();
    let mut publish = |s: &TorrentStats, seeding: bool| {
        speeds.update(&handle);
        let mut p = snapshot(&shared, s, &speeds);
        p.web_seeds = handle.live().map_or(0, |l| l.active_web_seeds() as u32);
        if p.state == TorrentState::Seeding && !seeding {
            p.state = TorrentState::Downloading; // complete, not yet seeding
        }
        progress.send_replace(p);
    };
    let check = |s: &TorrentStats| match &s.error {
        Some(e) => Err(Error::Torrent(e.clone())),
        None => Ok(()),
    };
    let size_of = |only: &Option<Vec<usize>>| -> u64 {
        info.files
            .iter()
            .filter(|f| only.as_ref().is_none_or(|o| o.contains(&f.index)))
            .map(|f| f.size)
            .sum()
    };
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut elapsed;
    let mut seeded = false;
    'download: loop {
        if claim.is_none() {
            claim = Some(make_room(&only)?); // for the new choice of files
        }
        {
            let completed = handle.wait_until_completed();
            tokio::pin!(completed);
            loop {
                tokio::select! {
                    r = &mut completed => { r.map_err(torrent_error)?; break; }
                    _ = tick.tick() => {
                        let s = handle.stats();
                        check(&s)?;
                        if let Some(claim) = claim.as_ref().filter(|_| s.live.is_some()) {
                            claim.missing(s.total_bytes.saturating_sub(s.progress_bytes));
                        }
                        publish(&s, false);
                    }
                    c = choice_changed(&mut choice_rx) => {
                        only = usable_choice(&info, c);
                        left.chosen = only.clone();
                        let all: HashSet<usize> = info.files.iter().map(|f| f.index).collect();
                        let set = only.as_ref().map_or(all, |o| o.iter().copied().collect());
                        session.update_only_files(&handle, &set).await.map_err(torrent_error)?;
                        claim = None;
                        // Waiting again: what "completed" means changed.
                        continue 'download;
                    }
                    _ = cancel.cancelled() => {
                        publish(&handle.stats(), false);
                        return Ok(TorrentOutcome::Paused);
                    }
                }
            }
        }
        elapsed = started.elapsed();
        claim = None; // all of it is on the disk

        // Seed until the ratio is reached, or until cancelled.
        if let Some(ratio) = opts.seed_ratio {
            seeded = true;
            let goal = (ratio.max(0.0) * size_of(&only) as f64) as u64;
            loop {
                let s = handle.stats();
                check(&s)?;
                publish(&s, true);
                if s.uploaded_bytes >= goal {
                    break;
                }
                tokio::select! {
                    _ = tick.tick() => {}
                    c = choice_changed(&mut choice_rx) => {
                        let new = usable_choice(&info, c);
                        let more = size_of(&new) > size_of(&only) || new.is_none() != only.is_none();
                        only = new;
                        left.chosen = only.clone();
                        let all: HashSet<usize> = info.files.iter().map(|f| f.index).collect();
                        let set = only.as_ref().map_or(all, |o| o.iter().copied().collect());
                        session.update_only_files(&handle, &set).await.map_err(torrent_error)?;
                        if more {
                            seeded = false;
                            continue 'download;
                        }
                    }
                    _ = cancel.cancelled() => break,
                }
            }
        }
        break;
    }

    let s = handle.stats();
    publish(&s, seeded);
    let transferred = s.live.as_ref().map_or(0, |l| l.snapshot.fetched_bytes);
    let files = info
        .files
        .iter()
        .filter(|f| only.as_ref().is_none_or(|o| o.contains(&f.index)))
        .map(|f| info.folder.join(&f.path))
        .collect();
    let size = size_of(&only);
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
    fn torrents_at_a_glance() {
        let g = magnet_glance(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Big+Buck%20Bunny&xl=276134947",
        );
        assert_eq!(g.name.as_deref(), Some("Big Buck Bunny"));
        assert_eq!(g.size, Some(276134947));
        assert_eq!(g.files, None);
        assert_eq!(
            magnet_glance("magnet:?xt=urn:btih:00"),
            TorrentGlance::default()
        );

        let mut t = b"d4:infod5:filesld6:lengthi3e4:pathl5:a.txteed6:lengthi5e4:pathl5:b.txteed4:attr1:p6:lengthi9e4:pathl4:.padeee4:name6:Photos12:piece lengthi16384e6:pieces20:".to_vec();
        t.extend([0u8; 20]);
        t.extend(b"ee");
        let g = torrent_glance(&t).unwrap();
        assert_eq!(g.name.as_deref(), Some("Photos"));
        assert_eq!((g.size, g.files), (Some(8), Some(2)));
        assert_eq!(g.list.len(), g.files.unwrap());
        assert_eq!(g.list.iter().map(|(_, n)| n).sum::<u64>(), g.size.unwrap());
        assert!(g.list.iter().all(|(path, _)| !path.is_empty()));
        assert!(torrent_glance(b"not a torrent").is_err());
    }

    #[test]
    fn web_seeds_in_torrents_and_links() {
        let urls = |t: &[u8], s: &str| -> Vec<String> {
            web_seeds_of(t, s).iter().map(|u| u.to_string()).collect()
        };
        let one =
            b"d8:announce3:abc4:infod6:lengthi3e4:listl1:ai5eee8:url-list18:http://a.org/x.isoe";
        assert_eq!(urls(one, ""), ["http://a.org/x.iso"]);
        let list =
            b"d4:infod6:lengthi3ee8:url-listl13:https://a.org13:https://a.org12:ftp://b.org/ee";
        assert_eq!(urls(list, ""), ["https://a.org/"]);
        assert_eq!(
            urls(b"de", "magnet:?xt=urn:btih:ab&ws=http%3A%2F%2Fc.org%2Fd%2F"),
            ["http://c.org/d/"]
        );
        // Broken, or meant to poke at the local network.
        for bad in [&b""[..], b"d8:url-list", b"d8:url-list99:x", b"d4:infod"] {
            assert!(urls(bad, "").is_empty());
        }
        assert!(urls(b"de", "magnet:?ws=http%3A%2F%2F192.168.1.1%2Fset%3Fx%3D1").is_empty());
    }

    #[test]
    fn local_addresses() {
        for (url, local) in [
            ("http://127.0.0.1:80/", true),
            ("http://192.168.0.9/", true),
            ("http://[::1]/", true),
            ("http://[::ffff:10.0.0.1]/", true),
            ("http://localhost/", true),
            ("https://archive.org/", false),
            ("http://8.8.8.8/", false),
        ] {
            assert_eq!(is_local(&url.parse().unwrap()), local, "{url}");
        }
    }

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
    fn trackers_in_magnet_links() {
        assert_eq!(
            trackers_of(
                None,
                "magnet:?xt=urn:btih:ab&tr=udp%3A%2F%2Fa.org%3A1337&tr=udp://a.org:1337&tr=http://b.org/announce"
            ),
            ["udp://a.org:1337", "http://b.org/announce"]
        );
        assert!(trackers_of(None, "x.torrent").is_empty());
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
