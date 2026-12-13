//! The list and settings on disk: `downloads.json` and `settings.json` in
//! the data folder, each replaced in one step so a crash leaves the old or
//! the new file, never half of one.

use crate::{Job, JobId, Settings};
use std::path::Path;

const JOBS: &str = "downloads.json";
const SETTINGS: &str = "settings.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct Saved {
    next_id: JobId,
    jobs: Vec<Job>,
}

pub fn load_settings(dir: &Path) -> Option<Settings> {
    let text = std::fs::read_to_string(dir.join(SETTINGS)).ok()?;
    serde_json::from_str(&text).ok()
}

/// The saved list and the next free id (an empty list if there is none, or
/// it can't be read: then it is kept aside as `downloads.json.bad`).
pub fn load_jobs(dir: &Path) -> (Vec<Job>, JobId) {
    let path = dir.join(JOBS);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (Vec::new(), 1);
    };
    match serde_json::from_str::<Saved>(&text) {
        Ok(s) => {
            let next = s.jobs.iter().map(|j| j.id + 1).max().unwrap_or(1);
            (s.jobs, s.next_id.max(next))
        }
        Err(_) => {
            let _ = std::fs::rename(&path, dir.join("downloads.json.bad"));
            (Vec::new(), 1)
        }
    }
}

pub fn jobs_json(jobs: &[Job], next_id: JobId) -> String {
    let saved = Saved {
        next_id,
        jobs: jobs.iter().filter(|j| !j.removing).cloned().collect(),
    };
    serde_json::to_string_pretty(&saved).unwrap_or_default()
}

pub fn save(dir: &Path, jobs: &str, settings: &Settings) {
    let _ = write(dir, JOBS, jobs);
    if let Ok(s) = serde_json::to_string_pretty(settings) {
        let _ = write(dir, SETTINGS, &s);
    }
}

fn write(dir: &Path, name: &str, text: &str) -> std::io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create_new(true);
    // The list can hold cookies from the browser: only the user may read it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    std::io::Write::write_all(&mut file.open(&tmp)?, text.as_bytes())?;
    std::fs::rename(&tmp, dir.join(name))
}
