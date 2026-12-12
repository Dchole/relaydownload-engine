//! Find out what we're downloading before opening many connections.

use crate::error::{Error, Result};
use percent_encoding::percent_decode_str;
use reqwest::{header, Client, StatusCode};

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
}

/// Ask for byte 0 only: a `206` reply carries the total size and proves that
/// ranges work, without downloading anything big.
pub async fn probe(client: &Client, url: &str) -> Result<RemoteFile> {
    let resp = client
        .get(url)
        .header(header::RANGE, "bytes=0-0")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(Error::Status(status.as_u16()));
    }
    let final_url = resp.url().clone();
    let headers = resp.headers();
    let text = |name| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let validator = text(header::ETAG).or_else(|| text(header::LAST_MODIFIED));
    let filename = text(header::CONTENT_DISPOSITION)
        .and_then(|cd| filename_from_disposition(&cd))
        .or_else(|| final_url.path_segments()?.next_back().map(decode))
        .and_then(|name| sanitize_filename(&name))
        .unwrap_or_else(|| "download.bin".to_owned());

    if status == StatusCode::PARTIAL_CONTENT {
        let size = text(header::CONTENT_RANGE)
            .and_then(|cr| parse_content_range(&cr))
            .and_then(|(_, _, total)| total);
        let _ = resp.bytes().await; // read the 1-byte body so the connection is reused
        Ok(RemoteFile {
            url: final_url.into(),
            size,
            ranges: size.is_some(),
            filename,
            validator,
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
        })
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

fn decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

/// `attachment; filename*=UTF-8''na%C3%AFve.txt` or `filename="report.pdf"`.
fn filename_from_disposition(value: &str) -> Option<String> {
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
pub(crate) fn sanitize_filename(name: &str) -> Option<String> {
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
