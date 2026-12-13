//! `dm`: command-line front end for the download engine.

mod torrent;

use clap::Parser;
use dm_engine::{
    build_client, download, is_torrent, plan, Checksum, Event, Options, Outcome, Progress, Request,
    SourceStatus,
};
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Download a file over many connections, from one server or several mirrors,
/// or over BitTorrent.
#[derive(Parser)]
#[command(
    version,
    after_help = "Several URLs are mirrors of the same file. A .meta4 or .metalink path or URL \
                  is read as a Metalink. A magnet link, a .torrent file or URL, or an info hash \
                  is downloaded over BitTorrent."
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
    /// No progress output.
    #[arg(short, long)]
    quiet: bool,
    /// Also show connection-tuning decisions.
    #[arg(short, long)]
    verbose: bool,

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
    match run(Args::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("\nError: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Print a line above the progress bar.
fn note(msg: &str) {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "\r\x1b[K{msg}");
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
    let timeout = Duration::from_secs(args.timeout);
    let client = build_client(timeout)?;
    let quiet = args.quiet;

    let plan = plan(
        &client,
        &Request {
            urls: args.urls.clone(),
            metalink: args.metalink.clone(),
            checksum: args.checksum.clone(),
            discover: !args.no_discover,
            timeout,
        },
    )
    .await?;
    let target = &plan.target;
    if !quiet {
        for n in &plan.notes {
            note(n);
        }
        if plan.candidates.len() > 1 {
            note(&format!("Checking {} sources:", plan.candidates.len()));
            for s in &target.sources {
                note(&format!("  ok    {s}"));
            }
            for r in &plan.rejected {
                note(&format!("  no    {}  ({})", r.url, r.reason));
            }
        }
    }
    let out = args
        .output
        .clone()
        .unwrap_or_else(|| PathBuf::from(&plan.name));
    if !quiet {
        println!(
            "File: {}  size: {}  ranges: {}  sources: {}",
            out.display(),
            target
                .file
                .size
                .map(|s| human(s as f64))
                .unwrap_or_else(|| "unknown".into()),
            if target.file.ranges { "yes" } else { "no" },
            target.sources.len(),
        );
        let mut checks = Vec::new();
        if let Some(w) = &target.checksums.whole {
            checks.push(format!("{} of the whole file", w.algorithm));
        }
        if let Some(p) = &target.checksums.pieces {
            checks.push(format!(
                "{} {} piece hashes ({} each)",
                p.count(),
                p.algorithm,
                human(p.length as f64)
            ));
        }
        if !checks.is_empty() {
            println!("Checking: {}", checks.join(", "));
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
        ..Options::default()
    };
    let verbose = args.verbose;
    let printer = tokio::spawn(async move {
        while let Some(e) = events.recv().await {
            if quiet {
                continue;
            }
            match e {
                Event::PieceFailed { index, sources } => note(&format!(
                    "Piece {index} failed its hash check (data from {}); fetching it again",
                    if sources.is_empty() {
                        "an earlier session".to_owned()
                    } else {
                        sources.join(", ")
                    }
                )),
                Event::SourceDropped { url, reason } => note(&format!("Dropping {url}: {reason}")),
                Event::ConnectionLimit { url, limit } => note(&format!(
                    "{url} refused a connection; using at most {limit}"
                )),
                Event::Tuned {
                    url,
                    from,
                    to,
                    speed,
                    reason,
                } if verbose => note(&format!(
                    "Tuning {url}: {from} -> {to} connections ({}/s at {from}; {reason})",
                    human(speed)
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
    let started = Instant::now();
    if !quiet {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        while !job.is_finished() {
            tick.tick().await;
            print_progress(&rx.borrow(), started.elapsed());
        }
        print_progress(&rx.borrow(), started.elapsed());
        eprintln!();
    }
    let result = job.await?;
    let _ = printer.await; // the job's end closes the events channel

    match result? {
        Outcome::Completed(s) => {
            if !quiet {
                let secs = s.elapsed.as_secs_f64().max(1e-9);
                println!(
                    "Done: {} in {:.2}s ({}/s){}",
                    human(s.transferred as f64),
                    secs,
                    human(s.transferred as f64 / secs),
                    if s.resumed_from > 0 {
                        format!(", resumed from {}", human(s.resumed_from as f64))
                    } else {
                        String::new()
                    },
                );
                if s.verified {
                    print!("Checksums match.");
                    if s.pieces_repaired > 0 {
                        print!(
                            " {} damaged piece(s) were downloaded again.",
                            s.pieces_repaired
                        );
                    }
                    println!();
                }
                if s.sources.len() > 1 || verbose {
                    for src in &s.sources {
                        println!(
                            "  {}",
                            describe_source(src, matches!(args.connections, Connections::Auto))
                        );
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Outcome::Paused { resumable } => {
            if resumable {
                eprintln!("Paused. Run the same command again to resume.");
            } else {
                eprintln!("Stopped. This server can't resume, so the next run starts over.");
            }
            Ok(ExitCode::from(130))
        }
    }
}

#[cfg(feature = "torrent")]
async fn run_torrent(args: &Args) -> anyhow::Result<ExitCode> {
    torrent::run(args, &args.urls[0]).await
}

#[cfg(not(feature = "torrent"))]
async fn run_torrent(_: &Args) -> anyhow::Result<ExitCode> {
    anyhow::bail!(
        "this build of dm has no BitTorrent support (it was built without the \
         `torrent` feature, e.g. with the ring TLS backend)"
    )
}

fn describe_source(s: &SourceStatus, auto: bool) -> String {
    let mut line = format!("{:>10}  {}", human(s.downloaded as f64), s.url);
    if auto {
        line.push_str(&format!("  peak {} connection(s)", s.peak_connections));
    }
    if let Some(limit) = s.limit {
        line.push_str(&format!(", server limit {limit}"));
    }
    if s.bad_pieces > 0 {
        line.push_str(&format!("  {} bad piece(s)", s.bad_pieces));
    }
    if let Some(reason) = &s.dropped {
        line.push_str(&format!("  (dropped: {reason})"));
    }
    line
}

fn print_progress(p: &Progress, elapsed: Duration) {
    if p.total.is_none() && p.downloaded == 0 {
        return; // nothing published yet
    }
    let session = p.downloaded.saturating_sub(p.resumed_from) as f64;
    let speed = session / elapsed.as_secs_f64().max(1e-9);
    let mut line = match p.total {
        Some(total) if total > 0 => {
            let frac = p.downloaded as f64 / total as f64;
            let eta = if speed > 0.0 {
                total.saturating_sub(p.downloaded) as f64 / speed
            } else {
                0.0
            };
            format!(
                "[{:<30}] {:>6.1}% {}/{} {}/s ETA {:>4.0}s conns {}",
                "#".repeat((frac * 30.0) as usize),
                frac * 100.0,
                human(p.downloaded as f64),
                human(total as f64),
                human(speed),
                eta,
                p.active_connections,
            )
        }
        _ => format!("{} {}/s", human(p.downloaded as f64), human(speed)),
    };
    let live = p.sources.iter().filter(|s| s.dropped.is_none()).count();
    if p.sources.len() > 1 {
        line.push_str(&format!(" sources {live}"));
    }
    if p.pieces_total > 0 {
        line.push_str(&format!(
            " verified {}/{}",
            p.pieces_verified, p.pieces_total
        ));
    }
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "\r\x1b[K{line}");
    let _ = err.flush();
}

fn human(mut n: f64) -> String {
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if n < 1024.0 {
            return format!("{n:.1} {unit}");
        }
        n /= 1024.0;
    }
    format!("{n:.1} TiB")
}
