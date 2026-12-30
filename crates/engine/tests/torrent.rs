//! BitTorrent, offline: a seeder on localhost serves files to the engine.

#![cfg(feature = "torrent")]

mod common;

use common::{serve, test_data, ServerOptions};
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

/// `seeder`'s torrent with a web seed added.
fn with_web_seed(seeder: &Seeder, url: &str, work: &Path) -> String {
    let mut t = std::fs::read(&seeder.torrent_file).unwrap();
    assert_eq!(t.pop(), Some(b'e'));
    t.extend(format!("8:url-list{}:{url}e", url.len()).into_bytes());
    let file = work.join("web.torrent");
    std::fs::write(&file, t).unwrap();
    file.to_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_from_a_web_seed_alone() {
    let work = temp_dir("web");
    let data = test_data((5 << 20) + 777, 41);
    let src = work.join("source").join("web.bin");
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    std::fs::write(&src, &data).unwrap();
    let seeder = seed(&src, &work).await;
    let server = serve(Arc::new(data.clone()), ServerOptions::default()).await;

    let out = work.join("out");
    let mut opts = leecher(out.clone(), &seeder);
    opts.peers.clear();
    let source = with_web_seed(&seeder, &server.url, &work);
    let TorrentOutcome::Completed(s) = fetch(&source, &opts).await else {
        panic!("not completed")
    };
    assert_eq!(std::fs::read(out.join("web.bin")).unwrap(), data);
    assert_eq!(s.transferred, data.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_file_on_a_web_seed_does_no_harm() {
    let work = temp_dir("web-changed");
    let data = test_data(2 << 20, 42);
    let src = work.join("source").join("web.bin");
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    std::fs::write(&src, &data).unwrap();
    let seeder = seed(&src, &work).await;
    let mut changed = data.clone();
    changed[700_000] ^= 1;
    let server = serve(Arc::new(changed), ServerOptions::default()).await;

    // The piece that differs has to come from the peer.
    let out = work.join("out");
    let source = with_web_seed(&seeder, &server.url, &work);
    let TorrentOutcome::Completed(_) = fetch(&source, &leecher(out.clone(), &seeder)).await else {
        panic!("not completed")
    };
    assert_eq!(std::fs::read(out.join("web.bin")).unwrap(), data);
}

/// Seeds keep new peers waiting, in silence, and can stop serving in the
/// middle of a piece. Neither is a reason to hang up, nor to download what
/// has arrived again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waits_for_a_seed_that_keeps_it_queued() {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let work = temp_dir("queued");
    let data = Arc::new(test_data(256 * 1024, 43));
    let src = work.join("source").join("queued.bin");
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    std::fs::write(&src, data.as_slice()).unwrap();
    let mut seeder = seed(&src, &work).await;

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    seeder.addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let sent: Arc<Mutex<HashMap<(u32, u32), u32>>> = Default::default();
    let (conns, log, content) = (connections.clone(), sent.clone(), data.clone());
    let peer = tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            // Asking for the metadata isn't needed: there's a torrent file.
            conns.fetch_add(1, Ordering::SeqCst);
            let mut hello = [0u8; 68];
            s.read_exact(&mut hello).await.unwrap();
            hello[20..28].fill(0); // no extensions
            hello[48..68].copy_from_slice(b"-XX0001-abcdefghijkl");
            s.write_all(&hello).await.unwrap();
            // It has all 4 pieces.
            s.write_all(&[0, 0, 0, 2, 5, 0xf0]).await.unwrap();
            tokio::time::sleep(Duration::from_secs(12)).await;
            s.write_all(&[0, 0, 0, 1, 1]).await.unwrap(); // unchoke

            let mut served = 0;
            let mut len = [0u8; 4];
            while s.read_exact(&mut len).await.is_ok() {
                let mut msg = vec![0u8; u32::from_be_bytes(len) as usize];
                s.read_exact(&mut msg).await.unwrap();
                if msg.first() != Some(&6) {
                    continue;
                }
                let field = |i: usize| u32::from_be_bytes(msg[i..i + 4].try_into().unwrap());
                let (index, begin, size) = (field(1), field(5), field(9));
                if served == 6 {
                    // In the middle of the second piece: choke, forget the
                    // other requests, and go on a little later.
                    served += 1;
                    s.write_all(&[0, 0, 0, 1, 0]).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let mut dropped = [0u8; 4096];
                    let _ = s.try_read(&mut dropped);
                    s.write_all(&[0, 0, 0, 1, 1]).await.unwrap();
                    continue;
                }
                served += 1;
                *log.lock().unwrap().entry((index, begin)).or_default() += 1;
                let at = (index * 64 * 1024 + begin) as usize;
                let mut reply = (9 + size).to_be_bytes().to_vec();
                reply.push(7);
                reply.extend(index.to_be_bytes());
                reply.extend(begin.to_be_bytes());
                reply.extend(&content[at..at + size as usize]);
                s.write_all(&reply).await.unwrap();
            }
        }
    });

    let out = work.join("out");
    let source = seeder.torrent_file.to_str().unwrap();
    let started = std::time::Instant::now();
    let TorrentOutcome::Completed(_) = fetch(source, &leecher(out.clone(), &seeder)).await else {
        panic!("not completed")
    };
    peer.abort();
    // Requests lost to the choke are only noticed after 30 s if it's ignored.
    let took = started.elapsed();
    assert!(took < Duration::from_secs(25), "took {took:?}");
    assert_eq!(std::fs::read(out.join("queued.bin")).unwrap(), *data);
    assert_eq!(connections.load(Ordering::SeqCst), 1, "hung up on the seed");
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 16);
    assert!(sent.values().all(|&n| n == 1), "asked again: {sent:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_file_can_be_read_while_it_downloads() {
    let work = temp_dir("early");
    let data = test_data(12 << 20, 81);
    let src = work.join("source").join("film.mkv");
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    std::fs::write(&src, &data).unwrap();
    let seeder = seed(&src, &work).await;
    let early = relay_engine::Early::new();
    let opts = TorrentOptions {
        early: Some(early.clone()),
        download_limit: Some(3 << 20), // 4 s
        ..leecher(work.join("out"), &seeder)
    };
    let torrent = seeder.torrent_file.to_str().unwrap().to_owned();
    let all = tokio::spawn(async move { fetch(&torrent, &opts).await });
    let mut r = loop {
        if let Some(Ok(r)) = early.read_from(0, 9 << 20).await {
            break r;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let from = std::time::Instant::now();
    let mut got = Vec::new();
    while got.len() < 1 << 20 {
        got.extend(r.next(1 << 18).await.unwrap());
    }
    assert_eq!(got, data[9 << 20..][..got.len()]);
    let took = from.elapsed();
    assert!(took < Duration::from_secs(2), "it took {took:?}");
    assert!(!all.is_finished(), "it had finished already");
    all.await.unwrap();
}
