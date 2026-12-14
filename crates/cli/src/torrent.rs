//! Torrent downloads: magnet links, `.torrent` files and URLs, info hashes.

#[cfg(feature = "torrent")]
pub use download::run;

#[cfg(feature = "torrent")]
mod download {
    use crate::ui::{self, paint, Part, BOLD, DIM};
    use crate::Args;
    use relay_engine::{
        download_torrent, torrent_info, TorrentInfo, TorrentOptions, TorrentOutcome,
        TorrentProgress, TorrentState,
    };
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
            download_limit: args.down_limit.or(args.limit),
            proxy: args.proxy.clone(),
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
                ui::note("Getting the file list from peers…");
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
            let mut view = View::new(magnet);
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            while !job.is_finished() {
                tick.tick().await;
                let p = rx.borrow().clone();
                view.show(&p);
            }
            ui::end_status();
        }

        match job.await?? {
            TorrentOutcome::Completed(s) => {
                if !quiet {
                    let name = s.info.name.as_deref().unwrap_or("the torrent");
                    anstream::println!(
                        "{} Done: {}, {} in {} ({})",
                        ui::ok_mark(),
                        paint(BOLD, name),
                        ui::size(s.transferred),
                        ui::took(s.elapsed),
                        ui::speed(s.transferred as f64 / s.elapsed.as_secs_f64().max(1e-9)),
                    );
                    anstream::println!("  {} Every piece matched its hash", ui::ok_mark());
                    let on_disk = s.size.saturating_sub(s.transferred);
                    if on_disk > 0 {
                        anstream::println!(
                            "  {}",
                            paint(DIM, format!("{} was already on disk", ui::size(on_disk)))
                        );
                    }
                    anstream::println!(
                        "  Saved {} {} in {}",
                        s.files.len(),
                        if s.files.len() == 1 { "file" } else { "files" },
                        s.info.folder.display()
                    );
                    if s.seeded || s.uploaded > 0 {
                        anstream::println!(
                            "  {}",
                            paint(
                                DIM,
                                format!(
                                    "Uploaded {} (ratio {:.2})",
                                    ui::size(s.uploaded),
                                    s.uploaded as f64 / s.size.max(1) as f64
                                )
                            )
                        );
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
            TorrentOutcome::Paused => {
                ui::note("Paused. Run the same command again to resume.");
                Ok(ExitCode::from(130))
            }
        }
    }

    fn print_files(info: &TorrentInfo) {
        let count = info.files.len();
        anstream::println!(
            "{}  {}",
            paint(BOLD, info.name.as_deref().unwrap_or("(no name)")),
            paint(
                DIM,
                format!(
                    "{count} {}, {}",
                    if count == 1 { "file" } else { "files" },
                    ui::size(info.size())
                )
            )
        );
        anstream::println!("{}", paint(DIM, format!("Info hash: {}", info.info_hash)));
        anstream::println!(
            "{}",
            paint(DIM, format!("Saves to: {}", info.folder.display()))
        );
        for f in &info.files {
            anstream::println!(
                "{}  {:>10}  {}",
                paint(BOLD, format!("{:>5}", f.index + 1)),
                ui::size(f.size),
                f.path.display()
            );
        }
        anstream::println!(
            "{}",
            paint(DIM, "Pick files with --files, e.g. --files 1,3-5")
        );
    }

    /// "1 peer", "3 peers".
    fn count(n: u32, one: &str, many: &str) -> String {
        format!("{n} {}", if n == 1 { one } else { many })
    }

    /// The status line of a torrent.
    struct View {
        magnet: bool,
        look: ui::Look,
        started: Instant,
        named: bool,
        state: Option<TorrentState>,
        milestones: ui::Milestones,
    }

    impl View {
        fn new(magnet: bool) -> View {
            View {
                magnet,
                look: ui::Look::stderr(),
                started: Instant::now(),
                named: false,
                state: None,
                milestones: ui::Milestones::new(),
            }
        }

        fn show(&mut self, p: &TorrentProgress) {
            let name = p.name.as_deref().unwrap_or("torrent");
            if !self.named && p.state != TorrentState::Metadata {
                self.named = true;
                ui::note(format!(
                    "Downloading {} ({}) over BitTorrent",
                    paint(BOLD, name),
                    ui::size(p.total)
                ));
            }
            if self.state != Some(p.state) {
                // Each stage gets its own lines in a log.
                self.state = Some(p.state);
                self.milestones = ui::Milestones::new();
                if !ui::live() && p.state == TorrentState::Seeding {
                    ui::note(
                        "Seeding: sharing the download until the ratio is reached (Ctrl+C to stop)",
                    );
                }
            }
            let (down, up) = ui::arrows();
            let mut peers = count(p.peers, "peer", "peers");
            if p.seeders > 0 {
                peers += &format!(" ({})", count(p.seeders, "seed", "seeds"));
            }
            let frac = p.downloaded as f64 / p.total.max(1) as f64;
            let pct = ui::steady(format!("{:.0}%", (frac * 100.0).floor()), 4, true);
            let widest = ui::sizes(p.total, p.total).chars().count();
            let sizes = ui::steady(ui::sizes(p.downloaded, p.total), widest, true);
            let (line, log, due_frac) = match p.state {
                TorrentState::Metadata => {
                    let text = if self.magnet {
                        format!(
                            "Getting the torrent's details from peers… {}, {} {} found",
                            ui::duration(self.started.elapsed()),
                            p.known_peers,
                            if p.known_peers == 1 { "peer" } else { "peers" }
                        )
                    } else {
                        "Reading the torrent…".to_owned()
                    };
                    (text.clone(), text, None)
                }
                TorrentState::Checking => {
                    let parts = vec![
                        Part::new(9, paint(DIM, "checking what's on disk")),
                        Part::new(8, paint(BOLD, pct)),
                        Part::new(6, sizes),
                    ];
                    let log = ui::fit(name, None, parts.clone(), 200, self.look);
                    (
                        ui::fit(name, Some(frac), parts, ui::width(), self.look),
                        log,
                        Some(frac),
                    )
                }
                TorrentState::Downloading | TorrentState::Paused => {
                    let speed = p.download_speed as f64;
                    let left = ui::left(p.total.saturating_sub(p.downloaded), speed);
                    let up_speed = ui::steady(ui::speed(p.upload_speed as f64), 11, true);
                    let parts = vec![
                        Part::new(9, paint(BOLD, pct)),
                        Part::new(6, sizes),
                        Part::new(
                            8,
                            format!("{down} {}", ui::steady(ui::speed(speed), 11, true)),
                        ),
                        Part::new(7, ui::steady(left, 12, false)),
                        Part::new(3, paint(DIM, format!("{up} {up_speed}"))),
                        Part::new(2, paint(DIM, peers)),
                    ];
                    let log = ui::fit(name, None, parts.clone(), 200, self.look);
                    (
                        ui::fit(name, Some(frac), parts, ui::width(), self.look),
                        log,
                        Some(frac),
                    )
                }
                TorrentState::Seeding => {
                    let parts = vec![
                        Part::new(9, paint(ui::GOOD, "seeding")),
                        Part::new(8, format!("{up} {}", ui::speed(p.upload_speed as f64))),
                        Part::new(
                            7,
                            format!(
                                "uploaded {} (ratio {:.2})",
                                ui::size(p.uploaded),
                                p.uploaded as f64 / p.total.max(1) as f64
                            ),
                        ),
                        Part::new(3, paint(DIM, peers)),
                        Part::new(2, paint(DIM, "Ctrl+C to stop")),
                    ];
                    let log = ui::fit(name, None, parts.clone(), 200, self.look);
                    (
                        ui::fit(name, None, parts, ui::width(), self.look),
                        log,
                        None,
                    )
                }
            };
            if ui::live() {
                ui::status(&line);
            } else if self.milestones.due(due_frac) {
                ui::note(log);
            }
        }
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
