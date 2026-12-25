//! The list and settings on disk: `downloads.json` and `settings.json` in
//! the data folder, each replaced in one step so a crash leaves the old or
//! the new file, never half of one.
//!
//! A computer that loses power can still leave a damaged one, and so can a
//! failing disk. So there is a second copy of each (`downloads.json.bak`),
//! made about once a minute, which takes over when the first can't be read.

use crate::{Job, JobId, Settings};
use serde::de::DeserializeOwned;
use std::io::{ErrorKind, Write};
use std::path::Path;

const JOBS: &str = "downloads.json";
const SETTINGS: &str = "settings.json";
/// Of `settings.json`. Files without a version are older than 2.
const VERSION: u32 = 2;

#[derive(serde::Serialize, serde::Deserialize)]
struct Saved {
    next_id: JobId,
    jobs: Vec<Job>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedSettings {
    #[serde(default)]
    version: u32,
    #[serde(flatten)]
    settings: Settings,
}

/// What happened to a file that couldn't be read when Relay started. It is
/// kept with `.bad` after its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// The copy made shortly before was used.
    Restored,
    /// There was no good copy either: it starts empty.
    Lost,
}

/// Files that couldn't be read when Relay started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Damaged {
    pub list: Option<Damage>,
    pub settings: Option<Damage>,
}

/// The saved settings, and whether they were damaged.
pub fn load_settings(dir: &Path) -> (Option<Settings>, Option<Damage>) {
    let (saved, damage) = load::<SavedSettings>(dir, SETTINGS);
    let settings = saved.map(|s| {
        let mut settings = s.settings;
        // The usual number before Relay could tell where more help.
        if s.version < 2 && settings.max_per_server == 16 {
            settings.max_per_server = Settings::default().max_per_server;
        }
        settings
    });
    (settings, damage)
}

/// The saved list and the next free id, and whether it was damaged.
pub fn load_jobs(dir: &Path) -> (Vec<Job>, JobId, Option<Damage>) {
    let (saved, damage) = load::<Saved>(dir, JOBS);
    let Some(s) = saved else {
        return (Vec::new(), 1, damage);
    };
    let next = s.jobs.iter().map(|j| j.id + 1).max().unwrap_or(1);
    (s.jobs, s.next_id.max(next), damage)
}

fn load<T: DeserializeOwned>(dir: &Path, name: &str) -> (Option<T>, Option<Damage>) {
    let read = |name: &str| std::fs::read(dir.join(name));
    let first = read(name);
    let missing = matches!(&first, Err(e) if e.kind() == ErrorKind::NotFound);
    if let Some(good) = first.ok().and_then(|t| serde_json::from_slice(&t).ok()) {
        return (Some(good), None);
    }
    if !missing {
        let _ = std::fs::rename(dir.join(name), dir.join(format!("{name}.bad")));
    }
    match read(&backup_of(name)).map(|t| serde_json::from_slice(&t)) {
        Ok(Ok(copy)) => (Some(copy), Some(Damage::Restored)),
        // Neither is there: nothing was saved yet.
        _ if missing => (None, None),
        _ => (None, Some(Damage::Lost)),
    }
}

fn backup_of(name: &str) -> String {
    format!("{name}.bak")
}

/// The list and settings as they go into their files.
pub struct Texts {
    jobs: String,
    settings: String,
}

impl Texts {
    pub fn new(jobs: &[Job], next_id: JobId, settings: &Settings) -> Option<Texts> {
        let saved = Saved {
            next_id,
            jobs: jobs.iter().filter(|j| !j.removing).cloned().collect(),
        };
        let settings = SavedSettings {
            version: VERSION,
            settings: settings.clone(),
        };
        Some(Texts {
            jobs: serde_json::to_string_pretty(&saved).ok()?,
            settings: serde_json::to_string_pretty(&settings).ok()?,
        })
    }

    pub fn save(&self, dir: &Path) {
        let _ = write(dir, JOBS, &self.jobs, false);
        let _ = write(dir, SETTINGS, &self.settings, false);
    }

    /// Write the second copies, which must survive a power cut. That can
    /// take a moment on a busy disk.
    pub fn back_up(&self, dir: &Path) {
        let _ = write(dir, &backup_of(JOBS), &self.jobs, true);
        let _ = write(dir, &backup_of(SETTINGS), &self.settings, true);
    }
}

/// With `sync`, the new file is safely on the disk before it replaces the
/// old one.
fn write(dir: &Path, name: &str, text: &str, sync: bool) -> std::io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create_new(true);
    // The list can hold cookies from the browser: only the user may read it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    let mut file = file.open(&tmp)?;
    file.write_all(text.as_bytes())?;
    if sync {
        file.sync_all()?;
    }
    drop(file);
    std::fs::rename(&tmp, dir.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("relay-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn texts(next_id: JobId, folder: &str) -> Texts {
        let settings = Settings {
            download_dir: folder.into(),
            ..Settings::default()
        };
        Texts::new(&[], next_id, &settings).unwrap()
    }

    fn list(dir: &Path) -> (usize, JobId, Option<Damage>) {
        let (jobs, next_id, damage) = load_jobs(dir);
        (jobs.len(), next_id, damage)
    }

    #[test]
    fn a_damaged_file_is_replaced_by_the_copy() {
        let dir = dir("damaged");
        texts(7, "/old").back_up(&dir);
        texts(9, "/new").save(&dir);
        assert_eq!(list(&dir), (0, 9, None));

        // What a power cut leaves: the right length, but nothing in it.
        for name in [JOBS, SETTINGS] {
            std::fs::write(dir.join(name), [0u8; 200]).unwrap();
        }
        let restored = Some(Damage::Restored);
        assert_eq!(list(&dir), (0, 7, restored));
        let (settings, damage) = load_settings(&dir);
        assert_eq!(settings.unwrap().download_dir, Path::new("/old"));
        assert_eq!(damage, restored);
        assert!(dir.join("downloads.json.bad").exists());
        assert!(dir.join("settings.json.bad").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn says_when_there_is_no_good_copy() {
        let dir = dir("lost");
        assert_eq!(list(&dir), (0, 1, None), "a first start");
        std::fs::write(dir.join(JOBS), "{\"next_id\": 5, \"jo").unwrap();
        assert_eq!(list(&dir), (0, 1, Some(Damage::Lost)));
        std::fs::write(dir.join(JOBS), [0xff, 0xfe]).unwrap();
        std::fs::write(dir.join("downloads.json.bak"), "").unwrap();
        assert_eq!(list(&dir), (0, 1, Some(Damage::Lost)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_old_usual_number_of_connections_grows() {
        let dir = dir("version");
        let most = |json: &str| {
            std::fs::write(dir.join(SETTINGS), json).unwrap();
            load_settings(&dir).0.unwrap().max_per_server
        };
        assert_eq!(most(r#"{"max_per_server": 16}"#), 32);
        assert_eq!(most(r#"{"max_per_server": 8}"#), 8);
        assert_eq!(most(r#"{"version": 2, "max_per_server": 16}"#), 16);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
