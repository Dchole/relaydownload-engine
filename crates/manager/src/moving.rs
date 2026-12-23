//! Moving finished files to another folder, on another drive if need be.

use std::io::{Error, ErrorKind, Read, Result, Write};
use std::path::{Path, PathBuf};

/// Move a file or folder to `to`, which isn't there yet. `progress` gets the bytes
/// copied and the total, when it has to be copied (to another drive), and returns
/// false to stop. The original is only deleted once the copy is complete: on an error
/// it's still there. Returns false if it couldn't be deleted.
pub fn move_path(
    from: &Path,
    to: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<bool> {
    match std::fs::rename(from, to) {
        Ok(()) => return Ok(true),
        Err(e) if e.kind() == ErrorKind::CrossesDevices => {}
        Err(e) => return Err(e),
    }
    copy_then_delete(from, to, progress)
}

fn copy_then_delete(
    from: &Path,
    to: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<bool> {
    // Under a name that says it isn't complete.
    let mut temp = to.as_os_str().to_owned();
    temp.push(".moving");
    let temp = PathBuf::from(temp);
    if temp.exists() {
        return Err(Error::new(
            ErrorKind::AlreadyExists,
            format!("{} is in the way", temp.display()),
        ));
    }
    let mut files = Vec::new();
    let mut folders = Vec::new();
    list(from, Path::new(""), &mut files, &mut folders)?;
    let copied =
        copy_all(from, &temp, &files, &folders, progress).and_then(|()| std::fs::rename(&temp, to));
    if let Err(e) = copied {
        // Only what was made here.
        let _ = if temp.is_dir() {
            std::fs::remove_dir_all(&temp)
        } else {
            std::fs::remove_file(&temp)
        };
        return Err(e);
    }
    // What was copied, and nothing that came since.
    let mut all_gone = true;
    for (f, _) in &files {
        all_gone &= std::fs::remove_file(join(from, f)).is_ok();
    }
    for d in folders.iter().rev() {
        all_gone &= std::fs::remove_dir(join(from, d)).is_ok();
    }
    Ok(all_gone)
}

/// `base` itself when `below` is empty (joining that would add a slash).
fn join(base: &Path, below: &Path) -> PathBuf {
    if below.as_os_str().is_empty() {
        base.to_owned()
    } else {
        base.join(below)
    }
}

/// The files (with their sizes) and folders in `root`, itself included, a
/// folder before what's in it.
fn list(
    root: &Path,
    below: &Path,
    files: &mut Vec<(PathBuf, u64)>,
    folders: &mut Vec<PathBuf>,
) -> Result<()> {
    let path = join(root, below);
    let meta = std::fs::symlink_metadata(&path)?;
    if meta.is_file() {
        files.push((below.to_owned(), meta.len()));
    } else if meta.is_dir() {
        folders.push(below.to_owned());
        for e in std::fs::read_dir(&path)? {
            list(root, &below.join(e?.file_name()), files, folders)?;
        }
    } else {
        return Err(Error::other(format!(
            "{} is a link to somewhere else",
            path.display()
        )));
    }
    Ok(())
}

fn copy_all(
    from: &Path,
    to: &Path,
    files: &[(PathBuf, u64)],
    folders: &[PathBuf],
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<()> {
    for d in folders {
        std::fs::create_dir(join(to, d))?;
    }
    let total = files.iter().map(|(_, size)| size).sum();
    let mut before = 0;
    for (f, size) in files {
        let copied = copy_file(&join(from, f), &join(to, f), &mut |n| {
            progress(before + n, total)
        })?;
        if copied != *size {
            return Err(Error::other("the file changed while it was being moved"));
        }
        before += size;
    }
    Ok(())
}

/// Copy the bytes, permissions and times, and see that they're on the disk.
fn copy_file(from: &Path, to: &Path, progress: &mut dyn FnMut(u64) -> bool) -> Result<u64> {
    let mut source = std::fs::File::open(from)?;
    let mut target = std::fs::File::create_new(to)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut copied = 0;
    loop {
        if !progress(copied) {
            return Err(Error::new(ErrorKind::Interrupted, "stopped"));
        }
        let n = match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        target.write_all(&buf[..n])?;
        copied += n as u64;
    }
    let meta = source.metadata()?;
    // Not every drive has these.
    if let Ok(t) = meta.modified() {
        let _ = target.set_modified(t);
    }
    target.sync_all()?;
    drop(target);
    #[cfg(windows)]
    copy_origin(from, to);
    let _ = std::fs::set_permissions(to, meta.permissions());
    Ok(copied)
}

/// Windows keeps where a file came from (which has it ask before running a
/// downloaded program) beside its content.
#[cfg(windows)]
fn copy_origin(from: &Path, to: &Path) {
    let stream = |p: &Path| {
        let mut s = p.as_os_str().to_owned();
        s.push(":Zone.Identifier");
        PathBuf::from(s)
    };
    if let Ok(origin) = std::fs::read(stream(from)) {
        let times = std::fs::metadata(to).and_then(|m| m.modified());
        let _ = std::fs::write(stream(to), origin);
        if let (Ok(t), Ok(f)) = (times, std::fs::File::options().write(true).open(to)) {
            let _ = f.set_modified(t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("relay-moving-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copies_a_folder_then_deletes_it() {
        let dir = temp_dir("folder");
        let (from, to) = (dir.join("album"), dir.join("moved"));
        std::fs::create_dir_all(from.join("cd1/empty")).unwrap();
        std::fs::write(from.join("cd1/a.bin"), vec![7u8; 3 << 20]).unwrap();
        std::fs::write(from.join("b.txt"), "b").unwrap();
        let mut last = (0, 0);
        let mut progress = |n, total| {
            assert!(n >= last.0);
            last = (n, total);
            true
        };
        assert!(copy_then_delete(&from, &to, &mut progress).unwrap());
        assert_eq!(last.1, (3 << 20) + 1);
        assert!(!from.exists());
        assert!(to.join("cd1/empty").is_dir());
        assert_eq!(
            std::fs::read(to.join("cd1/a.bin")).unwrap(),
            vec![7u8; 3 << 20]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stopping_leaves_the_original_alone() {
        let dir = temp_dir("stop");
        let (from, to) = (dir.join("a.bin"), dir.join("b.bin"));
        std::fs::write(&from, vec![7u8; 3 << 20]).unwrap();
        let time = std::fs::metadata(&from).unwrap().modified().unwrap();
        assert!(copy_then_delete(&from, &to, &mut |n, _| n < 2 << 20).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        assert!(copy_then_delete(&from, &to, &mut |_, _| true).unwrap());
        assert!(!from.exists());
        assert_eq!(std::fs::metadata(&to).unwrap().modified().unwrap(), time);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
