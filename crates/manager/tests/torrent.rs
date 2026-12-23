//! A torrent job, seeded from a local librqbit session.

#![cfg(feature = "torrent")]

use librqbit::{CreateTorrentOptions, ListenerOptions, Session, SessionOptions};
use relay_manager::{AddRequest, Manager, Settings, Status, Whereabouts};
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::runtime::Handle;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_a_torrent() {
    let work = std::env::temp_dir().join(format!("relay-manager-torrent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let album = work.join("source").join("album");
    std::fs::create_dir_all(album.join("sub")).unwrap();
    // The largest file is a video: the torrent is sorted into Video.
    std::fs::write(album.join("one.mkv"), vec![1u8; 300_000]).unwrap();
    std::fs::write(album.join("sub").join("two.bin"), vec![2u8; 200_000]).unwrap();

    let seeder = Session::new_with_opts(
        work.join("seeder"),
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
    .await
    .unwrap();
    let (created, handle) = seeder
        .create_and_serve_torrent(
            &album,
            CreateTorrentOptions {
                name: None,
                trackers: vec![],
                piece_length: Some(64 * 1024),
            },
        )
        .await
        .unwrap();
    handle.wait_until_completed().await.unwrap();
    let addr = seeder.listen_addr().unwrap();
    // Point the magnet link at the seeder (x.pe: a peer address).
    let magnet = format!(
        "magnet:?xt=urn:btih:{}&dn=album&x.pe={addr}",
        created.info_hash().as_string()
    );

    let m = Manager::open(
        &work.join("data"),
        work.join("downloads"),
        Handle::current(),
    )
    .unwrap();
    m.set_settings(Settings {
        dht: false,
        upnp: false,
        ..m.settings()
    })
    .unwrap();
    let id = m
        .add(AddRequest {
            sources: vec![magnet],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(m.job(id).unwrap().name.as_deref(), Some("album"));

    // Sharing is on by default: once downloaded, the job keeps seeding.
    assert_eq!(m.settings().seed_ratio, Some(1.0));
    let changes = m.subscribe();
    let wait = |want: Status| {
        let (m, mut changes) = (m.clone(), changes.clone());
        async move {
            tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    let j = m.job(id).unwrap();
                    assert_ne!(j.status, Status::Failed, "{:?}", j.error);
                    if j.status == want {
                        return j;
                    }
                    let _ = changes.changed().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("reaches {want:?}"))
        }
    };
    let seeding = wait(Status::Seeding).await;
    assert_eq!(seeding.downloaded, 500_000);
    // The only peer already has everything, so the ratio is never reached;
    // stopping the sharing completes the job.
    m.pause(id);
    let job = wait(Status::Completed).await;
    let folder = work.join("downloads").join("Video").join("album");
    assert_eq!(job.path.as_deref(), Some(folder.as_path()));
    assert_eq!(job.total, Some(500_000));
    let mut files = job.files.clone();
    files.sort();
    assert_eq!(
        files,
        [folder.join("one.mkv"), folder.join("sub").join("two.bin")]
    );
    assert_eq!(
        std::fs::read(folder.join("sub").join("two.bin")).unwrap(),
        vec![2u8; 200_000]
    );

    m.remove(id, true);
    assert!(!folder.exists(), "files and their folders are deleted");
    assert_eq!(job.dir, work.join("downloads").join("Video"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn choosing_another_file_after_it_finished() {
    let work =
        std::env::temp_dir().join(format!("relay-manager-torrent-more-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let album = work.join("source").join("album");
    std::fs::create_dir_all(&album).unwrap();
    std::fs::write(album.join("a.bin"), vec![1u8; 300_000]).unwrap();
    std::fs::write(album.join("b.bin"), vec![2u8; 200_000]).unwrap();
    let seeder = Session::new_with_opts(
        work.join("seeder"),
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
    .await
    .unwrap();
    let (created, handle) = seeder
        .create_and_serve_torrent(
            &album,
            CreateTorrentOptions {
                name: None,
                trackers: vec![],
                piece_length: Some(64 * 1024),
            },
        )
        .await
        .unwrap();
    handle.wait_until_completed().await.unwrap();
    let addr = seeder.listen_addr().unwrap();
    // A magnet link's trackers are the ones written in it.
    let magnet = format!(
        "magnet:?xt=urn:btih:{}&dn=album&tr=udp%3A%2F%2Ftracker.invalid%3A1337&x.pe={addr}",
        created.info_hash().as_string()
    );

    let m = Manager::open(
        &work.join("data"),
        work.join("downloads"),
        Handle::current(),
    )
    .unwrap();
    m.set_settings(Settings {
        dht: false,
        upnp: false,
        seed_ratio: None,
        ..m.settings()
    })
    .unwrap();
    // Before the torrent has been read, its files can't be chosen.
    let id = m
        .add(AddRequest {
            sources: vec![magnet],
            paused: true,
            ..Default::default()
        })
        .unwrap();
    assert!(m.set_torrent_files(id, Some(vec![0])).is_err());
    m.resume(id);

    let changes = m.subscribe();
    let wait = |want: Status| {
        let (m, mut changes) = (m.clone(), changes.clone());
        async move {
            tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    let j = m.job(id).unwrap();
                    assert_ne!(j.status, Status::Failed, "{:?}", j.error);
                    if j.status == want {
                        return j;
                    }
                    let _ = changes.changed().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("reaches {want:?}"))
        }
    };
    // Everything first; then the details are kept with the job.
    let job = wait(Status::Completed).await;
    let meta = job.torrent.clone().expect("torrent details");
    assert_eq!(meta.files.len(), 2);
    assert!(meta.files.iter().all(|f| f.done == f.size));
    assert_eq!(meta.piece_size, 64 * 1024);
    assert_eq!(meta.trackers, ["udp://tracker.invalid:1337"]);
    let index = |name: &str| {
        meta.files
            .iter()
            .find(|f| f.path.ends_with(name))
            .unwrap()
            .index
    };
    let (a, b) = (index("a.bin"), index("b.bin"));

    // Leaving a file out of a finished torrent changes the size, and keeps
    // the file.
    assert!(m.set_torrent_files(id, Some(vec![])).is_err());
    m.set_torrent_files(id, Some(vec![a])).unwrap();
    let job = m.job(id).unwrap();
    assert_eq!(job.status, Status::Completed);
    assert_eq!(job.total, Some(300_000));
    assert_eq!(job.torrent_files, Some(vec![a]));
    let folder = work.join("downloads").join("album");
    assert!(folder.join("b.bin").exists());

    // Taking it back: everything is there, nothing to fetch.
    m.set_torrent_files(id, Some(vec![a, b])).unwrap();
    let job = m.job(id).unwrap();
    assert_eq!(job.torrent_files, None, "every file chosen is all of them");
    assert_eq!(job.total, Some(500_000));
    assert_eq!(job.status, Status::Completed);

    // A deleted file chosen again is fetched again.
    m.set_torrent_files(id, Some(vec![a])).unwrap();
    std::fs::remove_file(folder.join("b.bin")).unwrap();
    m.set_torrent_files(id, None).unwrap();
    assert_ne!(
        m.job(id).unwrap().status,
        Status::Completed,
        "back in the queue"
    );
    wait(Status::Completed).await;
    assert_eq!(
        std::fs::read(folder.join("b.bin")).unwrap(),
        vec![2u8; 200_000]
    );

    // Its folder is moved by the app, then renamed by the user.
    let shelf = work.join("shelf");
    m.move_file(id, shelf.clone()).await.unwrap();
    assert!(!folder.exists());
    assert_eq!(
        m.job(id).unwrap().torrent.unwrap().folder,
        shelf.join("album")
    );
    std::fs::rename(shelf.join("album"), shelf.join("songs")).unwrap();
    let songs = shelf.join("songs");
    assert_eq!(m.find_file(id), Whereabouts::Moved(songs.clone()));
    let mut files = m.job(id).unwrap().files;
    files.sort();
    assert_eq!(files, [songs.join("a.bin"), songs.join("b.bin")]);

    // Deleted and downloaded again: under the torrent's own name.
    std::fs::remove_dir_all(&songs).unwrap();
    assert_eq!(m.find_file(id), Whereabouts::Gone);
    m.download_again(id);
    let job = wait(Status::Completed).await;
    assert_eq!(job.path, Some(shelf.join("album")));
    let mut files = job.files.clone();
    files.sort();
    let album = shelf.join("album");
    assert_eq!(files, [album.join("a.bin"), album.join("b.bin")]);
    assert!(files.iter().all(|f| f.exists()));
    m.remove(id, true);
    assert!(!album.exists());
}
