//! Reading a file while it's still being downloaded, to watch a video before
//! all of it is there. A reader gets what has arrived, waits for what hasn't,
//! and has the download fetch that first.
//!
//! Give an [`Early`] to the download ([`Options::early`](crate::Options::early)
//! and the like), and read from it meanwhile.

use crate::fileio::read_at;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// How often a reader looks whether its data has arrived.
const LOOK: Duration = Duration::from_millis(40);
/// How often it asks for its data to come first: what one more connection
/// does shows only after its request is answered.
const ASK: Duration = Duration::from_millis(120);

/// A download's file as far as it is there. Empty until the download has
/// started, and again after it stopped.
#[derive(Default)]
pub struct Early {
    now: Mutex<Option<Source>>,
    silent: AtomicBool,
}

impl std::fmt::Debug for Early {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Early")
    }
}

/// What can be said about the file so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EarlyFile {
    /// Its whole size, if known.
    pub size: Option<u64>,
    /// It's a video whose sound comes separately, and isn't in here.
    pub silent: bool,
}

/// A file downloaded in parts, in any order.
pub(crate) trait Parts: Send + Sync {
    /// How many bytes from `pos` on are there.
    fn ready(&self, pos: u64) -> u64;
    /// Someone waits for the data at `pos`.
    fn want(&self, pos: u64);
}

#[derive(Clone)]
enum Source {
    Parts {
        parts: Weak<dyn Parts>,
        path: PathBuf,
        size: u64,
        end: Arc<AtomicU8>,
    },
    /// A file written from its beginning to its end.
    Growing {
        path: PathBuf,
        size: Option<u64>,
        end: Arc<AtomicU8>,
    },
    #[cfg(feature = "torrent")]
    Torrent {
        torrent: Weak<librqbit::ManagedTorrent>,
        end: Arc<AtomicU8>,
    },
}

const RUNNING: u8 = 0;
const STOPPED: u8 = 1;
const COMPLETE: u8 = 2;

/// While it lives, the file can be read.
pub(crate) struct Shown {
    early: Arc<Early>,
    end: Arc<AtomicU8>,
}

impl Shown {
    /// All of the file is there, and is at `path` now or in a moment: it can
    /// be read to its end.
    pub fn complete(self, path: &Path) {
        if let Some(Source::Parts { path: at, .. } | Source::Growing { path: at, .. }) =
            self.early.lock().as_mut()
        {
            *at = path.to_owned();
        }
        self.end.store(COMPLETE, Ordering::Release);
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        let end = &self.end;
        if end
            .compare_exchange(RUNNING, STOPPED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            *self.early.lock() = None;
        }
    }
}

impl Early {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Source>> {
        self.now.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn show_parts(
        self: &Arc<Self>,
        parts: Weak<dyn Parts>,
        path: PathBuf,
        size: u64,
    ) -> Shown {
        let end = Arc::new(AtomicU8::new(RUNNING));
        *self.lock() = Some(Source::Parts {
            parts,
            path,
            size,
            end: end.clone(),
        });
        Shown {
            early: self.clone(),
            end,
        }
    }

    pub(crate) fn show_growing(self: &Arc<Self>, path: PathBuf, size: Option<u64>) -> Shown {
        let end = Arc::new(AtomicU8::new(RUNNING));
        *self.lock() = Some(Source::Growing {
            path,
            size,
            end: end.clone(),
        });
        Shown {
            early: self.clone(),
            end,
        }
    }

    #[cfg(feature = "torrent")]
    pub(crate) fn show_torrent(self: &Arc<Self>, torrent: &Arc<librqbit::ManagedTorrent>) -> Shown {
        let end = Arc::new(AtomicU8::new(RUNNING));
        *self.lock() = Some(Source::Torrent {
            torrent: Arc::downgrade(torrent),
            end: end.clone(),
        });
        Shown {
            early: self.clone(),
            end,
        }
    }

    /// The picture's sound comes in another file.
    pub(crate) fn set_silent(&self, silent: bool) {
        self.silent.store(silent, Ordering::Relaxed);
    }

    /// What there is to read: `None` before the download has begun to write
    /// and after it stopped. A torrent's sizes are in its
    /// [`TorrentInfo`](crate::TorrentInfo).
    pub fn file(&self) -> Option<EarlyFile> {
        let size = match self.lock().as_ref()? {
            Source::Parts { size, .. } => Some(*size),
            Source::Growing { size, .. } => *size,
            #[cfg(feature = "torrent")]
            Source::Torrent { .. } => None,
        };
        Some(EarlyFile {
            size,
            silent: self.silent.load(Ordering::Relaxed),
        })
    }

    /// Read on from byte `pos`: of a torrent's file number `file`, or of the
    /// only file. `None` when there's nothing to read (yet, or any more).
    pub async fn read_from(&self, file: usize, pos: u64) -> Option<io::Result<EarlyReader>> {
        let source = self.lock().clone()?;
        Some(EarlyReader::open(source, file, pos).await)
    }
}

/// Reads a file that is still being downloaded.
pub struct EarlyReader(Reader);

enum Reader {
    Parts {
        parts: Weak<dyn Parts>,
        file: File,
        size: u64,
        pos: u64,
        end: Arc<AtomicU8>,
        asked: Option<Instant>,
    },
    Growing {
        file: File,
        pos: u64,
        end: Arc<AtomicU8>,
    },
    #[cfg(feature = "torrent")]
    Torrent {
        stream: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
        end: Arc<AtomicU8>,
    },
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "the download stopped")
}

impl EarlyReader {
    async fn open(source: Source, file: usize, pos: u64) -> io::Result<Self> {
        #[cfg(not(feature = "torrent"))]
        let _ = file;
        Ok(EarlyReader(match source {
            Source::Parts {
                parts,
                path,
                size,
                end,
            } => Reader::Parts {
                parts,
                file: File::open(path)?,
                size,
                pos,
                end,
                asked: None,
            },
            Source::Growing { path, end, .. } => Reader::Growing {
                file: File::open(path)?,
                pos,
                end,
            },
            #[cfg(feature = "torrent")]
            Source::Torrent { torrent, end } => {
                use tokio::io::AsyncSeekExt;
                let torrent = torrent.upgrade().ok_or_else(stopped)?;
                let mut stream = torrent.stream(file).await.map_err(io::Error::other)?;
                stream.seek(io::SeekFrom::Start(pos)).await?;
                Reader::Torrent {
                    stream: Box::new(stream),
                    end,
                }
            }
        }))
    }

    /// The next bytes, at most `max`, once there are any; none at the end of
    /// the file. An error of the kind `Interrupted` when the download stopped
    /// before they came.
    pub async fn next(&mut self, max: usize) -> io::Result<Vec<u8>> {
        match &mut self.0 {
            Reader::Parts {
                parts,
                file,
                size,
                pos,
                end,
                asked,
            } => loop {
                if *pos >= *size {
                    return Ok(Vec::new());
                }
                // How it ended is said before the parts go.
                let how = end.load(Ordering::Acquire);
                let ready = match (how, parts.upgrade()) {
                    (COMPLETE, _) => *size - *pos,
                    (RUNNING, Some(p)) => {
                        let n = p.ready(*pos);
                        if n == 0 && asked.is_none_or(|a| a.elapsed() >= ASK) {
                            p.want(*pos);
                            *asked = Some(Instant::now());
                        }
                        n
                    }
                    (RUNNING, None) => 0, // about to say how it ended
                    _ => return Err(stopped()),
                };
                if ready > 0 {
                    let mut buf = vec![0; ready.min(max as u64) as usize];
                    read_at(file, &mut buf, *pos)?;
                    *pos += buf.len() as u64;
                    return Ok(buf);
                }
                tokio::time::sleep(LOOK).await;
            },
            Reader::Growing { file, pos, end } => loop {
                let how = end.load(Ordering::Acquire);
                let ready = file.metadata()?.len().saturating_sub(*pos);
                if ready > 0 {
                    let mut buf = vec![0; ready.min(max as u64) as usize];
                    read_at(file, &mut buf, *pos)?;
                    *pos += buf.len() as u64;
                    return Ok(buf);
                }
                match how {
                    COMPLETE => return Ok(Vec::new()),
                    STOPPED => return Err(stopped()),
                    _ => tokio::time::sleep(LOOK).await,
                }
            },
            #[cfg(feature = "torrent")]
            Reader::Torrent { stream, end } => {
                use tokio::io::AsyncReadExt;
                let mut buf = vec![0; max];
                let n = loop {
                    if end.load(Ordering::Acquire) == STOPPED {
                        return Err(stopped()); // no more data comes by itself
                    }
                    tokio::select! {
                        n = stream.read(&mut buf) => break n.map_err(|_| stopped())?,
                        _ = tokio::time::sleep(ASK) => {}
                    }
                };
                buf.truncate(n);
                Ok(buf)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[tokio::test]
    async fn follows_a_growing_file_to_its_end() {
        let path = std::env::temp_dir().join(format!("relay-early-{}", std::process::id()));
        let mut out = File::create(&path).unwrap();
        out.write_all(b"one ").unwrap();
        let early = Early::new();
        assert!(early.read_from(0, 0).await.is_none());
        let shown = early.show_growing(path.clone(), None);
        assert_eq!(early.file().unwrap().size, None);
        let mut r = early.read_from(0, 0).await.unwrap().unwrap();
        assert_eq!(r.next(99).await.unwrap(), b"one ");
        let to = path.clone();
        let more = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            out.write_all(b"two").unwrap();
            shown.complete(&to);
        });
        assert_eq!(r.next(99).await.unwrap(), b"two");
        more.await.unwrap();
        assert_eq!(r.next(99).await.unwrap(), b"");
        // Again from the middle, now that it's complete.
        let mut r = early.read_from(0, 2).await.unwrap().unwrap();
        assert_eq!(r.next(99).await.unwrap(), b"e two");
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn says_when_the_download_stopped() {
        let path = std::env::temp_dir().join(format!("relay-early-stop-{}", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        let early = Early::new();
        let shown = early.show_growing(path.clone(), Some(5));
        let mut r = early.read_from(0, 1).await.unwrap().unwrap();
        drop(shown);
        let e = r.next(9).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        std::fs::remove_file(&path).unwrap();
    }
}
