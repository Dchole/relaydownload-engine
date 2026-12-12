//! Running a download: segmented over many connections, or a single stream.

use crate::error::{Error, Result};
use crate::fileio::write_at;
use crate::probe::{parse_content_range, RemoteFile};
use crate::schedule::Schedule;
use crate::state;
use crate::verify::{hash_range, Checksums, Pieces};
use futures_util::StreamExt;
use reqwest::{header, Client, StatusCode};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct Options {
    /// Parallel connections (1 = single stream).
    pub connections: usize,
    /// Give up on a connection that delivers nothing for this long.
    pub read_timeout: Duration,
    /// Don't split a segment into halves smaller than this.
    pub min_split: u64,
    /// Retries per segment before the download fails.
    pub max_retries: u32,
    /// How often progress is saved for resuming.
    pub checkpoint_every: Duration,
    /// Gap between opening the first connections. Opening dozens in the same
    /// instant can overflow a small server's accept queue, which drops the
    /// excess and makes them retry a whole second later.
    pub connect_stagger: Duration,
    /// Expected hashes of the file and its pieces, if known.
    pub checksums: Checksums,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            connections: 8,
            read_timeout: Duration::from_secs(30),
            min_split: 512 * 1024,
            max_retries: 5,
            checkpoint_every: Duration::from_secs(1),
            connect_stagger: Duration::from_millis(20),
            checksums: Checksums::default(),
        }
    }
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
}

#[derive(Debug)]
pub struct Summary {
    pub path: PathBuf,
    /// Bytes fetched in this session (excludes resumed bytes).
    pub transferred: u64,
    pub elapsed: Duration,
    pub resumed_from: u64,
    pub segmented: bool,
    /// The file was checked against the checksums in [`Options::checksums`].
    pub verified: bool,
    pub pieces_repaired: usize,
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

/// Download `remote` to `out`. Cancel `cancel` to pause; progress snapshots
/// go to `progress`. Calling again after a pause resumes.
pub async fn download(
    client: &Client,
    remote: &RemoteFile,
    out: &Path,
    opts: &Options,
    cancel: CancellationToken,
    progress: watch::Sender<Progress>,
) -> Result<Outcome> {
    match remote.size {
        Some(size) if size > 0 && remote.ranges && opts.connections > 1 => {
            segmented(client, remote, size, out, opts, cancel, progress).await
        }
        _ => single_stream(client, remote, out, opts, cancel, progress).await,
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = OsString::from(path.as_os_str());
    s.push(suffix);
    PathBuf::from(s)
}

/// A piece that fails its hash check this many times ends the download.
const MAX_PIECE_FAILURES: u32 = 5;

/// What is left to fetch and, with piece hashes, what has been checked.
/// One lock for both, so a piece's byte count and the segments never disagree.
struct Book {
    schedule: Schedule,
    pieces: Option<PieceBook>,
}

struct PieceBook {
    pieces: Pieces,
    /// Bytes of each piece on disk; a piece is hashed when this reaches its size.
    written: Vec<u64>,
    verified: Vec<bool>,
    failures: Vec<u32>,
}

impl PieceBook {
    fn new(pieces: Pieces, size: u64, missing: &[(u64, u64)], verified: Vec<bool>) -> Self {
        let mut written: Vec<u64> = (0..pieces.count())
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
        let count = pieces.count();
        PieceBook {
            pieces,
            written,
            verified,
            failures: vec![0; count],
        }
    }

    /// Record bytes `[start, end)` as written; returns the pieces this completed.
    fn wrote(&mut self, start: u64, end: u64, size: u64) -> Vec<usize> {
        let mut complete = Vec::new();
        for i in self.pieces.overlapping(start, end) {
            let (s, e) = self.pieces.bounds(i, size);
            self.written[i] += e.min(end) - s.max(start);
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

/// State shared by the connections of one segmented download.
struct Shared {
    book: Mutex<Book>,
    file: File,
    url: String,
    size: u64,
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
}

async fn segmented(
    client: &Client,
    remote: &RemoteFile,
    size: u64,
    out: &Path,
    opts: &Options,
    cancel: CancellationToken,
    progress: watch::Sender<Progress>,
) -> Result<Outcome> {
    let part = with_suffix(out, ".part");
    let state_path = with_suffix(out, ".dmstate");
    let pieces = opts.checksums.pieces.as_ref();
    if pieces.is_some_and(|p| !p.fits(size)) {
        return Err(Error::PiecesDontFit(size));
    }

    let saved = if part.exists() {
        state::load(&state_path, size, &remote.validator, pieces)
    } else {
        None
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&part)?;
    let (missing, verified) = match saved {
        Some(saved) => (saved.segments, saved.verified),
        None => {
            file.set_len(0)?; // discard anything stale, then reserve the full size
            file.set_len(size)?;
            let missing =
                Schedule::split(size, opts.connections, opts.min_split).remaining_ranges();
            (missing, vec![false; pieces.map_or(0, Pieces::count)])
        }
    };
    let book = Book {
        pieces: pieces.map(|p| PieceBook::new(p.clone(), size, &missing, verified)),
        schedule: Schedule::from_ranges(missing, opts.min_split),
    };
    let on_disk = size - book.schedule.remaining_bytes();

    let sh = Arc::new(Shared {
        book: Mutex::new(book),
        file,
        url: remote.url.clone(),
        size,
        opts: opts.clone(),
        done: AtomicU64::new(on_disk),
        fetched: AtomicU64::new(0),
        repaired: AtomicUsize::new(0),
        active: AtomicUsize::new(0),
        stop: cancel.child_token(),
        failure: Mutex::new(None),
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
    let started = Instant::now();
    check_finished_pieces(&sh).await;
    let resumed_from = sh.done.load(Ordering::Relaxed);
    let publish = |sh: &Shared| {
        progress.send_replace(Progress {
            downloaded: sh.done.load(Ordering::Relaxed),
            total: Some(size),
            active_connections: sh.active.load(Ordering::Relaxed),
            resumed_from,
            pieces_repaired: sh.repaired.load(Ordering::Relaxed),
        });
    };

    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let mut last_save = Instant::now();
    // Normally one round. Another starts only if a piece failed its check
    // after every connection had already run out of work.
    loop {
        check_finished_pieces(&sh).await;
        if sh.stop.is_cancelled() || sh.book.lock().unwrap().schedule.remaining_bytes() == 0 {
            break;
        }
        let mut workers = JoinSet::new();
        for id in 0..opts.connections {
            let (sh, client) = (sh.clone(), client.clone());
            workers.spawn(async move { worker(id, sh, client).await });
        }
        loop {
            tokio::select! {
                joined = workers.join_next() => match joined {
                    None => break,
                    Some(Ok(())) => {}
                    Some(Err(e)) => fail(&sh, Error::Internal(e.to_string())),
                },
                _ = tick.tick() => {
                    publish(&sh);
                    if last_save.elapsed() >= opts.checkpoint_every {
                        save(&sh)?;
                        last_save = Instant::now();
                    }
                }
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
    if let Some(whole) = &opts.checksums.whole {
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
    drop(sh); // close the file before renaming it (required on Windows)
    fs::rename(&part, out)?;
    let _ = fs::remove_file(&state_path);
    Ok(Outcome::Completed(Summary {
        path: out.to_owned(),
        transferred,
        elapsed: started.elapsed(),
        resumed_from,
        segmented: true,
        verified: !opts.checksums.is_empty(),
        pieces_repaired,
    }))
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

/// Hash piece `i` from disk. If it is damaged, queue it to be fetched again.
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
    let Book { schedule, pieces } = &mut *b;
    let pb = pieces.as_mut().expect("piece hashes");
    if digest == expected {
        pb.verified[i] = true;
        return Ok(());
    }
    pb.written[i] = 0;
    pb.failures[i] += 1;
    if pb.failures[i] > MAX_PIECE_FAILURES {
        return Err(Error::PieceKeepsFailing {
            index: i,
            attempts: pb.failures[i],
        });
    }
    schedule.add(start, end);
    sh.done.fetch_sub(end - start, Ordering::Relaxed);
    sh.repaired.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// One connection: claim a segment, fetch it, repeat until nothing is left.
async fn worker(id: usize, sh: Arc<Shared>, client: Client) {
    let delay = sh.opts.connect_stagger * id as u32;
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = sh.stop.cancelled() => return,
    }
    while !sh.stop.is_cancelled() {
        let Some(seg) = sh.book.lock().unwrap().schedule.claim(id) else {
            return;
        };
        sh.active.fetch_add(1, Ordering::Relaxed);
        let result = fetch_with_retries(&sh, &client, seg).await;
        sh.active.fetch_sub(1, Ordering::Relaxed);
        sh.book.lock().unwrap().schedule.release(seg);
        if let Err(e) = result {
            fail(&sh, e);
            return;
        }
    }
}

async fn fetch_with_retries(sh: &Shared, client: &Client, seg: usize) -> Result<()> {
    let mut attempt = 0;
    loop {
        match fetch(sh, client, seg).await {
            Ok(()) => return Ok(()),
            Err(e @ Error::PieceKeepsFailing { .. }) => return Err(e),
            Err(_) if sh.stop.is_cancelled() => return Ok(()),
            Err(e) => {
                attempt += 1;
                if attempt > sh.opts.max_retries {
                    return Err(e);
                }
                // 0.2 s, then 2, 4, 8, 10, 10 ... seconds
                let delay = if attempt == 1 {
                    Duration::from_millis(200)
                } else {
                    Duration::from_secs((1u64 << (attempt - 1)).min(10))
                };
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = sh.stop.cancelled() => return Ok(()),
                }
            }
        }
    }
}

/// Fetch what is left of segment `seg` and write it into place. Returns early
/// (Ok) if another connection takes over the rest of it.
async fn fetch(sh: &Shared, client: &Client, seg: usize) -> Result<()> {
    let (start, end) = {
        let b = sh.book.lock().unwrap();
        (b.schedule.get(seg).pos, b.schedule.get(seg).end)
    };
    if start >= end {
        return Ok(());
    }
    let request = client
        .get(&sh.url)
        .header(header::RANGE, format!("bytes={}-{}", start, end - 1))
        .send();
    let resp = tokio::select! {
        r = tokio::time::timeout(sh.opts.read_timeout, request) => r.map_err(|_| Error::Timeout)??,
        _ = sh.stop.cancelled() => return Ok(()),
    };
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return Err(Error::RangeIgnored(resp.status().as_u16()));
    }
    let got = resp
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range);
    if got.map(|(s, _, _)| s) != Some(start) {
        return Err(Error::WrongRange);
    }

    let mut body = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            n = tokio::time::timeout(sh.opts.read_timeout, body.next()) => n.map_err(|_| Error::Timeout)?,
            _ = sh.stop.cancelled() => return Ok(()),
        };
        let Some(chunk) = next else {
            let left = sh.book.lock().unwrap().schedule.get(seg).remaining();
            return if left == 0 {
                Ok(())
            } else {
                Err(Error::ClosedEarly)
            };
        };
        let chunk = chunk?;
        let (finished, complete) = {
            let mut b = sh.book.lock().unwrap();
            let Book { schedule, pieces } = &mut *b;
            let sg = schedule.get_mut(seg);
            // The tail may have been handed to another connection meanwhile.
            let n = (chunk.len() as u64).min(sg.remaining());
            let pos = sg.pos;
            let mut complete = Vec::new();
            if n > 0 {
                write_at(&sh.file, &chunk[..n as usize], pos)?;
                sg.pos += n;
                sh.done.fetch_add(n, Ordering::Relaxed);
                sh.fetched.fetch_add(n, Ordering::Relaxed);
                if let Some(pb) = pieces {
                    complete = pb.wrote(pos, pos + n, sh.size);
                }
            }
            (sg.remaining() == 0, complete)
        };
        for i in complete {
            check_piece(sh, i).await?;
        }
        if finished {
            return Ok(());
        }
    }
}

/// For servers without Range support: one connection, front to back.
async fn single_stream(
    client: &Client,
    remote: &RemoteFile,
    out: &Path,
    opts: &Options,
    cancel: CancellationToken,
    progress: watch::Sender<Progress>,
) -> Result<Outcome> {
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
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&part)?;
    let mut whole = opts.checksums.whole.as_ref().map(|c| c.algorithm.hasher());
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
        file.write_all(&chunk)?;
        if let Some(h) = &mut whole {
            h.update(&chunk);
        }
        done += chunk.len() as u64;
        if last_publish.elapsed() >= Duration::from_millis(200) {
            progress.send_replace(Progress {
                downloaded: done,
                total,
                active_connections: 1,
                resumed_from: 0,
                pieces_repaired: 0,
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
    });
    if let Some(total) = expected {
        if done != total {
            return Err(Error::Incomplete { done, total });
        }
    }
    // Without Range support a damaged piece can't be fetched on its own, so
    // any mismatch fails the download.
    let mut bad = None;
    if let Some(expected) = &opts.checksums.whole {
        if whole.map(|h| h.finalize()).as_ref() != Some(&expected.digest) {
            bad = Some("the downloaded file".to_owned());
        }
    }
    if let (None, Some(pieces)) = (&bad, &opts.checksums.pieces) {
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
    drop(file);
    fs::rename(&part, out)?;
    Ok(Outcome::Completed(Summary {
        path: out.to_owned(),
        transferred: done,
        elapsed: started.elapsed(),
        resumed_from: 0,
        segmented: false,
        verified: !opts.checksums.is_empty(),
        pieces_repaired: 0,
    }))
}
