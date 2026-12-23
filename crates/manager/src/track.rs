//! Finding a finished file again after the user moved or renamed it.
//!
//! File systems give every file and folder a number, which it keeps when it's
//! renamed or moved within its drive. On Windows and macOS the system can say
//! where the file with a number is now. Linux doesn't, so there only a few
//! likely folders are looked through for it. For a move to another drive, Windows
//! has what its shortcuts use ("link tracking").

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// What to know a file by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    /// The drive, as the system numbers it.
    volume: u64,
    /// The file's number there, in hex.
    file: String,
    /// Numbers can be used again once a file is gone: the rest tells whether
    /// it's still the same one. Times are in nanoseconds since 1970.
    #[serde(default)]
    created: Option<u64>,
    #[serde(default)]
    modified: Option<u64>,
    /// For a file; `None` for a folder.
    #[serde(default)]
    size: Option<u64>,
    /// A Windows shortcut to it, in base64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
}

fn nanos(t: std::io::Result<SystemTime>) -> Option<u64> {
    u64::try_from(t.ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
}

impl Mark {
    /// Of a file or folder that's there. Can take a moment.
    pub fn of(path: &Path) -> Option<Mark> {
        let mut mark = Mark::without_link(path)?;
        if mark.size.is_some() {
            mark.link = system::shortcut_to(path);
        }
        Some(mark)
    }

    fn without_link(path: &Path) -> Option<Mark> {
        let (volume, file) = system::number_of(path)?;
        let meta = std::fs::metadata(path).ok()?;
        Some(Mark {
            volume,
            file: format!("{file:x}"),
            created: nanos(meta.created()),
            modified: nanos(meta.modified()),
            size: meta.is_file().then_some(meta.len()),
            link: None,
        })
    }

    /// Is this it, and not another file that took its name?
    pub fn is_at(&self, path: &Path) -> bool {
        system::number_of(path)
            .is_some_and(|(v, n)| v == self.volume && format!("{n:x}") == self.file)
    }

    /// Does it have the size and the time it had?
    pub fn is_unchanged(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|m| {
            self.modified.is_some()
                && self.modified == nanos(m.modified())
                && self.size == m.is_file().then_some(m.len())
        })
    }

    /// Where it is now, `old` being where it was. `folders` are looked through
    /// where the system can't say. Can take a few seconds.
    pub fn follow(&self, old: &Path, folders: &[PathBuf]) -> Option<PathBuf> {
        let number = u128::from_str_radix(&self.file, 16).ok()?;
        system::by_number(self.volume, number, old, folders)
            .into_iter()
            .find(|p| self.is_same(p))
            .or_else(|| {
                let p = system::by_shortcut(self.link.as_deref()?)?;
                self.is_copy(&p).then_some(p)
            })
    }

    /// The file with our number: is it ours, or a later one? Its content may
    /// have been edited.
    fn is_same(&self, path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if meta.is_file() != self.size.is_some() {
            return false;
        }
        let same = |a: Option<u64>, b: Option<u64>| a.is_some() && a == b;
        let unedited = same(self.modified, nanos(meta.modified()))
            && self.size.is_none_or(|s| s == meta.len());
        same(self.created, nanos(meta.created())) || unedited
    }

    /// A file on another drive: is it ours, copied there? The size and the time
    /// of its last change stay (some drives keep that to 2 seconds only).
    fn is_copy(&self, path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        meta.is_file()
            && self.size == Some(meta.len())
            && match (self.modified, nanos(meta.modified())) {
                (Some(a), Some(b)) => a.abs_diff(b) <= 2_000_000_000,
                _ => false,
            }
    }
}

/// Is it in the Recycle Bin (the Trash)?
pub fn in_trash(path: &Path) -> bool {
    let names: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    names
        .iter()
        .any(|n| n == "$recycle.bin" || n == ".trashes" || n.starts_with(".trash"))
        || names.windows(2).any(|w| w[0] == "trash" && w[1] == "files")
}

#[cfg(windows)]
mod system {
    use base64::Engine;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        ExtendedFileIdType, FileIdInfo, FileIdType, GetDriveTypeW, GetFileInformationByHandleEx,
        GetFinalPathNameByHandleW, GetLogicalDrives, OpenFileById, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_ID_128, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0, FILE_ID_INFO, FILE_NAME_NORMALIZED,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistStream, IStream,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, STREAM_SEEK_SET,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    fn open(path: &Path) -> Option<std::fs::File> {
        std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(path)
            .ok()
    }

    pub fn number_of(path: &Path) -> Option<(u64, u128)> {
        let file = open(path)?;
        let mut info = FILE_ID_INFO::default();
        // SAFETY: the handle is open, and the buffer is of the size given.
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileIdInfo,
                (&raw mut info).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        }
        .ok()?;
        Some((
            info.VolumeSerialNumber,
            u128::from_le_bytes(info.FileId.Identifier),
        ))
    }

    /// Its old drive, then the others: a USB drive can come back under another
    /// letter.
    fn drives(old: &Path) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = old.ancestors().last().map(Into::into).into_iter().collect();
        // SAFETY: no arguments; then a string that ends in a zero.
        let there = unsafe { GetLogicalDrives() };
        for (i, letter) in ('A'..='Z').enumerate() {
            let root = format!("{letter}:\\");
            let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
            // 2: removable, 3: fixed. Not network drives, which can take long.
            if there & (1 << i) != 0
                && matches!(unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) }, 2 | 3)
                && !out.iter().any(|d| d == Path::new(&root))
            {
                out.push(root.into());
            }
        }
        out
    }

    pub fn by_number(volume: u64, number: u128, old: &Path, _: &[PathBuf]) -> Vec<PathBuf> {
        drives(old)
            .iter()
            .filter(|d| number_of(d).is_some_and(|(v, _)| v == volume))
            .filter_map(|d| on_drive(d, number))
            .collect()
    }

    fn on_drive(root: &Path, number: u128) -> Option<PathBuf> {
        let hint = open(root)?;
        // NTFS numbers fit in 64 bits; ReFS uses all 128.
        let id = match i64::try_from(number) {
            Ok(n) => FILE_ID_DESCRIPTOR {
                dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
                Type: FileIdType,
                Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: n },
            },
            Err(_) => FILE_ID_DESCRIPTOR {
                dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
                Type: ExtendedFileIdType,
                Anonymous: FILE_ID_DESCRIPTOR_0 {
                    ExtendedFileId: FILE_ID_128 {
                        Identifier: number.to_le_bytes(),
                    },
                },
            },
        };
        // SAFETY: `hint` is open for the call, and `id` is as described by
        // its size. The new handle is ours to close, which `file` does.
        let file = unsafe {
            OwnedHandle::from_raw_handle(
                OpenFileById(
                    HANDLE(hint.as_raw_handle()),
                    &id,
                    FILE_READ_ATTRIBUTES.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    FILE_FLAG_BACKUP_SEMANTICS,
                )
                .ok()?
                .0,
            )
        };
        let mut buf = vec![0u16; 32 * 1024];
        // SAFETY: the handle is open, and the buffer's length goes with it.
        let n = unsafe {
            GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut buf, FILE_NAME_NORMALIZED)
        } as usize;
        (n > 0 && n < buf.len()).then(|| plain(&buf[..n]))
    }

    /// Without the `\\?\` in front, which many programs don't understand.
    fn plain(path: &[u16]) -> PathBuf {
        let text = std::ffi::OsString::from_wide(path);
        match text.to_str() {
            Some(t) => match (t.strip_prefix(r"\\?\UNC\"), t.strip_prefix(r"\\?\")) {
                (Some(share), _) => format!(r"\\{share}").into(),
                (_, Some(p)) => p.into(),
                _ => text.into(),
            },
            None => text.into(),
        }
    }

    /// Run `f` with COM, on a thread of its own: what this one uses COM for
    /// isn't known.
    fn with_com<T: Send>(f: impl FnOnce() -> windows::core::Result<T> + Send) -> Option<T> {
        std::thread::scope(|s| {
            s.spawn(|| {
                // SAFETY: undone below, on the same thread, once `f` and all
                // it used are done.
                unsafe {
                    CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
                        .ok()
                        .ok()?;
                    let result = f();
                    CoUninitialize();
                    result.ok()
                }
            })
            .join()
            .ok()?
        })
    }

    /// Making a shortcut has Windows start keeping track of the file.
    pub fn shortcut_to(path: &Path) -> Option<String> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let bytes = with_com(|| {
            // SAFETY: plain COM calls; `wide` ends in a zero, and reads stay
            // within `bytes`.
            unsafe {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                link.SetPath(PCWSTR(wide.as_ptr()))?;
                let stream = CreateStreamOnHGlobal(Default::default(), true)?;
                link.cast::<IPersistStream>()?.Save(&stream, true)?;
                stream.Seek(0, STREAM_SEEK_SET, None)?;
                let mut bytes = vec![0u8; 64 * 1024];
                let mut n = 0u32;
                stream
                    .Read(bytes.as_mut_ptr().cast(), bytes.len() as u32, Some(&mut n))
                    .ok()?;
                bytes.truncate(n as usize);
                Ok(bytes)
            }
        })?;
        // One this big was cut off.
        (!bytes.is_empty() && bytes.len() < 64 * 1024)
            .then(|| base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    /// Ask Windows where a shortcut's file went.
    pub fn by_shortcut(link: &str) -> Option<PathBuf> {
        /// Show nothing, don't change the shortcut, and don't guess by
        /// looking for a file with a similar name.
        const QUIETLY: u32 = 0x1 | 0x8 | 0x10;
        const WAIT_MS: u32 = 3000;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(link)
            .ok()?;
        let found = with_com(|| {
            // SAFETY: plain COM calls; lengths go with their buffers.
            unsafe {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                let stream: IStream = CreateStreamOnHGlobal(Default::default(), true)?;
                stream
                    .Write(bytes.as_ptr().cast(), bytes.len() as u32, None)
                    .ok()?;
                stream.Seek(0, STREAM_SEEK_SET, None)?;
                link.cast::<IPersistStream>()?.Load(&stream)?;
                link.Resolve(Default::default(), QUIETLY | (WAIT_MS << 16))?;
                let mut buf = vec![0u16; 1024];
                link.GetPath(&mut buf, std::ptr::null_mut(), 0)?;
                Ok(buf)
            }
        })?;
        let n = found.iter().position(|&c| c == 0).filter(|&n| n > 0)?;
        Some(plain(&found[..n]))
    }
}

#[cfg(unix)]
mod system {
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    pub fn number_of(path: &Path) -> Option<(u64, u128)> {
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.dev(), meta.ino().into()))
    }

    pub fn shortcut_to(_: &Path) -> Option<String> {
        None
    }

    pub fn by_shortcut(_: &str) -> Option<PathBuf> {
        None
    }

    /// macOS opens a file by its number at `/.vol/DRIVE/NUMBER`. A drive's own
    /// number changes when it's connected again, so all of them are tried.
    #[cfg(target_os = "macos")]
    pub fn by_number(_: u64, number: u128, old: &Path, _: &[PathBuf]) -> Vec<PathBuf> {
        let drive = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
        let mut drives: Vec<u64> = old.ancestors().find_map(drive).into_iter().collect();
        for d in std::fs::read_dir("/Volumes")
            .into_iter()
            .flatten()
            .flatten()
        {
            drives.extend(drive(&d.path()));
        }
        drives.sort_unstable();
        drives.dedup();
        drives
            .into_iter()
            .filter_map(|d| path_of(Path::new(&format!("/.vol/{d}/{number}"))))
            .collect()
    }

    #[cfg(target_os = "macos")]
    fn path_of(by_number: &Path) -> Option<PathBuf> {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStringExt;
        let file = std::fs::File::open(by_number).ok()?;
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: the file is open, and F_GETPATH writes PATH_MAX bytes at most.
        let r = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
        let n = buf.iter().position(|&b| b == 0)?;
        buf.truncate(n);
        (r != -1 && n > 0).then(|| std::ffi::OsString::from_vec(buf).into())
    }

    /// Where it was (for one that was renamed), `folders`, and the trash.
    #[cfg(not(target_os = "macos"))]
    pub fn by_number(volume: u64, number: u128, old: &Path, folders: &[PathBuf]) -> Vec<PathBuf> {
        use std::os::unix::fs::DirEntryExt;
        let trash = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))
            .map(|d| d.join("Trash/files"));
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for dir in old
            .parent()
            .into_iter()
            .chain(folders.iter().map(PathBuf::as_path))
            .chain(trash.as_deref())
        {
            if !seen.insert(dir) {
                continue;
            }
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if u128::from(e.ino()) == number && number_of(&e.path()) == Some((volume, number)) {
                    out.push(e.path());
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("relay-track-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn follows_a_file_and_a_folder() {
        let dir = temp_dir("follow");
        let (old, other) = (dir.join("old"), dir.join("other"));
        std::fs::create_dir_all(old.join("album")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(old.join("a.bin"), "one").unwrap();
        let folders = [other.clone()];

        // Renamed, then moved, then changed by another program (not under
        // Wine, which makes up creation times).
        let mark = Mark::of(&old.join("a.bin")).unwrap();
        std::fs::rename(old.join("a.bin"), old.join("b.bin")).unwrap();
        let found = mark.follow(&old.join("a.bin"), &folders).unwrap();
        assert_eq!(found.file_name().unwrap(), "b.bin");
        std::fs::rename(old.join("b.bin"), other.join("c.bin")).unwrap();
        if std::env::var_os("RELAY_TEST_WINE").is_none() {
            std::fs::write(other.join("c.bin"), "longer").unwrap();
        }
        let found = mark.follow(&old.join("a.bin"), &folders).unwrap();
        assert_eq!(found.file_name().unwrap(), "c.bin");

        let album = Mark::of(&old.join("album")).unwrap();
        std::fs::rename(old.join("album"), other.join("songs")).unwrap();
        let found = album.follow(&old.join("album"), &folders).unwrap();
        assert_eq!(found.file_name().unwrap(), "songs");

        // Deleted; a new file may well get its number.
        std::fs::remove_file(other.join("c.bin")).unwrap();
        for i in 0..20 {
            std::fs::write(other.join(format!("new{i}")), "x").unwrap();
        }
        assert_eq!(mark.follow(&old.join("a.bin"), &folders), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_mark_survives_saving() {
        let dir = temp_dir("save");
        std::fs::write(dir.join("a"), "one").unwrap();
        let mark = Mark::of(&dir.join("a")).unwrap();
        let text = serde_json::to_string(&mark).unwrap();
        assert_eq!(serde_json::from_str::<Mark>(&text).unwrap(), mark);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn knows_the_trash() {
        for p in [
            "C:/$Recycle.Bin/S-1-5/$RABC.mp4",
            "/Users/ama/.Trash/a.mp4",
            "/home/ama/.local/share/Trash/files/a.mp4",
            "/media/ama/Films/.Trash-1000/files/a.mp4",
        ] {
            assert!(in_trash(Path::new(p)), "{p}");
        }
        assert!(!in_trash(Path::new("/home/ama/Trash/a.mp4")));
        assert!(!in_trash(Path::new("/home/ama/files/a.mp4")));
    }
}
