//! Find out what we're downloading before opening many connections.

use crate::error::{Error, Result};
use crate::verify::{Algorithm, Checksum};
use base64::Engine;
use percent_encoding::percent_decode_str;
use reqwest::{header, Client, StatusCode, Url};
use std::time::Duration;

/// What the server told us about the file.
#[derive(Debug, Clone)]
pub struct RemoteFile {
    /// Final URL after redirects; segment requests go straight here.
    pub url: String,
    pub size: Option<u64>,
    /// Does the server honour `Range` requests?
    pub ranges: bool,
    /// A name that is safe to use as a file name on Windows, macOS and Linux.
    pub filename: String,
    /// `ETag` or `Last-Modified`, to detect a changed file when resuming.
    pub validator: Option<String>,
    /// Mirrors the server advertises (`Link: <…>; rel=duplicate`, RFC 6249),
    /// best first. Not checked yet: see [`crate::select_sources`].
    pub mirrors: Vec<String>,
    /// A Metalink the server points to (`Link: <…>; rel=describedby`).
    pub metalink: Option<String>,
    /// The file's hash from a `Digest` (RFC 3230) or `Repr-Digest` (RFC 9530)
    /// header.
    pub digest: Option<Checksum>,
    /// What the server says the file is (`Content-Type`, without parameters
    /// such as the charset), lowercase.
    pub content_type: Option<String>,
}

/// Ask for byte 0 only: a `206` reply carries the total size and proves that
/// ranges work, without downloading anything big. A server that is busy or
/// limits how fast requests come (HTTP 503, 429) is asked again a few times,
/// 1, 2 and 4 seconds later, before that counts as its answer.
pub async fn probe(client: &Client, url: &str) -> Result<RemoteFile> {
    let mut wait = Duration::from_secs(1);
    for _ in 0..BUSY_RETRIES {
        match probe_once(client, url).await {
            Err(Error::Status(429 | 503)) => {
                tokio::time::sleep(wait).await;
                wait *= 2;
            }
            other => return other,
        }
    }
    probe_once(client, url).await
}

/// Times [`probe`] asks a busy server again.
const BUSY_RETRIES: usize = 3;

async fn probe_once(client: &Client, url: &str) -> Result<RemoteFile> {
    let resp = client
        .get(url)
        .header(header::RANGE, "bytes=0-0")
        .header("Want-Digest", "sha-256;q=1, sha;q=0.5, md5;q=0.1")
        .header("Want-Repr-Digest", "sha-256=10, sha=5, md5=1")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(Error::Status(status.as_u16()));
    }
    let mut final_url = resp.url().clone();
    crate::auth::carry_login(url, &mut final_url);
    let headers = resp.headers();
    let text = |name| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let validator = text(header::ETAG).or_else(|| text(header::LAST_MODIFIED));
    let (mirrors, metalink) = parse_links(
        headers
            .get_all(header::LINK)
            .iter()
            .filter_map(|v| v.to_str().ok()),
        &final_url,
    );
    let mut digest = parse_digests(
        text(header::HeaderName::from_static("digest")).as_deref(),
        text(header::HeaderName::from_static("repr-digest")).as_deref(),
    );
    let content_type = text(header::CONTENT_TYPE)
        .and_then(|t| Some(t.split(';').next()?.trim().to_ascii_lowercase()))
        .filter(|t| !t.is_empty());
    let named = text(header::CONTENT_DISPOSITION).and_then(|cd| filename_from_disposition(&cd));
    let filename = match named {
        Some(name) => sanitize_filename(&name),
        None => final_url
            .path_segments()
            .and_then(|mut s| s.next_back())
            .map(decode)
            .and_then(|name| sanitize_filename(&name))
            .map(|name| page_name(name, content_type.as_deref())),
    }
    .unwrap_or_else(|| match content_type.as_deref() {
        Some("text/html" | "application/xhtml+xml") => "index.html".to_owned(),
        _ => "download.bin".to_owned(),
    });

    if status == StatusCode::PARTIAL_CONTENT {
        let size = text(header::CONTENT_RANGE)
            .and_then(|cr| parse_content_range(&cr))
            .and_then(|(_, _, total)| total);
        // Read the 1-byte body so the connection is reused.
        let body = resp.bytes().await.unwrap_or_default();
        // A digest of just this one-byte reply describes the reply, not the
        // file: a misconfigured server. Ignore it.
        if digest.as_ref().is_some_and(|d| {
            let mut h = d.algorithm.hasher();
            h.update(&body);
            h.finalize() == d.digest
        }) {
            digest = None;
        }
        Ok(RemoteFile {
            url: final_url.into(),
            size,
            ranges: size.is_some(),
            filename,
            validator,
            mirrors,
            metalink,
            digest,
            content_type,
        })
    } else {
        // A full 200 response: the server ignored Range. Don't read the body.
        let size = resp.content_length();
        Ok(RemoteFile {
            url: final_url.into(),
            size,
            ranges: false,
            filename,
            validator,
            mirrors,
            metalink,
            digest,
            content_type,
        })
    }
}

/// A web page's name from its address gets `.html` when it has no
/// extension ("downloads" -> "downloads.html"), so it opens as a page.
fn page_name(name: String, content_type: Option<&str>) -> String {
    let page = matches!(content_type, Some("text/html" | "application/xhtml+xml"));
    if page && !name.contains('.') {
        format!("{name}.html")
    } else {
        name
    }
}

/// `bytes 0-499/1234` -> (0, 499, Some(1234)); `bytes 0-499/*` -> (0, 499, None).
pub(crate) fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().ok()?),
    };
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?, total))
}

/// RFC 8288 `Link` headers: mirrors (`rel=duplicate`, ordered by `pri`, RFC
/// 6249) and a Metalink (`rel=describedby` with a Metalink type).
pub(crate) fn parse_links<'a>(
    values: impl Iterator<Item = &'a str>,
    base: &Url,
) -> (Vec<String>, Option<String>) {
    let mut mirrors = Vec::new();
    let mut metalink = None;
    for value in values {
        let mut rest = value;
        while let Some(open) = rest.find('<') {
            let Some(close) = rest[open..].find('>') else {
                break;
            };
            let target = &rest[open + 1..open + close];
            rest = &rest[open + close + 1..];
            // Parameters run to the next comma outside quotes.
            let mut quoted = false;
            let end = rest
                .char_indices()
                .find(|&(_, c)| {
                    if c == '"' {
                        quoted = !quoted;
                    }
                    c == ',' && !quoted
                })
                .map_or(rest.len(), |(i, _)| i);
            let params: Vec<(String, String)> = rest[..end]
                .split(';')
                .filter_map(|p| p.split_once('='))
                .map(|(k, v)| {
                    (
                        k.trim().to_ascii_lowercase(),
                        v.trim().trim_matches('"').to_owned(),
                    )
                })
                .collect();
            rest = &rest[end..];
            let param = |name: &str| {
                params
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.as_str())
            };
            let Some(url) = base
                .join(target.trim())
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https"))
            else {
                continue;
            };
            let rels: Vec<String> = param("rel")
                .unwrap_or("")
                .split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect();
            if rels.iter().any(|r| r == "duplicate") {
                let pri = param("pri").and_then(|p| p.parse::<u32>().ok());
                mirrors.push((pri.unwrap_or(u32::MAX), url.to_string()));
            } else if rels.iter().any(|r| r == "describedby")
                && param("type").is_some_and(|t| t.to_ascii_lowercase().contains("metalink"))
                && metalink.is_none()
            {
                metalink = Some(url.to_string());
            }
        }
    }
    mirrors.sort_by_key(|(pri, _)| *pri); // stable: equal priorities keep their order
    (mirrors.into_iter().map(|(_, u)| u).collect(), metalink)
}

/// The strongest hash in `Digest: SHA-256=<base64>,MD5=<base64>` (RFC 3230)
/// or `Repr-Digest: sha-256=:<base64>:` (RFC 9530).
pub(crate) fn parse_digests(digest: Option<&str>, repr: Option<&str>) -> Option<Checksum> {
    let mut found = Vec::new();
    for value in [digest, repr].into_iter().flatten() {
        for part in value.split(',') {
            let Some((name, val)) = part.trim().split_once('=') else {
                continue;
            };
            // RFC 3230 calls SHA-1 "SHA".
            let algorithm = match name.trim().to_ascii_lowercase().as_str() {
                "sha" => Some(Algorithm::Sha1),
                n => n.parse::<Algorithm>().ok(),
            };
            let val = val.trim().trim_matches(':');
            let bytes = base64::engine::general_purpose::STANDARD.decode(val);
            if let (Some(algorithm), Ok(digest)) = (algorithm, bytes) {
                if digest.len() == algorithm.digest_len() {
                    found.push(Checksum { algorithm, digest });
                }
            }
        }
    }
    found.into_iter().min_by_key(|c| c.algorithm)
}

pub(crate) fn decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

/// `attachment; filename*=UTF-8''na%C3%AFve.txt` or `filename="report.pdf"`.
pub(crate) fn filename_from_disposition(value: &str) -> Option<String> {
    let mut plain = None;
    for part in value.split(';').map(str::trim) {
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "filename*" => {
                // RFC 5987: charset'language'percent-encoded
                let encoded = val.trim().splitn(3, '\'').nth(2)?;
                return Some(decode(encoded));
            }
            "filename" => plain = Some(val.trim().trim_matches('"').to_owned()),
            _ => {}
        }
    }
    plain
}

/// Make a server-supplied name safe: no directories, no characters Windows
/// rejects, no reserved device names. `None` if nothing usable is left.
pub fn sanitize_filename(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .collect();
    let cleaned = cleaned.trim_matches(|c: char| c == ' ' || c == '.');
    if cleaned.is_empty() {
        return None;
    }
    let stem = cleaned.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    Some(if reserved {
        format!("_{cleaned}")
    } else {
        cleaned.to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_get_html_names() {
        let html = Some("text/html");
        assert_eq!(page_name("downloads".into(), html), "downloads.html");
        assert_eq!(page_name("index.php".into(), html), "index.php");
        assert_eq!(
            page_name("setup".into(), Some("application/octet-stream")),
            "setup"
        );
        assert_eq!(page_name("setup".into(), None), "setup");
    }

    #[test]
    fn content_range() {
        assert_eq!(
            parse_content_range("bytes 0-0/40000000"),
            Some((0, 0, Some(40_000_000)))
        );
        assert_eq!(
            parse_content_range("bytes 100-199/*"),
            Some((100, 199, None))
        );
        assert_eq!(parse_content_range("bytes */500"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
    }

    #[test]
    fn links() {
        let base = Url::parse("https://example.com/files/a.iso").unwrap();
        let (mirrors, metalink) = parse_links(
            [
                r#"<https://m2.example/a.iso>; rel=duplicate; pri=2; geo=de, <ftp://x/a.iso>; rel=duplicate"#,
                r#"</mirrors/a.iso>; rel="duplicate"; pri=1"#,
                r#"<a.iso.meta4>; rel=describedby; type="application/metalink4+xml""#,
                r#"<https://example.com/>; rel="next, prev""#,
            ]
            .into_iter(),
            &base,
        );
        assert_eq!(
            mirrors,
            [
                "https://example.com/mirrors/a.iso",
                "https://m2.example/a.iso"
            ]
        );
        assert_eq!(
            metalink.as_deref(),
            Some("https://example.com/files/a.iso.meta4")
        );
    }

    #[test]
    fn digests() {
        // sha-256("abc") and md5("abc"), base64
        let sha = "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=";
        let md5 = "kAFQmDzST7DWlj99KOF/cg==";
        let c = parse_digests(Some(&format!("MD5={md5}, SHA-256={sha}")), None).unwrap();
        assert_eq!(c.algorithm, Algorithm::Sha256);
        assert_eq!(c.digest[0], 0xba);
        let c = parse_digests(None, Some(&format!("sha-256=:{sha}:"))).unwrap();
        assert_eq!(c.algorithm, Algorithm::Sha256);
        assert_eq!(
            parse_digests(Some(&format!("md5={md5}")), None)
                .unwrap()
                .algorithm,
            Algorithm::Md5
        );
        assert!(parse_digests(Some("SHA-256=bm90IGEgaGFzaA=="), None).is_none());
        assert!(parse_digests(Some("UNIXsum=30637"), None).is_none());
    }

    #[test]
    fn disposition() {
        assert_eq!(
            filename_from_disposition(r#"attachment; filename="a b.zip""#).as_deref(),
            Some("a b.zip")
        );
        assert_eq!(
            filename_from_disposition(
                "attachment; filename=\"x.bin\"; filename*=UTF-8''na%C3%AFve.txt"
            )
            .as_deref(),
            Some("naïve.txt")
        );
        assert_eq!(filename_from_disposition("inline").as_deref(), None);
    }

    #[test]
    fn sanitizing() {
        assert_eq!(
            sanitize_filename("../../etc/passwd").as_deref(),
            Some("passwd")
        );
        assert_eq!(
            sanitize_filename(r"C:\Windows\evil.exe").as_deref(),
            Some("evil.exe")
        );
        assert_eq!(sanitize_filename("what?.txt").as_deref(), Some("what.txt"));
        assert_eq!(sanitize_filename("CON.txt").as_deref(), Some("_CON.txt"));
        assert_eq!(sanitize_filename("com1").as_deref(), Some("_com1"));
        assert_eq!(
            sanitize_filename("console.log").as_deref(),
            Some("console.log")
        );
        assert_eq!(sanitize_filename(" .. ").as_deref(), None);
    }
}
