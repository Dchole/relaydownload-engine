//! Web seeds (BEP 19): plain web servers that have the torrent's files.
//!
//! A web seed takes pieces from the same [`PieceTracker`] as peers do, under a made-up
//! peer address. To make up for the round trip of every request it takes a run of
//! neighbouring pieces at a time.
//!
//! [`PieceTracker`]: crate::piece_tracker::PieceTracker

use std::{
    collections::{HashMap, HashSet},
    net::{Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use librqbit_core::{constants::CHUNK_SIZE, lengths::ValidPieceIndex};
use parking_lot::Mutex;
use peer_binary_protocol::Piece;
use reqwest::{StatusCode, header};
use tracing::{debug, debug_span};
use url::Url;

use super::{TorrentStateLive, peer::stats::atomic::PeerCountersAtomic, write_to_disk};
use crate::{file_info::FileInfo, piece_tracker::AcquireResult, type_aliases::PeerHandle};

/// How many web seeds of a torrent to use, and connections to all of them together.
const MAX_WEB_SEEDS: usize = 4;
const MAX_CONNECTIONS: usize = 4;

/// How much to ask for at a time: what takes about `RUN_TIME`, within these limits.
const MIN_RUN: u64 = 1024 * 1024;
const FIRST_RUN: u64 = 4 * 1024 * 1024;
const MAX_RUN: u64 = 16 * 1024 * 1024;
const RUN_TIME: Duration = Duration::from_secs(8);

/// A server is left in the middle of a run when, after this long, another one that has
/// the file is known to be this many times faster.
const JUDGE_AFTER: Duration = Duration::from_secs(2);
const MUCH_FASTER: f64 = 4.0;

const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const MIN_RETRY: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(300);

pub(crate) struct WebSeed {
    url: Url,
    client: reqwest::Client,
    /// Connections it may use. Lowered when it says it's too busy.
    connections: AtomicU32,
    /// Pieces it can't give us: the file isn't there, or has changed.
    unusable: Mutex<HashSet<ValidPieceIndex>>,
    last_data: Mutex<Option<Instant>>,
    places: Mutex<Places>,
}

/// Where the server redirects us to. Following that every time can take as long as the
/// download, and some (the Internet Archive) pick one of several servers at random, of
/// which one can be many times faster than another.
#[derive(Default)]
struct Places {
    files: HashMap<PathBuf, FilePlaces>,
    /// Bytes per second of one connection, by host.
    speeds: HashMap<String, f64>,
}

#[derive(Default)]
struct FilePlaces {
    requests: u32,
    urls: Vec<Url>,
}

fn host_of(url: &Url) -> String {
    url.host_str().unwrap_or_default().to_owned()
}

impl Places {
    /// Where to get the file from. None: ask the web seed's own address, which is done a
    /// few times at first to learn of several servers, and now and then later.
    fn choose(&mut self, file: &Path) -> Option<Url> {
        let places = self.files.entry(file.to_owned()).or_default();
        places.requests += 1;
        if places.requests <= 3 || places.requests % 8 == 0 {
            return None;
        }
        // Those not tried yet come first.
        let speed = |u: &Url| self.speeds.get(&host_of(u)).copied().unwrap_or(f64::MAX);
        places
            .urls
            .iter()
            .max_by(|a, b| speed(a).total_cmp(&speed(b)))
            .cloned()
    }

    fn found(&mut self, file: &Path, url: &Url) {
        let urls = &mut self.files.entry(file.to_owned()).or_default().urls;
        if !urls.contains(url) && urls.len() < 8 {
            urls.push(url.clone());
        }
    }

    fn gone(&mut self, file: &Path, url: &Url) {
        if let Some(places) = self.files.get_mut(file) {
            places.urls.retain(|u| u != url);
        }
    }

    fn measured(&mut self, host: &str, speed: f64) {
        self.speeds
            .entry(host.to_owned())
            .and_modify(|s| *s = (*s + speed) / 2.0)
            .or_insert(speed);
    }

    fn much_faster_elsewhere(&self, file: &Path, host: &str, speed: f64) -> bool {
        self.files.get(file).is_some_and(|places| {
            places.urls.iter().map(host_of).any(|h| {
                h != host
                    && self
                        .speeds
                        .get(&h)
                        .is_some_and(|s| *s > speed * MUCH_FASTER)
            })
        })
    }

    fn best_speed(&self) -> Option<f64> {
        self.speeds.values().copied().max_by(f64::total_cmp)
    }
}

impl WebSeed {
    /// Has it sent anything lately?
    pub fn is_active(&self) -> bool {
        self.last_data
            .lock()
            .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
    }
}

/// Why a run ended early.
enum Failed {
    /// Try again later, after this long if the server said so.
    Later(anyhow::Error, Option<Duration>),
    Busy(Option<Duration>),
    /// Another server is much faster.
    Slow,
    /// This file is of no use.
    File(anyhow::Error, std::ops::Range<u32>),
}

impl TorrentStateLive {
    /// Web seeds sending data now.
    pub fn active_web_seeds(&self) -> usize {
        self.web_seeds.iter().filter(|s| s.is_active()).count()
    }

    pub(super) fn make_web_seeds(urls: &[Url], client: &reqwest::Client) -> Vec<Arc<WebSeed>> {
        let mut seen = HashSet::new();
        let urls: Vec<_> = urls
            .iter()
            .filter(|u| matches!(u.scheme(), "http" | "https") && seen.insert(*u))
            .take(MAX_WEB_SEEDS)
            .collect();
        #[allow(clippy::cast_possible_truncation)]
        let connections = (MAX_CONNECTIONS / urls.len().max(1)).max(1) as u32;
        urls.into_iter()
            .map(|url| {
                Arc::new(WebSeed {
                    url: url.clone(),
                    client: client.clone(),
                    connections: AtomicU32::new(connections),
                    unusable: Default::default(),
                    last_data: Default::default(),
                    places: Default::default(),
                })
            })
            .collect()
    }

    pub(super) fn start_web_seeds(self: &Arc<Self>) {
        for (i, seed) in (0u16..).zip(&self.web_seeds) {
            for n in 0..seed.connections.load(Ordering::Relaxed) {
                // 100::/64 is for discarding: no peer has such an address.
                let ip = Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, i, n as u16);
                let conn = Connection {
                    state: self.clone(),
                    seed: seed.clone(),
                    handle: SocketAddr::from((ip, 1)),
                    n,
                    counters: Default::default(),
                };
                self.spawn(
                    debug_span!(parent: self.shared.span.clone(), "web_seed", url = %seed.url, n),
                    format!("[{}]web_seed", self.shared.id),
                    conn.run(),
                );
            }
        }
    }
}

struct Connection {
    state: Arc<TorrentStateLive>,
    seed: Arc<WebSeed>,
    /// What pieces are reserved under.
    handle: PeerHandle,
    n: u32,
    counters: PeerCountersAtomic,
}

impl Connection {
    async fn run(self) -> crate::Result<()> {
        let mut retry = MIN_RETRY;
        // Not all at once: the first connection finds out if the server works.
        tokio::time::sleep(Duration::from_millis(500) * self.n).await;
        while self.n < self.seed.connections.load(Ordering::Relaxed) {
            let new_pieces = self.state.new_pieces_notify.notified();
            let run = self.acquire()?;
            if run.is_empty() {
                let _ = tokio::time::timeout(Duration::from_secs(5), new_pieces).await;
                continue;
            }
            let result = self.fetch(&run).await;
            self.release();
            let wait = match result {
                Ok(()) | Err(Failed::Slow) => {
                    retry = MIN_RETRY;
                    continue;
                }
                Err(Failed::File(e, pieces)) => {
                    debug!("web seed doesn't have pieces {pieces:?}: {e:#}");
                    let lengths = &self.state.lengths;
                    self.seed
                        .unusable
                        .lock()
                        .extend(pieces.filter_map(|p| lengths.validate_piece_index(p)));
                    continue;
                }
                Err(Failed::Busy(after)) => {
                    // The first connection stays, to try again later.
                    let _ = self.seed.connections.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| (c > 1).then(|| c - 1),
                    );
                    debug!("web seed is busy");
                    after
                }
                Err(Failed::Later(e, after)) => {
                    debug!("web seed error: {e:#}");
                    after
                }
            };
            tokio::time::sleep(wait.unwrap_or(retry).clamp(MIN_RETRY, MAX_RETRY)).await;
            retry = (retry * 2).min(MAX_RETRY);
        }
        Ok(())
    }

    /// Neighbouring pieces nobody is downloading, or one from a slow peer.
    fn acquire(&self) -> crate::Result<Vec<ValidPieceIndex>> {
        if self.state.is_finished_and_no_active_streams() {
            return Ok(Vec::new());
        }
        let unusable = self.seed.unusable.lock();
        let (run, stolen_from) = {
            let mut g = self.state.lock_write("web_seed_acquire");
            let locked = &mut **g;
            let left = locked.get_chunks()?.get_remaining_bytes();
            let piece = self.state.lengths.default_piece_length() as u64;
            // Smaller towards the end, the more so for a slow server, so that no one is
            // left waiting for it.
            let own = self.seed.places.lock().best_speed();
            let all: f64 = self
                .state
                .web_seeds
                .iter()
                .filter_map(|s| {
                    let n = s.connections.load(Ordering::Relaxed);
                    Some(s.places.lock().best_speed()? * f64::from(n))
                })
                .sum();
            let max = (run_bytes(left, own, all) / piece).clamp(1, 4096) as usize;
            let pieces = locked
                .pieces
                .as_mut()
                .ok_or(crate::Error::ChunkTrackerEmpty)?;
            match pieces.acquire_run(
                self.handle,
                self.counters.average_piece_download_time(),
                &locked.file_priorities,
                &self.state.metadata.file_infos,
                max,
                |p| !unusable.contains(&p),
                |p| {
                    self.state.per_piece_locks[p.get_usize()]
                        .try_write()
                        .is_some()
                },
            ) {
                (run, AcquireResult::Stolen { piece, from_peer }) => {
                    (run, Some((from_peer, piece)))
                }
                (run, _) => (run, None),
            }
        };
        if let Some((from, piece)) = stolen_from {
            self.state.peers.on_steal(from, self.handle, piece);
        }
        Ok(run)
    }

    fn release(&self) {
        let released = self
            .state
            .lock_write("web_seed_release")
            .get_pieces_mut()
            .map(|p| p.release_pieces_owned_by(self.handle))
            .unwrap_or(0);
        if released > 0 {
            self.state.new_pieces_notify.notify_waiters();
        }
    }

    async fn fetch(&self, run: &[ValidPieceIndex]) -> Result<(), Failed> {
        let (Some(first), Some(last)) = (run.first(), run.last()) else {
            return Ok(());
        };
        let lengths = &self.state.lengths;
        let start = lengths.piece_offset(*first);
        let end = lengths.piece_offset(*last) + lengths.piece_length(*last) as u64;
        let mut out = Chunks {
            conn: self,
            buf: Vec::with_capacity(CHUNK_SIZE as usize),
            pos: start,
        };
        let metadata = self.state.metadata.clone();
        for file in &metadata.file_infos {
            let from = start.max(file.offset_in_torrent);
            let to = end.min(file.offset_in_torrent + file.len);
            if from >= to {
                continue;
            }
            if file.attrs.padding {
                let zeros = [0u8; 4096];
                let mut left = to - from;
                while left > 0 {
                    let n = left.min(zeros.len() as u64) as usize;
                    if !out.add(&zeros[..n]).await? {
                        return Ok(());
                    }
                    left -= n as u64;
                }
                continue;
            }
            let range = from - file.offset_in_torrent..to - file.offset_in_torrent;
            if !self.fetch_file(file, range, &mut out).await? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Returns false when there's no point in going on: others took the pieces.
    async fn fetch_file(
        &self,
        file: &FileInfo,
        range: std::ops::Range<u64>,
        out: &mut Chunks<'_>,
    ) -> Result<bool, Failed> {
        let later = |e: anyhow::Error| Failed::Later(e, None);
        let no_use = |e: anyhow::Error| Failed::File(e, file.piece_range.clone());
        let name = &file.relative_filename;
        let moved = self.seed.places.lock().choose(name);
        let was_moved = moved.is_some();
        let url = match moved {
            Some(url) => url,
            None => self.file_url(file).map_err(no_use)?,
        };
        let request = self
            .seed
            .client
            .get(url.clone())
            .header(
                header::RANGE,
                format!("bytes={}-{}", range.start, range.end - 1),
            )
            // The server must not compress it: we count bytes of the file.
            .header(header::ACCEPT_ENCODING, "identity")
            .send();
        let response = tokio::time::timeout(REPLY_TIMEOUT, request)
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| Ok(r?));
        let usable = response
            .as_ref()
            .is_ok_and(|r| r.status().is_success() || r.status() == StatusCode::TOO_MANY_REQUESTS);
        if was_moved && !usable {
            // It may be somewhere else by now.
            self.seed.places.lock().gone(name, &url);
            return Err(later(anyhow::anyhow!("no longer at {url}")));
        }
        let mut response = response.map_err(later)?;
        if response.status().is_success() && *response.url() != url {
            self.seed.places.lock().found(name, response.url());
        }
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()?.trim().parse().ok())
            .map(Duration::from_secs);
        match status {
            StatusCode::PARTIAL_CONTENT => {
                let given = response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|v| parse_content_range(v.to_str().ok()?));
                match given {
                    Some((s, len)) if s == range.start && len.is_none_or(|l| l == file.len) => {}
                    other => {
                        return Err(no_use(anyhow::anyhow!(
                            "asked for {range:?} of {}, got {other:?}",
                            file.len
                        )));
                    }
                }
            }
            StatusCode::OK
                if range.start == 0 && response.content_length().is_none_or(|l| l == file.len) => {}
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                return Err(Failed::Busy(retry_after));
            }
            s if s.is_server_error() || s == StatusCode::REQUEST_TIMEOUT => {
                return Err(Failed::Later(anyhow::anyhow!("{s}"), retry_after));
            }
            s => return Err(no_use(anyhow::anyhow!("{s}"))),
        }

        let host = host_of(response.url());
        let started = Instant::now();
        let mut left = range.end - range.start;
        let speed = |left: u64| {
            (range.end - range.start - left) as f64 / started.elapsed().as_secs_f64().max(0.001)
        };
        let mut judged = false;
        while left > 0 {
            let data = tokio::time::timeout(REPLY_TIMEOUT, response.chunk())
                .await
                .map_err(|e| later(e.into()))?
                .map_err(|e| later(e.into()))?
                .ok_or_else(|| later(anyhow::anyhow!("the connection closed early")))?;
            #[allow(clippy::cast_possible_truncation)]
            let data = &data[..data.len().min(left as usize)];
            left -= data.len() as u64;
            *self.seed.last_data.lock() = Some(Instant::now());
            if !out.add(data).await? {
                return Ok(false);
            }
            if !judged && left > MIN_RUN && started.elapsed() > JUDGE_AFTER {
                judged = true;
                let speed = speed(left);
                let mut places = self.seed.places.lock();
                if places.much_faster_elsewhere(name, &host, speed) {
                    debug!("{host} is slow, using another server");
                    places.measured(&host, speed);
                    return Err(Failed::Slow);
                }
            }
        }
        // Short transfers say little about speed.
        if range.end - range.start >= MIN_RUN / 4 {
            self.seed.places.lock().measured(&host, speed(0));
        }
        Ok(true)
    }

    fn file_url(&self, file: &FileInfo) -> anyhow::Result<Url> {
        let info = self.state.metadata.info.info();
        let name = info
            .name
            .as_ref()
            .and_then(|n| std::str::from_utf8(n.as_ref()).ok());
        file_url(&self.seed.url, name, info.files.is_some(), file)
    }
}

/// How much to ask for, with `left` bytes to go. Speeds are in bytes per second: of this
/// connection, and of all web seeds together.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn run_bytes(left: u64, own: Option<f64>, all: f64) -> u64 {
    match own {
        Some(own) => {
            let run = ((own * RUN_TIME.as_secs_f64()) as u64).clamp(MIN_RUN, MAX_RUN);
            let share = left as f64 * (own / all.max(own)).min(0.5) / 2.0;
            run.min(share as u64)
        }
        None => FIRST_RUN.min(left / MAX_CONNECTIONS as u64),
    }
}

/// The address of a file: the web seed's own for a torrent with a single file, unless it
/// ends with a slash; else the torrent's name and the file's path are added.
fn file_url(
    base: &Url,
    name: Option<&str>,
    many_files: bool,
    file: &FileInfo,
) -> anyhow::Result<Url> {
    let mut url = base.clone();
    if !many_files && !url.path().ends_with('/') {
        return Ok(url);
    }
    let name = name.ok_or_else(|| anyhow::anyhow!("the torrent has no name"))?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("not a folder's address"))?;
        path.pop_if_empty().push(name);
        if many_files {
            for part in &file.relative_filename {
                path.push(
                    part.to_str()
                        .ok_or_else(|| anyhow::anyhow!("the file's name isn't text"))?,
                );
            }
        }
    }
    Ok(url)
}

/// "bytes 0-99/1234": where it starts, and the file's size if given.
fn parse_content_range(v: &str) -> Option<(u64, Option<u64>)> {
    let (range, len) = v.trim().strip_prefix("bytes")?.trim().split_once('/')?;
    let start = range.split_once('-')?.0.trim().parse().ok()?;
    Some((start, len.trim().parse().ok()))
}

/// Cuts what arrives into the torrent's chunks and stores them.
struct Chunks<'a> {
    conn: &'a Connection,
    buf: Vec<u8>,
    /// Where in the torrent `buf` starts.
    pos: u64,
}

impl Chunks<'_> {
    /// Returns false when none of the pieces is ours any more.
    async fn add(&mut self, mut data: &[u8]) -> Result<bool, Failed> {
        let state = &self.conn.state;
        let piece_len = state.lengths.default_piece_length() as u64;
        while !data.is_empty() {
            #[allow(clippy::cast_possible_truncation)]
            let index = state
                .lengths
                .validate_piece_index((self.pos / piece_len) as u32)
                .ok_or_else(|| Failed::Later(anyhow::anyhow!("bug: past the end"), None))?;
            #[allow(clippy::cast_possible_truncation)]
            let begin = (self.pos % piece_len) as u32;
            let size = CHUNK_SIZE.min(state.lengths.piece_length(index) - begin) as usize;
            let n = data.len().min(size - self.buf.len());
            self.buf.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.buf.len() < size {
                break;
            }
            let last_of_piece = begin + size as u32 == state.lengths.piece_length(index);
            self.store(index, begin).await?;
            self.pos += size as u64;
            self.buf.clear();
            if last_of_piece {
                let mut g = state.lock_write("web_seed_next_piece");
                let left = g
                    .get_pieces_mut()
                    .map(|p| p.restart_clock(self.conn.handle))
                    .unwrap_or(0);
                if left == 0 && !data.is_empty() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    async fn store(&self, index: ValidPieceIndex, begin: u32) -> Result<(), Failed> {
        let conn = self.conn;
        let state = &conn.state;
        let later = |e: anyhow::Error| Failed::Later(e, None);
        #[allow(clippy::cast_possible_truncation)]
        let len = self.buf.len() as u32;

        if let Some(len) = std::num::NonZeroU32::new(len) {
            let limited = async {
                state.ratelimits.prepare_for_download(len).await?;
                if let Some(session) = state.torrent().session.upgrade() {
                    session.ratelimits.prepare_for_download(len).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            limited.await.map_err(later)?;
        }

        let chunk = state
            .lengths
            .chunk_info_from_received_data(index, begin, len)
            .ok_or_else(|| later(anyhow::anyhow!("bug: not a chunk")))?;
        let wanted = state
            .lock_read("web_seed_wanted")
            .get_pieces()
            .map_err(|e| later(e.into()))?
            .should_request(conn.handle, &chunk);
        if wanted != Some(true) {
            return Ok(());
        }
        for counter in [
            &state.stats.fetched_bytes,
            &state.session_stats.counters.fetched_bytes,
        ] {
            counter.fetch_add(len as u64, Ordering::Relaxed);
        }
        let piece = Piece::from_data(index.get(), begin, &self.buf);
        let result = state
            .shared
            .spawner
            .block_in_place_with_semaphore(|| {
                write_to_disk(state, conn.handle, &conn.counters, &piece, &chunk)
            })
            .await;
        if let Err(e) = result {
            // The file isn't the one the torrent was made from. Others of its
            // pieces can still be good.
            debug!("piece {index} from a web seed is no good: {e:#}");
            conn.seed.unusable.lock().insert(index);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_urls() {
        let file = |p: &str| FileInfo {
            relative_filename: p.into(),
            offset_in_torrent: 0,
            piece_range: 0..1,
            attrs: Default::default(),
            len: 1,
        };
        let get = |base: &str, many, path: &str| {
            file_url(&base.parse().unwrap(), Some("My name"), many, &file(path))
                .unwrap()
                .to_string()
        };
        assert_eq!(
            get("http://a.org/x.iso", false, "My name"),
            "http://a.org/x.iso"
        );
        assert_eq!(
            get("http://a.org/d/", false, "My name"),
            "http://a.org/d/My%20name"
        );
        assert_eq!(
            get("http://a.org/d/", true, "b/c#1.txt"),
            "http://a.org/d/My%20name/b/c%231.txt"
        );
        assert_eq!(
            get("http://a.org/d", true, "c.txt"),
            "http://a.org/d/My%20name/c.txt"
        );
    }

    #[test]
    fn content_ranges() {
        assert_eq!(parse_content_range("bytes 5-9/100"), Some((5, Some(100))));
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((5, None)));
        assert_eq!(parse_content_range("bytes */100"), None);
    }

    #[test]
    fn run_sizes() {
        const M: u64 = 1024 * 1024;
        assert_eq!(run_bytes(400 * M, None, 0.0), FIRST_RUN);
        assert_eq!(run_bytes(400 * M, Some(2e7), 4e7), MAX_RUN);
        assert!(run_bytes(400 * M, Some(1e6), 4.2e7) < 8 * M);
        // 1 s left for the fast one: the slow one gets what it can do in that time.
        assert!(run_bytes(40 * M, Some(1e6), 4.2e7) < M);
        assert!(run_bytes(40 * M, Some(2e7), 4.2e7) > 9 * M);
    }

    #[test]
    fn fastest_place() {
        let file = Path::new("a/b.bin");
        let slow = Url::parse("https://slow.example/b.bin").unwrap();
        let fast = Url::parse("https://fast.example/b.bin").unwrap();
        let mut p = Places::default();
        // Asks the web seed itself a few times first.
        assert!((0..3).all(|_| p.choose(file).is_none()));
        // It doesn't redirect: nowhere else to go.
        assert_eq!(p.choose(file), None);
        p.found(file, &slow);
        p.measured("slow.example", 1e6);
        assert_eq!(p.choose(file), Some(slow.clone()));
        assert!(!p.much_faster_elsewhere(file, "slow.example", 1e6));
        // A new one is tried, and kept if it's faster.
        p.found(file, &fast);
        assert_eq!(p.choose(file), Some(fast.clone()));
        p.measured("fast.example", 2e7);
        assert_eq!(p.choose(file), Some(fast.clone()));
        assert!(p.much_faster_elsewhere(file, "slow.example", 1e6));
        assert!(!p.much_faster_elsewhere(file, "fast.example", 2e7));
        // The 8th request asks again.
        assert_eq!(p.choose(file), None);
        p.gone(file, &fast);
        assert_eq!(p.choose(file), Some(slow));
    }
}
