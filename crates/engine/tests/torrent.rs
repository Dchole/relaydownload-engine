//! BitTorrent, offline: a seeder on localhost serves files to the engine.

#![cfg(feature = "torrent")]

mod common;

use common::test_data;
use librqbit::{CreateTorrentOptions, ListenerOptions, Session, SessionOptions};
use relay_engine::{
    download_torrent, torrent_info, TorrentOptions, TorrentOutcome, TorrentProgress,
};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("relay-torrent-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A session that only talks to localhost: no DHT, trackers or discovery.
fn local_session_options() -> SessionOptions {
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
    }
}

struct Seeder {
    _session: Arc<Session>,
    addr: SocketAddr,
    torrent_file: PathBuf,
    info_hash: String,
}

/// Create a torrent of `path` (a file or folder) and seed it.
async fn seed(path: &Path, work: &Path) -> Seeder {
    seed_with(path, work, vec![]).await
}

async fn seed_with(path: &Path, work: &Path, trackers: Vec<String>) -> Seeder {
    let session = Session::new_with_opts(work.join("seeder"), local_session_options())
        .await
        .unwrap();
    let (created, handle) = session
        .create_and_serve_torrent(
            path,
            CreateTorrentOptions {
                name: None,
                trackers,
                piece_length: Some(64 * 1024),
            },
        )
        .await
        .unwrap();
    handle.wait_until_completed().await.unwrap(); // checked and ready to serve
    let torrent_file = work.join("test.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();
    Seeder {
        addr: session.listen_addr().expect("listening"),
        info_hash: created.info_hash().as_string(),
        torrent_file,
        _session: session,
    }
}

fn leecher(out_dir: PathBuf, seeder: &Seeder) -> TorrentOptions {
    TorrentOptions {
        out_dir,
        listen_ip: Some(Ipv4Addr::LOCALHOST.into()),
        upnp: false,
        dht: false,
        trackers: false,
        local_discovery: false,
        peers: vec![seeder.addr],
        ..TorrentOptions::default()
    }
}

async fn fetch(source: &str, opts: &TorrentOptions) -> TorrentOutcome {
    let (tx, _rx) = watch::channel(TorrentProgress::default());
    tokio::time::timeout(
        Duration::from_secs(60),
        download_torrent(source, opts, CancellationToken::new(), tx),
    )
    .await
    .expect("download timed out")
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_from_a_torrent_file() {
    let work = temp_dir("file");
    let data = test_data(3 << 20, 31);
    let src = work.join("source").join("movie.bin");
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    std::fs::write(&src, &data).unwrap();
    let seeder = seed(&src, &work).await;

    let out = work.join("out");
    let opts = leecher(out.clone(), &seeder);
    let TorrentOutcome::Completed(s) = fetch(seeder.torrent_file.to_str().unwrap(), &opts).await
    else {
        panic!("not completed")
    };
    assert_eq!(s.files, [out.join("movie.bin")]);
    assert_eq!(std::fs::read(out.join("movie.bin")).unwrap(), data);
    assert_eq!(s.info.size(), data.len() as u64);
    assert!(!s.seeded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_from_a_magnet_link() {
    let work = temp_dir("magnet");
    let data = test_data(1 << 20, 32);
    let src = work.join("source").join("song.bin");
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    std::fs::write(&src, &data).unwrap();
    let seeder = seed(&src, &work).await;

    let out = work.join("out");
    let magnet = format!("magnet:?xt=urn:btih:{}", seeder.info_hash);
    let outcome = fetch(&magnet, &leecher(out.clone(), &seeder)).await;
    assert!(matches!(outcome, TorrentOutcome::Completed(_)));
    assert_eq!(std::fs::read(out.join("song.bin")).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lists_files_and_downloads_only_the_chosen_ones() {
    let work = temp_dir("select");
    let album = work.join("source").join("album");
    std::fs::create_dir_all(album.join("extras")).unwrap();
    let one = test_data(700_000, 33);
    let two = test_data(900_000, 34);
    std::fs::write(album.join("one.bin"), &one).unwrap();
    std::fs::write(album.join("two.bin"), &two).unwrap();
    std::fs::write(album.join("extras").join("notes.txt"), b"hello").unwrap();
    let seeder = seed(&album, &work).await;

    let out = work.join("out");
    let mut opts = leecher(out.clone(), &seeder);
    let source = seeder.torrent_file.to_str().unwrap();
    let info = torrent_info(source, &opts, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(info.name.as_deref(), Some("album"));
    assert_eq!(info.folder, out.join("album"));
    let mut names: Vec<_> = info.files.iter().map(|f| f.path.clone()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            PathBuf::from("extras").join("notes.txt"),
            PathBuf::from("one.bin"),
            PathBuf::from("two.bin")
        ]
    );
    let two_index = info
        .files
        .iter()
        .find(|f| f.path == Path::new("two.bin"))
        .unwrap()
        .index;

    opts.only_files = Some(vec![two_index]);
    let TorrentOutcome::Completed(s) = fetch(source, &opts).await else {
        panic!("not completed")
    };
    assert_eq!(s.files, [out.join("album").join("two.bin")]);
    assert_eq!(
        std::fs::read(out.join("album").join("two.bin")).unwrap(),
        two
    );
    // Files not chosen get the edges of shared pieces while downloading;
    // they are removed afterwards, with folders left empty.
    assert!(!out.join("album").join("one.bin").exists());
    assert!(!out.join("album").join("extras").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn details_peers_and_choosing_more_files_while_it_runs() {
    let work = temp_dir("details");
    let album = work.join("source").join("album");
    std::fs::create_dir_all(&album).unwrap();
    let one = test_data(1 << 20, 36);
    let two = test_data(2 << 20, 37);
    std::fs::write(album.join("one.bin"), &one).unwrap();
    std::fs::write(album.join("two.bin"), &two).unwrap();
    let tracker = "http://tracker.invalid/announce".to_owned();
    let seeder = seed_with(&album, &work, vec![tracker.clone()]).await;

    let out = work.join("out");
    let mut opts = leecher(out.clone(), &seeder);
    let source = seeder.torrent_file.to_str().unwrap().to_owned();
    let info = torrent_info(&source, &opts, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(info.piece_size, 64 * 1024);
    assert_eq!(info.pieces as u64, (3u64 << 20).div_ceil(64 * 1024));
    assert_eq!(info.trackers, [tracker]);
    assert!(!info.private);
    let index = |name: &str| {
        info.files
            .iter()
            .find(|f| f.path == Path::new(name))
            .unwrap()
            .index
    };
    let (one_i, two_i) = (index("one.bin"), index("two.bin"));

    // Only two.bin, slowly, so there's time to look and change the choice.
    opts.only_files = Some(vec![two_i]);
    opts.download_limit = Some(1 << 20);
    let (choose, choice) = watch::channel(None);
    opts.file_choice = Some(choice);
    let (tx, mut rx) = watch::channel(TorrentProgress::default());
    let task = tokio::spawn({
        let (source, opts) = (source.clone(), opts.clone());
        async move { download_torrent(&source, &opts, CancellationToken::new(), tx).await }
    });

    // The seeder shows up in the peer list, with what came from it.
    let seen = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            rx.changed().await.unwrap();
            let p = rx.borrow().clone();
            if let Some(peer) = p.peer_list.iter().find(|p| p.addr == seeder.addr) {
                if peer.downloaded > 0 && p.file_progress.get(two_i).is_some_and(|&b| b > 0) {
                    break (peer.clone(), p);
                }
            }
        }
    })
    .await
    .expect("no peer details");
    let (peer, p) = seen;
    assert!(peer.connection.is_some());
    assert_eq!(p.file_progress[one_i], 0);

    // Now both files.
    choose.send(Some(vec![one_i, two_i])).unwrap();
    let TorrentOutcome::Completed(s) = tokio::time::timeout(Duration::from_secs(60), task)
        .await
        .expect("download timed out")
        .unwrap()
        .unwrap()
    else {
        panic!("not completed")
    };
    assert_eq!(s.size, 3 << 20);
    assert_eq!(
        std::fs::read(out.join("album").join("one.bin")).unwrap(),
        one
    );
    assert_eq!(
        std::fs::read(out.join("album").join("two.bin")).unwrap(),
        two
    );
    let last = rx.borrow().clone();
    assert_eq!(last.file_progress[one_i], one.len() as u64);
    assert_eq!(last.file_progress[two_i], two.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_and_resume() {
    let work = temp_dir("resume");
    let data = test_data(4 << 20, 35);
    let src = work.join("source").join("big.bin");
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    std::fs::write(&src, &data).unwrap();
    let seeder = seed(&src, &work).await;
    let out = work.join("out");
    let source = seeder.torrent_file.to_str().unwrap().to_owned();

    // Slowly, then pause part way.
    let mut slow = leecher(out.clone(), &seeder);
    slow.download_limit = Some(1 << 20);
    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    let (tx, rx) = watch::channel(TorrentProgress::default());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        stopper.cancel();
    });
    let first = download_torrent(&source, &slow, cancel, tx).await.unwrap();
    assert!(matches!(first, TorrentOutcome::Paused));
    let had = rx.borrow().downloaded;
    assert!(had > 0 && had < data.len() as u64, "paused at {had}");

    let TorrentOutcome::Completed(s) = fetch(&source, &leecher(out.clone(), &seeder)).await else {
        panic!("not completed")
    };
    assert!(
        s.transferred < data.len() as u64,
        "fetched everything again: {}",
        s.transferred
    );
    assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refuses_file_names_unsafe_on_windows() {
    // A hand-made single-file torrent named "CON", a reserved device on Windows.
    let mut t = b"d4:infod6:lengthi3e4:name3:CON12:piece lengthi16384e6:pieces20:".to_vec();
    t.extend_from_slice(&[7u8; 20]);
    t.extend_from_slice(b"ee");
    let work = temp_dir("unsafe");
    let file = work.join("bad.torrent");
    std::fs::write(&file, t).unwrap();
    let opts = TorrentOptions {
        out_dir: work.join("out"),
        listen_ip: Some(Ipv4Addr::LOCALHOST.into()),
        upnp: false,
        dht: false,
        trackers: false,
        local_discovery: false,
        ..TorrentOptions::default()
    };
    let err = torrent_info(file.to_str().unwrap(), &opts, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unsafe file name"), "{err}");
}
