//! `relay`: command-line front end for the download engine.

mod app;
mod batch;
mod links;
mod media;
mod page;
mod torrent;
mod ui;

use clap::Parser;
use relay_engine::{
    build_client_with, download, is_torrent, plan, with_credentials, BrowserContext, Checksum,
    ClientOptions, ConnectionNews, Error, Event, Options, Outcome, Progress, Request, ServerLimits,
    SourceStatus, SpeedLimit, Target,
};
use std::collections::HashSet;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use ui::{paint, Part, BAD, BOLD, DIM};

const VIDEO: &str = "Videos (streams, and sites through yt-dlp)";
const PAGES: &str = "Web pages";
const TORRENTS: &str = "BitTorrent";
const RARE: &str = "Fine tuning";

const EXAMPLES: &str = "\
Examples:
  relay https://example.com/file.zip             download a file
  relay -d ~/Downloads LINK LINK LINK            several files, into a folder
  relay -i links.txt                             every link in a text file
  relay --quality 720p https://youtube.com/...   a video, up to 720p
  relay file.torrent                             a torrent, or a magnet link
  relay add LINK                                 in the Relay app instead";

/// Download files, videos and torrents, fast
#[derive(Parser)]
#[command(
    name = "relay",
    version,
    args_conflicts_with_subcommands = true,
    subcommand_help_heading = "The Relay app",
    override_usage = "relay [OPTIONS] LINK...\n       relay add|list|pause|resume ...",
    after_help = format!("{EXAMPLES}\n\nEvery option: relay --help"),
    after_long_help = EXAMPLES
)]
struct Cli {
    #[command(subcommand)]
    command: Option<app::Command>,
    #[command(flatten)]
    args: Args,
}

#[derive(clap::Args, Clone)]
struct Args {
    /// Links to download: files, web pages, videos, magnet links, .torrent
    /// or .meta4 files
    #[arg(value_name = "LINK")]
    links: Vec<String>,
    /// Read links from a file, one on each line (-: standard input)
    #[arg(short, long, value_name = "FILE")]
    input_file: Option<PathBuf>,
    /// Folder to save into [default: this one]
    #[arg(short, long, value_name = "FOLDER", value_parser = links::folder)]
    dir: Option<PathBuf>,
    /// File name to save as [default: the server's]
    #[arg(short, long, value_name = "NAME")]
    output: Option<PathBuf>,
    /// Another copy of the same file, to download from both (repeatable)
    #[arg(long, value_name = "LINK")]
    mirror: Vec<String>,
    /// Speed limit, e.g. 2M or 500K (bytes per second)
    #[arg(long, value_parser = torrent::parse_rate, value_name = "RATE")]
    limit: Option<u32>,
    /// Login for a site that asks for one
    #[arg(short, long, value_name = "NAME:PASSWORD")]
    user: Option<String>,
    /// Proxy, e.g. http://host:8080 or socks5://host:1080 (direct: none)
    #[arg(long, value_name = "URL")]
    proxy: Option<String>,
    /// Check the file against its hash, e.g. sha-256=9f86d08...
    #[arg(long, value_name = "ALGO=HEX")]
    checksum: Option<Checksum>,
    /// Print errors only
    #[arg(short, long)]
    quiet: bool,

    /// Quality: best, worst, or up to a height, e.g. 720p [default: best]
    #[arg(long, value_name = "Q", help_heading = VIDEO)]
    quality: Option<relay_engine::Quality>,
    /// Choose the quality and sound in a menu
    #[arg(short, long, help_heading = VIDEO)]
    ask: bool,
    /// List the qualities and sound tracks
    #[arg(long, help_heading = VIDEO)]
    list_formats: bool,
    /// Take exactly this one from --list-formats (VIDEO+AUDIO for both)
    #[arg(long, value_name = "ID", help_heading = VIDEO, hide_short_help = true)]
    format: Option<String>,
    /// Sound in this language, e.g. en or de
    #[arg(long, value_name = "LANG", help_heading = VIDEO, hide_short_help = true)]
    audio_lang: Option<String>,
    /// Where ffmpeg is [default: found on the PATH]
    #[arg(long, value_name = "PATH", help_heading = VIDEO, hide_short_help = true)]
    ffmpeg: Option<PathBuf>,
    /// Where yt-dlp is [default: found on the PATH]
    #[arg(long, value_name = "PATH", help_heading = VIDEO, hide_short_help = true)]
    ytdlp: Option<PathBuf>,

    /// List the files on a page
    #[arg(long, help_heading = PAGES)]
    list_page: bool,
    /// Download these files of a page: 1,3,5-7, kinds (video, audio,
    /// document, archive, program, image, stream), or all
    #[arg(long, value_name = "WHICH", value_parser = page::parse_pick, help_heading = PAGES)]
    pick: Option<page::Pick>,
    /// Save the page itself, without looking for files on it
    #[arg(long, help_heading = PAGES, hide_short_help = true,
          conflicts_with_all = ["list_page", "pick", "follow"])]
    no_page: bool,
    /// Also look on the pages it links to, this many links deep
    #[arg(long, value_name = "N", help_heading = PAGES)]
    follow: Option<u32>,
    /// With --follow: the whole site, not only below the page's folder
    #[arg(long, requires = "follow", help_heading = PAGES, hide_short_help = true)]
    whole_site: bool,
    /// With --follow: files with these endings too, e.g. srt,psd
    #[arg(long, value_name = "EXT,...", value_delimiter = ',', requires = "follow",
          help_heading = PAGES, hide_short_help = true)]
    ext: Vec<String>,
    /// With --follow: leave out files smaller than this, e.g. 500K
    #[arg(long, value_name = "SIZE", value_parser = page::parse_size, requires = "follow",
          help_heading = PAGES, hide_short_help = true)]
    min_size: Option<u64>,
    /// With --follow: read at most this many pages [default: 500]
    #[arg(long, value_name = "N", requires = "follow", help_heading = PAGES,
          hide_short_help = true)]
    max_pages: Option<usize>,
    /// With --follow: also read pages the site's robots.txt closes to
    /// programs
    #[arg(long, requires = "follow", help_heading = PAGES, hide_short_help = true)]
    ignore_robots: bool,

    /// List the torrent's files
    #[arg(long, help_heading = TORRENTS)]
    list_files: bool,
    /// Download only these files, by their --list-files numbers
    #[arg(long, value_parser = torrent::parse_files, value_name = "1,3,5-7",
          help_heading = TORRENTS)]
    files: Option<torrent::FileList>,
    /// Stop when it's downloaded, without sharing it
    #[arg(long, help_heading = TORRENTS)]
    no_seed: bool,
    /// Share until this many times its size is uploaded [default: 1]
    #[arg(long, value_name = "RATIO", help_heading = TORRENTS, conflicts_with = "no_seed",
          hide_short_help = true)]
    seed_ratio: Option<f64>,
    /// Share until Ctrl+C
    #[arg(long, help_heading = TORRENTS, conflicts_with_all = ["seed_ratio", "no_seed"],
          hide_short_help = true)]
    seed: bool,
    /// Upload speed limit, e.g. 500K
    #[arg(long, value_parser = torrent::parse_rate, value_name = "RATE",
          help_heading = TORRENTS, hide_short_help = true)]
    up_limit: Option<u32>,
    /// Port for incoming connections [default: any free one]
    #[arg(long, help_heading = TORRENTS, hide_short_help = true)]
    port: Option<u16>,
    /// Use only this network interface, e.g. a VPN's (Linux, macOS)
    #[arg(long, value_name = "NAME", help_heading = TORRENTS, hide_short_help = true)]
    interface: Option<String>,
    /// Connect to this peer (repeatable)
    #[arg(long, value_name = "IP:PORT", help_heading = TORRENTS, hide_short_help = true)]
    peer: Vec<SocketAddr>,
    /// Most peers at once
    #[arg(long, value_name = "N", help_heading = TORRENTS, hide_short_help = true)]
    max_peers: Option<usize>,
    /// Don't look for peers in the DHT
    #[arg(long, help_heading = TORRENTS, hide_short_help = true)]
    no_dht: bool,
    /// Don't ask the router to open the port (UPnP)
    #[arg(long, help_heading = TORRENTS, hide_short_help = true)]
    no_upnp: bool,

    /// Connections to each server, or auto to find the best number
    #[arg(short = 'c', long, default_value = "auto", value_parser = parse_connections,
          value_name = "N|auto", help_heading = RARE, hide_short_help = true)]
    connections: Connections,
    /// With auto: most connections to one server (over 16 only where each one adds speed)
    #[arg(long, default_value_t = 32, value_name = "N", help_heading = RARE,
          hide_short_help = true)]
    max_per_server: usize,
    /// Most connections in all
    #[arg(long, default_value_t = 32, value_name = "N", help_heading = RARE,
          hide_short_help = true)]
    max_connections: usize,
    /// The longest wait for data, in seconds, before a connection is tried again
    #[arg(short, long, default_value_t = 30, value_name = "SECONDS", help_heading = RARE,
          hide_short_help = true)]
    timeout: u64,
    /// Read mirrors and hashes from this Metalink, whatever its name
    #[arg(short, long, value_name = "FILE|URL", conflicts_with_all = ["links", "input_file"],
          help_heading = RARE, hide_short_help = true)]
    metalink: Option<String>,
    /// Don't use mirrors the server advertises
    #[arg(long, help_heading = RARE, hide_short_help = true)]
    no_discover: bool,
    /// Also show what the connections do: opened, refused, failed
    #[arg(short, long, help_heading = RARE, hide_short_help = true)]
    verbose: bool,
    /// Colours: auto, always or never
    #[arg(long, value_name = "WHEN", default_value = "auto", hide_possible_values = true,
          help_heading = RARE, hide_short_help = true)]
    color: clap::ColorChoice,

    /// One of several downloads, from links or from a page: files that are
    /// here already aren't downloaded again.
    #[arg(skip)]
    several: bool,
    /// What this run has saved, or tried to: another file of the same name
    /// gets a name of its own.
    #[arg(skip)]
    taken: Arc<Mutex<Vec<PathBuf>>>,
}

impl Args {
    /// The folder to save into, made if it isn't there.
    fn folder(&self) -> anyhow::Result<PathBuf> {
        let Some(dir) = &self.dir else {
            return Ok(PathBuf::new());
        };
        make_folder(dir)?;
        Ok(dir.clone())
    }

    /// Where to save when -o says so.
    fn named(&self) -> anyhow::Result<Option<PathBuf>> {
        let Some(name) = &self.output else {
            return Ok(None);
        };
        let path = self.folder()?.join(name);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            make_folder(parent)?;
        }
        Ok(Some(path))
    }
}

fn make_folder(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("can't make the folder {}: {e}", dir.display()))
}

#[derive(Clone, Copy)]
enum Connections {
    Auto,
    Fixed(usize),
}

fn parse_connections(s: &str) -> Result<Connections, String> {
    if s.eq_ignore_ascii_case("auto") {
        return Ok(Connections::Auto);
    }
    match s.parse::<usize>() {
        Ok(n) if n >= 1 => Ok(Connections::Fixed(n)),
        _ => Err("use a number of connections (1 or more), or auto".into()),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.args.color {
        clap::ColorChoice::Auto => anstream::ColorChoice::Auto,
        clap::ColorChoice::Always => anstream::ColorChoice::Always,
        clap::ColorChoice::Never => anstream::ColorChoice::Never,
    }
    .write_global();
    let proxy = cli.args.proxy.clone();
    let result = match cli.command {
        Some(command) => app::run(command).await,
        None if cli.args.links.is_empty()
            && cli.args.input_file.is_none()
            && cli.args.metalink.is_none() =>
        {
            eprintln!("Give relay a link to download.\n\n{EXAMPLES}\n\nEvery option: relay --help");
            return ExitCode::from(2);
        }
        None => run(cli.args).await,
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            ui::clear_status();
            anstream::eprintln!("{} {}", paint(BAD, "error:"), error_text(&e));
            if let Some(hint) = hint(&e, proxy.as_deref()) {
                anstream::eprintln!("  {}", paint(DIM, hint));
            }
            ExitCode::FAILURE
        }
    }
}

/// What went wrong, in words.
fn error_text(e: &anyhow::Error) -> String {
    match e.downcast_ref::<Error>() {
        Some(e) => e.in_words(None),
        None => format!("{e:#}"),
    }
}

/// What to try about an error, when there's something.
fn hint(e: &anyhow::Error, proxy: Option<&str>) -> Option<String> {
    let e = e.downcast_ref::<Error>()?;
    let status = match e {
        Error::LinkDead(code, _) => Some(*code),
        _ => None,
    };
    Some(match status {
        Some(401) => "Give your login with -u NAME:PASSWORD".into(),
        Some(403) => "If it opens in your browser, copy a fresh link from there.".into(),
        Some(_) => "Check the link, or copy it again from the page it was on.".into(),
        None if e.no_connection() => match proxy {
            Some("direct" | "none") | None => {
                let set = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
                    .iter()
                    .find(|v| std::env::var(v).is_ok_and(|v| !v.is_empty()))
                    .filter(|_| proxy.is_none());
                match set {
                    Some(name) => format!(
                        "Check the link and your internet connection. The proxy in {name} is \
                         used; --proxy direct goes without it."
                    ),
                    None => "Check the link and your internet connection. If your network \
                             needs a proxy: --proxy http://host:port"
                        .into(),
                }
            }
            Some(_) => "Check the --proxy address, the link and your internet connection.".into(),
        },
        None if matches!(e, Error::Unreachable(_)) => "Try again in a while.".into(),
        None => return None,
    })
}

/// Stopped with Ctrl+C: from the first call on, which then does no more
/// than this.
fn stop_token() -> CancellationToken {
    static STOP: OnceLock<CancellationToken> = OnceLock::new();
    STOP.get_or_init(|| {
        let stop = CancellationToken::new();
        let on_ctrl_c = stop.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                on_ctrl_c.cancel();
            }
        });
        stop
    })
    .clone()
}

/// Wait for `work`, unless it's stopped with Ctrl+C (`None`).
async fn unless_stopped<T>(work: impl Future<Output = T>) -> Option<T> {
    let stop = stop_token();
    tokio::select! {
        done = work => Some(done),
        () = stop.cancelled() => {
            ui::clear_status();
            None
        }
    }
}

async fn run(mut args: Args) -> anyhow::Result<ExitCode> {
    let mut links = std::mem::take(&mut args.links);
    if let Some(file) = &args.input_file {
        links.extend(links::read_list(file)?);
    }
    let check = |l: &String| links::check(l).map_err(anyhow::Error::msg);
    let mut links: Vec<String> = links.iter().map(check).collect::<Result<_, _>>()?;
    args.mirror = args.mirror.iter().map(check).collect::<Result<_, _>>()?;
    // The same link twice is one download.
    let mut seen = HashSet::new();
    links.retain(|l| seen.insert(l.clone()));
    check_options(&args, &links)?;

    if let Some(user) = &args.user {
        let all: Vec<String> = links.iter().chain(&args.mirror).cloned().collect();
        if links::on_several_hosts(&all) {
            anyhow::bail!(
                "-u would send your login to several sites; put it in that site's link instead: \
                 https://name:password@example.com/file"
            );
        }
        let (name, password) = user.split_once(':').unwrap_or((user, ""));
        let (name, password) = (name.to_owned(), password.to_owned());
        for l in links.iter_mut().chain(&mut args.mirror) {
            *l = with_credentials(l, &name, &password);
        }
    }
    let client = client_for(&args, None)?;
    match links.as_slice() {
        // From the Metalink given with -m.
        [] => download_file(&args, &client, args.mirror.clone()).await,
        [link] => download_link(&args, &client, link).await,
        several => {
            args.several = true;
            let mut batch = batch::Batch::new(several.len(), args.quiet);
            for link in several {
                let name = links::label(link);
                batch.start(&name);
                let result = download_link(&args, &client, link).await;
                if let Some(stopped) = batch.end(&name, result, args.proxy.as_deref()) {
                    return Ok(stopped);
                }
            }
            Ok(batch.finish())
        }
    }
}

/// Refuse options that don't go together with these links, before anything
/// is downloaded.
fn check_options(args: &Args, links: &[String]) -> anyhow::Result<()> {
    if let Some(name) = &args.output {
        let folder = args.dir.clone().unwrap_or_default().join(name);
        let text = name.to_string_lossy();
        if text.ends_with(['/', std::path::MAIN_SEPARATOR]) || folder.is_dir() {
            anyhow::bail!(
                "-o is the file's name, and {} is a folder: use -d for the folder",
                name.display()
            );
        }
        if args.dir.is_some() && name.is_absolute() {
            anyhow::bail!("give -d the folder and -o just the file's name");
        }
        if links.iter().any(|l| is_torrent(l)) {
            anyhow::bail!("a torrent names its own files: use -d for the folder to save them in");
        }
    }
    if links.len() > 1 {
        if args.output.is_some() {
            anyhow::bail!(
                "-o names one file, and there are {} links: use -d for the folder",
                links.len()
            );
        }
        if !args.mirror.is_empty() {
            anyhow::bail!(
                "--mirror is another copy of one file, and there are {} links",
                links.len()
            );
        }
        if args.checksum.is_some() {
            anyhow::bail!(
                "--checksum is for one file, and there are {} links",
                links.len()
            );
        }
        if args.seed {
            anyhow::bail!("--seed shares until Ctrl+C: give that torrent on its own");
        }
    }
    if !links.iter().any(|l| is_torrent(l)) && (args.list_files || args.files.is_some()) {
        anyhow::bail!("--list-files and --files are for torrents");
    }
    if let Some(r) = args.seed_ratio {
        if !(r >= 0.0 && r.is_finite()) {
            anyhow::bail!("--seed-ratio must be a number, 0 or more");
        }
    }
    if args.ask && !ui::can_ask() {
        anyhow::bail!(
            "--ask shows a menu, so it needs a terminal; in a script choose with --quality or \
             --format"
        );
    }
    if let Some(p) = &args.proxy {
        if p != "direct" && p != "none" {
            relay_engine::parse_proxy(p)?;
        }
    }
    Ok(())
}

/// Download what one link leads to: a torrent, a video, files on a page,
/// or a file.
async fn download_link(
    args: &Args,
    client: &relay_engine::reqwest::Client,
    link: &str,
) -> anyhow::Result<ExitCode> {
    let on_page = args.list_page || args.pick.is_some() || args.follow.is_some();
    let torrent = is_torrent(link);
    let stream = relay_engine::is_stream_url(link);
    // A video on a site's page: a site known for them, or asked for with
    // the video options (unless the page's files are listed or picked, when
    // --quality chooses among its videos' qualities).
    let site = !torrent
        && !stream
        && !on_page
        && (relay_engine::unsupported_site(link).is_some()
            || args.list_formats
            || args.quality.is_some()
            || args.format.is_some()
            || args.audio_lang.is_some());
    if !args.mirror.is_empty() && (torrent || stream || site || on_page) {
        anyhow::bail!("--mirror is for a file's link, not a torrent, a video or a page");
    }
    if on_page && (torrent || stream) {
        anyhow::bail!("--list-page, --pick and --follow take a web page's link");
    }
    if torrent {
        return run_torrent(args, link).await;
    }
    if stream || site {
        return media::run(args, client.clone(), link, site).await;
    }
    // One of several isn't asked about, so that the rest needn't wait for
    // an answer.
    let look =
        !args.no_page && !args.several && args.mirror.is_empty() && page::worth_a_look(args, link);
    if on_page || look {
        if let Some(code) = page::run(args, client, link).await? {
            return Ok(code);
        }
    }
    let mut urls = vec![link.to_owned()];
    urls.extend(args.mirror.iter().cloned());
    download_file(args, client, urls).await
}

/// Where a file goes when -o doesn't say.
enum Place {
    At(PathBuf),
    /// It's here already.
    Here(PathBuf),
}

/// Find the place for the file `name` in `dir`: under its own name, or as
/// "name (2)" when another file has it. A file of the same size (and hash,
/// if it's known) is the same one.
async fn place(args: &Args, dir: &Path, name: &str, target: &Target) -> anyhow::Result<Place> {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    let mut path = dir.join(name);
    let mut n = 2;
    loop {
        let taken = args.taken.lock().unwrap().contains(&path);
        if !taken {
            let Ok(there) = std::fs::metadata(&path) else {
                break;
            };
            if there.is_file()
                && target.file.size == Some(there.len())
                && matches(&path, there.len(), target.checksums.whole.as_ref()).await?
            {
                args.taken.lock().unwrap().push(path.clone());
                return Ok(Place::Here(path));
            }
        }
        path = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    args.taken.lock().unwrap().push(path.clone());
    Ok(Place::At(path))
}

/// Does the file have this hash? (Without one, yes.)
async fn matches(path: &Path, size: u64, want: Option<&Checksum>) -> anyhow::Result<bool> {
    let Some(want) = want.cloned() else {
        return Ok(true);
    };
    let path = path.to_owned();
    let hash = tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path)?;
        relay_engine::hash_range(&file, want.algorithm, 0, size).map(|h| h == want.digest)
    });
    Ok(hash.await??)
}

/// The HTTP client for these options; `browser` carries a referrer.
fn client_for(
    args: &Args,
    browser: Option<BrowserContext>,
) -> anyhow::Result<relay_engine::reqwest::Client> {
    Ok(build_client_with(&ClientOptions {
        connect_timeout: Duration::from_secs(args.timeout),
        proxy: args.proxy.clone(),
        browser,
    })?)
}

/// Download one file over HTTP: from `urls` (mirrors of it), or the
/// Metalink.
async fn download_file(
    args: &Args,
    client: &relay_engine::reqwest::Client,
    urls: Vec<String>,
) -> anyhow::Result<ExitCode> {
    let quiet = args.quiet;
    let timeout = Duration::from_secs(args.timeout);
    let request = Request {
        urls,
        metalink: args.metalink.clone(),
        checksum: args.checksum.clone(),
        discover: !args.no_discover,
        timeout,
    };
    let Some(plan) = unless_stopped(plan(client, &request)).await else {
        return Ok(ExitCode::from(130));
    };
    let plan = plan?;
    let target = &plan.target;
    let out = match args.named()? {
        Some(out) => out,
        None => match place(args, &args.folder()?, &plan.name, target).await? {
            Place::At(path) => path,
            Place::Here(path) => {
                if !quiet {
                    anstream::println!(
                        "{} {} is here already ({}). To download it again, give a name with -o.",
                        ui::ok_mark(),
                        paint(BOLD, path.display()),
                        ui::size(target.file.size.unwrap_or(0)),
                    );
                }
                return Ok(ExitCode::SUCCESS);
            }
        },
    };
    let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| plan.name.clone());
    if !quiet {
        for n in &plan.notes {
            ui::note(n);
        }
        let size = match target.file.size {
            Some(s) => ui::size(s),
            None => "size unknown".into(),
        };
        let from = match target.sources.as_slice() {
            [one] => host(one),
            many => format!("{} mirrors", many.len()),
        };
        ui::note(format!(
            "Downloading {} ({size}) from {from}",
            paint(BOLD, &name)
        ));
        if plan.candidates.len() > 1 {
            for s in &target.sources {
                ui::note(format!("  {} {s}", ui::ok_mark()));
            }
            for r in &plan.rejected {
                ui::note(format!(
                    "  {} {}  {}",
                    ui::fail_mark(),
                    r.url,
                    paint(DIM, &r.reason)
                ));
            }
        }
        let mut checks = Vec::new();
        if let Some(w) = &target.checksums.whole {
            checks.push(format!("{} of the whole file", w.algorithm));
        }
        if let Some(p) = &target.checksums.pieces {
            checks.push(format!(
                "{} {} piece hashes ({} each)",
                p.count(),
                p.algorithm,
                ui::size(p.length)
            ));
        }
        if !checks.is_empty() {
            ui::note(paint(DIM, format!("  Checksums: {}", checks.join(", "))));
        }
        let page = target
            .file
            .content_type
            .as_deref()
            .is_some_and(|t| t == "text/html" || t == "application/xhtml+xml");
        if page && args.several {
            ui::note(paint(
                DIM,
                "  That's a web page: give its link on its own to choose from the files on it",
            ));
        } else if !target.file.ranges {
            ui::warn(
                "the server can't send parts of the file: one connection, and an \
                 interrupted download starts over",
            );
        }
    }

    let (events_tx, mut events) = mpsc::unbounded_channel();
    let opts = Options {
        connections: match args.connections {
            Connections::Fixed(n) => n,
            Connections::Auto => Options::default().connections,
        },
        auto_connections: matches!(args.connections, Connections::Auto),
        max_per_source: args.max_per_server.max(1),
        max_connections: args.max_connections.max(1),
        read_timeout: timeout,
        events: Some(events_tx),
        servers: known_servers(),
        limit: args.limit.map(|r| Arc::new(SpeedLimit::new(r.into()))),
        ..Options::default()
    };
    let verbose = args.verbose;
    let printer = tokio::spawn(async move {
        while let Some(e) = events.recv().await {
            if quiet {
                continue;
            }
            match e {
                Event::PieceFailed { index, sources } => ui::warn(format!(
                    "piece {index} failed its hash check (data from {}); downloading it again",
                    if sources.is_empty() {
                        "an earlier session".to_owned()
                    } else {
                        sources.join(", ")
                    }
                )),
                Event::SourceDropped { url, reason } => {
                    ui::warn(format!("stopped using {url}: {reason}"))
                }
                Event::ConnectionLimit { url, limit } => ui::warn(format!(
                    "{} refused a connection; using at most {limit}",
                    host(&url)
                )),
                Event::Connections {
                    url,
                    at,
                    receiving,
                    what,
                } if verbose => ui::note(paint(DIM, connection_news(&url, at, receiving, &what))),
                Event::Connections { .. } => {}
                Event::Tuned {
                    url,
                    at,
                    from,
                    to,
                    speed,
                    reason,
                } if verbose => ui::note(paint(
                    DIM,
                    format!(
                        "  {:6.2}s  {}: {from} -> {to} connections ({} at {from}; {reason})",
                        at.as_secs_f64(),
                        host(&url),
                        ui::speed(speed)
                    ),
                )),
                Event::Tuned { .. } => {}
            }
        }
    });

    let cancel = stop_token();
    let (tx, rx) = watch::channel(Progress::default());

    let job = {
        let (client, target, out, cancel) =
            (client.clone(), target.clone(), out.clone(), cancel.clone());
        tokio::spawn(async move { download(&client, &target, &out, &opts, cancel, tx).await })
    };
    if !quiet {
        let mut view = ProgressView::new(name.clone());
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        while !job.is_finished() {
            tick.tick().await;
            view.show(&rx.borrow());
        }
        ui::end_status();
    }
    let result = job.await?;
    let _ = printer.await; // the job's end closes the events channel

    match result? {
        Outcome::Completed(s) => {
            if !quiet {
                let mut line = format!(
                    "{} Done: {}, {} in {} ({})",
                    ui::ok_mark(),
                    paint(BOLD, &name),
                    ui::size(s.transferred),
                    ui::took(s.elapsed),
                    ui::speed(s.transferred as f64 / s.elapsed.as_secs_f64().max(1e-9)),
                );
                if s.resumed_from > 0 {
                    line += &format!(", resumed from {}", ui::size(s.resumed_from));
                }
                anstream::println!("{line}");
                if s.verified {
                    let mut line = format!("  {} Checksums match", ui::ok_mark());
                    if s.pieces_repaired > 0 {
                        line += &format!(
                            " ({} damaged {} downloaded again)",
                            s.pieces_repaired,
                            plural(s.pieces_repaired, "piece", "pieces")
                        );
                    }
                    anstream::println!("{line}");
                }
                if s.sources.len() > 1 || verbose {
                    let auto = matches!(args.connections, Connections::Auto);
                    let names = source_names(&s.sources);
                    for (src, name) in s.sources.iter().zip(names) {
                        anstream::println!("  {}", describe_source(src, &name, auto));
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Outcome::Paused { resumable } => {
            if resumable {
                ui::note("Paused. Run the same command again to resume.");
            } else {
                ui::warn("stopped. This server can't resume, so the next run starts over.");
            }
            Ok(ExitCode::from(130))
        }
    }
}

/// The status line of an HTTP download.
struct ProgressView {
    name: String,
    look: ui::Look,
    rate: ui::Rate,
    milestones: ui::Milestones,
}

impl ProgressView {
    fn new(name: String) -> ProgressView {
        ProgressView {
            name,
            look: ui::Look::stderr(),
            rate: ui::Rate::default(),
            milestones: ui::Milestones::new(),
        }
    }

    fn show(&mut self, p: &Progress) {
        let speed = self
            .rate
            .update(Instant::now(), p.downloaded, p.resumed_from);
        let total = p.total.filter(|&t| t > 0);
        let frac = total.map(|t| p.downloaded as f64 / t as f64);
        let mut parts = Vec::new();
        match total {
            Some(t) => {
                let pct = ui::steady(percent(frac.unwrap_or(0.0)), 5, true);
                parts.push(Part::new(9, paint(BOLD, pct)));
                let widest = ui::sizes(t, t).chars().count();
                parts.push(Part::new(
                    6,
                    ui::steady(ui::sizes(p.downloaded, t), widest, true),
                ));
            }
            None => parts.push(Part::new(9, ui::size(p.downloaded))),
        }
        parts.push(Part::new(8, ui::steady(ui::speed(speed), 11, true)));
        if let Some(t) = total {
            let left = ui::left(t.saturating_sub(p.downloaded), speed);
            parts.push(Part::new(7, ui::steady(left, 12, false)));
        }
        if p.retrying.is_some() {
            // Nothing arriving: the connections are trying again.
            parts.push(Part::new(8, paint(DIM, "waiting for the network…")));
        }
        let live = p.sources.iter().filter(|s| s.dropped.is_none()).count();
        if live > 1 {
            parts.push(Part::new(3, paint(DIM, format!("{live} mirrors"))));
        }
        if p.active_connections > 0 && p.retrying.is_none() {
            parts.push(Part::new(
                2,
                paint(
                    DIM,
                    format!(
                        "{} {}",
                        p.active_connections,
                        plural(p.active_connections, "connection", "connections")
                    ),
                ),
            ));
        }
        if ui::live() {
            if p.total.is_none() && p.downloaded == 0 {
                let line = format!("{}  {}", paint(BOLD, &self.name), paint(DIM, "connecting…"));
                ui::status(&line);
            } else {
                ui::status(&ui::fit(&self.name, frac, parts, ui::width(), self.look));
            }
        } else if self.milestones.due(frac) {
            // A log: one plain line, no bar.
            ui::note(ui::fit(&self.name, None, parts, 200, self.look));
        }
    }
}

/// "58%", with a decimal near the ends so 0% and 100% mean exactly that.
fn percent(frac: f64) -> String {
    let pct = frac.clamp(0.0, 1.0) * 100.0;
    if pct > 0.0 && pct < 1.0 || pct > 99.0 && pct < 100.0 {
        format!("{:.1}%", (pct * 10.0).floor() / 10.0)
    } else {
        format!("{:.0}%", pct.floor())
    }
}

fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 {
        one
    } else {
        many
    }
}

/// The connection limits that earlier downloads found, in the data folder:
/// the app uses the same ones.
fn known_servers() -> Option<Arc<ServerLimits>> {
    static KNOWN: OnceLock<Option<Arc<ServerLimits>>> = OnceLock::new();
    KNOWN
        .get_or_init(|| Some(ServerLimits::open(&relay_ipc::servers_file()?)))
        .clone()
}

/// What happened to a server's connections, for `--verbose`.
fn connection_news(url: &str, at: Duration, receiving: usize, what: &ConnectionNews) -> String {
    let count = |n: usize| match n {
        1 => "1 connection".to_owned(),
        n => format!("{n} connections"),
    };
    let what = match what {
        ConnectionNews::Remembered(n) => {
            format!("takes at most {} (known from before)", count(*n))
        }
        ConnectionNews::Share(n) => format!("{} for this download", count(*n)),
        ConnectionNews::Opening(n) => format!("opening {}", count(*n)),
        ConnectionNews::Refused(code) => format!("refused a connection (HTTP {code})"),
        ConnectionNews::TryingMore(n) => format!("trying {n} more"),
        ConnectionNews::MoreAccepted => "accepted".into(),
        ConnectionNews::Unanswered(after) => format!("no answer after {:.1}s", after.as_secs_f64()),
        ConnectionNews::Failed(why) => format!("a connection failed: {why}"),
        ConnectionNews::AllSilent => "nothing arrives any more; one connection keeps trying".into(),
        ConnectionNews::Back => "data arrives again".into(),
    };
    format!(
        "  {:6.2}s  {}: {what} ({receiving} receiving)",
        at.as_secs_f64(),
        host(url)
    )
}

/// The host of a URL, for short messages: "mirror.example.org".
fn host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    if host.is_empty() {
        url.to_owned()
    } else {
        host.to_owned()
    }
}

#[cfg(feature = "torrent")]
async fn run_torrent(args: &Args, link: &str) -> anyhow::Result<ExitCode> {
    torrent::run(args, link).await
}

#[cfg(not(feature = "torrent"))]
async fn run_torrent(_: &Args, _: &str) -> anyhow::Result<ExitCode> {
    anyhow::bail!(
        "this build of relay has no BitTorrent support (it was built without the \
         `torrent` feature, e.g. with the ring TLS backend)"
    )
}

/// What to call each source: its host if they're all different, else its URL.
fn source_names(sources: &[SourceStatus]) -> Vec<String> {
    let hosts: Vec<String> = sources.iter().map(|s| host(&s.url)).collect();
    let mut unique = hosts.clone();
    unique.sort();
    unique.dedup();
    if unique.len() == hosts.len() {
        hosts
    } else {
        sources.iter().map(|s| s.url.clone()).collect()
    }
}

fn describe_source(s: &SourceStatus, name: &str, auto: bool) -> String {
    let mut extra = Vec::new();
    if auto {
        extra.push(format!(
            "up to {} {}",
            s.peak_connections,
            plural(s.peak_connections, "connection", "connections")
        ));
    }
    if let Some(limit) = s.limit {
        extra.push(format!("server limit {limit}"));
    }
    if s.bad_pieces > 0 {
        extra.push(format!(
            "{} bad {}",
            s.bad_pieces,
            plural(s.bad_pieces as usize, "piece", "pieces")
        ));
    }
    let mark = match &s.dropped {
        Some(reason) => {
            extra.push(format!("dropped: {reason}"));
            ui::warn_mark()
        }
        None => " ".into(),
    };
    let mut line = format!("{mark} {:>10}  {name}", ui::size(s.downloaded));
    if !extra.is_empty() {
        line += &format!("  {}", paint(DIM, extra.join(", ")));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentages() {
        assert_eq!(percent(0.0), "0%");
        assert_eq!(percent(0.004), "0.4%");
        assert_eq!(percent(0.587), "58%");
        assert_eq!(percent(0.9996), "99.9%");
        assert_eq!(percent(1.0), "100%");
    }

    #[test]
    fn hosts() {
        assert_eq!(
            host("https://mirror.example.org/pub/x.iso"),
            "mirror.example.org"
        );
        assert_eq!(host("http://user:pw@127.0.0.1:8771/a?b"), "127.0.0.1:8771");
        assert_eq!(host("weird"), "weird");
    }
}
