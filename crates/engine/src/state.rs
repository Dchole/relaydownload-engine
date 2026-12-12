//! The resume file: which byte ranges are still missing.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct StateFile {
    version: u32,
    url: String,
    size: u64,
    validator: Option<String>,
    /// Unfinished `[pos, end)` ranges.
    segments: Vec<(u64, u64)>,
}

/// Saved ranges, if the file at `path` belongs to this same remote file.
pub fn load(path: &Path, size: u64, validator: &Option<String>) -> Option<Vec<(u64, u64)>> {
    let st: StateFile = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let sane = st.version == VERSION
        && st.size == size
        && &st.validator == validator
        && st.segments.iter().all(|&(p, e)| p <= e && e <= size);
    sane.then_some(st.segments)
}

/// Write atomically: a crash mid-save leaves the previous state intact.
pub fn save(
    path: &Path,
    url: &str,
    size: u64,
    validator: &Option<String>,
    segments: Vec<(u64, u64)>,
) -> io::Result<()> {
    let st = StateFile {
        version: VERSION,
        url: url.to_owned(),
        size,
        validator: validator.clone(),
        segments,
    };
    let tmp = path.with_extension("dmstate.tmp");
    fs::write(&tmp, serde_json::to_vec(&st)?)?;
    fs::rename(&tmp, path)
}
