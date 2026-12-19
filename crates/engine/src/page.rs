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
    /// It has a video player whose file its HTML doesn't give (an embedded
    /// player, or one its scripts fill in): a site-video reader such as
    /// yt-dlp may find it.
    pub player: bool,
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
    /// Other versions of it, when the page offers several: a video's
    /// qualities, a picture's sizes. Best first; `url` is the first's.
    /// Empty when there's just the one.
    pub versions: Vec<Version>,
}

/// One version of something on a page.
#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    pub url: String,
    /// "1080p", "WebM", "1280 px wide", "Full size".
    pub label: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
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
    /// A file of an ending asked for by name (`.srt`, `.txt`…), found by a
    /// site grab; never found on a page by itself.
    Other,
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

    /// A video, a stream or sound.
    pub fn playable(self) -> bool {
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
    // Each thing's own (best) version first, then the other versions.
    let mut wanted: Vec<(usize, Option<usize>, String)> = Vec::new();
    for (i, f) in found.iter().enumerate() {
        if f.kind != FoundKind::Stream {
            wanted.push((i, f.versions.first().map(|_| 0), f.url.clone()));
        }
    }
    for (i, f) in found.iter().enumerate() {
        for (v, version) in f.versions.iter().enumerate().skip(1) {
            wanted.push((i, Some(v), version.url.clone()));
        }
    }
    let asks = wanted
        .into_iter()
        .take(MAX_SIZED)
        .map(|(i, v, url)| {
            let req = client.head(&url).timeout(SIZE_TIME);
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
                (size > 0).then_some((i, v, size))
            }
        })
        .collect::<Vec<_>>();
    let mut sizes = futures_util::stream::iter(asks).buffer_unordered(6);
    let deadline = tokio::time::Instant::now() + SIZE_TIME;
    while let Ok(Some(answer)) = tokio::time::timeout_at(deadline, sizes.next()).await {
        if let Some((i, v, size)) = answer {
            match v {
                Some(v) => {
                    found[i].versions[v].size = Some(size);
                    if v == 0 {
                        found[i].size = Some(size);
                    }
                }
                None => found[i].size = Some(size),
            }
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
    /// Versions of one thing share a group: a player's sources, a
    /// picture's sizes.
    group: Option<usize>,
    hint: Hint,
}

impl Raw {
    fn new(href: String, kind: FoundKind, from: Origin) -> Raw {
        Raw {
            href,
            kind,
            from,
            name: None,
            group: None,
            hint: Hint::default(),
        }
    }
}

/// What the page says about one version.
#[derive(Clone, Default)]
struct Hint {
    label: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    /// A `2x` in a `srcset`.
    density: Option<f32>,
    /// A link to the picture itself, around a smaller copy of it.
    full: bool,
}

/// A found thing as it's gathered: where it came from, its group, and its
/// versions with what the page said of them.
type Gathered = (Found, Origin, Option<usize>, Vec<(Version, Hint)>);

/// A player or a picture whose versions are being gathered.
#[derive(Clone, Copy)]
enum Holder {
    Player(FoundKind, usize),
    Picture(usize),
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
    // The players and pictures the tags are inside of.
    let mut holders: Vec<Holder> = Vec::new();
    // Inside a link to a picture: its group, for the copies shown in it.
    let mut picture_link: Option<usize> = None;
    // Signs of a player whose file isn't in the HTML.
    let mut player_hint = false;
    let mut groups = 0;
    let mut new_group = || {
        groups += 1;
        groups
    };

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
            match tag.name.as_str() {
                "video" | "audio" | "picture" => {
                    holders.pop();
                }
                "a" => picture_link = None,
                _ => {}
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
            "iframe" | "embed" => player_hint |= attr("src").is_some(),
            "video" | "audio" => {
                player_hint = true;
                let kind = if tag.name == "video" {
                    FoundKind::Video
                } else {
                    FoundKind::Audio
                };
                let group = (!tag.self_closing).then(&mut new_group);
                if let Some(g) = group {
                    holders.push(Holder::Player(kind, g));
                }
                if poster.is_none() {
                    poster = attr("poster");
                }
                if let Some(src) = attr("src") {
                    let kind = FoundKind::of(&src).filter(|k| k.playable()).unwrap_or(kind);
                    let hint = Hint {
                        height: height_in(&src),
                        ..Hint::default()
                    };
                    raw.push(Raw {
                        group: group.filter(|_| kind != FoundKind::Stream),
                        hint,
                        ..Raw::new(src, kind, Origin::Player)
                    });
                }
            }
            // Inside a link to the full-size file, it's one more copy of that.
            "picture" if !tag.self_closing => {
                holders.push(Holder::Picture(picture_link.unwrap_or_else(&mut new_group)))
            }
            "source" => match holders.last() {
                Some(&Holder::Player(outer, group)) => {
                    if let Some(src) = attr("src") {
                        let kind = attr("type")
                            .and_then(|t| FoundKind::of_type(&t))
                            .or_else(|| FoundKind::of(&src).filter(|k| k.playable()))
                            .unwrap_or(outer);
                        // Players' quality menus label their sources.
                        let label = ["label", "data-label", "data-quality", "title", "res"]
                            .iter()
                            .find_map(|a| attr(a));
                        let height = ["res", "size", "data-res", "height"]
                            .iter()
                            .find_map(|a| attr(a)?.trim_end_matches(['p', 'P']).parse().ok())
                            .filter(|h| (100..=8640).contains(h))
                            .or_else(|| label.as_deref().and_then(height_in))
                            .or_else(|| height_in(&src));
                        raw.push(Raw {
                            group: (kind != FoundKind::Stream).then_some(group),
                            hint: Hint {
                                label,
                                height,
                                ..Hint::default()
                            },
                            ..Raw::new(src, kind, Origin::Player)
                        });
                    }
                }
                Some(&Holder::Picture(group)) => {
                    if let Some(set) = attr("srcset").or_else(|| attr("data-srcset")) {
                        raw.extend(picture_sizes(&set, group, Origin::Link));
                    }
                }
                None => {}
            },
            "img" => {
                let src = ["src", "data-src", "data-lazy-src", "data-original"]
                    .iter()
                    .find_map(|a| attr(a).filter(|s| !s.starts_with("data:")));
                let set = attr("srcset").or_else(|| attr("data-srcset"));
                let in_picture = match holders.last() {
                    Some(&Holder::Picture(g)) => Some(g),
                    _ => None,
                };
                let group = in_picture.or(picture_link);
                // A copy shown on its own is only taken when it's a picture
                // worth having, not an icon or a logo.
                let worth = group.is_some()
                    || set.is_some()
                    || src.as_deref().is_some_and(|src| {
                        let small = |a: &str| {
                            attr(a)
                                .and_then(|v| v.trim_end_matches("px").parse::<u32>().ok())
                                .is_some_and(|n| n < 150)
                        };
                        let named = |text: &str| {
                            let t = text.to_ascii_lowercase();
                            [
                                "logo",
                                "icon",
                                "sprite",
                                "avatar",
                                "badge",
                                "emoji",
                                "spinner",
                                "pixel",
                                "spacer",
                                "tracking",
                                "placeholder",
                                "blank",
                            ]
                            .iter()
                            .any(|w| t.contains(w))
                        };
                        !small("width")
                            && !small("height")
                            && !named(src)
                            && !["class", "id", "alt"]
                                .iter()
                                .any(|a| attr(a).is_some_and(|v| named(&v)))
                    });
                if worth {
                    let group = group.unwrap_or_else(&mut new_group);
                    if let Some(set) = &set {
                        raw.extend(picture_sizes(set, group, Origin::Link));
                    }
                    if let Some(src) = src.filter(|s| shown_picture(s)) {
                        let width = attr("width").and_then(|v| v.parse().ok());
                        raw.push(Raw {
                            group: Some(group),
                            hint: Hint {
                                width: width.filter(|_| set.is_none()),
                                ..Hint::default()
                            },
                            ..Raw::new(src, FoundKind::Image, Origin::Link)
                        });
                    }
                }
            }
            "meta" => {
                let key = attr("property")
                    .or_else(|| attr("name"))
                    .unwrap_or_default();
                let key = key.to_ascii_lowercase();
                if key == "twitter:player" {
                    player_hint = true;
                }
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
                    player_hint = true;
                    // Only a media file: many sites put their player page here.
                    if let Some(content) = attr("content") {
                        let kind = attr("type")
                            .and_then(|t| FoundKind::of_type(&t))
                            .or_else(|| FoundKind::of(&content))
                            .filter(|k| k.playable());
                        if let Some(kind) = kind {
                            raw.push(Raw::new(content, kind, Origin::Player));
                        }
                    }
                }
            }
            "a" => {
                picture_link = None;
                if let Some(href) = attr("href") {
                    if let Some(kind) = FoundKind::of(&href) {
                        let mut r = Raw {
                            name: attr("download"),
                            ..Raw::new(href, kind, Origin::Link)
                        };
                        if kind == FoundKind::Image && !tag.self_closing {
                            // The pictures shown in it are smaller copies.
                            let g = new_group();
                            picture_link = Some(g);
                            r.group = Some(g);
                            r.hint.full = true;
                        } else if kind == FoundKind::Video {
                            r.hint.height = height_in(&r.href);
                        }
                        raw.push(r);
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
    // Each found thing, where it came from, its group, and its versions
    // with what the page said of them.
    let mut found: Vec<Gathered> = Vec::new();
    for r in raw {
        let Ok(url) = base.join(&r.href) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") || unsupported_site(url.as_str()).is_some() {
            continue;
        }
        let url = url.to_string();
        let seen = found
            .iter_mut()
            .find(|(f, _, _, versions)| f.url == url || versions.iter().any(|(v, _)| v.url == url));
        if let Some((_, from, _, _)) = seen {
            *from = (*from).min(r.from);
            continue;
        }
        let version = Version {
            url: url.clone(),
            label: String::new(),
            width: r.hint.width,
            height: r.hint.height,
            size: None,
        };
        if let Some(g) = r.group {
            if let Some((_, from, _, versions)) =
                found.iter_mut().find(|(_, _, group, _)| *group == Some(g))
            {
                *from = (*from).min(r.from);
                versions.push((version, r.hint));
                continue;
            }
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
                versions: Vec::new(),
            },
            r.from,
            r.group,
            vec![(version, r.hint)],
        ));
    }
    group_linked_qualities(&mut found);
    for (f, _, _, versions) in &mut found {
        if versions.len() < 2 {
            continue;
        }
        order_versions(f.kind, versions);
        f.versions = versions.iter().map(|(v, _)| v.clone()).collect();
        let best = &f.versions[0];
        if best.url != f.url {
            f.url = best.url.clone();
            if f.kind != FoundKind::Stream {
                if let Some(name) = file_name(&f.url) {
                    f.name = name;
                }
            }
        }
    }
    let mut found: Vec<(Found, Origin)> = found.into_iter().map(|(f, o, _, _)| (f, o)).collect();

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
    let player = player_hint && !found.iter().any(|f| f.kind.playable());
    Page {
        url: page_url.to_string(),
        title,
        image,
        found,
        unsupported: None,
        player,
    }
}

/// Every web address this page links to (`<a>`, `<area>`, frames), in
/// page order, without repeats: absolute, `http(s)` only, without the
/// `#part`. Used to follow a site's links from page to page.
pub fn page_links(html: &str, page_url: &Url) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut base: Option<Url> = None;
    let mut hrefs: Vec<String> = Vec::new();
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
        if tag.closing {
            continue;
        }
        let attr = |name: &str| {
            tag.attrs
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| decode_entities(v).trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        match tag.name.as_str() {
            "script" | "style" | "textarea" => {
                let close = format!("</{}", tag.name);
                i = lower[i..].find(&close).map_or(lower.len(), |e| i + e);
            }
            "base" if base.is_none() => base = attr("href").and_then(|b| page_url.join(&b).ok()),
            "a" | "area" => hrefs.extend(attr("href")),
            "frame" | "iframe" => hrefs.extend(attr("src")),
            _ => {}
        }
    }
    let base = base.unwrap_or_else(|| page_url.clone());
    let mut out: Vec<String> = Vec::new();
    for href in hrefs {
        let Ok(mut url) = base.join(&href) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        url.set_fragment(None);
        let url = String::from(url);
        if !out.contains(&url) {
            out.push(url);
        }
    }
    out
}

/// Links to one video in several qualities ("talk-1080p.mp4",
/// "talk-480p.mp4") become one, with those versions.
fn group_linked_qualities(found: &mut Vec<Gathered>) {
    let key = |f: &Found, versions: &[(Version, Hint)]| -> Option<String> {
        if f.kind != FoundKind::Video || versions.len() != 1 {
            return None;
        }
        versions[0].0.height?;
        Some(without_quality(&f.name))
    };
    let mut i = 0;
    while i < found.len() {
        let Some(k) = key(&found[i].0, &found[i].3) else {
            i += 1;
            continue;
        };
        let mut j = i + 1;
        while j < found.len() {
            if key(&found[j].0, &found[j].3).as_ref() == Some(&k) {
                let (_, from, _, versions) = found.remove(j);
                found[i].1 = found[i].1.min(from);
                found[i].3.extend(versions);
            } else {
                j += 1;
            }
        }
        i += 1;
    }
}

/// Best first, with a label each: for a video by its height (the player's
/// own order when it gives none); for a picture the full one, then by width.
fn order_versions(kind: FoundKind, versions: &mut [(Version, Hint)]) {
    if kind == FoundKind::Image {
        versions.sort_by_key(|(v, h)| {
            (
                !h.full,
                std::cmp::Reverse(v.width.unwrap_or(0)),
                std::cmp::Reverse((h.density.unwrap_or(0.0) * 100.0) as u32),
            )
        });
    } else {
        versions.sort_by_key(|(v, _)| (v.height.is_none(), std::cmp::Reverse(v.height)));
    }
    let format_of = |url: &str| {
        Url::parse(url)
            .ok()
            .and_then(|u| {
                u.path()
                    .rsplit_once('.')
                    .map(|(_, e)| e.to_ascii_uppercase().replace("JPEG", "JPG"))
            })
            .filter(|e| e.len() <= 5 && !e.contains('/'))
    };
    for (n, (v, h)) in versions.iter_mut().enumerate() {
        let format = || format_of(&v.url);
        let label = if kind == FoundKind::Image {
            if h.full {
                Some("Full size".to_owned())
            } else if let Some(w) = v.width {
                Some(format!("{w} px wide"))
            } else if let Some(d) = h.density {
                Some(format!("{d}x"))
            } else {
                Some("As shown".to_owned())
            }
        } else {
            h.label
                .clone()
                .filter(|l| l.chars().count() <= 20)
                .or_else(|| v.height.map(|h| format!("{h}p")))
                .or_else(format)
        };
        v.label = label.unwrap_or_else(|| format!("Version {}", n + 1));
    }
    // Two of the same size in different formats (a JPG and a WebP) say
    // which is which; any still alike are numbered.
    let labels: Vec<String> = versions.iter().map(|(v, _)| v.label.clone()).collect();
    let mut used: Vec<String> = Vec::new();
    for (n, (v, _)) in versions.iter_mut().enumerate() {
        let shared = labels.iter().filter(|l| **l == v.label).count() > 1;
        if shared {
            if let Some(f) = format_of(&v.url).filter(|f| !v.label.contains(f.as_str())) {
                v.label = format!("{} · {f}", v.label);
            }
        }
        if used.contains(&v.label) {
            v.label = format!("{} ({})", v.label, n + 1);
        }
        used.push(v.label.clone());
    }
}

/// A `srcset`'s pictures: "a.jpg 640w, b.jpg 1280w" or "a.jpg 1x, b.jpg 2x".
fn picture_sizes(set: &str, group: usize, from: Origin) -> Vec<Raw> {
    let mut out = Vec::new();
    let mut rest = set.trim();
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (mut url, mut after) = (&rest[..end], &rest[end..]);
        let descriptor;
        if let Some(u) = url.strip_suffix(',') {
            url = u;
            descriptor = "";
        } else {
            let stop = after.find(',').unwrap_or(after.len());
            descriptor = after[..stop].trim();
            after = &after[stop..];
        }
        rest = after;
        if url.is_empty() || url.starts_with("data:") || !shown_picture(url) {
            continue;
        }
        let mut hint = Hint::default();
        if let Some(w) = descriptor.strip_suffix('w') {
            hint.width = w.parse().ok();
        } else if let Some(d) = descriptor.strip_suffix('x') {
            hint.density = d.parse().ok();
        }
        out.push(Raw {
            group: Some(group),
            hint,
            ..Raw::new(url.to_owned(), FoundKind::Image, from)
        });
    }
    out
}

/// A shown picture's address names a picture, or nothing else: not a
/// vector drawing or an icon.
fn shown_picture(url: &str) -> bool {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    if path.ends_with(".svg") || path.ends_with(".ico") {
        return false;
    }
    matches!(FoundKind::of(url), Some(FoundKind::Image) | None)
}

/// A video's height in a name or label: "1080p", "1280x720", "4K", "HD".
fn height_in(text: &str) -> Option<u32> {
    let t = text.to_ascii_lowercase();
    let words: Vec<&str> = t
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    for w in &words {
        if let Some(n) = w.strip_suffix('p').and_then(|n| n.parse::<u32>().ok()) {
            if (144..=4320).contains(&n) {
                return Some(n);
            }
        }
        if let Some((a, b)) = w.split_once('x') {
            if let (Ok(a), Ok(b)) = (a.parse::<u32>(), b.parse::<u32>()) {
                if (100..=8000).contains(&a) && (100..=8000).contains(&b) {
                    return Some(a.min(b));
                }
            }
        }
    }
    words.iter().find_map(|w| match *w {
        "8k" => Some(4320),
        "4k" | "uhd" => Some(2160),
        "fhd" | "fullhd" => Some(1080),
        "hd" => Some(720),
        "sd" => Some(480),
        _ => None,
    })
}

/// A name without its quality: "talk-1080p.mp4" and "talk_480p.mp4" are
/// both "talk".
fn without_quality(name: &str) -> String {
    let stem = name
        .rsplit_once('.')
        .map_or(name, |(s, _)| s)
        .to_ascii_lowercase();
    stem.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty() && height_in(w).is_none())
        .collect::<Vec<_>>()
        .join("-")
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
            out.push(Raw::new(url.to_owned(), kind, Origin::Script));
        }
    }
    out
}

/// The last part of a URL's path, decoded, as a file name.
pub(crate) fn file_name(url: &str) -> Option<String> {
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

    fn labels(f: &Found) -> Vec<&str> {
        f.versions.iter().map(|v| v.label.as_str()).collect()
    }

    #[test]
    fn a_players_qualities_are_one_video() {
        let p = page(
            r#"<video controls>
              <source src="/v/talk-480.mp4" type="video/mp4" label="480p">
              <source src="/v/talk-1080.mp4" type="video/mp4" label="1080p" res="1080">
              <source src="/v/talk-720.mp4" type="video/mp4" size="720">
            </video>
            <video><source src="/v/other.webm" type="video/webm"><source src="/v/other.mp4"></video>"#,
        );
        assert_eq!(p.found.len(), 2, "{:#?}", p.found);
        let talk = &p.found[0];
        assert!(talk.main);
        assert_eq!(talk.url, "https://example.com/v/talk-1080.mp4");
        assert_eq!(talk.name, "talk-1080.mp4");
        assert_eq!(labels(talk), ["1080p", "720p", "480p"]);
        assert_eq!(talk.versions[1].height, Some(720));
        // Without heights the player's own order stands, named by format.
        assert_eq!(p.found[1].url, "https://example.com/v/other.webm");
        assert_eq!(labels(&p.found[1]), ["WEBM", "MP4"]);
    }

    #[test]
    fn links_to_one_video_in_several_qualities() {
        let p = page(
            r#"<a href="dl/Keynote_1080p.mp4">HD</a> <a href="dl/Keynote_360p.mp4">Low</a>
            <a href="dl/Keynote_720p.mp4">Medium</a> <a href="dl/Trailer.mp4">Trailer</a>"#,
        );
        assert_eq!(p.found.len(), 2, "{:#?}", p.found);
        assert_eq!(
            p.found[0].url,
            "https://example.com/talks/dl/Keynote_1080p.mp4"
        );
        assert_eq!(labels(&p.found[0]), ["1080p", "720p", "360p"]);
        assert!(p.found[1].versions.is_empty());
    }

    #[test]
    fn pictures_shown_and_their_sizes() {
        let p = page(
            r#"<img src="/img/logo.png" alt="Logo"> <img src="/i/arrow.svg">
            <img src="/i/thumb.jpg" width="64" height="64">
            <img src="/photos/lake-800.jpg" srcset="/photos/lake-400.jpg 400w, /photos/lake-1600.jpg 1600w,/photos/lake-800.jpg 800w">
            <picture><source srcset="/p/hill.avif 1x, /p/hill@2x.avif 2x" type="image/avif"><img src="/p/hill.jpg"></picture>
            <a href="/full/bridge.jpg"><img src="/small/bridge.jpg"></a>
            <img data-src="/lazy/forest.webp" src="data:image/gif;base64,R0lGOD">
            <a href="/full/pier.jpg"><picture><source srcset="/p/pier-800.webp 800w" type="image/webp"><img src="/p/pier-400.jpg" srcset="/p/pier-800.jpg 800w"></picture></a>"#,
        );
        let names: Vec<&str> = p.found.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "lake-1600.jpg",
                "hill@2x.avif",
                "bridge.jpg",
                "forest.webp",
                "pier.jpg"
            ],
            "{:#?}",
            p.found
        );
        assert!(p.found.iter().all(|f| f.kind == FoundKind::Image));
        assert_eq!(
            labels(&p.found[0]),
            ["1600 px wide", "800 px wide", "400 px wide"]
        );
        assert_eq!(labels(&p.found[1]), ["2x", "1x", "As shown"]);
        assert_eq!(p.found[2].url, "https://example.com/full/bridge.jpg");
        assert_eq!(labels(&p.found[2]), ["Full size", "As shown"]);
        assert!(p.found[3].versions.is_empty());
        assert_eq!(
            labels(&p.found[4]),
            [
                "Full size",
                "800 px wide · WEBP",
                "800 px wide · JPG",
                "As shown"
            ]
        );
    }

    #[test]
    fn players_without_files() {
        assert!(page(r#"<iframe src="https://player.example.net/embed/9"></iframe>"#).player);
        assert!(page(r#"<div id="p"></div><video id="v"></video>"#).player);
        assert!(!page(r#"<video src="/a.mp4"></video>"#).player);
        assert!(!page(r#"<a href="/a.pdf">a</a>"#).player);
    }

    #[test]
    fn heights_in_names() {
        assert_eq!(height_in("talk_1080p.mp4"), Some(1080));
        assert_eq!(height_in("clip-1280x720.mp4"), Some(720));
        assert_eq!(height_in("Movie 4K.mkv"), Some(2160));
        assert_eq!(height_in("HD"), Some(720));
        assert_eq!(height_in("report-2024.pdf"), None);
        assert_eq!(height_in("episode-12.mp4"), None);
        assert_eq!(without_quality("Keynote_1080p.mp4"), "keynote");
        assert_eq!(without_quality("keynote-360p.mp4"), "keynote");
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
    fn links_to_follow() {
        let url = Url::parse("https://example.com/course/intro.html").unwrap();
        let links = page_links(
            r#"<a href="lesson-1.html#top">1</a> <a href='lesson-2.html'>2</a>
            <a href="lesson-1.html">again</a> <!-- <a href="old.html">old</a> -->
            <script>var a = '<a href="no.html">';</script>
            <a href="/files/notes.pdf">pdf</a> <a href="mailto:a@b.c">m</a>
            <a href="javascript:void(0)">j</a> <area href="map.html"> <iframe src="//cdn.example.org/embed"></iframe>
            <a href="lesson-3.html?x=1&amp;y=2">3</a>"#,
            &url,
        );
        assert_eq!(
            links,
            [
                "https://example.com/course/lesson-1.html",
                "https://example.com/course/lesson-2.html",
                "https://example.com/files/notes.pdf",
                "https://example.com/course/map.html",
                "https://cdn.example.org/embed",
                "https://example.com/course/lesson-3.html?x=1&y=2",
            ]
        );
        let based = page_links(
            r#"<base href="https://files.example.org/pub/"><a href="a.html">a</a>"#,
            &url,
        );
        assert_eq!(based, ["https://files.example.org/pub/a.html"]);
    }

    #[test]
    fn entities() {
        assert_eq!(
            decode_entities("a &amp; b &#39;c&#x27; &bogus; &"),
            "a & b 'c' &bogus; &"
        );
    }
}
