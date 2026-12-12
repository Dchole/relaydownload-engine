//! `dm`: command-line front end for the download engine.

use anyhow::Context;
use clap::Parser;
use dm_engine::metalink::{self, Metalink};
use dm_engine::{build_client, download, probe, Checksum, Options, Outcome, Progress};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Download a file over many connections at once.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// URL to download, or a Metalink (.meta4 / .metalink) file or URL.
    url: String,
    /// Treat URL as a Metalink even without a .meta4 or .metalink extension.
    #[arg(short, long)]
    metalink: bool,
    /// Expected hash of the file, e.g. sha-256=9f86d08… (also sha-1, md5).
    #[arg(long, value_name = "ALGO=HEX")]
    checksum: Option<Checksum>,
    /// Output file (default: the name the server gives, in the current folder).
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// Parallel connections.
    #[arg(short = 'c', long, default_value_t = 8)]
    connections: usize,
    /// Seconds without data before a connection is retried.
    #[arg(short, long, default_value_t = 30)]
    timeout: u64,
    /// No progress output.
    #[arg(short, long)]
    quiet: bool,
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

async fn run(args: Args) -> anyhow::Result<ExitCode> {
    let timeout = Duration::from_secs(args.timeout);
    let client = build_client(timeout)?;

    let meta = if args.metalink || metalink::looks_like_metalink(&args.url) {
        Some(load_metalink(&client, &args.url).await?)
    } else {
        None
    };
    let url = match &meta {
        // Mirrors come later; for now the best-ranked URL is used.
        Some(ml) => ml
            .urls
            .first()
            .context("the metalink lists no HTTP or HTTPS URL")?
            .clone(),
        None => args.url.clone(),
    };
    let mut checksums = meta
        .as_ref()
        .map(|ml| ml.checksums.clone())
        .unwrap_or_default();
    if let Some(c) = args.checksum {
        checksums.whole = Some(c);
    }

    let remote = probe(&client, &url)
        .await
        .context("could not reach the server")?;
    if let (Some(ml_size), Some(size)) = (meta.as_ref().and_then(|m| m.size), remote.size) {
        anyhow::ensure!(
            ml_size == size,
            "the server's file is {size} bytes, but the metalink says {ml_size}"
        );
    }
    let out = args.output.unwrap_or_else(|| {
        PathBuf::from(
            meta.as_ref()
                .and_then(|m| m.name.clone())
                .unwrap_or_else(|| remote.filename.clone()),
        )
    });
    if !args.quiet {
        println!(
            "File: {}  size: {}  ranges: {}",
            out.display(),
            remote
                .size
                .map(|s| human(s as f64))
                .unwrap_or_else(|| "unknown".into()),
            if remote.ranges { "yes" } else { "no" },
        );
        let mut checks = Vec::new();
        if let Some(w) = &checksums.whole {
            checks.push(format!("{} of the whole file", w.algorithm));
        }
        if let Some(p) = &checksums.pieces {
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

    let opts = Options {
        connections: args.connections.max(1),
        read_timeout: timeout,
        checksums,
        ..Options::default()
    };
    let cancel = CancellationToken::new();
    let (tx, rx) = watch::channel(Progress::default());

    let on_ctrl_c = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });

    let job = {
        let (client, remote, out, opts, cancel) = (
            client.clone(),
            remote.clone(),
            out.clone(),
            opts.clone(),
            cancel.clone(),
        );
        tokio::spawn(async move { download(&client, &remote, &out, &opts, cancel, tx).await })
    };
    let started = Instant::now();
    if !args.quiet {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        while !job.is_finished() {
            tick.tick().await;
            print_progress(&rx.borrow(), started.elapsed());
        }
        print_progress(&rx.borrow(), started.elapsed());
        eprintln!();
    }

    match job.await?? {
        Outcome::Completed(s) => {
            if !args.quiet {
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

/// Read a Metalink from a file or, for an http(s) address, from the web.
async fn load_metalink(client: &dm_engine::reqwest::Client, src: &str) -> anyhow::Result<Metalink> {
    const MAX: usize = 16 << 20;
    let xml = if src.starts_with("http://") || src.starts_with("https://") {
        let mut resp = client.get(src).send().await?.error_for_status()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            bytes.extend_from_slice(&chunk);
            anyhow::ensure!(bytes.len() <= MAX, "the metalink is too large");
        }
        String::from_utf8(bytes).context("the metalink is not UTF-8 text")?
    } else {
        std::fs::read_to_string(src).with_context(|| format!("could not read {src}"))?
    };
    metalink::parse(&xml).map_err(|e| anyhow::anyhow!("bad metalink {src}: {e}"))
}

fn print_progress(p: &Progress, elapsed: Duration) {
    let session = p.downloaded.saturating_sub(p.resumed_from) as f64;
    let speed = session / elapsed.as_secs_f64().max(1e-9);
    let line = match p.total {
        Some(total) if total > 0 => {
            let frac = p.downloaded as f64 / total as f64;
            let eta = if speed > 0.0 {
                (total - p.downloaded) as f64 / speed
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
