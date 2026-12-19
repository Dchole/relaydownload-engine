//! A site grab: start at a page, follow its links to other pages of the
//! site, a few links deep, and collect the files those pages offer that
//! match what's asked for (kinds, file endings, a smallest size).
//!
//! It keeps to the site (or one section of it), reads at most so many
//! pages, follows the site's `robots.txt` unless told not to, and leaves
//! alone links that would sign out or delete something. Pages are read a
//! few at a time with a pause between requests, so the site isn't flooded.
//! Files are only listed (with their sizes, asked with `HEAD`): downloading
//! them is the caller's choice.

use crate::page::{find_media, page_links, Found, FoundKind};
use crate::probe::filename_from_disposition;
use crate::robots::Robots;
use crate::Result;
use futures_util::stream::{FuturesUnordered, StreamExt};
use reqwest::{header, Client, Url};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The most of a page that's read.
const MAX_PAGE: usize = 4 << 20;
/// Pages read at once, and the pause between starting two requests.
const AT_ONCE: usize = 3;
const PAUSE: Duration = Duration::from_millis(150);
/// How long a page may take.
const PAGE_TIME: Duration = Duration::from_secs(30);
/// Sizes asked for: how many at most, how many at once, and for how long
/// each.
const MAX_SIZED: usize = 2000;
const SIZES_AT_ONCE: usize = 6;
const SIZE_TIME: Duration = Duration::from_secs(8);

/// What to grab.
#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    /// How many links away from the start page to follow: 0 reads only the
    /// start page, 1 also the pages it links to, and so on.
    pub depth: u32,
    pub scope: Scope,
    /// The kinds of file to collect; empty: all (but `Other`). `Video`
    /// takes video streams too. `[Other]` alone: only `extensions`.
    pub kinds: Vec<FoundKind>,
    /// File endings to collect too, whatever their kind ("srt", "txt"), in
    /// lower case, without the dot.
    pub extensions: Vec<String>,
    /// Leave out files smaller than this (when their server says).
    pub min_size: Option<u64>,
    /// Stop after reading this many pages.
    pub max_pages: usize,
    /// Follow the site's `robots.txt`.
    pub robots: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            depth: 1,
            scope: Scope::Section,
            kinds: Vec::new(),
            extensions: Vec::new(),
            min_size: None,
            max_pages: 500,
            robots: true,
        }
    }
}

/// Which pages may be followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
    /// The start page's folder and below: from `example.com/course/intro`,
    /// pages under `example.com/course/`.
    #[default]
    Section,
    /// Any page of the start page's site (with or without `www.`).
    Site,
}

/// How a grab is going.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Progress {
    /// Pages read so far.
    pub pages: usize,
    /// Pages found and still to read.
    pub waiting: usize,
    /// Files found so far.
    pub files: usize,
    /// Once the pages are read: sizes asked for, of how many.
    pub sizes: Option<(usize, usize)>,
    /// The page being read.
    pub at: String,
}

/// What a grab found.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Grabbed {
    /// The start page, after redirects, and its title.
    pub start: String,
    pub title: Option<String>,
    /// In the order they were found.
    pub files: Vec<GrabbedFile>,
    /// Pages read.
    pub pages: usize,
    /// Pages that couldn't be read (an error, or not found).
    pub failed: usize,
    /// Pages the site's `robots.txt` asks not to read.
    pub robots_skipped: usize,
    /// Files left out for being smaller than asked.
    pub small_skipped: usize,
    /// Files left out because their server says they aren't there (404,
    /// 410): dead links.
    pub missing: usize,
    /// It stopped at the most pages to read, with more to go.
    pub hit_limit: bool,
    /// Stopped early when asked to: what was found until then.
    pub stopped: bool,
}

/// A file a grab found, and the page it was found on (to send as the
/// referrer when it's downloaded).
#[derive(Debug, Clone, PartialEq)]
pub struct GrabbedFile {
    pub found: Found,
    pub page: String,
    pub page_title: Option<String>,
}

/// Grab from `start` by `rules`. `progress` hears how it's going; when
/// `stop` is cancelled, it returns what it found until then. Fails only
/// when the start page can't be read.
pub async fn grab(
    client: &Client,
    start: &str,
    rules: &Rules,
    progress: &(dyn Fn(Progress) + Send + Sync),
    stop: &CancellationToken,
) -> Result<Grabbed> {
    let start_url = Url::parse(start.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or_else(|| {
            crate::Error::Unreachable(format!("{start:?} isn't a web page's address"))
        })?;
    let mut out = Grabbed {
        start: start_url.to_string(),
        ..Grabbed::default()
    };
    let mut wanted_files = Wanted::new(rules);
    let mut robots: HashMap<String, Robots> = HashMap::new();
    let mut bounds: Option<Bounds> = None;
    // Pages to read: (address, links from the start, the page linking it,
    // its number in the order pages were found).
    let mut queue: VecDeque<(Url, u32, Option<String>, usize)> = VecDeque::new();
    let mut numbered = 1usize;
    // Files with the number of the page they were found on, to list them in
    // page order however the reads finish.
    let mut files: Vec<(usize, GrabbedFile)> = Vec::new();
    let mut seen_pages: HashSet<String> = HashSet::new();
    seen_pages.insert(start_url.to_string());
    queue.push_back((start_url, 0, None, 0));
    let mut reading = FuturesUnordered::new();
    let mut started = 0usize;
    let mut next_start = Instant::now();
    let mut at = String::new();

    'pages: loop {
        // Start reading what's waiting, a few at once.
        let at_once = if robots.values().any(|r| r.delay.is_some()) {
            1
        } else {
            AT_ONCE
        };
        while reading.len() < at_once && started < rules.max_pages {
            let Some((url, depth, referrer, number)) = queue.pop_front() else {
                break;
            };
            if rules.robots {
                let origin = url.origin().ascii_serialization();
                if !robots.contains_key(&origin) {
                    let r = tokio::select! {
                        r = read_robots(client, &url) => r,
                        _ = stop.cancelled() => {
                            out.stopped = true;
                            break 'pages;
                        }
                    };
                    robots.insert(origin.clone(), r);
                }
                let path = match url.query() {
                    Some(q) => format!("{}?{q}", url.path()),
                    None => url.path().to_owned(),
                };
                if !robots[&origin].allows(&path) {
                    out.robots_skipped += 1;
                    continue;
                }
            }
            tokio::select! {
                _ = tokio::time::sleep_until(next_start) => {}
                _ = stop.cancelled() => {
                    out.stopped = true;
                    break 'pages;
                }
            }
            let pause = robots
                .get(&url.origin().ascii_serialization())
                .and_then(|r| r.delay)
                .unwrap_or(PAUSE)
                .max(PAUSE);
            next_start = Instant::now() + pause;
            started += 1;
            at = url.to_string();
            reading.push(read_page(client, url, depth, referrer, number));
        }
        progress(Progress {
            pages: out.pages,
            waiting: queue.len() + reading.len(),
            files: files.len(),
            sizes: None,
            at: at.clone(),
        });
        let next = tokio::select! {
            next = reading.next() => next,
            _ = stop.cancelled() => {
                out.stopped = true;
                break 'pages;
            }
        };
        let Some((depth, number, read)) = next else {
            break;
        };
        match read {
            Read::Failed if depth == 0 && bounds.is_none() => {
                // The start page itself: say why.
                return Err(start_error(client, &out.start).await);
            }
            Read::Failed => out.failed += 1,
            Read::File {
                url,
                name,
                kind,
                size,
            } => {
                let page = url.to_string();
                if let Some(kind) = wanted_files.take(kind, &page) {
                    files.push((
                        number,
                        GrabbedFile {
                            found: Found {
                                url: page.clone(),
                                name,
                                kind,
                                main: false,
                                size,
                                versions: Vec::new(),
                            },
                            page: page.clone(),
                            page_title: None,
                        },
                    ));
                }
                if bounds.is_none() {
                    // The start "page" was a file: that's all there is.
                    out.start = page;
                    break;
                }
            }
            Read::Page { url, html } => {
                out.pages += 1;
                let first = bounds.is_none();
                let b = bounds.get_or_insert_with(|| Bounds::new(&url, rules.scope));
                if !first && !b.within(&url) {
                    // Redirected away from the site: not followed further.
                    continue;
                }
                seen_pages.insert(url.to_string());
                let page = find_media(&html, &url);
                if first {
                    out.start = url.to_string();
                    out.title = page.title.clone();
                }
                for f in page.found {
                    if let Some(kind) = wanted_files.take(Some(f.kind), &f.url) {
                        for v in &f.versions {
                            wanted_files.seen.insert(v.url.clone());
                        }
                        files.push((
                            number,
                            GrabbedFile {
                                found: Found {
                                    kind,
                                    main: false,
                                    ..f
                                },
                                page: url.to_string(),
                                page_title: page.title.clone(),
                            },
                        ));
                    }
                }
                for link in page_links(&html, &url) {
                    let Ok(link_url) = Url::parse(&link) else {
                        continue;
                    };
                    if FoundKind::of(link_url.path()).is_some() {
                        // A file of a known kind: found above.
                        continue;
                    }
                    if wanted_files.listed_ending(&link) {
                        if let Some(kind) = wanted_files.take(None, &link) {
                            files.push((
                                number,
                                GrabbedFile {
                                    found: Found {
                                        name: crate::page::file_name(&link)
                                            .unwrap_or_else(|| "file".into()),
                                        url: link.clone(),
                                        kind,
                                        main: false,
                                        size: None,
                                        versions: Vec::new(),
                                    },
                                    page: url.to_string(),
                                    page_title: page.title.clone(),
                                },
                            ));
                        }
                        continue;
                    }
                    if depth < rules.depth
                        && may_be_page(&link_url)
                        && b.within(&link_url)
                        && !risky(&link_url)
                        && seen_pages.insert(link.clone())
                    {
                        queue.push_back((link_url, depth + 1, Some(url.to_string()), numbered));
                        numbered += 1;
                    }
                }
            }
        }
    }
    out.hit_limit = !out.stopped && started >= rules.max_pages && !queue.is_empty();
    files.sort_by_key(|(number, _)| *number);
    out.files = files.into_iter().map(|(_, f)| f).collect();

    if !out.stopped {
        let gone = fill_sizes(client, &mut out.files, out.pages, progress, stop).await;
        out.missing = gone.len();
        let mut i = 0;
        out.files.retain(|_| {
            i += 1;
            !gone.contains(&(i - 1))
        });
        if let Some(min) = rules.min_size {
            let before = out.files.len();
            out.files.retain(|f| f.found.size.is_none_or(|s| s >= min));
            out.small_skipped = before - out.files.len();
        }
    }
    Ok(out)
}

/// The site, or section of it, a grab keeps to.
struct Bounds {
    host: String,
    port: Option<u16>,
    /// A path prefix (`/course/`); `/` for the whole site.
    prefix: String,
}

impl Bounds {
    fn new(start: &Url, scope: Scope) -> Bounds {
        let path = start.path();
        let prefix = match scope {
            Scope::Site => "/".to_owned(),
            Scope::Section => {
                let (dir, last) = path.rsplit_once('/').unwrap_or(("", path));
                if last.contains('.') || last.is_empty() {
                    format!("{dir}/")
                } else {
                    // "/course" is most likely a folder.
                    format!("{path}/")
                }
            }
        };
        Bounds {
            host: bare_host(start),
            port: start.port_or_known_default(),
            prefix,
        }
    }

    fn within(&self, url: &Url) -> bool {
        let path = url.path();
        bare_host(url) == self.host
            && url
                .port_or_known_default()
                .filter(|p| ![80, 443].contains(p))
                == self.port.filter(|p| ![80, 443].contains(p))
            && (path.starts_with(&self.prefix) || format!("{path}/") == self.prefix)
    }
}

fn bare_host(url: &Url) -> String {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    host.strip_prefix("www.").map(str::to_owned).unwrap_or(host)
}

/// The files a grab takes, and those it already has.
struct Wanted<'a> {
    rules: &'a Rules,
    seen: HashSet<String>,
}

impl<'a> Wanted<'a> {
    fn new(rules: &'a Rules) -> Self {
        Wanted {
            rules,
            seen: HashSet::new(),
        }
    }

    fn listed_ending(&self, url: &str) -> bool {
        ending(url).is_some_and(|e| self.rules.extensions.contains(&e))
    }

    /// The kind to list the file at `url` as, if it's wanted and not
    /// already taken. `kind`: what it is, when known.
    fn take(&mut self, kind: Option<FoundKind>, url: &str) -> Option<FoundKind> {
        let kind = kind.or_else(|| FoundKind::of(url));
        let by_kind = kind.is_some_and(|k| {
            k != FoundKind::Other
                && (self.rules.kinds.is_empty()
                    || self.rules.kinds.contains(&k)
                    || k == FoundKind::Stream && self.rules.kinds.contains(&FoundKind::Video))
        });
        if !by_kind && !self.listed_ending(url) {
            return None;
        }
        self.seen
            .insert(url.to_owned())
            .then(|| kind.unwrap_or(FoundKind::Other))
    }
}

/// A URL path's file ending, in lower case.
fn ending(url: &str) -> Option<String> {
    let path = Url::parse(url).ok()?.path().to_owned();
    let last = path.rsplit('/').next()?;
    let (_, ext) = last.rsplit_once('.')?;
    (!ext.is_empty()).then(|| ext.to_ascii_lowercase())
}

/// Whether a link may lead to another page (rather than a stylesheet,
/// script, feed or other file): no ending, or a page's.
fn may_be_page(url: &Url) -> bool {
    let last = url.path().rsplit('/').next().unwrap_or("");
    match last.rsplit_once('.') {
        None => true,
        Some((_, ext)) => matches!(
            ext.to_ascii_lowercase().as_str(),
            "html"
                | "htm"
                | "xhtml"
                | "shtml"
                | "php"
                | "asp"
                | "aspx"
                | "jsp"
                | "jspx"
                | "cfm"
                | "cgi"
                | "pl"
        ),
    }
}

/// Links a crawler with the user's sign-in must not follow: signing out,
/// deleting or unsubscribing.
fn risky(url: &Url) -> bool {
    let path = url.path().to_ascii_lowercase();
    let query = url.query().unwrap_or("").to_ascii_lowercase();
    let out = [
        "logout",
        "log-out",
        "log_out",
        "signout",
        "sign-out",
        "sign_out",
        "logoff",
        "log-off",
        "unsubscribe",
    ];
    out.iter().any(|w| path.contains(w) || query.contains(w))
        || ["delete", "remove", "destroy"]
            .iter()
            .any(|w| query.contains(w))
}

enum Read {
    Page {
        url: Url,
        html: String,
    },
    /// Not a page after all: a file (a download link without an ending).
    File {
        url: Url,
        name: String,
        kind: Option<FoundKind>,
        size: Option<u64>,
    },
    Failed,
}

async fn read_page(
    client: &Client,
    url: Url,
    depth: u32,
    referrer: Option<String>,
    number: usize,
) -> (u32, usize, Read) {
    let mut req = client
        .get(url.clone())
        .timeout(PAGE_TIME)
        .header(header::ACCEPT, "text/html,application/xhtml+xml,*/*;q=0.8");
    if let Some(r) = referrer {
        req = req.header(header::REFERER, r);
    }
    let Ok(resp) = req.send().await else {
        return (depth, number, Read::Failed);
    };
    if !resp.status().is_success() {
        return (depth, number, Read::Failed);
    }
    let url = resp.url().clone();
    let value = |name| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let content_type = value(header::CONTENT_TYPE).unwrap_or_default();
    let disposition = value(header::CONTENT_DISPOSITION);
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let attachment = disposition.as_deref().is_some_and(|d| {
        d.trim_start()
            .to_ascii_lowercase()
            .starts_with("attachment")
    });
    if !matches!(mime.as_str(), "text/html" | "application/xhtml+xml") || attachment {
        let name = disposition
            .as_deref()
            .and_then(filename_from_disposition)
            .or_else(|| crate::page::file_name(url.as_str()))
            .unwrap_or_else(|| "file".into());
        let kind = FoundKind::of(&name).or_else(|| kind_of_type(&mime));
        let size = resp.content_length().filter(|&s| s > 0);
        // The body isn't read: dropping the reply closes it.
        return (
            depth,
            number,
            Read::File {
                url,
                name,
                kind,
                size,
            },
        );
    }
    let mut body = Vec::new();
    let mut chunks = resp.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        match chunk {
            Ok(c) => body.extend_from_slice(&c),
            Err(_) if !body.is_empty() => break,
            Err(_) => return (depth, number, Read::Failed),
        }
        if body.len() >= MAX_PAGE {
            break;
        }
    }
    let html = String::from_utf8_lossy(&body).into_owned();
    (depth, number, Read::Page { url, html })
}

/// A file's kind by its content type.
fn kind_of_type(mime: &str) -> Option<FoundKind> {
    Some(match mime {
        "application/pdf"
        | "application/epub+zip"
        | "application/msword"
        | "text/csv"
        | "application/rtf" => FoundKind::Document,
        m if m.starts_with("application/vnd.openxmlformats-officedocument")
            || m.starts_with("application/vnd.oasis.opendocument")
            || m.starts_with("application/vnd.ms-") =>
        {
            FoundKind::Document
        }
        "application/zip"
        | "application/x-zip-compressed"
        | "application/x-7z-compressed"
        | "application/x-rar-compressed"
        | "application/vnd.rar"
        | "application/gzip"
        | "application/x-tar"
        | "application/x-xz"
        | "application/x-bzip2" => FoundKind::Archive,
        "application/x-msdownload"
        | "application/x-msi"
        | "application/vnd.android.package-archive"
        | "application/x-debian-package" => FoundKind::Program,
        "application/x-mpegurl" | "application/vnd.apple.mpegurl" | "application/dash+xml" => {
            FoundKind::Stream
        }
        m if m.starts_with("video/") => FoundKind::Video,
        m if m.starts_with("audio/") => FoundKind::Audio,
        m if m.starts_with("image/") => FoundKind::Image,
        _ => return None,
    })
}

/// The site's `robots.txt` for `url`'s origin; when there's none, or it
/// can't be read, everything is allowed.
async fn read_robots(client: &Client, url: &Url) -> Robots {
    let Ok(robots_url) = url.join("/robots.txt") else {
        return Robots::allow_all();
    };
    let Ok(resp) = client
        .get(robots_url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    else {
        return Robots::allow_all();
    };
    if !resp.status().is_success() {
        return Robots::allow_all();
    }
    match resp.text().await {
        Ok(text) => Robots::parse(&text[..text.len().min(500_000)]),
        Err(_) => Robots::allow_all(),
    }
}

/// Why the start page couldn't be read.
async fn start_error(client: &Client, url: &str) -> crate::Error {
    match client.get(url).timeout(PAGE_TIME).send().await {
        Ok(resp) if !resp.status().is_success() => crate::Error::Status(resp.status().as_u16()),
        Ok(_) => crate::Error::Unreachable("the page couldn't be read".into()),
        Err(e) => e.into(),
    }
}

/// Ask the servers how large the files are, as the page they were found on
/// would (`HEAD`, or a one-byte range when that isn't answered).
async fn fill_sizes(
    client: &Client,
    files: &mut [GrabbedFile],
    pages: usize,
    progress: &(dyn Fn(Progress) + Send + Sync),
    stop: &CancellationToken,
) -> HashSet<usize> {
    let mut gone = HashSet::new();
    let wanted: Vec<(usize, String, String)> = files
        .iter()
        .enumerate()
        .filter(|(_, f)| f.found.size.is_none() && f.found.kind != FoundKind::Stream)
        .take(MAX_SIZED)
        .map(|(i, f)| (i, f.found.url.clone(), f.page.clone()))
        .collect();
    let total = wanted.len();
    if total == 0 {
        return gone;
    }
    let asks = wanted.into_iter().map(|(i, url, page)| {
        let client = client.clone();
        async move { (i, size_of(&client, &url, &page).await) }
    });
    let mut sizes = futures_util::stream::iter(asks).buffer_unordered(SIZES_AT_ONCE);
    let mut done = 0;
    let count = files.len();
    let report = |done| {
        progress(Progress {
            pages,
            waiting: 0,
            files: count,
            sizes: Some((done, total)),
            at: String::new(),
        })
    };
    report(0);
    let mut found: Vec<(usize, u64)> = Vec::new();
    loop {
        let next = tokio::select! {
            next = sizes.next() => next,
            _ = stop.cancelled() => break,
        };
        let Some((i, size)) = next else { break };
        done += 1;
        match size {
            Size::Known(size) => found.push((i, size)),
            Size::Unknown => {}
            Size::Gone => {
                gone.insert(i);
            }
        }
        report(done);
    }
    drop(sizes);
    for (i, size) in found {
        files[i].found.size = Some(size);
        if let Some(v) = files[i].found.versions.first_mut() {
            v.size = Some(size);
        }
    }
    gone
}

/// What a file's server says of its size.
enum Size {
    Known(u64),
    Unknown,
    /// It isn't there.
    Gone,
}

fn is_gone(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 404 | 410)
}

async fn size_of(client: &Client, url: &str, page: &str) -> Size {
    let head = client
        .head(url)
        .timeout(SIZE_TIME)
        .header(header::REFERER, page)
        .send()
        .await
        .ok();
    if let Some(resp) = head.as_ref().filter(|r| r.status().is_success()) {
        if let Some(len) = resp
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            .filter(|&l| l > 0)
        {
            return Size::Known(len);
        }
    }
    // Some servers don't answer HEAD (or answer it wrongly): ask for one
    // byte and read the total.
    let Ok(resp) = client
        .get(url)
        .timeout(SIZE_TIME)
        .header(header::REFERER, page)
        .header(header::RANGE, "bytes=0-0")
        .send()
        .await
    else {
        return Size::Unknown;
    };
    if is_gone(resp.status()) {
        return Size::Gone;
    }
    resp.headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| r.rsplit('/').next()?.trim().parse().ok())
        .map_or(Size::Unknown, Size::Known)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn bounds() {
        let section = Bounds::new(
            &url("https://www.example.com/course/intro.html"),
            Scope::Section,
        );
        assert!(section.within(&url("https://example.com/course/lesson-2.html")));
        assert!(section.within(&url("http://www.example.com/course/a/b")));
        assert!(!section.within(&url("https://example.com/blog/")));
        assert!(!section.within(&url("https://other.com/course/x.html")));
        assert!(!section.within(&url("https://example.com:8443/course/x.html")));
        let folder = Bounds::new(&url("https://example.com/course"), Scope::Section);
        assert!(folder.within(&url("https://example.com/course/1")));
        assert!(folder.within(&url("https://example.com/course")));
        assert!(!folder.within(&url("https://example.com/courses")));
        let site = Bounds::new(&url("https://example.com/course/intro.html"), Scope::Site);
        assert!(site.within(&url("https://www.example.com/blog/")));
        assert!(!site.within(&url("https://cdn.example.com/x")));
        let local = Bounds::new(&url("http://127.0.0.1:8080/a/"), Scope::Section);
        assert!(local.within(&url("http://127.0.0.1:8080/a/b.html")));
        assert!(!local.within(&url("http://127.0.0.1:9090/a/b.html")));
    }

    #[test]
    fn links_worth_following() {
        assert!(may_be_page(&url("https://e.com/course/")));
        assert!(may_be_page(&url("https://e.com/course/lesson?id=3")));
        assert!(may_be_page(&url("https://e.com/a.php?x=1")));
        assert!(!may_be_page(&url("https://e.com/style.css")));
        assert!(!may_be_page(&url("https://e.com/feed.xml")));
        assert!(risky(&url("https://e.com/account/logout")));
        assert!(risky(&url("https://e.com/do?action=sign-out")));
        assert!(risky(&url("https://e.com/post?id=3&action=delete")));
        assert!(!risky(&url("https://e.com/how-to-remove-stains.html")));
        assert!(!risky(&url("https://e.com/course/lesson-1")));
    }

    #[test]
    fn what_is_wanted() {
        let rules = Rules {
            kinds: vec![FoundKind::Document, FoundKind::Video],
            extensions: vec!["srt".into(), "zip".into()],
            ..Rules::default()
        };
        let mut w = Wanted::new(&rules);
        assert_eq!(
            w.take(None, "https://e.com/a.pdf"),
            Some(FoundKind::Document)
        );
        assert_eq!(w.take(None, "https://e.com/a.pdf"), None, "taken already");
        assert_eq!(
            w.take(Some(FoundKind::Stream), "https://e.com/v.m3u8"),
            Some(FoundKind::Stream)
        );
        assert_eq!(w.take(None, "https://e.com/b.jpg"), None);
        assert_eq!(
            w.take(None, "https://e.com/sub.SRT"),
            Some(FoundKind::Other)
        );
        assert_eq!(
            w.take(None, "https://e.com/all.zip"),
            Some(FoundKind::Archive)
        );
        assert_eq!(w.take(None, "https://e.com/notes.txt"), None);
        let all = Rules::default();
        let mut w = Wanted::new(&all);
        assert_eq!(w.take(None, "https://e.com/b.jpg"), Some(FoundKind::Image));
        assert_eq!(w.take(None, "https://e.com/notes.txt"), None);
    }

    #[test]
    fn kinds_by_type() {
        assert_eq!(kind_of_type("application/pdf"), Some(FoundKind::Document));
        assert_eq!(kind_of_type("application/zip"), Some(FoundKind::Archive));
        assert_eq!(kind_of_type("video/mp4"), Some(FoundKind::Video));
        assert_eq!(kind_of_type("application/octet-stream"), None);
    }
}
