//! Seed a file or folder on localhost, for trying `relay` with torrents offline.
//!
//! ```text
//! cargo run -p relay-engine --example seed -- PATH [WORK_DIR]
//! ```
//!
//! Writes `seed.torrent` into WORK_DIR (default: the current folder), prints
//! the address to pass to `relay --peer` and a magnet link, then seeds until
//! Ctrl+C. Only talks to localhost: no DHT, trackers or discovery.
//! `SEED_TRACKERS` (comma-separated URLs) are written into the torrent, as
//! any real torrent has them; they are never contacted.

use librqbit::{CreateTorrentOptions, ListenerOptions, Session, SessionOptions};
use std::net::Ipv4Addr;
use std::path::PathBuf;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = PathBuf::from(
        args.next()
            .ok_or_else(|| anyhow::anyhow!("usage: seed PATH [WORK_DIR]"))?,
    );
    let work = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let session = Session::new_with_opts(
        work.join(".seed-session"),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions {
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                ipv4_only: true,
                ..Default::default()
            }),
            ipv4_only: true,
            ..Default::default()
        },
    )
    .await?;
    let (created, handle) = session
        .create_and_serve_torrent(
            &path,
            CreateTorrentOptions {
                name: None,
                trackers: std::env::var("SEED_TRACKERS")
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .collect(),
                piece_length: None,
            },
        )
        .await?;
    handle.wait_until_completed().await?;
    let torrent = work.join("seed.torrent");
    std::fs::write(&torrent, created.as_bytes()?)?;
    let addr = session
        .listen_addr()
        .ok_or_else(|| anyhow::anyhow!("not listening"))?;
    println!("torrent: {}", torrent.display());
    println!("peer:    {addr}");
    println!(
        "magnet:  magnet:?xt=urn:btih:{}",
        created.info_hash().as_string()
    );
    println!("Seeding until Ctrl+C");
    tokio::signal::ctrl_c().await?;
    Ok(())
}
