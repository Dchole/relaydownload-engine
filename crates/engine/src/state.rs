//! The resume file: which byte ranges are still missing, and which pieces
//! have already passed their hash check.

use crate::verify::{encode_hex, Algorithm, Pieces};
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
    /// Absent in files written without piece hashes (and by older versions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pieces: Option<PieceState>,
}

#[derive(Serialize, Deserialize)]
struct PieceState {
    /// Identifies the piece hashes the flags below were checked against.
    fingerprint: String,
    /// One character per piece: '1' = verified.
    verified: String,
}

/// What a resume file says about the download.
#[derive(Debug, PartialEq, Eq)]
pub struct Saved {
    pub segments: Vec<(u64, u64)>,
    /// Which pieces passed their hash check. All false when the file was
    /// saved without piece hashes or with different ones.
    pub verified: Vec<bool>,
}

/// The saved state, if the file at `path` belongs to this same remote file.
pub fn load(
    path: &Path,
    size: u64,
    validator: &Option<String>,
    pieces: Option<&Pieces>,
) -> Option<Saved> {
    let st: StateFile = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let sane = st.version == VERSION
        && st.size == size
        && &st.validator == validator
        && st.segments.iter().all(|&(p, e)| p <= e && e <= size);
    if !sane {
        return None;
    }
    let count = pieces.map_or(0, Pieces::count);
    let verified = match (pieces, st.pieces) {
        (Some(p), Some(saved))
            if saved.fingerprint == fingerprint(p) && saved.verified.len() == count =>
        {
            saved.verified.chars().map(|c| c == '1').collect()
        }
        _ => vec![false; count],
    };
    Some(Saved {
        segments: st.segments,
        verified,
    })
}

/// A new link to the same file (same size) takes over the download at
/// `out`: its resume file is kept, with the new link's validator, so the
/// download goes on instead of starting over. False if there's nothing to
/// go on from, or the saved file has another size.
pub fn adopt(out: &Path, url: &str, size: u64, validator: &Option<String>) -> io::Result<bool> {
    let path = crate::download::with_suffix(out, ".dmstate");
    let Some(mut st) = fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<StateFile>(&b).ok())
    else {
        return Ok(false);
    };
    if st.version != VERSION || st.size != size {
        return Ok(false);
    }
    st.url = url.to_owned();
    st.validator = validator.clone();
    let tmp = path.with_extension("dmstate.tmp");
    fs::write(&tmp, serde_json::to_vec(&st)?)?;
    fs::rename(&tmp, &path)?;
    Ok(true)
}

/// Write atomically: a crash mid-save leaves the previous state intact.
pub fn save(
    path: &Path,
    url: &str,
    size: u64,
    validator: &Option<String>,
    segments: Vec<(u64, u64)>,
    pieces: Option<(&Pieces, &[bool])>,
) -> io::Result<()> {
    let st = StateFile {
        version: VERSION,
        url: url.to_owned(),
        size,
        validator: validator.clone(),
        segments,
        pieces: pieces.map(|(p, verified)| PieceState {
            fingerprint: fingerprint(p),
            verified: verified
                .iter()
                .map(|&v| if v { '1' } else { '0' })
                .collect(),
        }),
    };
    let tmp = path.with_extension("dmstate.tmp");
    fs::write(&tmp, serde_json::to_vec(&st)?)?;
    fs::rename(&tmp, path)
}

/// A short hash of the piece list, so flags saved for one set of piece hashes
/// are never trusted for another.
fn fingerprint(p: &Pieces) -> String {
    let mut h = Algorithm::Sha256.hasher();
    h.update(p.algorithm.name().as_bytes());
    h.update(&p.length.to_le_bytes());
    for d in &p.digests {
        h.update(d);
    }
    encode_hex(&h.finalize()[..16])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pieces(first: u8) -> Pieces {
        Pieces {
            algorithm: Algorithm::Md5,
            length: 10,
            digests: vec![vec![first; 16], vec![2; 16], vec![3; 16]],
        }
    }

    #[test]
    fn verified_flags_survive_only_for_the_same_piece_hashes() {
        let dir = std::env::temp_dir().join(format!("relay-state-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.dmstate");
        let v = Some("\"etag\"".to_owned());
        let p = pieces(1);
        save(
            &path,
            "u",
            30,
            &v,
            vec![(25, 30)],
            Some((&p, &[true, true, false])),
        )
        .unwrap();

        let saved = load(&path, 30, &v, Some(&p)).unwrap();
        assert_eq!(saved.segments, vec![(25, 30)]);
        assert_eq!(saved.verified, vec![true, true, false]);
        // Different piece hashes: keep the ranges, distrust the flags.
        let other = load(&path, 30, &v, Some(&pieces(9))).unwrap();
        assert_eq!(other.verified, vec![false; 3]);
        // No piece hashes this time.
        assert!(load(&path, 30, &v, None).unwrap().verified.is_empty());
        // A different file on the server.
        assert!(load(&path, 30, &None, Some(&p)).is_none());
        assert!(load(&path, 31, &v, Some(&p)).is_none());

        // A fresh link to it, with another validator, takes it over.
        let out = dir.join("x");
        let w = Some("\"other\"".to_owned());
        assert!(!adopt(&out, "u2", 31, &w).unwrap());
        assert!(adopt(&out, "u2", 30, &w).unwrap());
        assert_eq!(load(&path, 30, &w, None).unwrap().segments, vec![(25, 30)]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
