//! What a link is when it isn't obviously a file: a file all the same (the
//! server says so), or a web page, and then what on the page is worth
//! downloading: its video or sound, and the documents, archives, programs
//! and full-size pictures it links to.
//!
//! Only what the page's HTML holds is found: the `<video>` and `<audio>`
//! players, the links, the page's sharing tags and media addresses written
//! into its scripts. Files a page loads later with scripts aren't seen; a
//! browser extension, which sees the live page, finds those.

use crate::{Error, Result};
use futures_util::StreamExt;
use reqwest::{header, Client, Url};
use std::time::Duration;

/// The most of a page that's read (pages are rarely larger; what's past
/// this is mostly scripts).
const MAX_PAGE: usize = 4 << 20;
/// Sizes are asked for this many found files at most, for this long.
const MAX_SIZED: usize = 40;
const SIZE_TIME: Duration = Duration::from_secs(4);

/// What a link turned out to be.
#[derive(Debug, Clone, PartialEq)]
pub enum Inspection {
    /// Not a web page: download it as it is.
    File {
        content_type: Option<String>,
        size: Option<u64>,
    },
    /// A web page.
    Page(Page),
}

/// A web page and what's on it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Page {
    /// Where the page ended up, after redirects.
    pub url: String,
    pub title: Option<String>,
    /// A picture standing for the page: its sharing image, or else its
    /// video's poster (an absolute address).
    pub image: Option<String>,
    /// The main item first (when there is one), then the rest by kind, in
    /// page order.
    pub found: Vec<Found>,
    /// A site this engine doesn't download from (its name); nothing was
    /// fetched.
    pub unsupported: Option<&'static str>,
}

/// Something on a page worth downloading.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub url: String,
    /// A file name, or for a stream the page's title.
    pub name: String,
    pub kind: FoundKind,
    /// The page's own video or sound, or its one file: offered first.
    pub main: bool,
    /// When the server said.
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FoundKind {
    Video,
    /// A video stream (HLS or DASH): its quality is chosen when it's read.
    Stream,
    Audio,
    Document,
    Archive,
    Program,
    Image,
}

impl FoundKind {
    /// By a file name or URL path's extension.
    pub fn of(path: &str) -> Option<FoundKind> {
        let path = path.split(['?', '#']).next().unwrap_or(path);
        let last = path.rsplit('/').next().unwrap_or(path);
        let ext = last.rsplit_once('.')?.1.to_ascii_lowercase();
        Some(match ext.as_str() {
            "m3u8" | "mpd" => FoundKind::Stream,
            "mp4" | "m4v" | "webm" | "mkv" | "mov" | "avi" | "wmv" | "flv" | "mpg" | "mpeg"
            | "3gp" => FoundKind::Video,
            "mp3" | "m4a" | "aac" | "ogg" | "oga" | "opus" | "flac" | "wav" | "wma" | "aiff" => {
                FoundKind::Audio
            }
            "pdf" | "epub" | "mobi" | "djvu" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx"
            | "odt" | "ods" | "odp" | "rtf" | "csv" => FoundKind::Document,
            "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "iso" | "dmg" => {
                FoundKind::Archive
            }
            "exe" | "msi" | "msix" | "apk" | "deb" | "rpm" | "appimage" | "pkg" => {
                FoundKind::Program
            }
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "tif" | "tiff" | "bmp" | "heic" => {
                FoundKind::Image
            }
            _ => return None,
        })
    }

    /// By a `type` attribute or content type.
    fn of_type(mime: &str) -> Option<FoundKind> {
        let mime = mime.split(';').next()?.trim().to_ascii_lowercase();
        match mime.as_str() {
            "application/x-mpegurl"
            | "application/vnd.apple.mpegurl"
            | "audio/mpegurl"
            | "application/dash+xml" => Some(FoundKind::Stream),
            m if m.starts_with("video/") => Some(FoundKind::Video),
            m if m.starts_with("audio/") => Some(FoundKind::Audio),
            _ => None,
        }
    }

    fn playable(self) -> bool {
        matches!(
            self,
            FoundKind::Video | FoundKind::Stream | FoundKind::Audio
        )
    }
}

/// Sites whose videos this engine doesn't download (they forbid it and
/// guard their streams): their pages aren't even fetched.
pub fn unsupported_site(url: &str) -> Option<&'static str> {
    let host = Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    let is = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    (is("youtube.com") || is("youtu.be") || is("youtube-nocookie.com") || is("googlevideo.com"))
        .then_some("YouTube")
}

/// Find out what `url` is: a file, or a page and what's on it. Only a
/// page's body is read; a file's is left unread.
pub async fn inspect(client: &Client, url: &str) -> Result<Inspection> {
    if let Some(site) = unsupported_site(url) {
        return Ok(Inspection::Page(Page {
            url: url.to_owned(),
            unsupported: Some(site),
            ..Page::default()
        }));
    }
    let resp = match open(client, url).await? {
        Opened::File(file) => return Ok(file),
        Opened::Page(resp) => resp,
    };
    let final_url = resp.url().clone();
    let mut body = Vec::new();
    let mut chunks = resp.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        body.extend_from_slice(&chunk?);
        if body.len() >= MAX_PAGE {
            break;
        }
    }
    let text = String::from_utf8_lossy(&body);
    let mut page = find_media(&text, &final_url);
    fill_sizes(client, &mut page.found).await;
    Ok(Inspection::Page(page))
}

/// Whether `url` is a web page (rather than a file), reading no more than
/// the reply's headers.
pub async fn is_web_page(client: &Client, url: &str) -> Result<bool> {
    if unsupported_site(url).is_some() {
        return Ok(true);
    }
    Ok(matches!(open(client, url).await?, Opened::Page(_)))
}

enum Opened {
    File(Inspection),
    /// A page, its body unread.
    Page(reqwest::Response),
}

async fn open(client: &Client, url: &str) -> Result<Opened> {
    let resp = client
        .get(url)
        .header(header::ACCEPT, "text/html,application/xhtml+xml,*/*;q=0.8")
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(Error::Status(resp.status().as_u16()));
    }
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let attachment = resp
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim_start()
                .to_ascii_lowercase()
                .starts_with("attachment")
        });
    let html = content_type.as_deref().is_some_and(|ct| {
        let ct = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        ct == "text/html" || ct == "application/xhtml+xml"
    });
    if !html || attachment {
        let size = resp
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse().ok());
        return Ok(Opened::File(Inspection::File { content_type, size }));
    }
    Ok(Opened::Page(resp))
}

/// Ask the servers how large the found files are, briefly (`HEAD`, so
/// nothing is downloaded and one-time links aren't used up).
async fn fill_sizes(client: &Client, found: &mut [Found]) {
    let asks = found
        .iter()
        .enumerate()
        .filter(|(_, f)| f.kind != FoundKind::Stream)
        .take(MAX_SIZED)
        .map(|(i, f)| {
            let req = client.head(&f.url).timeout(SIZE_TIME);
            async move {
                let resp = req.send().await.ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                let size: u64 = resp
                    .headers()
                    .get(header::CONTENT_LENGTH)?
                    .to_str()
                    .ok()?
                    .parse()
                    .ok()?;
                (size > 0).then_some((i, size))
            }
        })
        .collect::<Vec<_>>();
    let mut sizes = futures_util::stream::iter(asks).buffer_unordered(6);
    let deadline = tokio::time::Instant::now() + SIZE_TIME;
    while let Ok(Some(answer)) = tokio::time::timeout_at(deadline, sizes.next()).await {
        if let Some((i, size)) = answer {
            found[i].size = Some(size);
        }
    }
}

/// Where a found address came from, which decides what's the main item.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Origin {
    /// A `<video>` or `<audio>` player, or the page's sharing tags.
    Player,
    /// An address in a script.
    Script,
    /// A link.
    Link,
}

struct Raw {
    href: String,
    kind: FoundKind,
    from: Origin,
    name: Option<String>,
}

/// What on this page (its HTML, from `page_url`) is worth downloading.
pub fn find_media(html: &str, page_url: &Url) -> Page {
    let lower = html.to_ascii_lowercase();
    let mut raw: Vec<Raw> = Vec::new();
    let mut title: Option<String> = None;
    let mut og_title: Option<String> = None;
    let mut og_image: Option<String> = None;
    let mut poster: Option<String> = None;
    let mut base: Option<String> = None;
    // The player the next `<source>` belongs to.
    let mut player: Vec<FoundKind> = Vec::new();

    let mut i = 0;
    while let Some(p) = lower[i..].find('<').map(|p| p + i) {
        if lower[p..].starts_with("<!--") {
            i = lower[p..].find("-->").map_or(lower.len(), |e| p + e + 3);
            continue;
        }
        let Some(tag) = read_tag(html, p) else {
            i = p + 1;
            continue;
        };
        i = tag.end;
        let attr = |name: &str| {
            tag.attrs
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| decode_entities(v).trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        if tag.closing {
            if matches!(tag.name.as_str(), "video" | "audio") {
                player.pop();
            }
            continue;
        }
        match tag.name.as_str() {
            "script" | "style" | "textarea" => {
                // Their text isn't markup; skip to their end.
                let close = format!("</{}", tag.name);
                i = lower[i..].find(&close).map_or(lower.len(), |e| i + e);
            }
            "title" if title.is_none() => {
                let end = lower[i..].find("</title").map_or(lower.len(), |e| i + e);
                title = Some(tidy(&decode_entities(&html[i..end])));
                i = end;
            }
            "base" if base.is_none() => base = attr("href"),
            "video" | "audio" => {
                let kind = if tag.name == "video" {
                    FoundKind::Video
                } else {
                    FoundKind::Audio
                };
                if !tag.self_closing {
                    player.push(kind);
                }
                if poster.is_none() {
                    poster = attr("poster");
                }
                if let Some(src) = attr("src") {
                    let kind = FoundKind::of(&src).filter(|k| k.playable()).unwrap_or(kind);
                    raw.push(Raw {
                        href: src,
                        kind,
                        from: Origin::Player,
                        name: None,
                    });
                }
            }
            "source" => {
                if let (Some(src), Some(&outer)) = (attr("src"), player.last()) {
                    let kind = attr("type")
                        .and_then(|t| FoundKind::of_type(&t))
                        .or_else(|| FoundKind::of(&src).filter(|k| k.playable()))
                        .unwrap_or(outer);
                    raw.push(Raw {
                        href: src,
                        kind,
                        from: Origin::Player,
                        name: None,
                    });
                }
            }
            "meta" => {
                let key = attr("property")
                    .or_else(|| attr("name"))
                    .unwrap_or_default();
                let key = key.to_ascii_lowercase();
                if key == "og:title" {
                    og_title = attr("content").map(|t| tidy(&t));
                } else if matches!(
                    key.as_str(),
                    "og:image" | "og:image:url" | "og:image:secure_url" | "twitter:image"
                ) {
                    if og_image.is_none() {
                        og_image = attr("content");
                    }
                } else if matches!(
                    key.as_str(),
                    "og:video"
                        | "og:video:url"
                        | "og:video:secure_url"
                        | "og:audio"
                        | "og:audio:url"
                        | "og:audio:secure_url"
                        | "twitter:player:stream"
                ) {
                    // Only a media file: many sites put their player page here.
                    if let Some(content) = attr("content") {
                        let kind = attr("type")
                            .and_then(|t| FoundKind::of_type(&t))
                            .or_else(|| FoundKind::of(&content))
                            .filter(|k| k.playable());
                        if let Some(kind) = kind {
                            raw.push(Raw {
                                href: content,
                                kind,
                                from: Origin::Player,
                                name: None,
                            });
                        }
                    }
                }
            }
            "a" => {
                if let Some(href) = attr("href") {
                    if let Some(kind) = FoundKind::of(&href) {
                        raw.push(Raw {
                            href,
                            kind,
                            from: Origin::Link,
                            name: attr("download"),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    raw.extend(script_media(html));

    let base = base
        .and_then(|b| page_url.join(&b).ok())
        .unwrap_or_else(|| page_url.clone());
    let title = og_title
        .filter(|t| !t.is_empty())
        .or(title)
        .filter(|t| !t.is_empty());
    let image = og_image
        .or(poster)
        .and_then(|i| base.join(&i).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .map(String::from);
    let mut found: Vec<(Found, Origin)> = Vec::new();
    for r in raw {
        let Ok(url) = base.join(&r.href) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") || unsupported_site(url.as_str()).is_some() {
            continue;
        }
        let url = url.to_string();
        if let Some((_, from)) = found.iter_mut().find(|(f, _)| f.url == url) {
            *from = (*from).min(r.from);
            continue;
        }
        let name = if r.kind == FoundKind::Stream {
            title.clone().unwrap_or_else(|| crate::stream_name(&url))
        } else {
            r.name
                .as_deref()
                .and_then(crate::sanitize_filename)
                .or_else(|| file_name(&url))
                .unwrap_or_else(|| "file".into())
        };
        found.push((
            Found {
                url,
                name,
                kind: r.kind,
                main: false,
                size: None,
            },
            r.from,
        ));
    }

    // The main item: the player's video or sound, else one in a script,
    // else the page's only file.
    let main = [Origin::Player, Origin::Script]
        .iter()
        .find_map(|&from| {
            let pick = |kinds: &[FoundKind]| {
                found
                    .iter()
                    .position(|(f, w)| *w == from && kinds.contains(&f.kind))
            };
            pick(&[FoundKind::Stream, FoundKind::Video]).or_else(|| pick(&[FoundKind::Audio]))
        })
        .or_else(|| (found.len() == 1).then_some(0));
    if let Some(m) = main {
        found[m].0.main = true;
    }
    // Scripts often hold several sizes of one video: beyond the main one,
    // their addresses are noise.
    found.retain(|(f, from)| f.main || *from != Origin::Script);
    let mut found: Vec<Found> = found.into_iter().map(|(f, _)| f).collect();
    found.sort_by_key(|f| (!f.main, f.kind));
    Page {
        url: page_url.to_string(),
        title,
        image,
        found,
        unsupported: None,
    }
}

/// Media addresses written into scripts (players' settings, JSON), with
/// their escapes undone.
fn script_media(html: &str) -> Vec<Raw> {
    let text = html
        .replace("\\/", "/")
        .replace("\\u002F", "/")
        .replace("\\u002f", "/")
        .replace("\\u0026", "&")
        .replace("&amp;", "&");
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(p) = text[i..].find("http").map(|p| p + i) {
        let rest = &text[p..];
        if !(rest.starts_with("http://") || rest.starts_with("https://")) {
            i = p + 4;
            continue;
        }
        let end = rest
            .find(|c: char| c.is_whitespace() || "\"'<>\\`".contains(c))
            .unwrap_or(rest.len());
        let url = &rest[..end];
        i = p + end.max(4);
        if let Some(kind) = FoundKind::of(url).filter(|k| k.playable()) {
            out.push(Raw {
                href: url.to_owned(),
                kind,
                from: Origin::Script,
                name: None,
            });
        }
    }
    out
}

/// The last part of a URL's path, decoded, as a file name.
fn file_name(url: &str) -> Option<String> {
    let path = Url::parse(url).ok()?.path().to_owned();
    let last = path.rsplit('/').next()?;
    let decoded = percent_encoding::percent_decode_str(last).decode_utf8_lossy();
    crate::sanitize_filename(&decoded)
}

struct Tag {
    name: String,
    closing: bool,
    self_closing: bool,
    /// Names in lower case, values as written (entities not decoded).
    attrs: Vec<(String, String)>,
    /// Just past the `>`.
    end: usize,
}

/// The tag starting at `html[start] == '<'`, if it is one.
fn read_tag(html: &str, start: usize) -> Option<Tag> {
    let b = html.as_bytes();
    let mut i = start + 1;
    let closing = b.get(i) == Some(&b'/');
    if closing {
        i += 1;
    }
    let name_start = i;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'-' || b[i] == b':') {
        i += 1;
    }
    if i == name_start || !b[name_start].is_ascii_alphabetic() {
        return None;
    }
    let name = html[name_start..i].to_ascii_lowercase();
    let mut attrs = Vec::new();
    let mut self_closing = false;
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        match b.get(i) {
            None => return None,
            Some(b'>') => {
                i += 1;
                break;
            }
            Some(b'/') => {
                self_closing = true;
                i += 1;
                continue;
            }
            _ => {}
        }
        self_closing = false;
        let n0 = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        if i == n0 {
            i += 1;
            continue;
        }
        let attr_name = html[n0..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if b.get(i) == Some(&b'=') {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            match b.get(i) {
                Some(&q @ (b'"' | b'\'')) => {
                    let v0 = i + 1;
                    let v1 = html[v0..].find(q as char).map(|e| v0 + e)?;
                    value = html[v0..v1].to_owned();
                    i = v1 + 1;
                }
                _ => {
                    let v0 = i;
                    while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                        i += 1;
                    }
                    value = html[v0..i].to_owned();
                }
            }
        }
        attrs.push((attr_name, value));
    }
    Some(Tag {
        name,
        closing,
        self_closing,
        attrs,
        end: i,
    })
}

/// Whitespace runs as single spaces, trimmed.
fn tidy(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Undo HTML's character references (`&amp;`, `&#39;`, `&#x2013;` and the
/// common named ones).
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let end = rest[1..].find(';').map(|e| e + 1).filter(|&e| e <= 10);
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            let c = if let Some(num) = name.strip_prefix('#') {
                let n = match num.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => num.parse().ok()?,
                };
                char::from_u32(n)?
            } else {
                match name {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    "nbsp" => '\u{a0}',
                    "ndash" => '–',
                    "mdash" => '—',
                    "lsquo" => '‘',
                    "rsquo" => '’',
                    "ldquo" => '“',
                    "rdquo" => '”',
                    "hellip" => '…',
                    "middot" => '·',
                    "bull" => '•',
                    "copy" => '©',
                    "reg" => '®',
                    "trade" => '™',
                    _ => return None,
                }
            };
            Some((c, e + 1))
        });
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(html: &str) -> Page {
        find_media(html, &Url::parse("https://example.com/talks/4").unwrap())
    }

    fn urls(p: &Page) -> Vec<&str> {
        p.found.iter().map(|f| f.url.as_str()).collect()
    }

    #[test]
    fn a_player_and_its_links() {
        let p = page(
            r#"<html><head><title>Lecture 4 &ndash; Sorting &amp; searching</title></head>
            <body><!-- <a href="old.zip">old</a> -->
            <video controls poster="thumb.jpg"><source src="/media/lecture4.mp4" type="video/mp4"></video>
            <a href="slides.pdf">Slides</a> <a href='files/Exercises.zip' download="Exercises 4.zip">x</a>
            <a href="/about">About</a> <a href="photo.JPG">Photo</a></body></html>"#,
        );
        assert_eq!(p.title.as_deref(), Some("Lecture 4 – Sorting & searching"));
        assert_eq!(
            urls(&p),
            [
                "https://example.com/media/lecture4.mp4",
                "https://example.com/talks/slides.pdf",
                "https://example.com/talks/files/Exercises.zip",
                "https://example.com/talks/photo.JPG",
            ]
        );
        assert!(p.found[0].main && p.found[0].kind == FoundKind::Video);
        assert!(p.found[1..].iter().all(|f| !f.main));
        assert_eq!(p.found[1].kind, FoundKind::Document);
        assert_eq!(p.found[2].name, "Exercises 4.zip");
        assert_eq!(p.found[3].kind, FoundKind::Image);
        // The poster stands for the page when it has no sharing image.
        assert_eq!(
            p.image.as_deref(),
            Some("https://example.com/talks/thumb.jpg")
        );
    }

    #[test]
    fn streams_named_by_the_page() {
        let p = page(
            r#"<title>Launch</title><video><source src="https://cdn.example.net/live/master.m3u8"
            type="application/x-mpegURL"></video>"#,
        );
        assert_eq!(p.found.len(), 1);
        assert_eq!(p.found[0].kind, FoundKind::Stream);
        assert_eq!(p.found[0].name, "Launch");
        assert!(p.found[0].main);
    }

    #[test]
    fn sharing_tags_and_scripts() {
        // og:video pointing at a player page is ignored; a file isn't.
        let p = page(
            r#"<meta property="og:title" content="Episode 142"><meta property="og:video" content="https://example.com/embed/142">
            <meta property="og:image" content="/art/142.jpg">
            <meta property="og:audio" content="https://media.example.com/ep142.mp3">"#,
        );
        assert_eq!(urls(&p), ["https://media.example.com/ep142.mp3"]);
        assert_eq!(p.title.as_deref(), Some("Episode 142"));
        assert_eq!(p.image.as_deref(), Some("https://example.com/art/142.jpg"));
        assert_eq!(p.found[0].kind, FoundKind::Audio);

        // Escaped addresses in a player's settings; only the first counts.
        let p = page(
            r#"<script>player.setup({"sources":[{"file":"https:\/\/cdn.example.com\/v\/clip_1080.mp4?token=a&b=c"},
            {"file":"https:\/\/cdn.example.com\/v\/clip_480.mp4"}]})</script><a href="notes.pdf">notes</a>"#,
        );
        assert_eq!(
            urls(&p),
            [
                "https://cdn.example.com/v/clip_1080.mp4?token=a&b=c",
                "https://example.com/talks/notes.pdf"
            ]
        );
        assert!(p.found[0].main);
    }

    #[test]
    fn one_file_is_the_main_one() {
        let p = page(r#"<a href="setup-3.2.exe">Download</a> <a href="/">Home</a>"#);
        assert_eq!(p.found.len(), 1);
        assert!(p.found[0].main);
        let p = page(r#"<a href="a.pdf">a</a> <a href="b.pdf">b</a>"#);
        assert!(p.found.iter().all(|f| !f.main));
    }

    #[test]
    fn nothing_useful() {
        let p = page(
            r#"<!doctype html><title>Blog</title><img src="logo.png"><a href="/post/2">Next</a>
            <a href="javascript:void(0)">x</a><a href="mailto:a@b.c">mail</a>"#,
        );
        assert!(p.found.is_empty());
    }

    #[test]
    fn base_and_duplicates() {
        let p = page(
            r#"<base href="https://files.example.org/pub/"><video src="v.webm"></video>
            <a href="v.webm">same</a><a href="data:video/mp4;base64,AAAA">inline</a>"#,
        );
        assert_eq!(urls(&p), ["https://files.example.org/pub/v.webm"]);
        assert!(p.found[0].main);
    }

    #[test]
    fn youtube_is_not_read() {
        assert_eq!(
            unsupported_site("https://www.youtube.com/watch?v=abc"),
            Some("YouTube")
        );
        assert_eq!(unsupported_site("https://youtu.be/abc"), Some("YouTube"));
        assert_eq!(unsupported_site("https://notyoutube.com/x"), None);
        let p = page(r#"<a href="https://rr1.googlevideo.com/videoplayback/x.mp4">v</a>"#);
        assert!(p.found.is_empty());
    }

    #[test]
    fn entities() {
        assert_eq!(
            decode_entities("a &amp; b &#39;c&#x27; &bogus; &"),
            "a & b 'c' &bogus; &"
        );
    }
}
