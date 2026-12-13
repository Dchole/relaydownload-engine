//! Torrent downloads: magnet links, `.torrent` files and URLs, info hashes.

#[cfg(feature = "torrent")]
pub use download::run;

#[cfg(feature = "torrent")]
mod download {
    use crate::{human, note, Args};
    use dm_engine::{
        download_torrent, torrent_info, TorrentInfo, TorrentOptions, TorrentOutcome,
        TorrentProgress, TorrentState,
    };
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::time::{Duration, Instant};
    use tokio::sync::watch;
    use tokio_util::sync::CancellationToken;

    pub async fn run(args: &Args, source: &str) -> anyhow::Result<ExitCode> {
        let quiet = args.quiet;
        let mut opts = TorrentOptions {
            out_dir: args.output.clone().unwrap_or_else(|| PathBuf::from(".")),
            // Share until as much is uploaded as was downloaded, as torrent
            // clients do, unless told otherwise.
            seed_ratio: if args.no_seed {
                None
            } else if args.seed {
                Some(f64::INFINITY)
            } else {
                match args.seed_ratio.unwrap_or(1.0) {
                    r if r > 0.0 => Some(r),
                    _ => None,
                }
            },
            listen_port: args.port,
            upnp: !args.no_upnp,
            dht: !args.no_dht,
            peers: args.peer.clone(),
            interface: args.interface.clone(),
            max_peers: args.max_peers,
            download_limit: args.down_limit,
            upload_limit: args.up_limit,
            ..TorrentOptions::default()
        };

        let cancel = CancellationToken::new();
        let on_ctrl_c = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                on_ctrl_c.cancel();
            }
        });

        if args.list_files {
            if !quiet && !source.to_ascii_lowercase().ends_with(".torrent") {
                eprintln!("Getting the file list from peers…");
            }
            let info = torrent_info(source, &opts, cancel).await?;
            print_files(&info);
            return Ok(ExitCode::SUCCESS);
        }
        if let Some(files) = &args.files {
            opts.only_files = Some(files.0.iter().map(|n| n - 1).collect());
        }

        let (tx, rx) = watch::channel(TorrentProgress::default());
        let job = {
            let (source, opts, cancel) = (source.to_owned(), opts.clone(), cancel.clone());
            tokio::spawn(async move { download_torrent(&source, &opts, cancel, tx).await })
        };
        let magnet = !source.to_ascii_lowercase().ends_with(".torrent");
        if !quiet {
            let started = Instant::now();
            let mut named = false;
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            while !job.is_finished() {
                tick.tick().await;
                let p = rx.borrow().clone();
                if !named && p.state != TorrentState::Metadata {
                    named = true;
                    note(&format!(
                        "Torrent: {}  size: {}",
                        p.name.as_deref().unwrap_or("(no name)"),
                        human(p.total as f64)
                    ));
                }
                print_progress(&p, started.elapsed(), magnet);
            }
            eprintln!();
        }

        match job.await?? {
            TorrentOutcome::Completed(s) => {
                if !quiet {
                    let secs = s.elapsed.as_secs_f64().max(1e-9);
                    println!(
                        "Done: {} in {:.2}s ({}/s). Every piece matched its hash.",
                        human(s.transferred as f64),
                        secs,
                        human(s.transferred as f64 / secs),
                    );
                    let on_disk = s.size.saturating_sub(s.transferred);
                    if on_disk > 0 {
                        println!("{} was already on disk.", human(on_disk as f64));
                    }
                    println!(
                        "Saved {} file(s) in {}",
                        s.files.len(),
                        s.info.folder.display()
                    );
                    if s.seeded || s.uploaded > 0 {
                        println!(
                            "Uploaded {} (ratio {:.2})",
                            human(s.uploaded as f64),
                            s.uploaded as f64 / s.size.max(1) as f64
                        );
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
            TorrentOutcome::Paused => {
                eprintln!("Paused. Run the same command again to resume.");
                Ok(ExitCode::from(130))
            }
        }
    }

    fn print_files(info: &TorrentInfo) {
        println!(
            "{}  ({} file(s), {})",
            info.name.as_deref().unwrap_or("(no name)"),
            info.files.len(),
            human(info.size() as f64)
        );
        println!("Info hash: {}", info.info_hash);
        println!("Saves to: {}", info.folder.display());
        for f in &info.files {
            println!(
                "{:>5}  {:>10}  {}",
                f.index + 1,
                human(f.size as f64),
                f.path.display()
            );
        }
        println!("Pick files with --files, e.g. --files 1,3-5");
    }

    fn print_progress(p: &TorrentProgress, elapsed: Duration, magnet: bool) {
        let peers = if p.seeders > 0 {
            format!("peers {} ({} seeds)", p.peers, p.seeders)
        } else {
            format!("peers {}", p.peers)
        };
        let line = match p.state {
            TorrentState::Metadata if magnet => format!(
                "Getting metadata from peers… {:.0}s, {} peer(s) known",
                elapsed.as_secs_f64(),
                p.known_peers
            ),
            TorrentState::Metadata => "Reading the torrent…".to_owned(),
            TorrentState::Checking => format!(
                "Checking pieces already on disk… {}/{}",
                human(p.downloaded as f64),
                human(p.total as f64)
            ),
            TorrentState::Downloading | TorrentState::Paused => {
                let frac = p.downloaded as f64 / p.total.max(1) as f64;
                let eta = if p.download_speed > 0 {
                    format!(
                        "{:>4.0}s",
                        p.total.saturating_sub(p.downloaded) as f64 / p.download_speed as f64
                    )
                } else {
                    "   ?".into()
                };
                format!(
                    "[{:<30}] {:>6.1}% {}/{} down {}/s up {}/s ETA {eta} {peers}",
                    "#".repeat((frac * 30.0) as usize),
                    frac * 100.0,
                    human(p.downloaded as f64),
                    human(p.total as f64),
                    human(p.download_speed as f64),
                    human(p.upload_speed as f64),
                )
            }
            TorrentState::Seeding => format!(
                "Seeding (Ctrl+C to stop): uploaded {} ratio {:.2} up {}/s {peers}",
                human(p.uploaded as f64),
                p.uploaded as f64 / p.total.max(1) as f64,
                human(p.upload_speed as f64),
            ),
        };
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "\r\x1b[K{line}");
        let _ = err.flush();
    }
}

/// File numbers as `--list-files` shows them (from 1).
#[derive(Clone, Debug)]
#[cfg_attr(not(feature = "torrent"), allow(dead_code))]
pub struct FileList(pub Vec<usize>);

/// "1,3,5-7" → [1, 3, 5, 6, 7].
pub fn parse_files(s: &str) -> Result<FileList, String> {
    let bad = || format!("use file numbers from --list-files, like 1,3,5-7 (got {s:?})");
    let mut out = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let a: usize = a.trim().parse().map_err(|_| bad())?;
        let b: usize = b.trim().parse().map_err(|_| bad())?;
        if a == 0 || b < a || b - a > 1_000_000 {
            return Err(bad());
        }
        out.extend(a..=b);
    }
    out.sort_unstable();
    out.dedup();
    if out.is_empty() {
        return Err(bad());
    }
    Ok(FileList(out))
}

/// "500K", "2M", "1.5MiB", "800000" → bytes per second.
pub fn parse_rate(s: &str) -> Result<u32, String> {
    let bad = || format!("use a speed like 500K or 2M (bytes per second), got {s:?}");
    let t = s.trim().trim_end_matches("/s");
    let t = t
        .strip_suffix("iB")
        .or_else(|| t.strip_suffix('B'))
        .unwrap_or(t);
    let (num, mult) = match t.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => {
            let mult = match c.to_ascii_uppercase() {
                'K' => 1024.0,
                'M' => 1024.0 * 1024.0,
                'G' => 1024.0 * 1024.0 * 1024.0,
                _ => return Err(bad()),
            };
            (&t[..i], mult)
        }
        _ => (t, 1.0),
    };
    let n: f64 = num.trim().parse().map_err(|_| bad())?;
    let bytes = n * mult;
    if !(1.0..=u32::MAX as f64).contains(&bytes) {
        return Err(bad());
    }
    Ok(bytes as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_lists() {
        assert_eq!(parse_files("1,3,5-7").unwrap().0, vec![1, 3, 5, 6, 7]);
        assert_eq!(parse_files("2, 2,1").unwrap().0, vec![1, 2]);
        assert!(parse_files("0").is_err());
        assert!(parse_files("3-1").is_err());
        assert!(parse_files("x").is_err());
        assert!(parse_files("").is_err());
    }

    #[test]
    fn rates() {
        assert_eq!(parse_rate("800000").unwrap(), 800_000);
        assert_eq!(parse_rate("500K").unwrap(), 512_000);
        assert_eq!(parse_rate("2M").unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_rate("1.5MiB").unwrap(), 1_572_864);
        assert_eq!(parse_rate("2MB/s").unwrap(), 2 * 1024 * 1024);
        assert!(parse_rate("0").is_err());
        assert!(parse_rate("fast").is_err());
        assert!(parse_rate("5X").is_err());
    }
}
