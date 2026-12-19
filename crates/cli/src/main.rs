//! `relay`: command-line front end for the download engine.

mod media;
mod page;
mod torrent;
mod ui;

use clap::Parser;
use relay_engine::{
    build_client_with, download, is_torrent, plan, with_credentials, BrowserContext, Checksum,
    ClientOptions, Event, Options, Outcome, Progress, Request, SourceStatus, SpeedLimit,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use ui::{paint, Part, BAD, BOLD, DIM};

/// Download a file over many connections, from one server or several mirrors,
/// or over BitTorrent.
#[derive(Parser, Clone)]
#[command(
    name = "relay",
    version,
    after_help = "Several URLs are mirrors of the same file. A .meta4 or .metalink path or URL \
                  is read as a Metalink. A .m3u8 (HLS) or .mpd (DASH) link is a video stream. \
                  A magnet link, a .torrent file or URL, or an info hash is downloaded over \
                  BitTorrent. A web page's link, in a terminal, shows the files found on the \
                  page to tick and download (--list-page and --pick do it without asking)."
)]
struct Args {
    /// URLs of the file, a Metalink file or URL, or a torrent.
    #[arg(required_unless_present = "metalink")]
    urls: Vec<String>,
    /// A Metalink file or URL listing mirrors and checksums.
    #[arg(short, long, value_name = "FILE|URL")]
    metalink: Option<String>,
    /// Expected hash of the file, e.g. sha-256=9f86d08… (also sha-1, md5).
    #[arg(long, value_name = "ALGO=HEX")]
    checksum: Option<Checksum>,
    /// Output file (default: the name from the Metalink or the server). For
    /// a torrent, the folder to save into (default: the current one).
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// Connections per server, or "auto" to tune them while downloading.
    #[arg(short = 'c', long, default_value = "auto", value_parser = parse_connections, value_name = "N|auto")]
    connections: Connections,
    /// Most connections to one server when tuning automatically.
    #[arg(long, default_value_t = 16, value_name = "N")]
    max_per_server: usize,
    /// Most connections in total, over all servers.
    #[arg(long, default_value_t = 32, value_name = "N")]
    max_connections: usize,
    /// Don't use mirrors or Metalinks that the server advertises.
    #[arg(long)]
    no_discover: bool,
    /// Seconds without data before a connection is retried.
    #[arg(short, long, default_value_t = 30)]
    timeout: u64,
    /// Speed limit over all connections, e.g. 2M or 500K (bytes per second).
    #[arg(long, value_parser = torrent::parse_rate, value_name = "RATE")]
    limit: Option<u32>,
    /// Proxy: http://host:port, socks5://host:port (user:pass@ allowed), or
    /// "direct" to ignore the system's proxy settings.
    #[arg(long, value_name = "URL")]
    proxy: Option<String>,
    /// User name and password for sites that ask for one (HTTP Basic auth).
    #[arg(short, long, value_name = "USER:PASSWORD")]
    user: Option<String>,
    /// No progress output.
    #[arg(short, long)]
    quiet: bool,
    /// Also show connection-tuning decisions.
    #[arg(short, long)]
    verbose: bool,
    /// When to use colours ("auto": in a terminal, unless NO_COLOR is set).
    #[arg(long, value_name = "WHEN", default_value = "auto")]
    color: clap::ColorChoice,

    /// List a video stream's qualities and audio tracks, and exit.
    #[arg(long, help_heading = "Video streams and sites (HLS, DASH, yt-dlp)")]
    list_formats: bool,
    /// Quality: best (the default), worst, or the best up to a height, e.g. 720p.
    #[arg(
        long,
        value_name = "Q",
        help_heading = "Video streams and sites (HLS, DASH, yt-dlp)"
    )]
    quality: Option<relay_engine::Quality>,
    /// Exactly this quality, by the id --list-formats shows (VIDEO+AUDIO for both).
    #[arg(
        long,
        value_name = "ID",
        help_heading = "Video streams and sites (HLS, DASH, yt-dlp)"
    )]
    format: Option<String>,
    /// Ask which quality and sound to download, in a menu (in a terminal;
    /// without it the best is taken). On a page, asked for each video ticked.
    #[arg(
        short,
        long,
        help_heading = "Video streams and sites (HLS, DASH, yt-dlp)"
    )]
    interactive: bool,
    /// Preferred audio language, e.g. en or de.
    #[arg(
        long,
        value_name = "LANG",
        help_heading = "Video streams and sites (HLS, DASH, yt-dlp)"
    )]
    audio_lang: Option<String>,
    /// ffmpeg to join what can't be joined natively (default: found on PATH).
    #[arg(
        long,
        value_name = "PATH",
        help_heading = "Video streams and sites (HLS, DASH, yt-dlp)"
    )]
    ffmpeg: Option<PathBuf>,
    /// yt-dlp, for videos on sites' pages such as YouTube (default: found on PATH).
    #[arg(
        long,
        value_name = "PATH",
        help_heading = "Video streams and sites (HLS, DASH, yt-dlp)"
    )]
    ytdlp: Option<PathBuf>,

    /// List the files found on a web page (its videos, sound, documents,
    /// archives, programs and pictures), and exit.
    #[arg(long, help_heading = "Web pages")]
    list_page: bool,
    /// Download these of a web page's files, without asking: numbers as
    /// --list-page shows them (1,3,5-7), kinds (video, audio, document,
    /// archive, program, image, stream), or all.
    #[arg(long, value_name = "WHICH", value_parser = page::parse_pick, help_heading = "Web pages")]
    pick: Option<page::Pick>,
    /// Don't look at a link to see whether it's a web page: download it as it is.
    #[arg(long, help_heading = "Web pages", conflicts_with_all = ["list_page", "pick", "follow"])]
    no_page: bool,
    /// Grab a site: also read the pages a web page links to, this many links
    /// deep (0: just the page), and offer the files of them all. Keeps to
    /// the page's folder of the site (see --whole-site) and to its
    /// robots.txt, and leaves alone sign-out and delete links.
    #[arg(long, value_name = "N", help_heading = "Web pages")]
    follow: Option<u32>,
    /// With --follow: go anywhere on the site, not only below the page's
    /// folder.
    #[arg(long, requires = "follow", help_heading = "Web pages")]
    whole_site: bool,
    /// With --follow: take files with these endings too, whatever they are
    /// (srt,txt,psd).
    #[arg(
        long,
        value_name = "EXT,…",
        value_delimiter = ',',
        requires = "follow",
        help_heading = "Web pages"
    )]
    ext: Vec<String>,
    /// With --follow: leave out files smaller than this, e.g. 500K or 10M
    /// (when their server says their size).
    #[arg(long, value_name = "SIZE", value_parser = page::parse_size, requires = "follow", help_heading = "Web pages")]
    min_size: Option<u64>,
    /// With --follow: read at most this many pages (default 500).
    #[arg(
        long,
        value_name = "N",
        requires = "follow",
        help_heading = "Web pages"
    )]
    max_pages: Option<usize>,
    /// With --follow: read the pages the site's robots.txt asks programs
    /// not to.
    #[arg(long, requires = "follow", help_heading = "Web pages")]
    ignore_robots: bool,

    /// List the torrent's files and exit.
    #[arg(long, help_heading = "BitTorrent")]
    list_files: bool,
    /// Download only these files, numbered as --list-files shows them.
    #[arg(long, value_parser = torrent::parse_files, value_name = "1,3,5-7", help_heading = "BitTorrent")]
    files: Option<torrent::FileList>,
    /// Keep uploading after the download until Ctrl+C, whatever the ratio.
    #[arg(long, help_heading = "BitTorrent", conflicts_with_all = ["seed_ratio", "no_seed"])]
    seed: bool,
    /// After the download, keep uploading until this many times the size is
    /// uploaded (default: 1, as much as was downloaded; 0 stops right away).
    #[arg(
        long,
        value_name = "RATIO",
        help_heading = "BitTorrent",
        conflicts_with = "no_seed"
    )]
    seed_ratio: Option<f64>,
    /// Stop when the download is done, without sharing it.
    #[arg(long, help_heading = "BitTorrent")]
    no_seed: bool,
    /// Port for incoming peer connections (default: any free port).
    #[arg(long, help_heading = "BitTorrent")]
    port: Option<u16>,
    /// Only use this network interface, e.g. a VPN's (Linux, macOS).
    #[arg(long, value_name = "NAME", help_heading = "BitTorrent")]
    interface: Option<String>,
    /// Connect to this peer directly (repeatable).
    #[arg(long, value_name = "IP:PORT", help_heading = "BitTorrent")]
    peer: Vec<SocketAddr>,
    /// Most peers to connect to at once.
    #[arg(long, value_name = "N", help_heading = "BitTorrent")]
    max_peers: Option<usize>,
    /// Download speed limit, e.g. 2M.
    #[arg(long, value_parser = torrent::parse_rate, value_name = "RATE", help_heading = "BitTorrent")]
    down_limit: Option<u32>,
    /// Upload speed limit, e.g. 500K.
    #[arg(long, value_parser = torrent::parse_rate, value_name = "RATE", help_heading = "BitTorrent")]
    up_limit: Option<u32>,
    /// Don't find peers through the DHT.
    #[arg(long, help_heading = "BitTorrent")]
    no_dht: bool,
    /// Don't ask the router to forward the port (UPnP).
    #[arg(long, help_heading = "BitTorrent")]
    no_upnp: bool,

    /// The folder files are saved into when several are downloaded (from
    /// a page, with -o naming a folder).
    #[arg(skip)]
    into: Option<PathBuf>,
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
    let args = Args::parse();
    match args.color {
        clap::ColorChoice::Auto => anstream::ColorChoice::Auto,
        clap::ColorChoice::Always => anstream::ColorChoice::Always,
        clap::ColorChoice::Never => anstream::ColorChoice::Never,
    }
    .write_global();
    match run(args).await {
        Ok(code) => code,
        Err(e) => {
            ui::clear_status();
            anstream::eprintln!("{} {e:#}", paint(BAD, "error:"));
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> anyhow::Result<ExitCode> {
    let torrents = args.urls.iter().filter(|u| is_torrent(u)).count();
    if torrents > 0 {
        if torrents != 1 || args.urls.len() != 1 || args.metalink.is_some() {
            anyhow::bail!("give one torrent at a time, without other URLs or a Metalink");
        }
        if let Some(r) = args.seed_ratio {
            if !(r >= 0.0 && r.is_finite()) {
                anyhow::bail!("--seed-ratio must be a number, 0 or more");
            }
        }
        return run_torrent(&args).await;
    }
    if args.list_files || args.files.is_some() {
        anyhow::bail!("--list-files and --files are for torrents");
    }
    let one = args.urls.len() == 1;
    let stream = one && relay_engine::is_stream_url(&args.urls[0]);
    // A video on a site's page: a site known for them, or asked for with
    // the video options (unless the page's files are listed or picked, when
    // --quality chooses among its videos' qualities).
    let site = one
        && !stream
        && !(args.list_page || args.pick.is_some() || args.follow.is_some())
        && (relay_engine::unsupported_site(&args.urls[0]).is_some()
            || args.list_formats
            || args.quality.is_some()
            || args.format.is_some()
            || args.audio_lang.is_some());
    if !one && (args.list_formats || args.quality.is_some() || args.format.is_some()) {
        anyhow::bail!("--list-formats, --quality and --format take one video link");
    }
    if args.interactive && !ui::can_ask() {
        anyhow::bail!(
            "-i asks in a menu, so it needs a terminal; in a script choose with --quality or \
             --format"
        );
    }
    let on_page = args.list_page || args.pick.is_some() || args.follow.is_some();
    if on_page && (!one || args.metalink.is_some() || stream || site) {
        anyhow::bail!("--list-page, --pick and --follow take one web page link");
    }
    if let Some(p) = &args.proxy {
        if p != "direct" && p != "none" {
            relay_engine::parse_proxy(p)?;
        }
    }
    let client = client_for(&args, None)?;
    let urls: Vec<String> = match &args.user {
        Some(user) => {
            let (name, password) = user.split_once(':').unwrap_or((user, ""));
            args.urls
                .iter()
                .map(|u| with_credentials(u, name, password))
                .collect()
        }
        None => args.urls.clone(),
    };
    if stream || site {
        return media::run(&args, client, &urls[0], site).await;
    }
    if one
        && args.metalink.is_none()
        && (on_page || (!args.no_page && page::worth_a_look(&args, &urls[0])))
    {
        if let Some(code) = page::run(&args, &client, &urls[0]).await? {
            return Ok(code);
        }
    }
    download_file(&args, &client, urls).await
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
    let plan = plan(
        client,
        &Request {
            urls,
            metalink: args.metalink.clone(),
            checksum: args.checksum.clone(),
            discover: !args.no_discover,
            timeout,
        },
    )
    .await?;
    let target = &plan.target;
    let out = args.output.clone().unwrap_or_else(|| match &args.into {
        Some(dir) => dir.join(&plan.name),
        None => PathBuf::from(&plan.name),
    });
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
        if !target.file.ranges {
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
                Event::Tuned {
                    url,
                    from,
                    to,
                    speed,
                    reason,
                } if verbose => ui::note(paint(
                    DIM,
                    format!(
                        "  {}: {from} -> {to} connections ({} at {from}; {reason})",
                        host(&url),
                        ui::speed(speed)
                    ),
                )),
                Event::Tuned { .. } => {}
            }
        }
    });

    let cancel = CancellationToken::new();
    let (tx, rx) = watch::channel(Progress::default());
    let on_ctrl_c = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });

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
        let speed = self.rate.update(Instant::now(), p.downloaded);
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
async fn run_torrent(args: &Args) -> anyhow::Result<ExitCode> {
    torrent::run(args, &args.urls[0]).await
}

#[cfg(not(feature = "torrent"))]
async fn run_torrent(_: &Args) -> anyhow::Result<ExitCode> {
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
