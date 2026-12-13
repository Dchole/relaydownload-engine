//! A torrent job, seeded from a local librqbit session.

#![cfg(feature = "torrent")]

use dm_manager::{AddRequest, Manager, Settings, Status};
use librqbit::{CreateTorrentOptions, ListenerOptions, Session, SessionOptions};
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::runtime::Handle;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_a_torrent() {
    let work = std::env::temp_dir().join(format!("dm-manager-torrent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let album = work.join("source").join("album");
    std::fs::create_dir_all(album.join("sub")).unwrap();
    std::fs::write(album.join("one.bin"), vec![1u8; 300_000]).unwrap();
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
    let folder = work.join("downloads").join("album");
    assert_eq!(job.path.as_deref(), Some(folder.as_path()));
    assert_eq!(job.total, Some(500_000));
    let mut files = job.files.clone();
    files.sort();
    assert_eq!(
        files,
        [folder.join("one.bin"), folder.join("sub").join("two.bin")]
    );
    assert_eq!(
        std::fs::read(folder.join("sub").join("two.bin")).unwrap(),
        vec![2u8; 200_000]
    );

    m.remove(id, true);
    assert!(!folder.exists(), "files and their folders are deleted");
}
