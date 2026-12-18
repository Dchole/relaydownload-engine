//! Web pages: what a page offers (its videos, sound, documents, archives,
//! programs and pictures), listed with `--list-page`, chosen with `--pick`,
//! or, for a person at a terminal, ticked in a checklist.
//!
//! The checklist only appears when someone can answer it: when input and
//! output are a terminal. A script, a pipe or `--quiet` never waits on a
//! question; there a page's link is downloaded as it is, as before.

use crate::ui::{self, paint, BAD, BOLD, DIM};
use crate::{client_for, download_file, media, Args};
use relay_engine::reqwest::{Client, Url};
use relay_engine::{
    inspect, sanitize_filename, BrowserContext, Found, FoundKind, Inspection, MediaInfo, Page,
    Quality,
};
use std::process::ExitCode;

/// What `--pick` takes: numbers, ranges, kinds, or all.
#[derive(Clone, Debug, PartialEq)]
pub struct Pick(Vec<Part>);

#[derive(Clone, Debug, PartialEq)]
enum Part {
    All,
    Kind(FoundKind),
    Numbers(usize, usize),
}

/// "1,3,5-7", "video", "audio,document", "all".
pub fn parse_pick(s: &str) -> Result<Pick, String> {
    let bad = || {
        format!(
            "use numbers from --list-page (1,3,5-7), kinds (video, audio, document, archive, \
             program, image, stream) or all, got {s:?}"
        )
    };
    let mut parts = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let word = part.to_ascii_lowercase();
        if word == "all" {
            parts.push(Part::All);
        } else if let Some(kind) = kind_named(&word) {
            parts.push(Part::Kind(kind));
        } else {
            let (a, b) = part.split_once('-').unwrap_or((part, part));
            let a: usize = a.trim().parse().map_err(|_| bad())?;
            let b: usize = b.trim().parse().map_err(|_| bad())?;
            if a == 0 || b < a {
                return Err(bad());
            }
            parts.push(Part::Numbers(a, b));
        }
    }
    if parts.is_empty() {
        return Err(bad());
    }
    Ok(Pick(parts))
}

fn kind_named(word: &str) -> Option<FoundKind> {
    let word = word.strip_suffix('s').unwrap_or(word);
    Some(match word {
        "video" | "movie" => FoundKind::Video,
        "stream" => FoundKind::Stream,
        "audio" | "sound" | "music" => FoundKind::Audio,
        "document" | "doc" => FoundKind::Document,
        "archive" => FoundKind::Archive,
        "program" | "app" => FoundKind::Program,
        "image" | "picture" | "photo" => FoundKind::Image,
        _ => return None,
    })
}

/// The word for a kind, as `--pick` takes it.
fn kind_word(kind: FoundKind) -> &'static str {
    match kind {
        FoundKind::Video => "video",
        FoundKind::Stream => "stream",
        FoundKind::Audio => "audio",
        FoundKind::Document => "document",
        FoundKind::Archive => "archive",
        FoundKind::Program => "program",
        FoundKind::Image => "image",
    }
}

/// Which of `found` (by index) a pick names, in page order.
fn select(found: &[Found], pick: &Pick) -> Result<Vec<usize>, String> {
    let mut chosen = vec![false; found.len()];
    for part in &pick.0 {
        match *part {
            Part::All => chosen.iter_mut().for_each(|c| *c = true),
            Part::Kind(kind) => {
                for (i, f) in found.iter().enumerate() {
                    // "video" takes the page's video streams too.
                    if f.kind == kind || kind == FoundKind::Video && f.kind == FoundKind::Stream {
                        chosen[i] = true;
                    }
                }
            }
            Part::Numbers(a, b) => {
                if b > found.len() {
                    return Err(format!(
                        "there {} only {} on this page (--list-page shows them)",
                        if found.len() == 1 { "is" } else { "are" },
                        count(found.len())
                    ));
                }
                chosen[a - 1..b].iter_mut().for_each(|c| *c = true);
            }
        }
    }
    let picked: Vec<usize> = (0..found.len()).filter(|&i| chosen[i]).collect();
    if picked.is_empty() {
        return Err("none of the page's files is of that kind (--list-page shows them)".into());
    }
    Ok(picked)
}

/// "1 file", "3 files".
fn count(n: usize) -> String {
    format!("{n} {}", if n == 1 { "file" } else { "files" })
}

/// Can a person answer a question here?
fn someone_there(args: &Args) -> bool {
    !args.quiet && ui::can_ask()
}

/// Whether `url` should be looked at before it's downloaded: when someone
/// could be asked what to take from it, and it doesn't plainly name a file
/// (`.zip`, `.mp4`…), so plain downloads aren't held up.
pub fn worth_a_look(args: &Args, url: &str) -> bool {
    someone_there(args) && may_be_page(url)
}

fn may_be_page(url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let last = url.path().rsplit('/').next().unwrap_or("");
    match last.rsplit_once('.') {
        None => true,
        Some((_, ext)) => matches!(
            ext.to_ascii_lowercase().as_str(),
            "html" | "htm" | "xhtml" | "shtml" | "php" | "asp" | "aspx" | "jsp" | "cgi"
        ),
    }
}

/// One of the checklist's lines.
struct Choice {
    /// Into the page's found files; `None` for the page itself.
    index: Option<usize>,
    /// What it's called, for the answer's line.
    name: String,
    text: String,
}

impl std::fmt::Display for Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// What to download from the page.
enum Chosen {
    Files(Vec<usize>),
    /// Of the found files, and the page itself.
    FilesAndPage(Vec<usize>),
}

/// A page and what was found on it, with the video yt-dlp found on it
/// when its HTML had none (the last of `page.found`).
struct Looked {
    page: Page,
    site: Option<MediaInfo>,
}

/// Look at `url`, and if it's a web page, list it, or download what's picked
/// or ticked from it. `None`: it's a file (or the page itself is wanted),
/// to download as it is.
pub async fn run(args: &Args, client: &Client, url: &str) -> anyhow::Result<Option<ExitCode>> {
    let asked = args.list_page || args.pick.is_some();
    let quiet = args.quiet;
    if !quiet && ui::live() {
        ui::status(&paint(DIM, "Looking at the link…"));
    }
    let looked = inspect(client, url).await;
    ui::clear_status();
    let page = match looked {
        Ok(Inspection::Page(page)) => page,
        Ok(Inspection::File { .. }) if asked => anyhow::bail!(
            "that link is a file, not a web page: download it without --list-page or --pick"
        ),
        Ok(Inspection::File { .. }) => return Ok(None),
        Err(e) if asked => return Err(e.into()),
        // Downloading it says what's wrong.
        Err(_) => return Ok(None),
    };
    if let Some(site) = page.unsupported {
        anyhow::bail!("{site} pages aren't read for files; give the video's link on its own");
    }
    let looked = with_site_video(args, page).await;
    let page = &looked.page;
    if args.list_page {
        print_list(&looked);
        return Ok(Some(ExitCode::SUCCESS));
    }
    if page.found.is_empty() {
        if asked {
            anyhow::bail!(
                "no files to download were found on this page (only what its HTML holds is seen)"
            );
        }
        ui::note(paint(
            DIM,
            "No files to download were found on this page; saving the page itself.",
        ));
        return Ok(None);
    }
    let chosen = match &args.pick {
        Some(pick) => Chosen::Files(select(&page.found, pick).map_err(anyhow::Error::msg)?),
        None => match ask(&looked).await? {
            Some(chosen) => chosen,
            None => {
                ui::note("Nothing downloaded.");
                return Ok(Some(ExitCode::from(130)));
            }
        },
    };
    let (files, with_page) = match chosen {
        Chosen::Files(files) => (files, false),
        Chosen::FilesAndPage(files) => (files, true),
    };
    if files.is_empty() {
        // Only the page itself.
        return Ok(None);
    }
    Ok(Some(
        download(args, client, url, &looked, &files, with_page).await?,
    ))
}

/// When the page has a player whose file its HTML doesn't give, ask yt-dlp
/// (if there is one) for its video, and offer that first.
async fn with_site_video(args: &Args, mut page: Page) -> Looked {
    let ytdlp = if page.player {
        media::ytdlp(args)
    } else {
        None
    };
    let Some(ytdlp) = ytdlp else {
        return Looked { page, site: None };
    };
    if !args.quiet && ui::live() {
        ui::status(&paint(DIM, "Asking yt-dlp about the page's video…"));
    }
    let info = tokio::time::timeout(SITE_TIME, media::site_video(args, ytdlp, &page.url)).await;
    ui::clear_status();
    let info = match info {
        Ok(Ok(info)) if !info.variants.is_empty() || !info.audio.is_empty() => info,
        _ => return Looked { page, site: None },
    };
    let best = info.choose(Quality::Best, args.audio_lang.as_deref());
    let name = info
        .title
        .clone()
        .or_else(|| page.title.clone())
        .unwrap_or_else(|| "video".into());
    page.found.iter_mut().for_each(|f| f.main = false);
    page.found.insert(
        0,
        Found {
            url: page.url.clone(),
            name,
            kind: FoundKind::Video,
            main: true,
            size: info.estimate(&best),
            versions: Vec::new(),
        },
    );
    Looked {
        page,
        site: Some(info),
    }
}

/// How long yt-dlp may take to read a page.
const SITE_TIME: std::time::Duration = std::time::Duration::from_secs(40);

/// "1080p, 720p, 480p": the versions offered, for a list line.
fn versions_line(f: &Found, site: Option<&MediaInfo>) -> Option<String> {
    let labels: Vec<String> = match site {
        Some(info) => info
            .variants
            .iter()
            .filter_map(|v| v.height)
            .map(|h| format!("{h}p"))
            .collect(),
        None => f.versions.iter().map(|v| v.label.clone()).collect(),
    };
    let mut labels = labels;
    labels.dedup();
    (labels.len() > 1).then(|| labels.join(", "))
}

fn print_list(looked: &Looked) {
    let page = &looked.page;
    let title = page.title.as_deref().unwrap_or(&page.url);
    anstream::println!(
        "{}  {}",
        paint(BOLD, title),
        paint(DIM, format!("{} found", count(page.found.len())))
    );
    for (i, f) in page.found.iter().enumerate() {
        let site = (i == 0).then_some(looked.site.as_ref()).flatten();
        let size = f.size.map(ui::size).unwrap_or_else(|| "?".into());
        let mut line = format!(
            "{}  {:<8} {:>10}  {}",
            paint(BOLD, format!("{:>4}", i + 1)),
            kind_word(f.kind),
            size,
            f.name
        );
        if site.is_some() {
            line += &format!("  {}", paint(DIM, "(the page's video, through yt-dlp)"));
        } else if f.main {
            line += &format!("  {}", paint(DIM, "(the page's own)"));
        }
        anstream::println!("{line}");
        if let Some(qualities) = site.and_then(|_| versions_line(f, site)) {
            anstream::println!("{}", paint(DIM, format!("{:25}{qualities}", "")));
        } else if f.versions.len() > 1 {
            for v in &f.versions {
                let size = v.size.map(ui::size).unwrap_or_default();
                anstream::println!(
                    "{}",
                    paint(
                        DIM,
                        format!("{:12}{:>12} {size:>10}  {}", "", v.label, v.url)
                    )
                );
            }
        } else {
            anstream::println!("{}", paint(DIM, format!("{:25}{}", "", f.url)));
        }
    }
    if page.found.is_empty() {
        anstream::println!(
            "{}",
            paint(
                DIM,
                "Nothing to download was found (only what the page's HTML holds is seen)."
            )
        );
    } else {
        anstream::println!(
            "{}",
            paint(
                DIM,
                "Pick with --pick, e.g. --pick 1,3-5, --pick video or --pick all; -i asks \
                 which quality or size"
            )
        );
    }
}

/// The checklist. `None`: cancelled.
async fn ask(looked: &Looked) -> anyhow::Result<Option<Chosen>> {
    let page = &looked.page;
    let width = ui::width();
    let look = ui::Look::stderr();
    // "> [ ] " before each line, the kind and size columns, a margin.
    let name_width = width.saturating_sub(6 + 9 + 11 + 2).max(12);
    let mut options: Vec<Choice> = page
        .found
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let size = f.size.map(ui::size).unwrap_or_default();
            let mut text = f.name.clone();
            let site = (i == 0).then_some(looked.site.as_ref()).flatten();
            if let Some(more) = versions_line(f, site) {
                text = format!("{text}  ({more})");
            }
            Choice {
                index: Some(i),
                name: f.name.clone(),
                text: format!(
                    "{:<8} {:>10}  {}",
                    kind_word(f.kind),
                    size,
                    ui::shorten(&text, name_width, look)
                ),
            }
        })
        .collect();
    options.push(Choice {
        index: None,
        name: "the page itself".into(),
        text: format!(
            "{:<8} {:>10}  the page itself, as an .html file",
            "page", ""
        ),
    });
    // The page's own video or file is ticked to start with.
    let ticked: Vec<usize> = page
        .found
        .iter()
        .enumerate()
        .filter(|(_, f)| f.main)
        .map(|(i, _)| i)
        .collect();
    let title = page.title.clone().unwrap_or_else(|| page.url.clone());
    let heading = paint(BOLD, ui::shorten(&title, width.saturating_sub(2), look));
    ui::note(format!(
        "{heading}  {}",
        paint(DIM, format!("{} found", count(page.found.len())))
    ));
    let page_size = options.len().clamp(3, 15);
    let unicode = look.unicode;
    let answer = tokio::task::spawn_blocking(move || {
        inquire::MultiSelect::new("Download which?", options)
            .with_render_config(ui::prompt_look())
            .with_default(&ticked)
            .with_page_size(page_size)
            .with_help_message(if unicode {
                "↑↓ move, Space ticks, → all, ← none, type to filter, Enter downloads, Esc cancels"
            } else {
                "arrows move, Space ticks, Right all, Left none, type to filter, Enter downloads, \
                 Esc cancels"
            })
            .with_validator(|ticked: &[inquire::list_option::ListOption<&Choice>]| {
                Ok(if ticked.is_empty() {
                    inquire::validator::Validation::Invalid(
                        "Tick at least one with Space, or press Esc to cancel.".into(),
                    )
                } else {
                    inquire::validator::Validation::Valid
                })
            })
            .with_formatter(&|ticked| match ticked.len() {
                1 => ticked[0].value.name.clone(),
                n => count(n),
            })
            .prompt()
    })
    .await?;
    let ticked = match answer {
        Ok(ticked) => ticked,
        Err(inquire::InquireError::OperationCanceled)
        | Err(inquire::InquireError::OperationInterrupted) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let files: Vec<usize> = ticked.iter().filter_map(|c| c.index).collect();
    Ok(Some(if ticked.iter().any(|c| c.index.is_none()) {
        Chosen::FilesAndPage(files)
    } else {
        Chosen::Files(files)
    }))
}

/// Which version of `f` to download: asked with -i, else for a video the
/// best up to --quality, else the best. `None`: cancelled.
async fn version_of(args: &Args, f: &Found) -> anyhow::Result<Option<String>> {
    if f.versions.len() < 2 {
        return Ok(Some(f.url.clone()));
    }
    let usual = match (f.kind, args.quality) {
        (FoundKind::Video, Some(Quality::Worst)) => f.versions.len() - 1,
        (FoundKind::Video, Some(Quality::AtMost(h))) => f
            .versions
            .iter()
            .position(|v| v.height.is_some_and(|vh| vh <= h))
            .unwrap_or(f.versions.len() - 1),
        _ => 0,
    };
    if !args.interactive {
        return Ok(Some(f.versions[usual].url.clone()));
    }
    let lines = f
        .versions
        .iter()
        .map(|v| media::Line {
            value: v.url.clone(),
            text: format!(
                "{:<16} {:>10}",
                v.label,
                v.size.map(ui::size).unwrap_or_default()
            ),
        })
        .collect();
    let question = if f.kind == FoundKind::Image {
        "Size"
    } else {
        "Quality"
    };
    media::choose_from(question, lines, usual).await
}

/// Download the chosen files one after another (and the page itself), with
/// the page as their referrer, as a browser would send it.
async fn download(
    args: &Args,
    client: &Client,
    url: &str,
    looked: &Looked,
    files: &[usize],
    with_page: bool,
) -> anyhow::Result<ExitCode> {
    let page = &looked.page;
    let total = files.len() + usize::from(with_page);
    let mut each = args.clone();
    each.pick = None;
    if total > 1 {
        // Several: -o names the folder they go into.
        if let Some(dir) = args.output.clone() {
            std::fs::create_dir_all(&dir)
                .map_err(|e| anyhow::anyhow!("can't make the folder {}: {e}", dir.display()))?;
            each.output = None;
            each.into = Some(dir);
        }
    }
    let from_page = client_for(
        args,
        Some(BrowserContext {
            referrer: Some(page.url.clone()),
            ..BrowserContext::default()
        }),
    )?;
    let mut failed: Vec<String> = Vec::new();
    let mut done = 0;
    let jobs = files
        .iter()
        .map(|&i| Some(i))
        .chain(with_page.then_some(None));
    for (n, job) in jobs.enumerate() {
        let name = job.map_or("the page itself", |i| page.found[i].name.as_str());
        if total > 1 && !args.quiet {
            ui::note(paint(DIM, format!("[{}/{total}] {name}", n + 1)));
        }
        let result = match job {
            None => download_file(&each, client, vec![url.to_owned()]).await,
            Some(0) if looked.site.is_some() => {
                let info = looked.site.clone();
                media::run_with(&each, from_page.clone(), &page.url, true, info).await
            }
            Some(i) => {
                let f = &page.found[i];
                match version_of(args, f).await {
                    Ok(Some(link)) if f.kind == FoundKind::Stream => {
                        // Named as it's listed: the page's title.
                        let mut named = each.clone();
                        if named.output.is_none() {
                            let name = sanitize_filename(&f.name).unwrap_or_else(|| "video".into());
                            named.output = Some(named.into.clone().unwrap_or_default().join(name));
                        }
                        media::run(&named, from_page.clone(), &link, false).await
                    }
                    Ok(Some(link)) => download_file(&each, &from_page, vec![link]).await,
                    Ok(None) => {
                        ui::note("Nothing downloaded.");
                        return Ok(ExitCode::from(130));
                    }
                    Err(e) => Err(e),
                }
            }
        };
        match result {
            Ok(code) if code == ExitCode::SUCCESS => done += 1,
            // Stopped with Ctrl+C or Esc: the rest wait too.
            Ok(code) => return Ok(code),
            Err(e) => {
                ui::clear_status();
                anstream::eprintln!("{} {name}: {e:#}", paint(BAD, "error:"));
                failed.push(name.to_owned());
            }
        }
    }
    if total > 1 && !args.quiet {
        let line = if failed.is_empty() {
            format!("{} Downloaded {done} of {}", ui::ok_mark(), count(total))
        } else {
            format!(
                "{} Downloaded {done} of {}; failed: {}",
                ui::fail_mark(),
                count(total),
                failed.join(", ")
            )
        };
        anstream::println!("{line}");
    }
    Ok(if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(kinds: &[FoundKind]) -> Vec<Found> {
        kinds
            .iter()
            .enumerate()
            .map(|(i, &kind)| Found {
                url: format!("https://example.com/{i}"),
                name: format!("file{i}"),
                kind,
                main: false,
                size: None,
                versions: Vec::new(),
            })
            .collect()
    }

    #[test]
    fn picks() {
        use FoundKind::*;
        let page = found(&[Video, Stream, Document, Archive, Image, Image]);
        let pick = |s| select(&page, &parse_pick(s).unwrap());
        assert_eq!(pick("1,3"), Ok(vec![0, 2]));
        assert_eq!(pick("2-4"), Ok(vec![1, 2, 3]));
        assert_eq!(pick("video"), Ok(vec![0, 1]));
        assert_eq!(pick("stream"), Ok(vec![1]));
        assert_eq!(pick("Pictures, 3"), Ok(vec![2, 4, 5]));
        assert_eq!(pick("all"), Ok(vec![0, 1, 2, 3, 4, 5]));
        assert!(pick("7").unwrap_err().contains("only 6 files"));
        assert!(pick("audio").unwrap_err().contains("none of"));
        for bad in ["", "0", "3-1", "x", "1,,videoz"] {
            assert!(parse_pick(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn which_links_may_be_pages() {
        assert!(may_be_page("https://example.com/"));
        assert!(may_be_page("https://example.com/downloads"));
        assert!(may_be_page("https://example.com/files/index.php?id=3"));
        assert!(may_be_page("http://example.com/talk.html#x"));
        assert!(!may_be_page("https://example.com/setup.exe"));
        assert!(!may_be_page("https://example.com/a/file.tar.gz?token=1"));
        assert!(!may_be_page("https://example.com/data.bin"));
        assert!(!may_be_page("ftp://example.com/"));
        assert!(!may_be_page("not a url"));
    }
}
