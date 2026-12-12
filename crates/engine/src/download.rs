//! Running a download: segmented over many connections, or a single stream.

use crate::error::{Error, Result};
use crate::fileio::write_at;
use crate::probe::{parse_content_range, RemoteFile};
use crate::schedule::Schedule;
use crate::state;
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
}

#[derive(Debug)]
pub struct Summary {
    pub path: PathBuf,
    /// Bytes fetched in this session (excludes resumed bytes).
    pub transferred: u64,
    pub elapsed: Duration,
    pub resumed_from: u64,
    pub segmented: bool,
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

/// State shared by the connections of one segmented download.
struct Shared {
    schedule: Mutex<Schedule>,
    file: File,
    url: String,
    opts: Options,
    done: AtomicU64,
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

    let saved = if part.exists() {
        state::load(&state_path, size, &remote.validator)
    } else {
        None
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&part)?;
    let schedule = match saved {
        Some(ranges) => Schedule::from_ranges(ranges, opts.min_split),
        None => {
            file.set_len(0)?; // discard anything stale, then reserve the full size
            file.set_len(size)?;
            Schedule::split(size, opts.connections, opts.min_split)
        }
    };
    let resumed_from = size - schedule.remaining_bytes();

    let sh = Arc::new(Shared {
        schedule: Mutex::new(schedule),
        file,
        url: remote.url.clone(),
        opts: opts.clone(),
        done: AtomicU64::new(resumed_from),
        active: AtomicUsize::new(0),
        stop: cancel.child_token(),
        failure: Mutex::new(None),
    });
    let save = |sh: &Shared| {
        let ranges = sh.schedule.lock().unwrap().remaining_ranges();
        state::save(&state_path, &remote.url, size, &remote.validator, ranges)
    };
    let publish = |sh: &Shared| {
        progress.send_replace(Progress {
            downloaded: sh.done.load(Ordering::Relaxed),
            total: Some(size),
            active_connections: sh.active.load(Ordering::Relaxed),
            resumed_from,
        });
    };

    let started = Instant::now();
    let mut workers = JoinSet::new();
    for id in 0..opts.connections {
        let (sh, client) = (sh.clone(), client.clone());
        workers.spawn(async move { worker(id, sh, client).await });
    }
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let mut last_save = Instant::now();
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
    publish(&sh);

    let remaining = sh.schedule.lock().unwrap().remaining_bytes();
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
    sh.file.sync_all()?;
    drop(sh); // close the file before renaming it (required on Windows)
    fs::rename(&part, out)?;
    let _ = fs::remove_file(&state_path);
    Ok(Outcome::Completed(Summary {
        path: out.to_owned(),
        transferred: size - resumed_from,
        elapsed: started.elapsed(),
        resumed_from,
        segmented: true,
    }))
}

fn fail(sh: &Shared, err: Error) {
    sh.failure.lock().unwrap().get_or_insert(err);
    sh.stop.cancel();
}

/// One connection: claim a segment, fetch it, repeat until nothing is left.
async fn worker(id: usize, sh: Arc<Shared>, client: Client) {
    let delay = sh.opts.connect_stagger * id as u32;
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = sh.stop.cancelled() => return,
    }
    while !sh.stop.is_cancelled() {
        let Some(seg) = sh.schedule.lock().unwrap().claim(id) else {
            return;
        };
        sh.active.fetch_add(1, Ordering::Relaxed);
        let result = fetch_with_retries(&sh, &client, seg).await;
        sh.active.fetch_sub(1, Ordering::Relaxed);
        sh.schedule.lock().unwrap().release(seg);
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
        let s = sh.schedule.lock().unwrap();
        (s.get(seg).pos, s.get(seg).end)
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
            let left = sh.schedule.lock().unwrap().get(seg).remaining();
            return if left == 0 {
                Ok(())
            } else {
                Err(Error::ClosedEarly)
            };
        };
        let chunk = chunk?;
        let finished = {
            let mut s = sh.schedule.lock().unwrap();
            let sg = s.get_mut(seg);
            // The tail may have been handed to another connection meanwhile.
            let n = (chunk.len() as u64).min(sg.remaining()) as usize;
            if n > 0 {
                write_at(&sh.file, &chunk[..n], sg.pos)?;
                sg.pos += n as u64;
                sh.done.fetch_add(n as u64, Ordering::Relaxed);
            }
            sg.remaining() == 0
        };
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
    let mut file = File::create(&part)?;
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
        done += chunk.len() as u64;
        if last_publish.elapsed() >= Duration::from_millis(200) {
            progress.send_replace(Progress {
                downloaded: done,
                total,
                active_connections: 1,
                resumed_from: 0,
            });
            last_publish = Instant::now();
        }
    }
    progress.send_replace(Progress {
        downloaded: done,
        total,
        active_connections: 0,
        resumed_from: 0,
    });
    if let Some(total) = expected {
        if done != total {
            return Err(Error::Incomplete { done, total });
        }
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
    }))
}
