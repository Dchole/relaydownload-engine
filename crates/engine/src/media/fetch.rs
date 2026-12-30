//! Fetching a stream's tracks: many segments at a time, written in order,
//! resumable, decrypted when the playlist says AES-128.

use super::output::{self, Container, Joined, Part};
use super::{hls, resolve, MediaChoice, MediaInfo, Role, Seg, Source, TrackPlan};
use crate::download::{download, with_suffix, Options, Outcome, Progress};
use crate::error::{Error, Result};
use crate::limit::SpeedLimit;
use crate::probe::probe;
use crate::sources::Target;
use aes::cipher::{block_padding::Pkcs7, BlockModeDecrypt, KeyIvInit};
use futures_util::{stream, StreamExt, TryStreamExt};
use reqwest::{header, Client};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::{watch, Semaphore};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct MediaOptions {
    /// Segments fetched at once, over all tracks.
    pub connections: usize,
    pub read_timeout: Duration,
    /// Tries per segment before the download fails.
    pub max_retries: u32,
    pub limit: Option<Arc<SpeedLimit>>,
    /// ffmpeg, for what can't be joined here (`None`: look for it).
    pub ffmpeg: Option<PathBuf>,
    /// yt-dlp, for a site's video ([`StreamKind::Site`](super::StreamKind)).
    pub ytdlp: Option<PathBuf>,
    /// For a site's video: the browser's cookies, page and user agent.
    pub browser: Option<crate::browser::BrowserContext>,
    /// For a site's video (other downloads get it from the client).
    pub proxy: Option<String>,
    /// Deno, for YouTube's videos ([`SiteOptions::deno`](super::SiteOptions)).
    pub deno: Option<PathBuf>,
    /// Lets the video (or the sound alone) be read while it's downloaded.
    pub early: Option<Arc<crate::Early>>,
}

impl Default for MediaOptions {
    fn default() -> Self {
        MediaOptions {
            connections: 8,
            read_timeout: Duration::from_secs(30),
            max_retries: 5,
            limit: None,
            ffmpeg: None,
            ytdlp: None,
            deno: None,
            browser: None,
            proxy: None,
            early: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaStage {
    #[default]
    Starting,
    Downloading,
    /// A live stream: recording until stopped.
    Recording,
    /// Joining the tracks into one file.
    Joining,
}

/// A snapshot published a few times a second.
#[derive(Debug, Clone, Default)]
pub struct MediaProgress {
    pub stage: MediaStage,
    /// Bytes fetched, including any from an earlier, resumed session.
    pub downloaded: u64,
    /// From the bandwidths and the length; the real size is only known at
    /// the end.
    pub estimated_total: Option<u64>,
    pub segments_done: usize,
    /// `None` for a live stream.
    pub segments_total: Option<usize>,
    /// Seconds of video fetched (of the track furthest behind).
    pub seconds_done: f64,
    pub seconds_total: Option<f64>,
    pub resumed_from: u64,
    /// How much is done, 0.0 to 1.0 (`None` for a live stream): the share
    /// of each track's length that is in, weighted by its bandwidth, or of
    /// the estimated size if that is further, since sizes aren't known in
    /// advance.
    pub done: Option<f64>,
}

impl MediaProgress {
    /// 0.0 to 1.0, if known.
    pub fn fraction(&self) -> Option<f64> {
        self.done
    }
}

#[derive(Debug)]
pub struct MediaSummary {
    pub path: PathBuf,
    /// Bytes fetched in this session.
    pub transferred: u64,
    pub size: u64,
    pub elapsed: Duration,
    pub joined: Joined,
    /// Kept as separate files when they couldn't be joined (no ffmpeg).
    pub other_files: Vec<PathBuf>,
    pub resumed_from: u64,
}

#[derive(Debug)]
pub enum MediaOutcome {
    Completed(MediaSummary),
    Paused,
}

/// Saved for resuming.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct State {
    url: String,
    choice: MediaChoice,
    tracks: Vec<TrackState>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct TrackState {
    /// Segments written (the init segment counts as one).
    written: usize,
    bytes: u64,
    seconds: f64,
}

struct Shared {
    client: Client,
    opts: MediaOptions,
    slots: Semaphore,
    downloaded: AtomicU64,
    segments_done: AtomicUsize,
    /// Each track's length in seconds.
    lengths: Vec<f64>,
    keys: tokio::sync::Mutex<HashMap<String, [u8; 16]>>,
    state: Mutex<(State, Instant)>,
    state_path: PathBuf,
    cancel: CancellationToken,
}

impl Shared {
    fn save(&self, force: bool) {
        let mut s = self.state.lock().unwrap();
        if force || s.1.elapsed() >= Duration::from_secs(1) {
            if let Ok(json) = serde_json::to_vec(&s.0) {
                let tmp = with_suffix(&self.state_path, ".tmp");
                if std::fs::write(&tmp, json).is_ok() {
                    let _ = std::fs::rename(&tmp, &self.state_path);
                }
            }
            s.1 = Instant::now();
        }
    }
}

/// Download `choice` from the stream `info` into `out`. The extension of
/// `out` is replaced by what the content turns out to be (`.mp4`, `.ts`…);
/// the summary has the path. Cancel to pause; a live stream is then saved
/// as recorded so far. Calling again after a pause resumes.
///
/// A fresh link to the same stream (another sign-in token in its query, as
/// when the old one expired) resumes too.
pub async fn download_media(
    client: &Client,
    info: &MediaInfo,
    choice: &MediaChoice,
    out: &Path,
    opts: &MediaOptions,
    cancel: CancellationToken,
    progress: watch::Sender<MediaProgress>,
) -> Result<MediaOutcome> {
    if info.kind == super::StreamKind::Site {
        let site = super::SiteOptions {
            ytdlp: opts
                .ytdlp
                .clone()
                .ok_or_else(|| Error::Media("yt-dlp is needed for this site's videos".into()))?,
            ffmpeg: opts.ffmpeg.clone().or_else(output::find_ffmpeg),
            browser: opts.browser.clone(),
            proxy: opts.proxy.clone(),
            deno: opts.deno.clone(),
        };
        return super::download_site(info, choice, out, opts, &site, cancel, progress).await;
    }
    let started = Instant::now();
    let tracks = resolve(client, info, choice).await?;
    let state_path = with_suffix(out, ".media.dmstate");
    let fresh = State {
        url: info.url.clone(),
        choice: choice.clone(),
        tracks: vec![TrackState::default(); tracks.len()],
    };
    let saved = std::fs::read(&state_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<State>(&b).ok())
        .filter(|s| {
            same_stream(&s.url, &fresh.url)
                && s.choice == fresh.choice
                && s.tracks.len() == fresh.tracks.len()
        });
    let live = tracks
        .iter()
        .any(|t| matches!(&t.source, Source::Segments { live: Some(_), .. }));
    // A live recording isn't resumed: the old segments are gone.
    let state = saved.filter(|_| !live).unwrap_or(fresh);
    let resumed_from: u64 = state.tracks.iter().map(|t| t.bytes).sum();
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }

    let total_segments: Option<usize> = (!live).then(|| {
        tracks
            .iter()
            .map(|t| match &t.source {
                Source::Segments { init, segs, .. } => segs.len() + init.is_some() as usize,
                Source::Whole(_) => 1,
            })
            .sum()
    });
    // Each track's length, and its weight in the progress: its bandwidth.
    let lengths: Vec<f64> = tracks
        .iter()
        .map(|t| match &t.source {
            Source::Segments { segs, .. } => segs.iter().map(|s| s.duration).sum(),
            Source::Whole(_) => info.duration.unwrap_or(0.0),
        })
        .collect();
    let weights: Vec<f64> = tracks
        .iter()
        .map(|t| {
            let bandwidth = match t.role {
                Role::Video => choice
                    .video
                    .as_ref()
                    .and_then(|id| info.variants.iter().find(|v| &v.id == id))
                    .map(|v| v.bandwidth),
                Role::Audio => choice
                    .audio
                    .as_ref()
                    .and_then(|id| info.audio.iter().find(|a| &a.id == id))
                    .map(|a| a.bandwidth),
            };
            bandwidth.filter(|b| *b > 0).map_or(1.0, |b| b as f64)
        })
        .collect();
    let seconds_total = (!live).then(|| lengths.iter().copied().fold(0.0, f64::max));
    let sh = Arc::new(Shared {
        client: client.clone(),
        opts: opts.clone(),
        slots: Semaphore::new(opts.connections.max(1)),
        downloaded: AtomicU64::new(resumed_from),
        segments_done: AtomicUsize::new(state.tracks.iter().map(|t| t.written).sum()),
        lengths: lengths.clone(),
        keys: Default::default(),
        state: Mutex::new((state.clone(), Instant::now())),
        state_path: state_path.clone(),
        cancel: cancel.clone(),
    });

    // Progress, a few times a second.
    let estimated_total = info.estimate(choice);
    let publisher = {
        let sh = sh.clone();
        let progress = progress.clone();
        tokio::spawn(async move {
            loop {
                let seconds: Vec<f64> = sh
                    .state
                    .lock()
                    .unwrap()
                    .0
                    .tracks
                    .iter()
                    .map(|t| t.seconds)
                    .collect();
                // The track that is furthest behind: all are needed.
                let seconds_done = seconds.iter().copied().reduce(f64::min).unwrap_or(0.0);
                let (mut done, mut all) = (0.0, 0.0);
                for ((s, len), w) in seconds.iter().zip(&lengths).zip(&weights) {
                    if *len > 0.0 {
                        done += w * (s / len).min(1.0);
                        all += w;
                    }
                }
                // Segments count once written, in order, while several are
                // fetched at once: until they are, go by the bytes in and
                // the estimated size (short of the end, which it can miss).
                let by_bytes = estimated_total
                    .filter(|t| *t > 0)
                    .map(|t| (sh.downloaded.load(Ordering::Relaxed) as f64 / t as f64).min(0.99));
                let fraction =
                    (!live && all > 0.0).then(|| (done / all).max(by_bytes.unwrap_or(0.0)));
                progress.send_modify(|p| {
                    if p.stage == MediaStage::Starting {
                        p.stage = if live {
                            MediaStage::Recording
                        } else {
                            MediaStage::Downloading
                        };
                    }
                    p.downloaded = sh.downloaded.load(Ordering::Relaxed);
                    p.estimated_total = estimated_total;
                    p.segments_done = sh.segments_done.load(Ordering::Relaxed);
                    p.segments_total = total_segments;
                    p.seconds_done = seconds_done;
                    p.seconds_total = seconds_total;
                    p.resumed_from = resumed_from;
                    p.done = fraction;
                });
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
    };

    let runs = tracks.iter().enumerate().map(|(i, t)| {
        let sh = sh.clone();
        let path = with_suffix(
            out,
            match t.role {
                Role::Video if i == 0 => ".video.part",
                Role::Video => ".video2.part",
                Role::Audio => ".audio.part",
            },
        );
        let done = state.tracks[i].clone();
        // To watch meanwhile: the picture, which has the sound in it if that
        // has no track of its own.
        let early = opts.early.clone().filter(|_| i == 0);
        if let Some(early) = &early {
            early.set_silent(t.role == Role::Video && tracks.iter().any(|t| t.role == Role::Audio));
        }
        async move {
            let container = run_track(&sh, i, t, &path, done, early).await?;
            Ok::<_, Error>(Part {
                role: t.role,
                path,
                container,
            })
        }
    });
    let result = futures_util::future::try_join_all(runs).await;
    publisher.abort();
    let parts = match result {
        Ok(parts) => parts,
        Err(e) => {
            sh.save(true);
            return Err(e);
        }
    };
    if cancel.is_cancelled() && !live {
        sh.save(true);
        return Ok(MediaOutcome::Paused);
    }

    progress.send_modify(|p| {
        p.stage = MediaStage::Joining;
        p.downloaded = sh.downloaded.load(Ordering::Relaxed);
    });
    let ffmpeg = opts.ffmpeg.clone().or_else(output::find_ffmpeg);
    let (path, joined, other_files) = output::finish(parts, out, ffmpeg.as_deref()).await?;
    let _ = std::fs::remove_file(&state_path);
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let downloaded = sh.downloaded.load(Ordering::Relaxed);
    Ok(MediaOutcome::Completed(MediaSummary {
        path,
        transferred: downloaded.saturating_sub(resumed_from),
        size,
        elapsed: started.elapsed(),
        joined,
        other_files,
        resumed_from,
    }))
}

/// Fetch one track into `path`; returns what kind of file it is.
async fn run_track(
    sh: &Arc<Shared>,
    index: usize,
    track: &TrackPlan,
    path: &Path,
    done: TrackState,
    early: Option<Arc<crate::Early>>,
) -> Result<Container> {
    match &track.source {
        Source::Whole(url) => run_whole(sh, index, url, path, track, early).await,
        Source::Segments { init, segs, live } => {
            let file = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(path)
                .await?;
            // Back to the end of the last whole segment.
            file.set_len(done.bytes).await?;
            let shown = early.map(|e| e.show_growing(path.to_owned(), None));
            let mut file = tokio::io::BufWriter::new(file);
            tokio::io::AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(done.bytes)).await?;
            let mut written = done.written;
            let mut head: Vec<u8> = Vec::new();
            if written > 0 {
                head = read_head(path).await;
            }
            let mut items: Vec<(Seg, bool)> = Vec::new();
            if let Some(i) = init {
                items.push((i.clone(), true));
            }
            items.extend(segs.iter().map(|s| (s.clone(), false)));
            let skip = written.min(items.len());
            let mut last_seq = segs.last().map(|s| s.seq);
            let pending = items.split_off(skip);
            write_segments(sh, index, &mut file, pending, &mut written, &mut head).await?;

            // A live stream: keep reading the playlist for new segments.
            if let Some(url) = live {
                let mut quiet_since = Instant::now();
                while !sh.cancel.is_cancelled() {
                    let (new, ended, wait) = match poll_live(sh, url, last_seq).await {
                        Ok(r) => r,
                        Err(_) if quiet_since.elapsed() < Duration::from_secs(60) => {
                            (Vec::new(), false, Duration::from_secs(2))
                        }
                        Err(e) => return Err(e),
                    };
                    if let Some(s) = new.last() {
                        last_seq = Some(s.seq);
                        quiet_since = Instant::now();
                    }
                    let items = new.into_iter().map(|s| (s, false)).collect();
                    write_segments(sh, index, &mut file, items, &mut written, &mut head).await?;
                    if ended {
                        break;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = sh.cancel.cancelled() => {}
                    }
                }
            }
            file.flush().await?;
            if let Some(shown) = shown.filter(|_| !sh.cancel.is_cancelled()) {
                shown.complete(path);
            }
            Ok(output::sniff(&head, track.mime.as_deref()))
        }
    }
}

async fn read_head(path: &Path) -> Vec<u8> {
    let mut buf = vec![0u8; 512];
    match tokio::fs::File::open(path).await {
        Ok(mut f) => {
            let n = tokio::io::AsyncReadExt::read(&mut f, &mut buf)
                .await
                .unwrap_or(0);
            buf.truncate(n);
            buf
        }
        Err(_) => Vec::new(),
    }
}

/// New segments of a live playlist after `last_seq`; whether it ended; how
/// long to wait before asking again.
async fn poll_live(
    sh: &Shared,
    url: &str,
    last_seq: Option<u64>,
) -> Result<(Vec<Seg>, bool, Duration)> {
    let resp = sh.client.get(url).send().await?;
    if !resp.status().is_success() {
        return Err(Error::Status(resp.status().as_u16()));
    }
    let mut final_url = resp.url().clone();
    crate::auth::carry_login(url, &mut final_url);
    let text = resp.text().await?;
    let media = hls::parse_media(&text, &final_url).map_err(Error::Media)?;
    let new: Vec<Seg> = media
        .segments
        .into_iter()
        .filter(|s| last_seq.is_none_or(|l| s.seq > l))
        .collect();
    let wait = Duration::from_secs_f64((media.target_duration / 2.0).clamp(1.0, 10.0));
    Ok((new, !media.live, wait))
}

async fn write_segments(
    sh: &Arc<Shared>,
    index: usize,
    file: &mut tokio::io::BufWriter<tokio::fs::File>,
    items: Vec<(Seg, bool)>,
    written: &mut usize,
    head: &mut Vec<u8>,
) -> Result<()> {
    let per_track = sh.opts.connections.max(1);
    let mut results = stream::iter(items)
        .map(|(seg, _init)| {
            let sh = sh.clone();
            async move {
                let data = fetch_segment(&sh, &seg).await?;
                Ok::<_, Error>((seg, data))
            }
        })
        .buffered(per_track);
    loop {
        let next = tokio::select! {
            n = results.try_next() => match n {
                // Stopping: what's written so far stays.
                Err(_) if sh.cancel.is_cancelled() => None,
                n => n?,
            },
            _ = sh.cancel.cancelled() => None,
        };
        let Some((seg, data)) = next else { break };
        if head.len() < 512 {
            head.extend_from_slice(&data[..data.len().min(512 - head.len())]);
        }
        file.write_all(&data).await?;
        file.flush().await?;
        *written += 1;
        sh.segments_done.fetch_add(1, Ordering::Relaxed);
        {
            let mut s = sh.state.lock().unwrap();
            let t = &mut s.0.tracks[index];
            t.written = *written;
            t.bytes += data.len() as u64;
            t.seconds += seg.duration;
        }
        sh.save(false);
    }
    Ok(())
}

/// One segment, decrypted, with retries.
async fn fetch_segment(sh: &Shared, seg: &Seg) -> Result<Vec<u8>> {
    let mut attempt = 0;
    loop {
        let counted = AtomicU64::new(0);
        let result = {
            let _slot = tokio::select! {
                s = sh.slots.acquire() => s.map_err(|_| Error::Internal("closed".into()))?,
                _ = sh.cancel.cancelled() => return Err(Error::Internal("cancelled".into())),
            };
            fetch_once(sh, seg, &counted).await
        };
        match result {
            Ok(data) => return decrypt(sh, seg, data).await,
            Err(e) => {
                // What this try counted doesn't stay.
                sh.downloaded
                    .fetch_sub(counted.load(Ordering::Relaxed), Ordering::Relaxed);
                attempt += 1;
                let fatal = matches!(e, Error::Status(404 | 410 | 401 | 403)) && attempt >= 2;
                if attempt >= sh.opts.max_retries || fatal || sh.cancel.is_cancelled() {
                    return Err(match e {
                        Error::Status(s) => Error::Media(format!(
                            "a segment of the video failed (HTTP {s}); the link may have expired"
                        )),
                        other => other,
                    });
                }
                let backoff = Duration::from_millis(500 * (1 << attempt.min(5)));
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = sh.cancel.cancelled() => return Err(Error::Internal("cancelled".into())),
                }
            }
        }
    }
}

async fn fetch_once(sh: &Shared, seg: &Seg, counted: &AtomicU64) -> Result<Vec<u8>> {
    let mut req = sh.client.get(&seg.url);
    if let Some((start, len)) = seg.range {
        req = req.header(
            header::RANGE,
            format!("bytes={start}-{}", start + len.max(1) - 1),
        );
    }
    let resp = tokio::time::timeout(sh.opts.read_timeout, req.send())
        .await
        .map_err(|_| Error::Timeout)??;
    let status = resp.status();
    if !status.is_success() {
        return Err(Error::Status(status.as_u16()));
    }
    // A server that ignored the range sends the whole file: cut it out.
    let whole_reply = seg.range.is_some() && status == reqwest::StatusCode::OK;
    let mut data = Vec::with_capacity(resp.content_length().unwrap_or(0).min(64 << 20) as usize);
    let mut body = resp.bytes_stream();
    loop {
        let next = tokio::time::timeout(sh.opts.read_timeout, body.next())
            .await
            .map_err(|_| Error::Timeout)?;
        let Some(chunk) = next else { break };
        let chunk = chunk?;
        if let Some(limit) = &sh.opts.limit {
            limit.take(chunk.len()).await;
        }
        sh.downloaded
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
        counted.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        data.extend_from_slice(&chunk);
        if data.len() > 1 << 30 {
            return Err(Error::Media("a segment is larger than 1 GiB".into()));
        }
    }
    if whole_reply {
        let (start, len) = seg.range.unwrap();
        let end = (start + len) as usize;
        if end > data.len() {
            return Err(Error::ClosedEarly);
        }
        data = data[start as usize..end].to_vec();
    } else if let Some((_, len)) = seg.range {
        if data.len() as u64 != len {
            return Err(Error::ClosedEarly);
        }
    }
    Ok(data)
}

async fn decrypt(sh: &Shared, seg: &Seg, mut data: Vec<u8>) -> Result<Vec<u8>> {
    let Some(key) = &seg.key else {
        return Ok(data);
    };
    let k = get_key(sh, &key.uri).await?;
    let iv = key.iv.unwrap_or_else(|| (seg.seq as u128).to_be_bytes());
    let n = cbc::Decryptor::<aes::Aes128>::new(&k.into(), &iv.into())
        .decrypt_padded::<Pkcs7>(&mut data)
        .map_err(|_| Error::Media("a segment couldn't be decrypted (wrong key?)".into()))?
        .len();
    data.truncate(n);
    Ok(data)
}

async fn get_key(sh: &Shared, uri: &str) -> Result<[u8; 16]> {
    let mut keys = sh.keys.lock().await;
    if let Some(k) = keys.get(uri) {
        return Ok(*k);
    }
    let mut last = None;
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
        }
        match sh.client.get(uri).send().await {
            Ok(r) if r.status().is_success() => {
                let b = r.bytes().await?;
                let k: [u8; 16] = b[..].try_into().map_err(|_| {
                    Error::Media(format!("the decryption key is {} bytes, not 16", b.len()))
                })?;
                keys.insert(uri.to_owned(), k);
                return Ok(k);
            }
            Ok(r) => last = Some(Error::Status(r.status().as_u16())),
            Err(e) => last = Some(e.into()),
        }
    }
    Err(Error::Media(format!(
        "the video's decryption key couldn't be fetched ({})",
        last.map_or_else(String::new, |e| e.to_string())
    )))
}

/// A track that is one whole file: the regular multi-connection download.
async fn run_whole(
    sh: &Arc<Shared>,
    index: usize,
    url: &str,
    path: &Path,
    track: &TrackPlan,
    early: Option<Arc<crate::Early>>,
) -> Result<Container> {
    let remote = probe(&sh.client, url).await?;
    let target = Target::new(remote);
    let opts = Options {
        read_timeout: sh.opts.read_timeout,
        limit: sh.opts.limit.clone(),
        early,
        ..Options::default()
    };
    let (tx, mut rx) = watch::channel(Progress::default());
    // Fold its progress into ours.
    let forward = {
        let sh = sh.clone();
        let length = sh.lengths[index];
        tokio::spawn(async move {
            let mut last = 0u64;
            while rx.changed().await.is_ok() {
                let (now, total) = {
                    let p = rx.borrow();
                    (p.downloaded, p.total)
                };
                if now > last {
                    sh.downloaded.fetch_add(now - last, Ordering::Relaxed);
                    let mut s = sh.state.lock().unwrap();
                    s.0.tracks[index].bytes = now;
                    // Its length in, by the share of its bytes.
                    if let Some(t) = total.filter(|t| *t > 0) {
                        s.0.tracks[index].seconds = length * (now as f64 / t as f64).min(1.0);
                    }
                    last = now;
                }
            }
        })
    };
    let before = sh.state.lock().unwrap().0.tracks[index].bytes;
    sh.downloaded.fetch_sub(
        before.min(sh.downloaded.load(Ordering::Relaxed)),
        Ordering::Relaxed,
    );
    let outcome = download(
        &sh.client,
        &target,
        path,
        &opts,
        sh.cancel.child_token(),
        tx,
    )
    .await;
    let _ = forward.await;
    match outcome? {
        Outcome::Completed(_) => {
            sh.segments_done.fetch_add(1, Ordering::Relaxed);
            let head = read_head(path).await;
            Ok(output::sniff(&head, track.mime.as_deref()))
        }
        Outcome::Paused { .. } => Ok(Container::Other),
    }
}

/// The same stream at two links: the same address but for its query, where
/// sites put the token that lets it be fetched for a while.
fn same_stream(a: &str, b: &str) -> bool {
    let base = |u: &str| u.split(['?', '#']).next().unwrap_or(u).to_owned();
    a == b || base(a) == base(b)
}

#[cfg(test)]
mod tests {
    use super::same_stream;

    #[test]
    fn fresh_tokens_are_the_same_stream() {
        assert!(same_stream(
            "https://cdn.x/v/1/master.m3u8?token=a&exp=1",
            "https://cdn.x/v/1/master.m3u8?token=b&exp=2"
        ));
        assert!(!same_stream(
            "https://cdn.x/v/1/master.m3u8",
            "https://cdn.x/v/2/master.m3u8"
        ));
    }
}
