//! Running a download: segmented over many connections and sources, or a
//! single stream.
//!
//! In a segmented download every source (mirror) has its own connections.
//! A controller ticks a few times a second: it tunes each source's
//! connection count (optional), starts connections where some are missing,
//! publishes progress and checkpoints the resume file. Connections claim
//! segments from a shared [`Schedule`]; a source that keeps failing, or keeps
//! sending damaged pieces, is dropped and its connections move to the others.

use crate::auth::redact;
use crate::early::{Early, Parts};
use crate::error::{Error, Result};
use crate::fileio::write_at;
use crate::limit::SpeedLimit;
use crate::probe::parse_content_range;
use crate::schedule::Schedule;
use crate::servers::{Place, Room, ServerLimits, Share, STILL_COUNTED};
use crate::sources::Target;
use crate::space::{on_disk, Claim};
use crate::state;
use crate::tuning::Tuner;
use crate::verify::{hash_range, Pieces};
use futures_util::StreamExt;
use reqwest::{header, Client, StatusCode};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// A piece that fails its hash check this many times ends the download.
const MAX_PIECE_FAILURES: u32 = 5;
/// Failures in a row before a source is dropped (if others are left).
const SOURCE_MAX_FAILURES: u32 = 3;
/// Bytes a connection must deliver before being cut for the cut not to count
/// as a failure.
const USEFUL_BEFORE_CUT: u64 = 1024 * 1024;
/// Bounds of the gap between new requests to a server that answers 429
/// ("too many requests"): many limit how often requests come, so retrying
/// each on its own clock only keeps the server saying no.
const MIN_REQUEST_GAP: Duration = Duration::from_millis(250);
const MAX_REQUEST_GAP: Duration = Duration::from_secs(16);
/// Damaged pieces blamed on a source before it is dropped. A piece made of
/// data from several sources spreads the blame over all of them, so a good
/// source that shares pieces with a bad one is not dropped with it.
const SOURCE_MAX_BAD_PIECES: f64 = 3.0;
/// How often the controller runs.
const TICK: Duration = Duration::from_millis(200);
/// The same while a server's first connections are being answered.
const OPENING_TICK: Duration = Duration::from_millis(40);
/// Connections a server gets at first. When all are accepted it gets twice as
/// many, and so on: a server that limits connections may block an address
/// after a few refusals, and a program can't tell its limit beforehand.
const FIRST_WAVE: usize = 4;
/// From this size on, a server's first connections ask for all the missing
/// data after their place. Some of what is on its way when they stop earlier is
/// wasted, which would be much of a small file.
const LARGE: u64 = 1024 * 1024;
/// Seconds to wait for the last of a wave before opening the next.
const WAVE_WAIT: f64 = 0.5;
/// Seconds without any answer, not even a refusal, before the next wave is
/// opened regardless: some servers just take long to answer.
const SLOW_ANSWER: f64 = 1.0;
/// Before more than half of the usual most are opened, how fast it is with
/// those is measured for this many seconds, if at least so much is missing:
/// when twice as many are twice as fast, still more may help.
const COMPARE: f64 = 0.25;
const COMPARE_FROM: u64 = 32 * 1024 * 1024;
/// It stops early, after this many seconds, when all of the usual ones would
/// finish the download within so many: too soon for more to help.
const COMPARE_FIRST: f64 = 0.08;
const COMPARE_LEFT: f64 = 2.5;
/// A server that goes silent this many seconds after it got more connections
/// than ever does so because of them.
const TOO_MANY_WITHIN: f64 = 2.0;
/// The most connections for a server that went silent on us.
const WARY_MAX: usize = 8;
/// Seconds after a refusal (HTTP 429) before one more connection is tried,
/// to learn whether it was about their number or about how fast they came.
const TRIAL_AFTER: f64 = 3.0;
/// With fewer connections than this, one refused trial proves little: the
/// next ones follow after pauses twice as long each time. There is much to
/// gain too, so the first one comes sooner, and closer to the end…
const FEW: usize = 3;
const TRIAL_AFTER_FEW: f64 = 1.0;
const TRIAL_LEFT_FEW: f64 = 3.0;
/// …until this many were refused.
const TRIALS_MAX: u32 = 4;
/// No such trial when the download needs only this many seconds more.
const TRIAL_LEFT: f64 = 6.0;
/// With a server that answered 429, a part that has a connection already is
/// divided only this many seconds later, and if it needs this many more:
/// some limit how many requests they get, too.
const SPLIT_AFTER: f64 = 3.0;
const SPLIT_LEFT: f64 = 2.0;
/// So many refusals below what it served before show that it does. Then no
/// part is divided any more.
const RATIONED: u32 = 2;
/// A server that goes silent within this many seconds of a refusal did so
/// because of it, so it is asked for no more than it served.
const BLOCKED_WITHIN: f64 = 30.0;
/// A connection silent for this long is replaced while others receive data
/// ([`Options::read_timeout`] if that is less). Doubled with each try, for
/// servers that really take that long.
const SILENT: Duration = Duration::from_secs(5);
/// The same when nothing else arrives either.
const SILENT_ALONE: Duration = Duration::from_secs(10);
/// How often a connection waiting for data checks whether it's still needed.
const LOOK_UP: Duration = Duration::from_millis(100);
/// Connections in a row a server leaves unanswered, while others still
/// receive data, before it is asked for no more than those.
const UNANSWERED_MAX: u32 = 3;

#[derive(Debug, Clone)]
pub struct Options {
    /// Connections per source. With `auto_connections`, the number each
    /// source starts with.
    pub connections: usize,
    /// Tune each source's connection count while downloading: more while
    /// that adds speed, fewer while fewer keep the same speed.
    pub auto_connections: bool,
    /// Most connections to one source when tuning automatically. More than
    /// `connections` are only opened where the speed grows with each one.
    pub max_per_source: usize,
    /// Most connections in total, over all sources.
    pub max_connections: usize,
    /// The longest wait for data before a connection is tried again; most are
    /// tried again sooner, after 5 or 10 seconds.
    pub read_timeout: Duration,
    /// Don't split a segment into halves smaller than this.
    pub min_split: u64,
    /// Retries per connection before it hands its segment back. With other
    /// connections still receiving data, it then stands down; otherwise it
    /// keeps trying, every 10 seconds at most.
    pub max_retries: u32,
    /// How long to keep trying through network trouble (dropped
    /// connections, timeouts, a busy or failing server) while no data at
    /// all arrives, before the download fails. Errors that waiting can't
    /// fix, such as a missing file, fail it at once.
    pub patience: Duration,
    /// How often progress is saved for resuming.
    pub checkpoint_every: Duration,
    /// Gap between opening the first connections. Opening dozens in the same
    /// instant can overflow a small server's accept queue, which drops the
    /// excess and makes them retry a whole second later.
    pub connect_stagger: Duration,
    /// Where to report [`Event`]s, if anywhere.
    pub events: Option<mpsc::UnboundedSender<Event>>,
    /// A speed limit, possibly shared with other downloads.
    pub limit: Option<Arc<SpeedLimit>>,
    /// What is known about how many connections servers take, kept up to
    /// date with what this download finds out. With `auto_connections` it
    /// stays within those limits from the start.
    pub servers: Option<Arc<ServerLimits>>,
    /// Lets the file be read while it's downloaded; what is waited for there
    /// is fetched first.
    pub early: Option<Arc<Early>>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            connections: 16,
            auto_connections: true,
            max_per_source: 32,
            max_connections: 32,
            read_timeout: Duration::from_secs(30),
            min_split: 512 * 1024,
            max_retries: 5,
            patience: Duration::from_secs(5 * 60),
            checkpoint_every: Duration::from_secs(1),
            connect_stagger: Duration::from_millis(5),
            events: None,
            limit: None,
            servers: None,
            early: None,
        }
    }
}

/// Something worth telling the user about while downloading.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A piece failed its hash check and will be fetched again.
    PieceFailed { index: usize, sources: Vec<String> },
    /// A source is no longer used; its connections moved to the others.
    SourceDropped { url: String, reason: String },
    /// A source refused connections (HTTP 429/503); it gets at most `limit`.
    ConnectionLimit { url: String, limit: usize },
    /// What happened to a source's connections, in detail: to find out why
    /// a server is slow or stops answering.
    Connections {
        url: String,
        /// Since the download started.
        at: Duration,
        /// Connections receiving data at that moment.
        receiving: usize,
        what: ConnectionNews,
    },
    /// Automatic tuning changed a source's connection count.
    Tuned {
        url: String,
        /// Since the download started.
        at: Duration,
        from: usize,
        to: usize,
        /// Bytes/s from this source at `from` connections.
        speed: f64,
        reason: &'static str,
    },
}

/// See [`Event::Connections`].
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionNews {
    /// The server takes no more than this many, as is known from before.
    Remembered(usize),
    /// This many are for this download: others use the server too, or did
    /// until now.
    Share(usize),
    /// Up to this many are opened, at the start or because the server
    /// accepted the ones before.
    Opening(usize),
    /// The server refused one, with this HTTP status (429 or 503).
    Refused(u16),
    /// Some time after a refusal, this many more are tried.
    TryingMore(usize),
    /// The server accepted those.
    MoreAccepted,
    /// The server left one without any answer for this long.
    Unanswered(Duration),
    /// One failed, for this reason: it was cut off, fell silent, or couldn't
    /// be made.
    Failed(String),
    /// Nothing arrives any more: a single one keeps trying.
    AllSilent,
    /// Data arrives again after that.
    Back,
}

/// How one source is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceStatus {
    pub url: String,
    /// Bytes received from it in this session.
    pub downloaded: u64,
    pub connections: usize,
    pub peak_connections: usize,
    /// The connection limit it signalled with HTTP 429/503, if any.
    pub limit: Option<usize>,
    /// Damaged pieces it contributed to.
    pub bad_pieces: u32,
    /// Why it is no longer used, if it was dropped.
    pub dropped: Option<String>,
}

/// A snapshot published a few times a second while downloading.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    /// Bytes on disk, including any from an earlier, resumed session.
    pub downloaded: u64,
    pub total: Option<u64>,
    pub active_connections: usize,
    /// Bytes that were already on disk when this session started.
    pub resumed_from: u64,
    /// Pieces that failed their hash check and were fetched again.
    pub pieces_repaired: usize,
    pub pieces_verified: usize,
    /// 0 without piece hashes.
    pub pieces_total: usize,
    pub sources: Vec<SourceStatus>,
    /// Nothing has arrived for a while and the connections are trying
    /// again: the last error, in a few words ("the connection was lost",
    /// "the server is busy (HTTP 503)"…).
    pub retrying: Option<String>,
}

#[derive(Debug)]
pub struct Summary {
    pub path: PathBuf,
    /// Bytes fetched in this session (excludes resumed bytes).
    pub transferred: u64,
    pub elapsed: Duration,
    pub resumed_from: u64,
    pub segmented: bool,
    /// The file was checked against the target's checksums.
    pub verified: bool,
    pub pieces_repaired: usize,
    pub sources: Vec<SourceStatus>,
}

#[derive(Debug)]
pub enum Outcome {
    Completed(Summary),
    /// Cancelled. `resumable` is false when the server can't resume, so a
    /// retry starts over.
    Paused {
        resumable: bool,
    },
}

/// Download `target` to `out`. Cancel `cancel` to pause; progress snapshots
/// go to `progress`. Calling again after a pause resumes.
pub async fn download(
    client: &Client,
    target: &Target,
    out: &Path,
    opts: &Options,
    cancel: CancellationToken,
    progress: watch::Sender<Progress>,
) -> Result<Outcome> {
    let file = &target.file;
    let many = opts.auto_connections || opts.connections > 1 || target.sources.len() > 1;
    match file.size {
        Some(size) if size > 0 && file.ranges && many => {
            segmented(client, target, size, out, opts, cancel, progress).await
        }
        _ => single_stream(client, target, out, opts, cancel, progress).await,
    }
}

/// Wait while other downloads use all the connections the server takes, if
/// that is known. None when cancelled meanwhile.
async fn wait_for_place(
    target: &Target,
    size: u64,
    out: &Path,
    opts: &Options,
    cancel: &CancellationToken,
    progress: &watch::Sender<Progress>,
) -> Option<Option<Room>> {
    let (Some(servers), true) = (&opts.servers, opts.auto_connections) else {
        return Some(None);
    };
    let url = match target.sources.as_slice() {
        [] => &target.file.url,
        [one] => one,
        _ => return Some(None), // there are other servers
    };
    if servers.full(url) {
        let state_path = with_suffix(out, ".dmstate");
        let pieces = target.checksums.pieces.as_ref();
        let missing = state::load(&state_path, size, &target.file.validator, pieces)
            .map_or(size, |s| {
                s.segments.iter().map(|(from, to)| to - from).sum()
            });
        progress.send_replace(Progress {
            downloaded: size.saturating_sub(missing),
            total: Some(size),
            retrying: Some("waiting for other downloads from this server".into()),
            ..Progress::default()
        });
    }
    tokio::select! {
        room = servers.make_room_for(url, FIRST_WAVE) => Some(Some(room)),
        _ = cancel.cancelled() => None,
    }
}

fn folder_of(file: &Path) -> &Path {
    let folder = file.parent().filter(|p| !p.as_os_str().is_empty());
    folder.unwrap_or(Path::new("."))
}

pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = OsString::from(path.as_os_str());
    s.push(suffix);
    PathBuf::from(s)
}

fn emit(opts: &Options, mut event: Event) {
    if let Some(tx) = &opts.events {
        // Never show a login that is part of a URL.
        match &mut event {
            Event::PieceFailed { sources, .. } => {
                sources.iter_mut().for_each(|u| *u = redact(u));
            }
            Event::SourceDropped { url, .. }
            | Event::ConnectionLimit { url, .. }
            | Event::Connections { url, .. }
            | Event::Tuned { url, .. } => *url = redact(url),
        }
        let _ = tx.send(event);
    }
}

// --------------------------------------------------------------------------
// Bookkeeping, all behind one lock
// --------------------------------------------------------------------------

struct PieceBook {
    pieces: Pieces,
    /// Bytes of each piece on disk; a piece is hashed when this reaches its size.
    written: Vec<u64>,
    verified: Vec<bool>,
    failures: Vec<u32>,
    /// Sources whose data is in each piece (since it was last checked).
    from: Vec<Vec<usize>>,
}

impl PieceBook {
    fn new(pieces: Pieces, size: u64, missing: &[(u64, u64)], verified: Vec<bool>) -> Self {
        let count = pieces.count();
        let mut written: Vec<u64> = (0..count)
            .map(|i| {
                let (s, e) = pieces.bounds(i, size);
                e - s
            })
            .collect();
        for &(p, e) in missing {
            for i in pieces.overlapping(p, e) {
                let (s, pe) = pieces.bounds(i, size);
                written[i] -= pe.min(e) - s.max(p);
            }
        }
        PieceBook {
            pieces,
            written,
            verified,
            failures: vec![0; count],
            from: vec![Vec::new(); count],
        }
    }

    /// Record bytes `[start, end)` from `source` as written; returns the
    /// pieces this completed.
    fn wrote(&mut self, start: u64, end: u64, size: u64, source: usize) -> Vec<usize> {
        let mut complete = Vec::new();
        for i in self.pieces.overlapping(start, end) {
            let (s, e) = self.pieces.bounds(i, size);
            self.written[i] += e.min(end) - s.max(start);
            if !self.from[i].contains(&source) {
                self.from[i].push(source);
            }
            if self.written[i] == e - s {
                complete.push(i);
            }
        }
        complete
    }

    /// Pieces fully on disk whose hash has not been checked yet.
    fn unchecked(&self, size: u64) -> Vec<usize> {
        (0..self.pieces.count())
            .filter(|&i| {
                let (s, e) = self.pieces.bounds(i, size);
                !self.verified[i] && self.written[i] == e - s
            })
            .collect()
    }
}

/// One source (mirror) of the file.
struct Src {
    url: String,
    bytes: u64,
    /// Failed requests in a row.
    failures: u32,
    dropped: Option<String>,
    /// Live connections using this source.
    workers: usize,
    /// How many it should have.
    want: usize,
    peak: usize,
    /// When there were more of them than ever before.
    peak_at: f64,
    /// The time and the bytes when measuring its speed with half of the usual
    /// connections began, and what came out: how many there were, and bytes/s.
    compare_from: Option<(f64, u64)>,
    comparing: bool,
    half: Option<(usize, f64)>,
    /// The count to start with, or in fixed mode to keep.
    requested: usize,
    /// Only the first few connections are open; the rest wait for them to be
    /// answered.
    opening: bool,
    /// When the last of them were opened.
    wave_at: f64,
    /// It stopped answering altogether: a single connection keeps trying
    /// until more arrives.
    quiet: Option<Quiet>,
    /// The most connections it gets since it went silent on us.
    wary: usize,
    /// Connections it left unanswered in a row.
    unanswered: u32,
    /// Connection limit learned from 429/503 replies.
    ceiling: Option<usize>,
    /// It is certain: one more connection by itself was refused too, or the
    /// server says it is full (503).
    ceiling_sure: bool,
    /// It comes from what was known before, not from a refusal just now.
    ceiling_known: bool,
    /// The limit the user was told about.
    told: Option<usize>,
    /// When it last refused a connection.
    refused_at: Option<f64>,
    /// It answered 429, so it may limit how many requests it gets.
    counts_requests: bool,
    /// Refusals (429) with fewer connections than it served before: it does
    /// limit requests.
    refused_below: u32,
    /// Where limits are remembered, what was last noted there, and the last
    /// share of the server's connections that came from there.
    place: Option<Place>,
    noted: Option<(usize, bool)>,
    share: Option<Share>,
    /// Requests sent and not answered yet.
    asked: usize,
    /// Extra connections being tried above an uncertain limit (0: none), how
    /// many to try next, and when.
    trial: usize,
    next_trial: usize,
    trials_refused: u32,
    trial_at: f64,
    /// Connections currently receiving data, and the most there have been.
    streaming: usize,
    max_streaming: usize,
    tuner: Tuner,
    /// Speed of one of its connections (bytes/s, smoothed; 0 until known),
    /// and the byte count and time it was last worked out from.
    conn_rate: f64,
    rate_bytes: u64,
    rate_at: f64,
    /// Time to leave between new requests, after 429 replies said they came
    /// too fast (zero until then), and when the last one went.
    request_gap: Duration,
    last_request: Option<Instant>,
    /// When the gap last grew: replies to requests sent before then were
    /// already counted.
    gap_raised: Option<Instant>,
    bad_pieces: u32,
    blame: f64,
}

impl Src {
    /// Zero, taking the turn, if a new request may go now; otherwise how
    /// long until it may (ask again then: the gap may have changed).
    fn request_turn(&mut self) -> Duration {
        let now = Instant::now();
        let due = self.last_request.map_or(now, |t| t + self.request_gap);
        if due > now {
            return due - now;
        }
        self.last_request = Some(now);
        Duration::ZERO
    }

    /// A request sent at `sent` was turned away for coming too fast: space
    /// them out more. A burst of refusals counts once, as one reply would.
    fn too_fast(&mut self, sent: Instant) {
        let now = Instant::now();
        self.counts_requests = true;
        if self.gap_raised.is_none_or(|t| sent >= t) {
            self.request_gap = (self.request_gap * 2).clamp(MIN_REQUEST_GAP, MAX_REQUEST_GAP);
            self.gap_raised = Some(now);
        }
        self.last_request = Some(self.last_request.map_or(now, |t| t.max(now)));
    }

    /// A request was let through: the gap can shrink again. Only a little,
    /// and not to nothing, while more connections are being tried after a
    /// refusal: half the gap would often be too fast again.
    fn accepted(&mut self) {
        if self.trial > 0 {
            self.request_gap = self.request_gap.mul_f64(0.85).max(MIN_REQUEST_GAP);
            return;
        }
        self.request_gap /= 2;
        if self.request_gap < MIN_REQUEST_GAP / 4 {
            self.request_gap = Duration::ZERO;
        }
    }

    /// Whether its next connections may be opened: before the last of the
    /// usual ones, how fast it is with half of them is measured, if finding
    /// out whether still more help is worth it.
    fn compared(&mut self, now: f64, left: u64, opts: &Options) -> bool {
        let last = self.want * 2 >= self.requested && opts.max_per_source > self.requested;
        if !last || self.half.is_some() || self.max_streaming < self.want || left < COMPARE_FROM {
            return true;
        }
        let Some((since, bytes)) = self.compare_from else {
            if self.bytes > 0 {
                self.compare_from = Some((now, self.bytes));
            }
            return false;
        };
        let rate = (self.bytes - bytes) as f64 / (now - since).max(0.001);
        if now - since >= COMPARE_FIRST && !self.comparing {
            self.comparing = true; // decided once, or the wait was for nothing
            return (left as f64) < 2.0 * rate * COMPARE_LEFT;
        }
        if now - since < COMPARE {
            return false;
        }
        self.half = (rate > 0.0).then_some((self.want, rate));
        true
    }

    fn new(url: String) -> Self {
        Src {
            url,
            bytes: 0,
            failures: 0,
            dropped: None,
            workers: 0,
            want: 0,
            peak: 0,
            peak_at: 0.0,
            compare_from: None,
            comparing: false,
            half: None,
            requested: 0,
            opening: false,
            wave_at: 0.0,
            quiet: None,
            wary: usize::MAX,
            unanswered: 0,
            ceiling: None,
            ceiling_sure: false,
            ceiling_known: false,
            told: None,
            refused_at: None,
            counts_requests: false,
            refused_below: 0,
            place: None,
            noted: None,
            share: None,
            asked: 0,
            trial: 0,
            next_trial: 1,
            trials_refused: 0,
            trial_at: 0.0,
            streaming: 0,
            max_streaming: 0,
            tuner: Tuner::new(0.0, usize::MAX),
            conn_rate: 0.0,
            rate_bytes: 0,
            rate_at: 0.0,
            request_gap: Duration::ZERO,
            last_request: None,
            gap_raised: None,
            bad_pieces: 0,
            blame: 0.0,
        }
    }

    fn status(&self) -> SourceStatus {
        SourceStatus {
            url: redact(&self.url),
            downloaded: self.bytes,
            connections: self.workers,
            peak_connections: self.peak,
            limit: self.ceiling.filter(|_| self.ceiling_sure),
            bad_pieces: self.bad_pieces,
            dropped: self.dropped.clone(),
        }
    }
}

/// A source that stopped answering.
#[derive(Clone, Copy)]
struct Quiet {
    /// What it had sent until then.
    bytes: u64,
    /// Connections couldn't even be tried, or were turned down: the network
    /// here is gone, or the server restarts. It isn't ignoring us.
    outage: bool,
    /// It began right after more connections than ever were opened.
    too_many: bool,
}

struct Book {
    schedule: Schedule,
    pieces: Option<PieceBook>,
    sources: Vec<Src>,
    next_worker: usize,
}

impl Book {
    /// Tell what happened to source `i`'s connections.
    fn tell(&self, i: usize, now: f64, what: ConnectionNews, opts: &Options) {
        if opts.events.is_some() {
            let s = &self.sources[i];
            emit(
                opts,
                Event::Connections {
                    url: s.url.clone(),
                    at: Duration::from_secs_f64(now),
                    receiving: s.streaming,
                    what,
                },
            );
        }
    }

    fn alive(&self, i: usize) -> bool {
        self.sources[i].dropped.is_none()
    }

    /// The live source with the fewest connections, not in `exclude`.
    fn best_source(&self, exclude: &[usize]) -> Option<usize> {
        (0..self.sources.len())
            .filter(|&i| self.alive(i) && !exclude.contains(&i))
            .min_by_key(|&i| self.sources[i].workers)
    }

    fn move_worker(&mut self, from: usize, to: usize) -> usize {
        self.sources[from].workers -= 1;
        let s = &mut self.sources[to];
        s.workers += 1;
        s.peak = s.peak.max(s.workers);
        to
    }

    /// Stop using source `i`, unless it is the last one.
    fn drop_source(&mut self, i: usize, reason: String, opts: &Options) {
        let others = (0..self.sources.len()).any(|j| j != i && self.alive(j));
        if self.alive(i) && others {
            emit(
                opts,
                Event::SourceDropped {
                    url: self.sources[i].url.clone(),
                    reason: reason.clone(),
                },
            );
            self.sources[i].dropped = Some(reason);
        }
    }

    /// If source `i` has more connections than it should, count one out.
    fn try_retire(&mut self, i: usize) -> bool {
        let s = &mut self.sources[i];
        if s.workers > s.want && s.dropped.is_none() {
            s.workers -= 1;
            return true;
        }
        false
    }

    /// Find `worker` something to do: a segment, and the source to fetch it
    /// from. The worker moves to another source if its own was dropped or
    /// already sent damaged data for the range.
    ///
    /// `src` is where the worker is counted, so it changes with a move even
    /// when there is nothing to do.
    fn claim(&mut self, worker: usize, src: &mut usize, now: f64) -> Option<usize> {
        if !self.alive(*src) {
            if let Some(alt) = self.best_source(&[]) {
                *src = self.move_worker(*src, alt);
            }
        }
        let rates: Vec<f64> = self.sources.iter().map(|s| s.conn_rate).collect();
        // Splitting a segment costs a request, which a server that says
        // they come too fast would rather not get.
        let s = &self.sources[*src];
        let split = match s.refused_at {
            _ if s.refused_below >= RATIONED => None,
            _ if s.trial > 0 => Some(0.0),
            Some(refused) if s.counts_requests && s.ceiling.is_some() => {
                (now - refused >= SPLIT_AFTER).then_some(SPLIT_LEFT)
            }
            _ => s.request_gap.is_zero().then_some(0.0),
        };
        let rate = |i: usize| rates.get(i).copied().unwrap_or(0.0);
        let seg = self.schedule.claim_by(worker, *src, rate, split, now)?;
        if self.schedule.get(seg).avoid.contains(src) {
            let avoid = self.schedule.get(seg).avoid.clone();
            // If every source is suspect, try this one again anyway.
            if let Some(alt) = self.best_source(&avoid) {
                *src = self.move_worker(*src, alt);
            }
        }
        Some(seg)
    }

    /// Most connections source `i` may have right now.
    fn cap(&self, i: usize, opts: &Options) -> usize {
        let cap = self.room(i, opts);
        cap.min(self.sources[i].ceiling.unwrap_or(usize::MAX))
            .max(1)
    }

    /// The same, leaving aside the limit it signalled.
    fn room(&self, i: usize, opts: &Options) -> usize {
        if !opts.auto_connections {
            return self.sources[i].requested;
        }
        let others: usize = (0..self.sources.len())
            .filter(|&j| j != i && self.alive(j))
            .map(|j| self.sources[j].want)
            .sum();
        let share = self.sources[i].share.filter(|s| s.sure);
        opts.max_per_source
            .min(opts.max_connections.saturating_sub(others))
            .min(self.sources[i].wary)
            .min(share.map_or(usize::MAX, |s| s.connections))
            .max(1)
    }

    fn fit_to_ceiling(&mut self, i: usize, opts: &Options) {
        let s = &mut self.sources[i];
        if let Some(c) = s.ceiling {
            s.want = if opts.auto_connections {
                s.want.min(c)
            } else {
                s.requested.min(c)
            };
        }
    }

    /// A 429/503 reply from source `i`. Its limit is at least the number of
    /// connections it has served at once; a refusal below that is a busy
    /// moment, not a limit. Requests still on their way may well be accepted:
    /// they count until they are refused too. 429 may also be about how fast requests come, so
    /// that limit is tried again later, carefully (`follow_answers`).
    /// Returns whether this connection should stand down.
    fn on_busy(&mut self, i: usize, code: u16, now: f64, opts: &Options) -> bool {
        self.tell(i, now, ConnectionNews::Refused(code), opts);
        let s = &mut self.sources[i];
        let limit = s.max_streaming.max(s.streaming + s.asked).max(1);
        if s.trial == 1 && s.streaming >= s.max_streaming.max(1) {
            s.trials_refused += 1;
        }
        // Below a limit known from before it's a bad moment, such as a
        // connection of the last download that the server still counts.
        let known = std::mem::take(&mut s.ceiling_known);
        if known {
            s.ceiling_sure = false;
        }
        s.refused_at = Some(now);
        if code == 429 && s.streaming + s.asked < s.max_streaming {
            s.refused_below += 1;
        }
        if (code == 503 && !known) || s.trials_refused >= if limit < FEW { TRIALS_MAX } else { 1 } {
            s.ceiling_sure = true;
        }
        s.ceiling = Some(limit);
        s.opening = false;
        s.trial = 0;
        s.next_trial = 1;
        let after = if limit < FEW {
            TRIAL_AFTER_FEW
        } else {
            TRIAL_AFTER
        };
        s.trial_at = now + after * f64::from(1u32 << s.trials_refused.min(TRIALS_MAX));
        self.fit_to_ceiling(i, opts);
        let s = &self.sources[i];
        s.workers > s.want
    }

    /// See whether source `i` takes more connections than it did when it
    /// refused some: one more, then twice as many each time that works.
    fn try_more(&mut self, i: usize, now: f64, left: f64, opts: &Options) {
        let room = self.room(i, opts);
        let s = &mut self.sources[i];
        let Some(limit) = s.ceiling.filter(|_| !s.ceiling_sure) else {
            return;
        };
        if s.trial > 0 {
            if s.max_streaming < limit {
                return; // not answered yet
            }
            s.next_trial = s.trial * 2;
            s.trials_refused = 0;
            s.trial = 0;
            s.trial_at = now;
            self.tell(i, now, ConnectionNews::MoreAccepted, opts);
        }
        let s = &mut self.sources[i];
        let enough = if limit < FEW {
            TRIAL_LEFT_FEW
        } else {
            TRIAL_LEFT
        };
        if limit >= room {
            // It was only about their pace, or as many as were known before.
            s.ceiling = s.share.filter(|s| s.sure).map(|_| limit);
            s.ceiling_sure = s.ceiling.is_some();
            s.tuner = Tuner::new(now, s.requested);
        } else if now >= s.trial_at && s.streaming >= limit && left > enough {
            s.trial = s.next_trial.min(room - limit);
            s.request_gap = s.request_gap.max(MIN_REQUEST_GAP);
            s.ceiling = Some(limit + s.trial);
            s.want = limit + s.trial;
            let more = s.trial;
            self.tell(i, now, ConnectionNews::TryingMore(more), opts);
        }
    }

    /// Source `i` left a connection unanswered while others receive data.
    /// After a few of those it gets no more than it serves now, for a while:
    /// more attempts would only look like an attack. Returns whether this
    /// connection should stand down.
    fn on_unanswered(&mut self, i: usize, now: f64, opts: &Options) -> bool {
        let s = &mut self.sources[i];
        s.unanswered += 1;
        if s.unanswered >= UNANSWERED_MAX && s.streaming > 0 && opts.auto_connections {
            s.unanswered = 0;
            s.opening = false;
            s.want = s.want.min(s.streaming);
            s.tuner.hold(now, s.want);
        }
        s.workers > s.want
    }

    /// Nothing arrives any more: one connection keeps trying source `i`, and
    /// the others hang up. Returns whether this one should.
    /// `last` is when data arrived last.
    fn go_quiet(&mut self, i: usize, err: &Error, now: f64, last: f64, opts: &Options) -> bool {
        if self.sources[i].quiet.is_none() {
            self.tell(i, now, ConnectionNews::AllSilent, opts);
        }
        let s = &mut self.sources[i];
        let outage = matches!(err, Error::Http(e) if e.is_connect() && !e.is_timeout());
        let q = s.quiet.get_or_insert(Quiet {
            bytes: s.bytes,
            outage,
            too_many: s.max_streaming > 0
                && s.peak > FIRST_WAVE
                && last <= s.peak_at + TOO_MANY_WITHIN,
        });
        q.outage |= outage;
        s.opening = false;
        s.want = 1;
        if let (Some(refused), Some(limit)) = (s.refused_at, s.ceiling) {
            if !outage && now - refused <= BLOCKED_WITHIN {
                s.ceiling = Some((limit - s.trial.min(limit)).max(1));
                s.ceiling_sure = true;
                s.trial = 0;
            }
        }
        s.workers > s.want
    }

    /// Remember what source `i`'s server just showed about its limit, and
    /// follow what others found out: earlier downloads, or those using it
    /// at the same time.
    fn follow_known(&mut self, i: usize, now: f64, opts: &Options) {
        let s = &mut self.sources[i];
        let Some(place) = &s.place else { return };
        if s.refused_at.is_some() && s.trial == 0 && (s.asked == 0 || s.ceiling_sure) {
            let found = s.ceiling.map(|limit| (limit, s.ceiling_sure));
            if found != s.noted {
                s.noted = found;
                match found {
                    // Not more than it really served: it may serve others.
                    Some((limit, sure)) => {
                        place.learn(limit.min(s.max_streaming), s.streaming, sure)
                    }
                    None => place.forget(),
                }
            }
        }
        if s.refused_below >= RATIONED {
            place.counts_requests();
        }
        let share = place.share();
        if !opts.auto_connections || share == s.share {
            return;
        }
        if let (Some(new), Some(old)) = (share, s.ceiling) {
            // The others' connections have to be gone first.
            if new.connections > old && place.free() < new.connections - old {
                return;
            }
        }
        let first = s.share.is_none() && s.refused_at.is_none() && s.max_streaming == 0;
        s.share = share;
        let Some(share) = share else { return };
        if share.rationed {
            s.refused_below = RATIONED;
        }
        let limit = share.connections.max(1);
        if s.ceiling == Some(limit) && s.ceiling_sure == share.sure {
            return;
        }
        // Use all of it: a server that limits connections usually limits
        // each one's speed too.
        s.want = if first { s.want.min(limit) } else { limit };
        s.opening &= s.want < limit;
        s.ceiling = Some(limit);
        s.ceiling_sure = share.sure;
        s.ceiling_known = true;
        if share.sure {
            s.told = Some(limit);
        }
        s.trial = 0;
        s.next_trial = 1;
        s.trials_refused = 0;
        s.trial_at = now + TRIAL_AFTER;
        s.tuner = Tuner::new(now, s.requested);
        let what = if first {
            ConnectionNews::Remembered(limit)
        } else {
            ConnectionNews::Share(limit)
        };
        self.tell(i, now, what, opts);
    }

    /// Bring the wanted connections of source `i` up to date with how it
    /// answers: the next wave, more after a refusal, and the return after a
    /// silence. `left_bytes` are still missing, and `left` is how many
    /// seconds they take.
    fn follow_answers(&mut self, i: usize, now: f64, left_bytes: u64, left: f64, opts: &Options) {
        self.follow_known(i, now, opts);
        let cap = self.cap(i, opts);
        if self.sources[i]
            .quiet
            .is_some_and(|q| self.sources[i].bytes > q.bytes)
        {
            self.tell(i, now, ConnectionNews::Back, opts);
        }
        let s = &mut self.sources[i];
        if let Some(limit) = s.ceiling.filter(|_| s.ceiling_sure && s.asked == 0) {
            if s.told != Some(limit) {
                s.told = Some(limit);
                let url = s.url.clone();
                emit(opts, Event::ConnectionLimit { url, limit });
            }
        }
        if let Some(q) = s.quiet.filter(|q| s.bytes > q.bytes) {
            s.quiet = None;
            if !q.outage && opts.auto_connections && s.peak > FIRST_WAVE {
                // It may have blocked us for opening too many. By now some
                // have given up, so count from the most there were.
                s.wary = (s.peak.min(s.wary) / 2).clamp(FIRST_WAVE, WARY_MAX);
                if q.too_many {
                    // It did: next time it gets no more than that at once.
                    s.ceiling = Some(s.wary);
                    s.ceiling_sure = true;
                    s.ceiling_known = false;
                    s.trial = 0;
                    s.noted = Some((s.wary, true));
                    if let Some(place) = &s.place {
                        place.learn(s.wary, s.streaming, true);
                    }
                }
            }
            if opts.auto_connections {
                // Not one by one again: it worked with a few before.
                let most = s.requested.min(s.wary).min(s.ceiling.unwrap_or(usize::MAX));
                s.want = FIRST_WAVE.min(most).max(1);
                s.opening = s.want < most;
                s.wave_at = now;
                s.failures = 0;
                s.unanswered = 0;
                s.max_streaming = s.streaming;
                s.tuner = Tuner::new(now, s.requested); // find the right number afresh
            } else {
                s.want = s.requested.min(s.ceiling.unwrap_or(usize::MAX));
            }
        }
        if s.opening {
            let answered = s.max_streaming >= s.want
                || (s.max_streaming * 2 >= s.want && now >= s.wave_at + WAVE_WAIT)
                || (s.max_streaming == 0 && now >= s.wave_at + SLOW_ANSWER);
            if s.failures > 0 || s.unanswered > 0 || !s.request_gap.is_zero() {
                s.opening = false; // let the tuner find out carefully
            } else if answered && !s.compared(now, left_bytes, opts) {
                // Measuring: the next ones come a moment later.
            } else if answered {
                let before = s.want;
                s.want = (s.want * 2).min(s.requested).min(cap).max(s.want);
                s.wave_at = now;
                s.opening = s.want < s.requested.min(cap);
                s.tuner = Tuner::new(now, s.requested);
                if let Some((count, rate)) = s.half {
                    s.tuner.compare_with(count, rate);
                }
                let want = s.want;
                if want > before {
                    self.tell(i, now, ConnectionNews::Opening(want), opts);
                }
            }
        }
        if self.sources[i].quiet.is_none() {
            self.try_more(i, now, left, opts);
        }
    }
}

/// State shared by the connections of one segmented download.
struct Shared {
    book: Mutex<Book>,
    file: File,
    size: u64,
    client: Client,
    opts: Options,
    /// Bytes on disk (minus pieces that failed their check).
    done: AtomicU64,
    /// Bytes received in this session.
    fetched: AtomicU64,
    repaired: AtomicUsize,
    active: AtomicUsize,
    /// Cancelled on pause or on a fatal error; every connection watches it.
    stop: CancellationToken,
    failure: Mutex<Option<Error>>,
    started: Instant,
    /// When data last arrived, in milliseconds since `started`.
    last_data: AtomicU64,
    /// The last network error a connection retried after.
    last_error: Mutex<Option<String>>,
}

impl Parts for Shared {
    fn ready(&self, pos: u64) -> u64 {
        self.book.lock().unwrap().schedule.ready(pos, self.size)
    }

    fn want(&self, pos: u64) {
        let now = self.now();
        self.book.lock().unwrap().schedule.fetch_first(pos, now);
    }
}

impl Shared {
    fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    fn data_arrived(&self) {
        self.last_data
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// When data last arrived, in seconds since the start.
    fn last_data_at(&self) -> f64 {
        self.last_data.load(Ordering::Relaxed) as f64 / 1000.0
    }

    /// How long since any connection received data.
    fn starved_for(&self) -> Duration {
        let last = Duration::from_millis(self.last_data.load(Ordering::Relaxed));
        self.started.elapsed().saturating_sub(last)
    }

    /// The last error, while nothing has arrived for a few seconds.
    fn retrying(&self) -> Option<String> {
        if self.starved_for() < Duration::from_secs(3) {
            return None;
        }
        self.last_error.lock().unwrap().clone()
    }
}

// --------------------------------------------------------------------------
// The segmented download
// --------------------------------------------------------------------------

async fn segmented(
    client: &Client,
    target: &Target,
    size: u64,
    out: &Path,
    opts: &Options,
    cancel: CancellationToken,
    progress: watch::Sender<Progress>,
) -> Result<Outcome> {
    let Some(room) = wait_for_place(target, size, out, opts, &cancel, &progress).await else {
        return Ok(Outcome::Paused { resumable: true });
    };
    let remote = &target.file;
    let part = with_suffix(out, ".part");
    let state_path = with_suffix(out, ".dmstate");
    let pieces = target.checksums.pieces.as_ref();
    if pieces.is_some_and(|p| !p.fits(size)) {
        return Err(Error::PiecesDontFit(size));
    }
    let urls = if target.sources.is_empty() {
        vec![remote.url.clone()]
    } else {
        target.sources.clone()
    };

    // Starting connections per source, shared out round-robin under the cap.
    let mut sources: Vec<Src> = urls.into_iter().map(Src::new).collect();
    let desired = if opts.auto_connections {
        opts.connections.max(1).min(opts.max_per_source.max(1))
    } else {
        opts.connections.max(1)
    };
    let mut budget = opts.max_connections.max(1);
    while budget > 0 && sources.iter().any(|s| s.want < desired) {
        for s in sources.iter_mut() {
            if budget > 0 && s.want < desired {
                s.want += 1;
                budget -= 1;
            }
        }
    }
    for s in sources.iter_mut() {
        s.requested = s.want;
        s.place = opts.servers.as_ref().and_then(|known| known.enter(&s.url));
    }
    drop(room);
    // One part for each connection. With a known limit that's fewer: each
    // part is a request, and the limit may be on those.
    let parts = |s: &Src| {
        let share = s.place.as_ref().and_then(Place::share);
        let share = share.filter(|_| opts.auto_connections);
        s.want
            .min(share.map_or(usize::MAX, |s| s.connections.max(1)))
    };
    let initial: usize = sources.iter().map(parts).sum();
    if opts.auto_connections {
        for s in sources.iter_mut().filter(|s| s.want > FIRST_WAVE) {
            s.want = FIRST_WAVE;
            s.opening = true;
        }
    }

    let saved = if part.exists() {
        state::load(&state_path, size, &remote.validator, pieces)
    } else {
        None
    };
    // What is there already takes no more space: that of an older try is
    // free again once it's emptied.
    let still = |missing: u64| missing.min(size.saturating_sub(on_disk(&part)));
    let missing = saved.as_ref().map_or(size, |s| {
        s.segments.iter().map(|(from, to)| to - from).sum()
    });
    let claim = Claim::new(folder_of(out), still(missing))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&part)?;
    let (missing, verified) = match saved {
        Some(saved) => (saved.segments, saved.verified),
        None => {
            claim.take(
                || {
                    file.set_len(0)?; // discard anything stale, then reserve the full size
                    file.set_len(size)
                },
                || still(size),
            )?;
            let missing = Schedule::split(size, initial, opts.min_split).remaining_ranges();
            (missing, vec![false; pieces.map_or(0, Pieces::count)])
        }
    };
    let book = Book {
        pieces: pieces.map(|p| PieceBook::new(p.clone(), size, &missing, verified)),
        schedule: Schedule::from_ranges(missing, opts.min_split),
        sources,
        next_worker: 0,
    };
    let on_disk = size - book.schedule.remaining_bytes();

    let started = Instant::now();
    let sh = Arc::new(Shared {
        book: Mutex::new(book),
        file,
        size,
        client: client.clone(),
        opts: opts.clone(),
        done: AtomicU64::new(on_disk),
        fetched: AtomicU64::new(0),
        repaired: AtomicUsize::new(0),
        active: AtomicUsize::new(0),
        stop: cancel.child_token(),
        failure: Mutex::new(None),
        started,
        last_data: AtomicU64::new(0),
        last_error: Mutex::new(None),
    });
    let shown = opts.early.as_ref().map(|early| {
        let parts: Weak<Shared> = Arc::downgrade(&sh);
        early.show_parts(parts, part.clone(), size)
    });
    let save = |sh: &Shared| {
        let b = sh.book.lock().unwrap();
        let ranges = b.schedule.remaining_ranges();
        let pieces = b.pieces.as_ref().map(|p| (&p.pieces, &p.verified[..]));
        state::save(
            &state_path,
            &remote.url,
            size,
            &remote.validator,
            ranges,
            pieces,
        )
    };

    // Pieces left on disk by an earlier session are checked before anything
    // else, so damaged ones are fetched again and don't count as resumed.
    check_finished_pieces(&sh).await;
    let resumed_from = sh.done.load(Ordering::Relaxed);
    let publish = |sh: &Shared| {
        let b = sh.book.lock().unwrap();
        claim.missing(b.schedule.remaining_bytes());
        let (verified, total) = b.pieces.as_ref().map_or((0, 0), |p| {
            (p.verified.iter().filter(|&&v| v).count(), p.pieces.count())
        });
        progress.send_replace(Progress {
            downloaded: sh.done.load(Ordering::Relaxed),
            total: Some(size),
            active_connections: sh.active.load(Ordering::Relaxed),
            resumed_from,
            pieces_repaired: sh.repaired.load(Ordering::Relaxed),
            pieces_verified: verified,
            pieces_total: total,
            sources: b.sources.iter().map(Src::status).collect(),
            retrying: sh.retrying(),
        });
    };

    let mut workers = JoinSet::new();
    {
        // The first connections, staggered.
        let mut b = sh.book.lock().unwrap();
        let mut k = 0;
        for i in 0..b.sources.len() {
            b.follow_known(i, sh.now(), opts);
            let want = b.sources[i].want;
            b.tell(i, sh.now(), ConnectionNews::Opening(want), opts);
            for _ in 0..want {
                spawn_worker(&sh, &mut b, &mut workers, i, opts.connect_stagger * k);
                k += 1;
            }
        }
    }
    let mut tick = tokio::time::interval(TICK);
    let mut last_save = Instant::now();
    let mut speed = Speed::default();
    loop {
        tokio::select! {
            Some(joined) = workers.join_next(), if !workers.is_empty() => {
                if let Err(e) = joined {
                    fail(&sh, Error::Internal(e.to_string()));
                }
            }
            _ = tick.tick() => {
                let rate = speed.update(&sh);
                control(&sh, &mut workers, rate);
                if let Some(servers) = &opts.servers {
                    servers.save();
                }
                if sh.book.lock().unwrap().sources.iter().any(|s| s.opening) {
                    tick.reset_after(OPENING_TICK);
                }
                publish(&sh);
                if last_save.elapsed() >= opts.checkpoint_every {
                    save(&sh)?;
                    last_save = Instant::now();
                }
            }
        }
        if workers.is_empty() {
            // Normally the end. Pieces that failed their check after every
            // connection ran out of work need new connections.
            check_finished_pieces(&sh).await;
            control(&sh, &mut workers, speed.rate);
            if workers.is_empty() {
                break;
            }
        }
    }
    publish(&sh);

    let remaining = sh.book.lock().unwrap().schedule.remaining_bytes();
    if let Some(err) = sh.failure.lock().unwrap().take() {
        save(&sh)?;
        return Err(err);
    }
    if remaining > 0 {
        save(&sh)?;
        return if cancel.is_cancelled() {
            Ok(Outcome::Paused { resumable: true })
        } else {
            Err(Error::Incomplete {
                done: size - remaining,
                total: size,
            })
        };
    }
    if let Some(pb) = &sh.book.lock().unwrap().pieces {
        if let Some(i) = pb.verified.iter().position(|v| !v) {
            return Err(Error::Internal(format!("piece {i} was never checked")));
        }
    }
    if let Some(whole) = &target.checksums.whole {
        let file = sh.file.try_clone()?;
        let algorithm = whole.algorithm;
        let digest = blocking(move || hash_range(&file, algorithm, 0, size)).await?;
        if digest != whole.digest {
            drop(sh);
            let _ = fs::remove_file(&part);
            let _ = fs::remove_file(&state_path);
            return Err(Error::ChecksumMismatch("the downloaded file".into()));
        }
    }
    sh.file.sync_all()?;
    let transferred = sh.fetched.load(Ordering::Relaxed);
    let pieces_repaired = sh.repaired.load(Ordering::Relaxed);
    let sources = sh
        .book
        .lock()
        .unwrap()
        .sources
        .iter()
        .map(Src::status)
        .collect();
    if let Some(shown) = shown {
        shown.complete(out);
    }
    drop(sh); // close the file before renaming it (required on Windows)
    rename_into_place(&part, out).await?;
    let _ = fs::remove_file(&state_path);
    Ok(Outcome::Completed(Summary {
        path: out.to_owned(),
        transferred,
        elapsed: started.elapsed(),
        resumed_from,
        segmented: true,
        verified: !target.checksums.is_empty(),
        pieces_repaired,
        sources,
    }))
}

/// Overall speed, measured over windows of at least a second.
#[derive(Default)]
struct Speed {
    mark: Option<(f64, u64)>,
    rate: f64,
}

impl Speed {
    fn update(&mut self, sh: &Shared) -> f64 {
        let (now, done) = (sh.now(), sh.fetched.load(Ordering::Relaxed));
        match self.mark {
            None => self.mark = Some((now, done)),
            Some((t0, b0)) if now - t0 >= 1.0 => {
                self.rate = done.saturating_sub(b0) as f64 / (now - t0);
                self.mark = Some((now, done));
            }
            Some(_) => {}
        }
        self.rate
    }
}

/// The controller: tune connection counts, then start any that are missing.
fn control(sh: &Arc<Shared>, workers: &mut JoinSet<()>, speed: f64) {
    if sh.stop.is_cancelled() {
        return;
    }
    let opts = &sh.opts;
    let now = sh.now();
    let remaining = sh.size - sh.done.load(Ordering::Relaxed).min(sh.size);
    let mut b = sh.book.lock().unwrap();
    // Under a speed limit the connections wait for each other, so how fast
    // one is says nothing about it.
    if opts.limit.as_ref().is_some_and(|l| l.rate() > 0) {
        b.schedule.forget_pace(now);
    } else {
        b.schedule.measure(now);
    }
    for i in 0..b.sources.len() {
        if !b.alive(i) {
            continue;
        }
        b.follow_answers(i, now, remaining, remaining as f64 / speed.max(1.0), opts);
        let s = &mut b.sources[i];
        let dt = now - s.rate_at;
        if dt >= 0.25 && s.streaming * 2 < s.want {
            // Hardly any are left, perhaps only the slow ones: keep what is
            // known about a normal connection.
            s.rate_bytes = s.bytes;
            s.rate_at = now;
        } else if dt >= 0.25 {
            let r = s.bytes.saturating_sub(s.rate_bytes) as f64 / dt / s.streaming.max(1) as f64;
            s.conn_rate = if s.conn_rate > 0.0 {
                0.6 * s.conn_rate + 0.4 * r
            } else {
                r
            };
            s.rate_bytes = s.bytes;
            s.rate_at = now;
        }
        if !opts.auto_connections || s.quiet.is_some() || s.opening {
            continue;
        }
        let cap = b.cap(i, opts);
        let answer = b.schedule.answer(i);
        let s = &mut b.sources[i];
        s.want = s.want.min(cap);
        s.tuner.set_answer(answer);
        s.tuner.set_server_limit(s.ceiling == Some(cap));
        if let Some(c) = s.tuner.step(now, s.bytes, s.want, cap, remaining, speed) {
            emit(
                opts,
                Event::Tuned {
                    url: s.url.clone(),
                    at: Duration::from_secs_f64(now),
                    from: s.want,
                    to: c.to,
                    speed: c.rate,
                    reason: c.reason,
                },
            );
            s.want = c.to;
        }
    }
    // Start no more connections than there is work to hand out.
    let rates: Vec<f64> = b.sources.iter().map(|s| s.conn_rate).collect();
    let mut started = 0;
    for i in 0..b.sources.len() {
        let rate = |i: usize| rates.get(i).copied().unwrap_or(0.0);
        let mut budget = b.schedule.claimable(i, rate, now).saturating_sub(started);
        while budget > 0 && b.alive(i) && b.sources[i].workers < b.sources[i].want {
            spawn_worker(sh, &mut b, workers, i, Duration::ZERO);
            budget -= 1;
            started += 1;
        }
    }
}

fn spawn_worker(
    sh: &Arc<Shared>,
    b: &mut Book,
    workers: &mut JoinSet<()>,
    src: usize,
    delay: Duration,
) {
    let s = &mut b.sources[src];
    s.workers += 1;
    if s.workers > s.peak {
        s.peak = s.workers;
        s.peak_at = sh.now();
    }
    let id = b.next_worker;
    b.next_worker += 1;
    let sh = sh.clone();
    workers.spawn(async move { worker(id, src, delay, sh).await });
}

fn fail(sh: &Shared, err: Error) {
    sh.failure.lock().unwrap().get_or_insert(err);
    sh.stop.cancel();
}

/// Run file hashing off the async threads.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Internal(e.to_string()))?
        .map_err(Error::Io)
}

/// Check every piece that is on disk but not yet checked.
async fn check_finished_pieces(sh: &Shared) {
    let unchecked = match &sh.book.lock().unwrap().pieces {
        Some(pb) => pb.unchecked(sh.size),
        None => return,
    };
    for i in unchecked {
        if let Err(e) = check_piece(sh, i).await {
            fail(sh, e);
            return;
        }
    }
}

/// Hash piece `i` from disk. If it is damaged, blame the sources it came
/// from and queue it to be fetched again, from other sources if possible.
async fn check_piece(sh: &Shared, i: usize) -> Result<()> {
    let (algorithm, start, end, expected) = {
        let b = sh.book.lock().unwrap();
        let p = &b.pieces.as_ref().expect("piece hashes").pieces;
        let (s, e) = p.bounds(i, sh.size);
        (p.algorithm, s, e, p.digests[i].clone())
    };
    let file = sh.file.try_clone()?;
    let digest = blocking(move || hash_range(&file, algorithm, start, end)).await?;

    let mut b = sh.book.lock().unwrap();
    let pb = b.pieces.as_mut().expect("piece hashes");
    let contributors = std::mem::take(&mut pb.from[i]);
    if digest == expected {
        pb.verified[i] = true;
        return Ok(());
    }
    pb.written[i] = 0;
    pb.failures[i] += 1;
    let failures = pb.failures[i];
    sh.done.fetch_sub(end - start, Ordering::Relaxed);
    sh.repaired.fetch_add(1, Ordering::Relaxed);
    emit(
        &sh.opts,
        Event::PieceFailed {
            index: i,
            sources: contributors
                .iter()
                .map(|&c| b.sources[c].url.clone())
                .collect(),
        },
    );
    for &c in &contributors {
        let s = &mut b.sources[c];
        s.bad_pieces += 1;
        s.blame += 1.0 / contributors.len() as f64;
        if s.blame >= SOURCE_MAX_BAD_PIECES {
            let reason = format!("it sent {} damaged pieces", s.bad_pieces);
            b.drop_source(c, reason, &sh.opts);
        }
    }
    if failures > MAX_PIECE_FAILURES {
        return Err(Error::PieceKeepsFailing {
            index: i,
            attempts: failures,
        });
    }
    b.schedule.add(start, end, contributors);
    Ok(())
}

/// How a fetch ended without an error.
enum Fetched {
    /// The segment is done, was taken over, or the source was dropped.
    Done,
    /// This connection was surplus for its source and stands down.
    Retired,
    /// This connection kept failing while others work: it stands down and
    /// its segment goes back to them.
    GaveUp,
    /// Wait this long before trying again. Others are working, so the
    /// segment goes back meanwhile: it isn't held up by a waiting connection.
    Backoff(Duration),
    /// The same, before it even asked: it isn't its turn for a request.
    NotYet(Duration),
}

/// Data arrived lately, so other connections are working.
fn others_deliver(sh: &Shared) -> bool {
    sh.starved_for() < Duration::from_secs(5)
}

/// Rename the finished `.part` file to its name. On Windows a virus scanner
/// often has a new file open for a moment, which makes the rename fail
/// ("used by another process"); it is tried again for a few seconds.
async fn rename_into_place(part: &Path, out: &Path) -> Result<()> {
    let mut tries = 0;
    loop {
        match fs::rename(part, out) {
            Ok(()) => return Ok(()),
            Err(e) if tries < 25 && in_use(&e) => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Another program has the file open (Windows: sharing violation, lock
/// violation, or access denied while it's being scanned).
fn in_use(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(32 | 33))
        || (cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// One connection: claim a segment, fetch it, repeat until nothing is left.
async fn worker(id: usize, mut src: usize, delay: Duration, sh: Arc<Shared>) {
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = sh.stop.cancelled() => {}
    }
    let mut counted = true; // spawn_worker counted us in sources[src].workers
    let mut streak = 0; // failed requests in a row, over backoffs
    while !sh.stop.is_cancelled() {
        let claimed = {
            let mut b = sh.book.lock().unwrap();
            if b.try_retire(src) {
                counted = false;
                break;
            }
            b.claim(id, &mut src, sh.now())
        };
        let Some(seg) = claimed else {
            break;
        };
        sh.active.fetch_add(1, Ordering::Relaxed);
        let result = fetch_with_retries(&sh, seg, &mut src, &mut streak).await;
        sh.active.fetch_sub(1, Ordering::Relaxed);
        sh.book.lock().unwrap().schedule.release(seg);
        match result {
            Ok(Fetched::Done) => {}
            Ok(Fetched::Backoff(delay) | Fetched::NotYet(delay)) => {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = sh.stop.cancelled() => {}
                }
            }
            Ok(Fetched::Retired) => {
                counted = false;
                break;
            }
            Ok(Fetched::GaveUp) => break,
            Err(e) => {
                fail(&sh, e);
                break;
            }
        }
    }
    if counted {
        sh.book.lock().unwrap().sources[src].workers -= 1;
    }
}

async fn fetch_with_retries(
    sh: &Shared,
    seg: usize,
    src: &mut usize,
    streak: &mut u32,
) -> Result<Fetched> {
    let mut attempt = std::mem::take(streak);
    loop {
        let before = sh.book.lock().unwrap().schedule.get(seg).pos;
        let mut sent = Instant::now();
        let err = match fetch(sh, seg, *src, attempt, &mut sent).await {
            Ok(Fetched::NotYet(delay)) => {
                *streak = attempt;
                return Ok(Fetched::NotYet(delay));
            }
            Ok(f) => {
                // Healthy again only once a request ends cleanly: a source
                // that sends a little and then cuts off every time is broken.
                sh.book.lock().unwrap().sources[*src].failures = 0;
                return Ok(f);
            }
            Err(_) if sh.stop.is_cancelled() => return Ok(Fetched::Done),
            Err(e) => e,
        };
        // Waiting can't fix some errors: a missing file, a full disk…
        let transient = err.is_transient();
        *sh.last_error.lock().unwrap() = Some(err.brief());
        // A connection that delivered plenty before it was cut (servers and
        // proxies that close long transfers) worked: carry on at once.
        let delivered = sh.book.lock().unwrap().schedule.get(seg).pos - before;
        if !matches!(err, Error::Busy(_)) {
            let what = match &err {
                Error::Timeout if delivered == 0 => ConnectionNews::Unanswered(sent.elapsed()),
                Error::Http(e) if e.is_timeout() && delivered == 0 => {
                    ConnectionNews::Unanswered(sent.elapsed())
                }
                Error::ClosedEarly => ConnectionNews::Failed("cut off".into()),
                Error::Http(e) if !e.is_connect() && !e.is_timeout() && e.status().is_none() => {
                    ConnectionNews::Failed("cut off".into())
                }
                _ => ConnectionNews::Failed(err.brief()),
            };
            let b = sh.book.lock().unwrap();
            b.tell(*src, sh.now(), what, &sh.opts);
        }
        if transient && delivered >= USEFUL_BEFORE_CUT {
            attempt = 0;
            continue;
        }
        attempt += 1;
        let busy = matches!(err, Error::Busy(_));
        if let Error::Busy(code) = err {
            // Not the source's fault: it is full, or wants fewer requests.
            // Asking again at once could get us blocked.
            let mut b = sh.book.lock().unwrap();
            if b.on_busy(*src, code, sh.now(), &sh.opts) {
                return Ok(Fetched::Done); // the worker loop retires us
            }
        }
        let unanswered = delivered == 0
            && match &err {
                Error::Timeout => true,
                Error::Http(e) => e.is_connect(),
                _ => false,
            };
        if transient && !busy {
            let mut b = sh.book.lock().unwrap();
            let surplus = if !others_deliver(sh) {
                b.go_quiet(*src, &err, sh.now(), sh.last_data_at(), &sh.opts)
            } else {
                unanswered && b.on_unanswered(*src, sh.now(), &sh.opts)
            };
            if surplus {
                return Ok(Fetched::Done); // the worker loop retires us
            }
        }
        if !busy {
            let moved = {
                let mut b = sh.book.lock().unwrap();
                b.sources[*src].failures += 1;
                // A source that keeps failing while others deliver is at
                // fault; when nothing arrives from anywhere, it's the network.
                if !transient
                    || (b.sources[*src].failures >= SOURCE_MAX_FAILURES && others_deliver(sh))
                {
                    b.drop_source(*src, err.to_string(), &sh.opts);
                }
                match b.best_source(&[]) {
                    Some(alt) if !b.alive(*src) => {
                        *src = b.move_worker(*src, alt);
                        true
                    }
                    _ => false,
                }
            };
            if moved {
                attempt = 0; // a fresh start on another source
                continue;
            }
        }
        if !transient || sh.starved_for() >= sh.opts.patience {
            // Nothing at all has arrived for that long: give up.
            return Err(err);
        }
        if attempt > sh.opts.max_retries && others_deliver(sh) {
            // Others are still at it: leave this segment to them (it is
            // released, and claimed again by whoever is free).
            return Ok(Fetched::GaveUp);
        }
        let delay = if busy {
            // Twice as long each time: each refusal may bring a block nearer.
            // Spread out, so the retries don't arrive as another burst.
            let jitter = (seg as u64 * 97 + attempt as u64 * 31) % 400;
            Duration::from_millis((500 << (attempt - 1).min(5)) + jitter)
        } else if attempt == 1 {
            Duration::from_millis(200)
        } else {
            // 2, 4, 8, then every 10 seconds while the network is down.
            Duration::from_secs((1u64 << (attempt - 1).min(4)).min(10))
        };
        if others_deliver(sh) {
            // Let someone else get on with this segment meanwhile.
            *streak = attempt;
            return Ok(Fetched::Backoff(delay));
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = sh.stop.cancelled() => return Ok(Fetched::Done),
        }
    }
}

/// Counts a request as sent and not answered while it lives.
struct Asked<'a> {
    sh: &'a Shared,
    src: usize,
}

impl<'a> Asked<'a> {
    fn start(sh: &'a Shared, src: usize) -> Self {
        sh.book.lock().unwrap().sources[src].asked += 1;
        Asked { sh, src }
    }
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        if let Ok(mut b) = self.sh.book.lock() {
            b.sources[self.src].asked -= 1;
        }
    }
}

/// Counts a connection as receiving data from a source while it lives.
struct Streaming<'a> {
    sh: &'a Shared,
    src: usize,
}

impl<'a> Streaming<'a> {
    fn start(sh: &'a Shared, src: usize) -> Self {
        let mut b = sh.book.lock().unwrap();
        let s = &mut b.sources[src];
        s.streaming += 1;
        if let Some(place) = &s.place {
            place.streaming(true);
        }
        s.unanswered = 0;
        s.max_streaming = s.max_streaming.max(s.streaming);
        if s.ceiling.is_some_and(|c| s.max_streaming > c) {
            // The limit was underestimated: it served more than that at once.
            s.ceiling = Some(s.max_streaming);
            s.want = s.want.max(s.streaming);
        }
        Streaming { sh, src }
    }
}

impl Drop for Streaming<'_> {
    fn drop(&mut self) {
        if let Ok(mut b) = self.sh.book.lock() {
            let s = &mut b.sources[self.src];
            s.streaming -= 1;
            if let Some(place) = &s.place {
                place.streaming(false);
            }
        }
    }
}

/// Wait for `data` from the server. None when it's no longer needed: the
/// download stops, or another connection took over all of segment `seg`.
/// Fails when the server stays silent for too long.
async fn unless_idle<T>(
    sh: &Shared,
    seg: usize,
    attempt: u32,
    data: impl std::future::Future<Output = T>,
) -> Result<Option<T>> {
    tokio::pin!(data);
    let since = Instant::now();
    loop {
        tokio::select! {
            r = &mut data => return Ok(Some(r)),
            _ = tokio::time::sleep(LOOK_UP) => {}
            _ = sh.stop.cancelled() => return Ok(None),
        }
        if sh.book.lock().unwrap().schedule.get(seg).remaining() == 0 {
            return Ok(None);
        }
        let silent = if others_deliver(sh) {
            SILENT
        } else {
            SILENT_ALONE
        };
        if since.elapsed() >= (silent * (1 << attempt.min(4))).min(sh.opts.read_timeout) {
            return Err(Error::Timeout);
        }
    }
}

/// Fetch what is left of segment `seg` from source `src` and write it into
/// place. Returns early (Ok) if another connection takes over the rest, the
/// source is dropped, or this connection is surplus.
/// `attempt` is how many requests in a row failed before this one, and `sent`
/// is set to when this one goes out.
async fn fetch(
    sh: &Shared,
    seg: usize,
    src: usize,
    attempt: u32,
    sent: &mut Instant,
) -> Result<Fetched> {
    loop {
        let wait = {
            let mut b = sh.book.lock().unwrap();
            let s = &mut b.sources[src];
            if s.workers > s.want {
                return Ok(Fetched::Done); // surplus by now: don't even ask
            }
            s.request_turn()
        };
        if wait.is_zero() {
            break;
        }
        if others_deliver(sh) {
            // Don't hold the segment: one that is running may get to it.
            return Ok(Fetched::NotYet(wait));
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = sh.stop.cancelled() => return Ok(Fetched::Done),
        }
    }
    let (start, reach, url) = {
        let mut b = sh.book.lock().unwrap();
        let sg = b.schedule.get_mut(seg);
        sg.source = Some(src);
        let (start, end) = (sg.pos, sg.end);
        if start >= end {
            return Ok(Fetched::Done);
        }
        // Ask for more than the segment when what follows may stay free: the
        // connections after this one may be refused, or were already.
        let s = &b.sources[src];
        let first = if s.ceiling_known {
            s.max_streaming < s.want
        } else {
            !s.ceiling_sure
                && s.want <= FIRST_WAVE
                && (s.opening || (s.max_streaming == 0 && s.refused_at.is_none()))
        };
        let reach = if sh.size >= LARGE && (first || s.refused_below >= RATIONED) {
            b.schedule.missing_end(seg)
        } else if s.ceiling.is_some() {
            b.schedule.stretch_end(seg, src)
        } else {
            end
        };
        (start, reach, s.url.clone())
    };
    *sent = Instant::now();
    let asked = Asked::start(sh, src);
    let request = sh
        .client
        .get(&url)
        .header(header::RANGE, format!("bytes={}-{}", start, reach - 1))
        .send();
    let Some(resp) = unless_idle(sh, seg, attempt, request).await? else {
        return Ok(Fetched::Done);
    };
    let resp = resp?;
    let status = resp.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        sh.book.lock().unwrap().sources[src].too_fast(*sent);
    } else {
        sh.book.lock().unwrap().sources[src].accepted();
    }
    if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
        return Err(Error::Busy(status.as_u16()));
    }
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(Error::RangeIgnored(status.as_u16()));
    }
    let got = resp
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range);
    if got.map(|(s, _, _)| s) != Some(start) {
        return Err(Error::WrongRange);
    }

    {
        let mut b = sh.book.lock().unwrap();
        if b.schedule.get(seg).remaining() == 0 {
            return Ok(Fetched::Done); // the one before it got there first
        }
        b.schedule.accept(seg);
    }
    let _streaming = Streaming::start(sh, src);
    drop(asked);
    let mut body = resp.bytes_stream();
    loop {
        let Some(next) = unless_idle(sh, seg, attempt, body.next()).await? else {
            return Ok(Fetched::Done);
        };
        let Some(chunk) = next else {
            let left = sh.book.lock().unwrap().schedule.get(seg).remaining();
            return if left == 0 {
                Ok(Fetched::Done)
            } else {
                Err(Error::ClosedEarly)
            };
        };
        let chunk = chunk?;
        if let Some(limit) = &sh.opts.limit {
            tokio::select! {
                _ = limit.take(chunk.len()) => {}
                _ = sh.stop.cancelled() => return Ok(Fetched::Done),
            }
        }
        let (finished, limited, complete) = {
            let mut b = sh.book.lock().unwrap();
            if !b.alive(src) {
                return Ok(Fetched::Done);
            }
            if b.try_retire(src) {
                return Ok(Fetched::Retired);
            }
            let Book {
                schedule,
                pieces,
                sources,
                ..
            } = &mut *b;
            let mut complete = Vec::new();
            let mut rest = &chunk[..];
            let sg = loop {
                let sg = schedule.get_mut(seg);
                // The tail may have been handed to another connection
                // meanwhile.
                let n = (rest.len() as u64).min(sg.remaining());
                let pos = sg.pos;
                if n > 0 {
                    write_at(&sh.file, &rest[..n as usize], pos)?;
                    sh.data_arrived();
                    sg.pos += n;
                    sh.done.fetch_add(n, Ordering::Relaxed);
                    sh.fetched.fetch_add(n, Ordering::Relaxed);
                    sources[src].bytes += n;
                    if let Some(pb) = pieces {
                        complete.extend(pb.wrote(pos, pos + n, sh.size, src));
                    }
                    rest = &rest[n as usize..];
                }
                // On into what follows, if no other connection has it.
                if schedule.get(seg).remaining() > 0 || !schedule.run_on(seg, src, reach) {
                    break schedule.get(seg);
                }
            };
            // Others took over the rest of what was asked for, so this closes
            // the connection. A server at its limit may need a moment for it.
            let limited = sg.end < reach && sources[src].ceiling.is_some();
            (sg.remaining() == 0, limited, complete)
        };
        for i in complete {
            check_piece(sh, i).await?;
        }
        if finished {
            return Ok(if limited {
                Fetched::Backoff(STILL_COUNTED)
            } else {
                Fetched::Done
            });
        }
    }
}

// --------------------------------------------------------------------------
// Single stream
// --------------------------------------------------------------------------

async fn single_stream(
    client: &Client,
    target: &Target,
    out: &Path,
    opts: &Options,
    cancel: CancellationToken,
    progress: watch::Sender<Progress>,
) -> Result<Outcome> {
    let remote = &target.file;
    let checksums = &target.checksums;
    let part = with_suffix(out, ".part");
    let resp = tokio::select! {
        r = client.get(&remote.url).send() => r?,
        _ = cancel.cancelled() => return Ok(Outcome::Paused { resumable: false }),
    };
    if !resp.status().is_success() {
        return Err(Error::Status(resp.status().as_u16()));
    }
    // Only this response's own length says what complete means: a page
    // generated per request can differ from the size the probe saw. The
    // probe's size still serves as a progress estimate when there is none.
    let expected = resp.content_length();
    let total = expected.or(remote.size);
    let claim = expected
        .map(|size| Claim::new(folder_of(out), size.saturating_sub(on_disk(&part))))
        .transpose()?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&part)?;
    let shown = opts
        .early
        .as_ref()
        .map(|early| early.show_growing(part.clone(), expected));
    let mut whole = checksums.whole.as_ref().map(|c| c.algorithm.hasher());
    let started = Instant::now();
    let mut done = 0u64;
    let mut last_publish = Instant::now();
    let mut body = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            n = tokio::time::timeout(opts.read_timeout, body.next()) => n.map_err(|_| Error::Timeout)?,
            _ = cancel.cancelled() => {
                drop(file);
                let _ = fs::remove_file(&part); // can't resume without Range support
                return Ok(Outcome::Paused { resumable: false });
            }
        };
        let Some(chunk) = next else { break };
        let chunk = chunk?;
        if let Some(limit) = &opts.limit {
            limit.take(chunk.len()).await;
        }
        file.write_all(&chunk)?;
        if let Some(h) = &mut whole {
            h.update(&chunk);
        }
        done += chunk.len() as u64;
        if last_publish.elapsed() >= Duration::from_millis(200) {
            if let (Some(claim), Some(size)) = (&claim, expected) {
                claim.missing(size.saturating_sub(done));
            }
            progress.send_replace(Progress {
                downloaded: done,
                total,
                active_connections: 1,
                resumed_from: 0,
                pieces_repaired: 0,
                ..Progress::default()
            });
            last_publish = Instant::now();
        }
    }
    progress.send_replace(Progress {
        downloaded: done,
        total,
        active_connections: 0,
        resumed_from: 0,
        pieces_repaired: 0,
        ..Progress::default()
    });
    if let Some(total) = expected {
        if done != total {
            return Err(Error::Incomplete { done, total });
        }
    }
    // Without Range support a damaged piece can't be fetched on its own, so
    // any mismatch fails the download.
    let mut bad = None;
    if let Some(expected) = &checksums.whole {
        if whole.map(|h| h.finalize()).as_ref() != Some(&expected.digest) {
            bad = Some("the downloaded file".to_owned());
        }
    }
    if let (None, Some(pieces)) = (&bad, &checksums.pieces) {
        if !pieces.fits(done) {
            return Err(Error::PiecesDontFit(done));
        }
        let copy = file.try_clone()?;
        let pieces = pieces.clone();
        bad = blocking(move || {
            for i in 0..pieces.count() {
                let (s, e) = pieces.bounds(i, done);
                if hash_range(&copy, pieces.algorithm, s, e)? != pieces.digests[i] {
                    return Ok(Some(format!("piece {i}")));
                }
            }
            Ok(None)
        })
        .await?;
    }
    if let Some(what) = bad {
        drop(file);
        let _ = fs::remove_file(&part);
        return Err(Error::ChecksumMismatch(what));
    }
    file.sync_all()?;
    if let Some(shown) = shown {
        shown.complete(out);
    }
    drop(file);
    rename_into_place(&part, out).await?;
    Ok(Outcome::Completed(Summary {
        path: out.to_owned(),
        transferred: done,
        elapsed: started.elapsed(),
        resumed_from: 0,
        segmented: false,
        verified: !checksums.is_empty(),
        pieces_repaired: 0,
        sources: vec![SourceStatus {
            url: remote.url.clone(),
            downloaded: done,
            connections: 0,
            peak_connections: 1,
            ..SourceStatus::default()
        }],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that refuses a request in the middle of a download.
    fn refused() -> Src {
        let mut s = Src::new("http://localhost/".into());
        s.too_fast(Instant::now());
        s.ceiling = Some(8);
        assert_eq!(s.request_gap, MIN_REQUEST_GAP);
        s
    }

    #[test]
    fn a_connection_that_moves_is_counted_in_one_place() {
        // It left a dropped source, but there was nothing to do for it.
        let mut dropped = Src::new("http://a/".into());
        dropped.dropped = Some("broken".into());
        dropped.workers = 1;
        let mut b = Book {
            schedule: Schedule::from_ranges([], 1),
            pieces: None,
            sources: vec![dropped, Src::new("http://b/".into())],
            next_worker: 1,
        };
        let mut src = 0;
        assert_eq!(b.claim(0, &mut src, 0.0), None);
        assert_eq!(src, 1);
        assert_eq!((b.sources[0].workers, b.sources[1].workers), (0, 1));
    }

    #[test]
    fn the_pause_between_requests_fades_after_a_refusal() {
        // It once stayed for good, and dozens of small parts queued up for it.
        let mut s = refused();
        for _ in 0..4 {
            s.accepted();
        }
        assert!(s.request_gap.is_zero(), "{:?}", s.request_gap);
    }

    #[test]
    fn the_pause_stays_while_more_connections_are_tried() {
        let mut s = refused();
        s.trial = 2;
        for _ in 0..4 {
            s.accepted();
        }
        assert_eq!(s.request_gap, MIN_REQUEST_GAP);
    }

    #[test]
    fn requests_go_at_once_until_a_server_says_too_fast() {
        let mut s = Src::new("http://x".into());
        assert!(s.request_turn().is_zero());
        assert!(s.request_turn().is_zero());
        let sent = Instant::now();
        s.too_fast(sent);
        assert_eq!(s.request_gap, MIN_REQUEST_GAP);
        // The next request waits for the gap.
        assert!(s.request_turn() > MIN_REQUEST_GAP / 2);
    }

    #[test]
    fn a_burst_of_refusals_widens_the_gap_once() {
        let mut s = Src::new("http://x".into());
        let sent = Instant::now();
        for _ in 0..5 {
            s.too_fast(sent);
        }
        assert_eq!(s.request_gap, MIN_REQUEST_GAP);
        // A refusal of a request sent after the gap grew counts again.
        s.too_fast(Instant::now() + Duration::from_millis(1));
        assert_eq!(s.request_gap, MIN_REQUEST_GAP * 2);
        for _ in 0..10 {
            s.too_fast(Instant::now() + Duration::from_secs(1));
        }
        assert_eq!(s.request_gap, MAX_REQUEST_GAP);
    }

    #[test]
    fn accepted_requests_close_the_gap() {
        let mut s = Src::new("http://x".into());
        s.too_fast(Instant::now());
        s.too_fast(Instant::now() + Duration::from_millis(1));
        s.accepted();
        assert_eq!(s.request_gap, MIN_REQUEST_GAP);
        for _ in 0..3 {
            s.accepted();
        }
        assert!(s.request_gap.is_zero());
        s.last_request = None;
        assert!(s.request_turn().is_zero());
    }
}
