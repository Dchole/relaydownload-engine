//! Checksums: a hash of the whole file, and hashes of fixed-size pieces.
//!
//! Piece hashes let a download find exactly which part of the file arrived
//! damaged, so only that part is fetched again instead of the whole file.

use crate::fileio::read_at;
use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::File;
use std::io;
use std::str::FromStr;

/// Hash functions, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Algorithm {
    Sha256,
    Sha1,
    Md5,
}

impl Algorithm {
    /// The name Metalink uses (RFC 5854, IANA hash function textual names).
    pub fn name(self) -> &'static str {
        match self {
            Algorithm::Sha256 => "sha-256",
            Algorithm::Sha1 => "sha-1",
            Algorithm::Md5 => "md5",
        }
    }

    pub fn digest_len(self) -> usize {
        match self {
            Algorithm::Sha256 => 32,
            Algorithm::Sha1 => 20,
            Algorithm::Md5 => 16,
        }
    }

    pub fn hasher(self) -> Hasher {
        match self {
            Algorithm::Sha256 => Hasher::Sha256(Sha256::new()),
            Algorithm::Sha1 => Hasher::Sha1(Sha1::new()),
            Algorithm::Md5 => Hasher::Md5(Md5::new()),
        }
    }
}

impl fmt::Display for Algorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Algorithm {
    type Err = String;
    /// Accepts "sha-256" and "sha256" (and so on), any letter case.
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().replace('-', "").as_str() {
            "sha256" => Ok(Algorithm::Sha256),
            "sha1" => Ok(Algorithm::Sha1),
            "md5" => Ok(Algorithm::Md5),
            _ => Err(format!("unsupported hash algorithm {s:?}")),
        }
    }
}

/// An incremental hash.
pub enum Hasher {
    Sha256(Sha256),
    Sha1(Sha1),
    Md5(Md5),
}

impl Hasher {
    pub fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Sha256(h) => h.update(data),
            Hasher::Sha1(h) => h.update(data),
            Hasher::Md5(h) => h.update(data),
        }
    }

    pub fn finalize(self) -> Vec<u8> {
        match self {
            Hasher::Sha256(h) => h.finalize().to_vec(),
            Hasher::Sha1(h) => h.finalize().to_vec(),
            Hasher::Md5(h) => h.finalize().to_vec(),
        }
    }
}

/// An expected hash value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checksum {
    pub algorithm: Algorithm,
    pub digest: Vec<u8>,
}

impl Checksum {
    /// From a hex string, checking that the length fits the algorithm.
    pub fn from_hex(algorithm: Algorithm, hex: &str) -> Result<Self, String> {
        let digest = decode_hex(hex.trim())?;
        if digest.len() != algorithm.digest_len() {
            return Err(format!(
                "a {algorithm} hash has {} hex digits, not {}",
                algorithm.digest_len() * 2,
                hex.trim().len()
            ));
        }
        Ok(Checksum { algorithm, digest })
    }
}

impl FromStr for Checksum {
    type Err = String;
    /// `ALGORITHM=HEX`, e.g. `sha-256=9f86d0…`.
    fn from_str(s: &str) -> Result<Self, String> {
        let (algo, hex) = s
            .split_once('=')
            .ok_or_else(|| format!("expected ALGORITHM=HEX, e.g. sha-256=…, got {s:?}"))?;
        Checksum::from_hex(algo.parse()?, hex)
    }
}

impl fmt::Display for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.algorithm, encode_hex(&self.digest))
    }
}

/// Hashes of consecutive pieces: piece `i` covers bytes
/// `[i * length, min((i + 1) * length, size))`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pieces {
    pub algorithm: Algorithm,
    pub length: u64,
    pub digests: Vec<Vec<u8>>,
}

impl Pieces {
    /// Does this piece list describe a file of `size` bytes?
    pub fn fits(&self, size: u64) -> bool {
        self.length > 0
            && self.digests.len() as u64 == size.div_ceil(self.length)
            && self
                .digests
                .iter()
                .all(|d| d.len() == self.algorithm.digest_len())
    }

    pub fn count(&self) -> usize {
        self.digests.len()
    }

    /// Byte range `[start, end)` of piece `i`.
    pub fn bounds(&self, i: usize, size: u64) -> (u64, u64) {
        let start = i as u64 * self.length;
        (start, (start + self.length).min(size))
    }

    /// Pieces that overlap the byte range `[start, end)`.
    pub fn overlapping(&self, start: u64, end: u64) -> std::ops::Range<usize> {
        if start >= end {
            return 0..0;
        }
        (start / self.length) as usize..end.div_ceil(self.length) as usize
    }
}

/// Everything known about what the file's bytes should be. Empty by default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checksums {
    /// Hash of the whole file, checked once it is complete.
    pub whole: Option<Checksum>,
    /// Piece hashes, checked as each piece completes; bad pieces are fetched
    /// again.
    pub pieces: Option<Pieces>,
}

impl Checksums {
    pub fn is_empty(&self) -> bool {
        self.whole.is_none() && self.pieces.is_none()
    }
}

/// Hash bytes `[start, end)` of `file`.
pub fn hash_range(file: &File, algorithm: Algorithm, start: u64, end: u64) -> io::Result<Vec<u8>> {
    let mut hasher = algorithm.hasher();
    let mut buf = vec![0u8; 256 * 1024];
    let mut pos = start;
    while pos < end {
        let n = ((end - pos) as usize).min(buf.len());
        read_at(file, &mut buf[..n], pos)?;
        hasher.update(&buf[..n]);
        pos += n as u64;
    }
    Ok(hasher.finalize())
}

pub fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(format!("odd number of hex digits in {s:?}"));
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(format!("not a hex digit: {:?}", c as char)),
    };
    bytes
        .chunks(2)
        .map(|p| Ok(digit(p[0])? << 4 | digit(p[1])?))
        .collect()
}

pub fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(algorithm: Algorithm, data: &[u8]) -> String {
        let mut h = algorithm.hasher();
        h.update(data);
        encode_hex(&h.finalize())
    }

    #[test]
    fn known_digests() {
        assert_eq!(
            hash(Algorithm::Sha256, b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hash(Algorithm::Sha1, b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hash(Algorithm::Md5, b"abc"),
            "900150983cd24fb0d6963f7d28e17f72"
        );
    }

    #[test]
    fn parses_checksum_arguments() {
        let c: Checksum = "SHA256=BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
            .parse()
            .unwrap();
        assert_eq!(c.algorithm, Algorithm::Sha256);
        assert_eq!(
            c.to_string(),
            "sha-256=ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!("sha-1=abcd".parse::<Checksum>().is_err(), "too short");
        assert!("crc32=abcd".parse::<Checksum>().is_err());
        assert!("abcd".parse::<Checksum>().is_err());
    }

    #[test]
    fn piece_geometry() {
        let p = Pieces {
            algorithm: Algorithm::Md5,
            length: 100,
            digests: vec![vec![0; 16]; 3],
        };
        assert!(p.fits(201) && p.fits(300));
        assert!(!p.fits(200) && !p.fits(301));
        assert_eq!(p.bounds(2, 250), (200, 250));
        assert_eq!(p.overlapping(0, 100), 0..1);
        assert_eq!(p.overlapping(99, 101), 0..2);
        assert_eq!(p.overlapping(150, 150), 0..0);
    }
}
