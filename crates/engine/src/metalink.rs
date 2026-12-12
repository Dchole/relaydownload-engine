//! Metalink files (RFC 5854 "v4", and the older v3): where a file can be
//! downloaded from, and the hashes it should have.
//!
//! Only the first `<file>` is read.

use crate::probe::sanitize_filename;
use crate::verify::{Algorithm, Checksum, Checksums, Pieces};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metalink {
    /// The file name, made safe to use: no directories, nothing Windows rejects.
    pub name: Option<String>,
    pub size: Option<u64>,
    /// HTTP(S) URLs, best first.
    pub urls: Vec<String>,
    /// The strongest whole-file hash, and the strongest piece list that fits
    /// the size.
    pub checksums: Checksums,
}

/// Is this name or URL path a Metalink file, by its extension?
pub fn looks_like_metalink(path: &str) -> bool {
    let path = path.split(['?', '#']).next().unwrap_or("");
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".meta4") || lower.ends_with(".metalink")
}

/// Read a Metalink from a file or, for an http(s) address, from the web.
pub async fn load(client: &reqwest::Client, src: &str) -> crate::Result<Metalink> {
    const MAX: usize = 16 << 20;
    let bad = |e: String| crate::Error::Metalink(format!("{src}: {e}"));
    let xml = if src.starts_with("http://") || src.starts_with("https://") {
        let mut resp = client.get(src).send().await?;
        if !resp.status().is_success() {
            return Err(crate::Error::Status(resp.status().as_u16()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX {
                return Err(bad("too large".into()));
            }
        }
        String::from_utf8(bytes).map_err(|_| bad("not UTF-8 text".into()))?
    } else {
        std::fs::read_to_string(src).map_err(|e| bad(e.to_string()))?
    };
    parse(&xml).map_err(bad)
}

pub fn parse(xml: &str) -> Result<Metalink, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| format!("not valid XML: {e}"))?;
    let file = doc
        .descendants()
        .find(|n| n.tag_name().name() == "file")
        .ok_or("the metalink lists no <file>")?;

    let mut ml = Metalink {
        name: file.attribute("name").and_then(sanitize_filename),
        ..Metalink::default()
    };
    let mut wholes = Vec::new();
    let mut piece_sets = Vec::new();
    let mut urls = Vec::new();
    for n in file.descendants().filter(|n| n.is_element()) {
        match n.tag_name().name() {
            "size" => ml.size = text(n).parse().ok(),
            "hash" if n.parent().map(|p| p.tag_name().name()) != Some("pieces") => {
                let algo = n
                    .attribute("type")
                    .and_then(|t| t.parse::<Algorithm>().ok());
                if let Some(c) = algo.and_then(|a| Checksum::from_hex(a, text(n)).ok()) {
                    wholes.push(c);
                }
            }
            "pieces" => {
                let algo = n
                    .attribute("type")
                    .and_then(|t| t.parse::<Algorithm>().ok());
                let length = n.attribute("length").and_then(|l| l.parse::<u64>().ok());
                let (Some(algorithm), Some(length)) = (algo, length) else {
                    continue;
                };
                let mut hashes: Vec<_> = n
                    .children()
                    .filter(|h| h.tag_name().name() == "hash")
                    .map(|h| {
                        (
                            h.attribute("piece").and_then(|p| p.parse::<u64>().ok()),
                            text(h),
                        )
                    })
                    .collect();
                // v3 numbers its hashes with piece="N"; v4 relies on their order.
                if hashes.iter().all(|(p, _)| p.is_some()) {
                    hashes.sort_by_key(|(p, _)| *p);
                }
                let digests: Result<Vec<_>, _> = hashes
                    .iter()
                    .map(|(_, h)| Checksum::from_hex(algorithm, h).map(|c| c.digest))
                    .collect();
                if let Ok(digests) = digests {
                    piece_sets.push(Pieces {
                        algorithm,
                        length,
                        digests,
                    });
                }
            }
            "url" => {
                let url = text(n);
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    continue;
                }
                // v4 "priority": 1 is best. v3 "preference": 100 is best.
                let key = if let Some(p) = n.attribute("priority") {
                    p.parse::<i64>().unwrap_or(i64::MAX)
                } else if let Some(p) = n.attribute("preference") {
                    p.parse::<i64>().map_or(i64::MAX, |p| -p)
                } else {
                    i64::MAX
                };
                urls.push((key, url.to_owned()));
            }
            _ => {}
        }
    }
    urls.sort_by_key(|(k, _)| *k); // stable: equal keys keep document order
    ml.urls = urls.into_iter().map(|(_, u)| u).collect();
    ml.checksums.whole = wholes.into_iter().min_by_key(|c| c.algorithm);
    if let Some(size) = ml.size {
        ml.checksums.pieces = piece_sets
            .into_iter()
            .filter(|p| p.fits(size))
            .min_by_key(|p| p.algorithm);
    }
    Ok(ml)
}

fn text<'a>(n: roxmltree::Node<'a, '_>) -> &'a str {
    n.text().map(str::trim).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA256_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn reads_metalink_4() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <metalink xmlns="urn:ietf:params:xml:ns:metalink">
              <file name="abc.txt">
                <size>3</size>
                <hash type="md5">900150983cd24fb0d6963f7d28e17f72</hash>
                <hash type="sha-256">{SHA256_ABC}</hash>
                <pieces length="2" type="md5">
                  <hash>00000000000000000000000000000001</hash>
                  <hash>00000000000000000000000000000002</hash>
                </pieces>
                <pieces length="2" type="sha-256">
                  <hash>{SHA256_ABC}</hash>
                </pieces>
                <url priority="2">https://b.example/abc.txt</url>
                <url priority="1">https://a.example/abc.txt</url>
                <url>ftp://c.example/abc.txt</url>
              </file>
            </metalink>"#
        );
        let ml = parse(&xml).unwrap();
        assert_eq!(ml.name.as_deref(), Some("abc.txt"));
        assert_eq!(ml.size, Some(3));
        assert_eq!(
            ml.urls,
            ["https://a.example/abc.txt", "https://b.example/abc.txt"]
        );
        assert_eq!(
            ml.checksums.whole.unwrap().to_string(),
            format!("sha-256={SHA256_ABC}")
        );
        // The sha-256 piece list has one hash, but 3 bytes in 2-byte pieces
        // need two: it is ignored and the md5 list is used.
        let p = ml.checksums.pieces.unwrap();
        assert_eq!((p.algorithm, p.length, p.count()), (Algorithm::Md5, 2, 2));
        assert_eq!(p.digests[1][15], 2);
    }

    #[test]
    fn reads_metalink_3() {
        let xml = r#"<metalink version="3.0" xmlns="http://www.metalinker.org/">
          <files><file name="abc.txt"><size>3</size>
            <verification>
              <hash type="sha1">a9993e364706816aba3e25717850c26c9cd0d89d</hash>
              <pieces length="2" type="sha1">
                <hash piece="1">0000000000000000000000000000000000000002</hash>
                <hash piece="0">0000000000000000000000000000000000000001</hash>
              </pieces>
            </verification>
            <resources>
              <url type="http" preference="10">http://low.example/abc.txt</url>
              <url type="http" preference="100">http://high.example/abc.txt</url>
            </resources>
          </file></files></metalink>"#;
        let ml = parse(xml).unwrap();
        assert_eq!(
            ml.urls,
            ["http://high.example/abc.txt", "http://low.example/abc.txt"]
        );
        assert_eq!(ml.checksums.whole.unwrap().algorithm, Algorithm::Sha1);
        let p = ml.checksums.pieces.unwrap();
        assert_eq!(p.digests[0][19], 1, "pieces sorted by their number");
    }

    #[test]
    fn file_names_cannot_leave_the_folder() {
        let ml = parse(r#"<metalink><file name="../../etc/passwd"/></metalink>"#).unwrap();
        assert_eq!(ml.name.as_deref(), Some("passwd"));
    }

    #[test]
    fn rejects_documents_without_a_file() {
        assert!(parse("<metalink/>").is_err());
        assert!(parse("not xml").is_err());
    }

    #[test]
    fn recognises_metalink_names() {
        assert!(looks_like_metalink("https://x.example/a.iso.meta4?x=1"));
        assert!(looks_like_metalink("C:\\files\\A.METALINK"));
        assert!(!looks_like_metalink("https://x.example/a.iso"));
    }
}
