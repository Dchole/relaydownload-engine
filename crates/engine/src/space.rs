//! Whether a download fits on its disk.
//!
//! Every running download says how much it still has to write, so that a new
//! one is only started when there is room for all of them.

use crate::{Error, Result};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// What running downloads still need, in this program.
static CLAIMS: Mutex<Claims> = Mutex::new(Claims {
    next: 0,
    held: Vec::new(),
});

struct Claims {
    next: u64,
    held: Vec<Held>,
}

struct Held {
    id: u64,
    volume: Volume,
    bytes: u64,
}

/// Room for one download, kept for it until this is dropped.
#[derive(Debug)]
pub struct Claim {
    id: u64,
}

fn claims() -> MutexGuard<'static, Claims> {
    CLAIMS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Claim {
    /// Keep `bytes` for a download into `folder`, or fail when there isn't
    /// that much besides what other downloads to the same disk still need.
    /// A disk that doesn't tell its free space is taken to have enough.
    pub fn new(folder: &Path, bytes: u64) -> Result<Claim> {
        let folder = existing(folder);
        claims().add(volume(&folder), bytes, free(&folder))
    }

    /// Do something that takes the space on the disk itself (as reserving a
    /// whole file does on Windows). `rest` tells what is still needed then.
    pub fn take(
        &self,
        what: impl FnOnce() -> std::io::Result<()>,
        rest: impl FnOnce() -> u64,
    ) -> std::io::Result<()> {
        let mut all = claims();
        what()?;
        all.lower(self.id, rest());
        Ok(())
    }

    /// Only this much is still missing.
    pub fn missing(&self, bytes: u64) {
        claims().lower(self.id, bytes);
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        claims().held.retain(|h| h.id != self.id);
    }
}

impl Claims {
    fn add(&mut self, volume: Option<Volume>, bytes: u64, free: Option<u64>) -> Result<Claim> {
        let id = self.next;
        self.next += 1;
        if let Some(volume) = volume {
            let others = self.held.iter().filter(|h| h.volume == volume);
            let promised = others.fold(0u64, |sum, h| sum.saturating_add(h.bytes));
            if let Some(free) = free.filter(|f| bytes > f.saturating_sub(promised)) {
                return Err(Error::NoSpace {
                    needed: bytes,
                    free,
                    promised,
                });
            }
            self.held.push(Held { id, volume, bytes });
        }
        Ok(Claim { id })
    }

    fn lower(&mut self, id: u64, bytes: u64) {
        if let Some(h) = self.held.iter_mut().find(|h| h.id == id) {
            h.bytes = h.bytes.min(bytes);
        }
    }
}

/// `path`, or the nearest folder above it that is there.
fn existing(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let there = path.ancestors().find(|p| p.exists());
    there.unwrap_or(&path).to_owned()
}

/// How much of the disk the file at `path` takes up: less than its length
/// where parts of it were never written. 0 when there is none.
pub fn on_disk(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| allocated(path, &m))
}

#[cfg(unix)]
type Volume = u64;

#[cfg(unix)]
fn volume(path: &Path) -> Option<Volume> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.dev())
}

/// What this user may still write there. None for a file system that doesn't
/// say (some network and virtual ones report a size of 0).
#[cfg(unix)]
fn free(path: &Path) -> Option<u64> {
    let s = rustix::fs::statvfs(path).ok()?;
    (s.f_blocks > 0).then(|| s.f_bavail.saturating_mul(s.f_frsize))
}

#[cfg(unix)]
fn allocated(_: &Path, m: &Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::blocks(m).saturating_mul(512)
}

#[cfg(windows)]
type Volume = Vec<u16>;

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// The folder a disk is mounted at, such as `C:\`.
#[cfg(windows)]
fn volume(path: &Path) -> Option<Volume> {
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
    let path = wide(path);
    let mut root = vec![0u16; path.len().max(260) + 1];
    // SAFETY: `path` ends with a 0, and `root` is as long as we say.
    let ok = unsafe { GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) };
    let end = root.iter().position(|&c| c == 0)?;
    root.truncate(end);
    (ok != 0).then_some(root)
}

/// What this user may still write there.
#[cfg(windows)]
fn free(path: &Path) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path = wide(path);
    let mut bytes = 0u64;
    // SAFETY: `path` ends with a 0; the other pointers are to one number, or
    // null for what we don't want to know.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut bytes,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(bytes)
}

#[cfg(windows)]
fn allocated(path: &Path, m: &Metadata) -> u64 {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError, NO_ERROR};
    use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};
    let path = wide(path);
    let mut high = 0u32;
    // SAFETY: `path` ends with a 0, and `high` is one number.
    let (low, error) = unsafe {
        SetLastError(NO_ERROR);
        let low = GetCompressedFileSizeW(path.as_ptr(), &mut high);
        (low, GetLastError())
    };
    if low == INVALID_FILE_SIZE && error != NO_ERROR {
        return m.len();
    }
    u64::from(high) << 32 | u64::from(low)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none() -> Claims {
        Claims {
            next: 0,
            held: Vec::new(),
        }
    }

    /// Any volume will do, as long as they differ.
    fn disk(n: u8) -> Option<Volume> {
        #[cfg(unix)]
        return Some(n.into());
        #[cfg(windows)]
        return Some(vec![n.into()]);
    }

    #[test]
    fn counts_what_other_downloads_to_the_same_disk_need() {
        let mut all = none();
        let first = all.add(disk(1), 60, Some(100)).unwrap();
        let full = all.add(disk(1), 50, Some(100)).unwrap_err();
        assert!(
            matches!(
                full,
                Error::NoSpace {
                    needed: 50,
                    free: 100,
                    promised: 60
                }
            ),
            "{full:?}"
        );
        let other = all.add(disk(2), 50, Some(100)).unwrap();
        // The first one wrote 20: now both of them fit.
        all.lower(first.id, 40);
        let second = all.add(disk(1), 40, Some(80)).unwrap();
        // It never needs more than it said.
        all.lower(first.id, 90);
        assert!(all.add(disk(1), 1, Some(80)).is_err());
        for claim in [first, other, second] {
            std::mem::forget(claim); // these aren't among the real ones
        }
    }

    #[test]
    fn a_disk_that_does_not_tell_is_no_reason_to_refuse() {
        let mut all = none();
        std::mem::forget(all.add(disk(1), u64::MAX, None).unwrap());
        std::mem::forget(all.add(None, u64::MAX, Some(1)).unwrap());
    }

    #[test]
    fn asks_the_real_disk() {
        let dir = std::env::temp_dir();
        let new = dir.join("relay-space-not-there").join("deeper");
        assert_eq!(volume(&existing(&new)), volume(&existing(&dir)));
        assert!(free(&dir).is_some());
        assert!(matches!(
            Claim::new(&new, u64::MAX / 2),
            Err(Error::NoSpace { .. })
        ));
        let claim = Claim::new(&new, 1).unwrap();
        assert!(claims().held.iter().any(|h| h.id == claim.id));
        let id = claim.id;
        drop(claim);
        assert!(!claims().held.iter().any(|h| h.id == id));
    }

    #[test]
    fn knows_what_a_file_takes_up() {
        let file = std::env::temp_dir().join(format!("relay-space-{}", std::process::id()));
        assert_eq!(on_disk(&file), 0);
        std::fs::write(&file, vec![7u8; 100_000]).unwrap();
        std::fs::File::open(&file).unwrap().sync_all().ok();
        let size = on_disk(&file);
        std::fs::remove_file(&file).unwrap();
        assert!((100_000..400_000).contains(&size), "{size}");
    }
}
