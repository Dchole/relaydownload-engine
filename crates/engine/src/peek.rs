//! A quick look at a link, for showing what it is before it's downloaded:
//! its name, size and type from the server's headers, and small pictures
//! (a page's cover, an image itself) to show as thumbnails.

use crate::error::{Error, Result};
use crate::probe::{decode, filename_from_disposition, parse_content_range};
use futures_util::StreamExt;
use reqwest::header::{self, HeaderMap};
use reqwest::{Client, StatusCode, Url};

/// What a link's headers say it is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Peek {
    /// The file's name, from the server or the address; `None` when
    /// neither gives one (such as a site's front page).
    pub name: Option<String>,
    pub size: Option<u64>,
    /// `Content-Type` without parameters, lowercase.
    pub content_type: Option<String>,
    /// The server sends parts of it, so a download can resume.
    pub resumable: bool,
    /// A web page (HTML that isn't sent as a file to save).
    pub page: bool,
}

const ACCEPT: &str = "text/html,application/xhtml+xml,*/*;q=0.8";

/// Look at a link without downloading it: a `HEAD` request, so nothing is
/// sent and one-time links aren't used up. Servers that refuse `HEAD` are
/// asked for the first byte instead, and the rest isn't read.
pub async fn peek(client: &Client, url: &str) -> Result<Peek> {
    match client.head(url).header(header::ACCEPT, ACCEPT).send().await {
        Ok(resp) if resp.status().is_success() => {
            let headers = resp.headers();
            let size = headers
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()?.trim().parse().ok());
            let resumable = headers
                .get(header::ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("bytes"));
            return Ok(read(resp.url(), headers, size, resumable));
        }
        // Gone for good: asking again won't change that.
        Ok(resp) if matches!(resp.status().as_u16(), 404 | 410) => {
            return Err(Error::Status(resp.status().as_u16()));
        }
        _ => {}
    }
    let resp = client
        .get(url)
        .header(header::ACCEPT, ACCEPT)
        .header(header::RANGE, "bytes=0-0")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(Error::Status(status.as_u16()));
    }
    let headers = resp.headers();
    let (size, resumable) = if status == StatusCode::PARTIAL_CONTENT {
        let total = headers
            .get(header::CONTENT_RANGE)
            .and_then(|v| parse_content_range(v.to_str().ok()?))
            .and_then(|(_, _, total)| total);
        (total, total.is_some())
    } else {
        let size = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.trim().parse().ok());
        (size, false)
    };
    // The reply is dropped unread.
    Ok(read(resp.url(), headers, size, resumable))
}

fn read(url: &Url, headers: &HeaderMap, size: Option<u64>, resumable: bool) -> Peek {
    let text = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let content_type = text(header::CONTENT_TYPE)
        .and_then(|t| Some(t.split(';').next()?.trim().to_ascii_lowercase()))
        .filter(|t| !t.is_empty());
    let disposition = text(header::CONTENT_DISPOSITION);
    let attachment = disposition.is_some_and(|d| {
        d.trim_start()
            .to_ascii_lowercase()
            .starts_with("attachment")
    });
    let page = !attachment
        && matches!(
            content_type.as_deref(),
            Some("text/html" | "application/xhtml+xml")
        );
    let name = disposition
        .and_then(filename_from_disposition)
        .or_else(|| {
            url.path_segments()?
                .next_back()
                .filter(|s| !s.is_empty())
                .map(decode)
        })
        .and_then(|n| crate::sanitize_filename(&n));
    Peek {
        name,
        size,
        content_type,
        resumable,
        page,
    }
}

/// A small file, such as a picture to show as a thumbnail: refused when
/// it's larger than `max` bytes (by what the server says, or once that
/// much has come).
pub async fn fetch_small(client: &Client, url: &str, max: usize) -> Result<Vec<u8>> {
    let resp = client.get(url).send().await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(Error::Status(status.as_u16()));
    }
    let too_large = || Error::Internal(format!("larger than {max} bytes"));
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    let mut chunks = resp.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        body.extend_from_slice(&chunk?);
        if body.len() > max {
            return Err(too_large());
        }
    }
    Ok(body)
}
