//! Checksums: damaged pieces are found and fetched again; a bad whole file
//! fails the download.

mod common;

use common::{serve, test_data, ServerOptions};
use relay_engine::{
    build_client, download, probe, Algorithm, Checksum, Checksums, Error, Options, Outcome, Pieces,
    Progress, Target,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const PIECE: u64 = 256 * 1024;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("relay-verify-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn digest(algorithm: Algorithm, data: &[u8]) -> Vec<u8> {
    let mut h = algorithm.hasher();
    h.update(data);
    h.finalize()
}

fn pieces_of(data: &[u8]) -> Pieces {
    Pieces {
        algorithm: Algorithm::Sha256,
        length: PIECE,
        digests: data
            .chunks(PIECE as usize)
            .map(|c| digest(Algorithm::Sha256, c))
            .collect(),
    }
}

fn whole_of(data: &[u8]) -> Checksum {
    Checksum {
        algorithm: Algorithm::Sha256,
        digest: digest(Algorithm::Sha256, data),
    }
}

fn options(connections: usize) -> Options {
    Options {
        connections,
        auto_connections: false,
        min_split: 64 * 1024,
        read_timeout: Duration::from_secs(5),
        checkpoint_every: Duration::from_millis(100),
        ..Options::default()
    }
}

async fn fetch(
    url: &str,
    out: &Path,
    checksums: Checksums,
    cancel: CancellationToken,
) -> relay_engine::Result<Outcome> {
    let client = build_client(Duration::from_secs(5)).unwrap();
    let mut target = Target::new(probe(&client, url).await.unwrap());
    target.checksums = checksums;
    let (tx, _rx) = watch::channel(Progress::default());
    download(&client, &target, out, &options(4), cancel, tx).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_pieces_are_fetched_again() {
    // Usually 2 pieces. It can be fewer: a response carrying the bad byte may
    // be cut short, its tail handed to another connection, before that byte
    // is written. If that happens to both, there was nothing to repair.
    for _ in 0..10 {
        let repaired = damaged_pieces_repaired().await;
        assert!(repaired <= 2, "{repaired} pieces repaired");
        if repaired > 0 {
            return;
        }
    }
    panic!("no damage was ever repaired");
}

async fn damaged_pieces_repaired() -> usize {
    let data = Arc::new(test_data(4 << 20, 11));
    let bad_byte = 1_500_000;
    let srv = serve(
        data.clone(),
        ServerOptions {
            corrupt: Some((bad_byte, 2)),
            ..Default::default()
        },
    )
    .await;
    let dir = temp_dir("repair");
    let out = dir.join("out.bin");
    let checksums = Checksums {
        whole: Some(whole_of(&data)),
        pieces: Some(pieces_of(&data)),
    };

    let outcome = fetch(&srv.url, &out, checksums, CancellationToken::new())
        .await
        .unwrap();
    let Outcome::Completed(summary) = outcome else {
        panic!("expected completion, got {outcome:?}")
    };
    assert!(summary.verified);
    let repaired = summary.pieces_repaired;
    // Only the damaged piece was fetched again, not the file.
    assert_eq!(
        summary.transferred,
        data.len() as u64 + repaired as u64 * PIECE
    );
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    assert!(!dir.join("out.bin.dmstate").exists());
    repaired
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gives_up_on_a_piece_that_keeps_failing() {
    let data = Arc::new(test_data(2 << 20, 12));
    let bad_byte = 600_000; // in piece 2
    let srv = serve(
        data.clone(),
        ServerOptions {
            corrupt: Some((bad_byte, usize::MAX)),
            ..Default::default()
        },
    )
    .await;
    let out = temp_dir("hopeless").join("out.bin");
    let checksums = Checksums {
        whole: None,
        pieces: Some(pieces_of(&data)),
    };
    let err = fetch(&srv.url, &out, checksums, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::PieceKeepsFailing {
                index: 2,
                attempts: 6
            }
        ),
        "got {err:?}"
    );
    assert!(!out.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_whole_file_checksum_fails_the_download() {
    let data = Arc::new(test_data(1 << 20, 13));
    let srv = serve(data.clone(), ServerOptions::default()).await;
    let dir = temp_dir("whole");
    let out = dir.join("out.bin");
    let mut wrong = whole_of(&data);
    wrong.digest[0] ^= 1;
    let checksums = Checksums {
        whole: Some(wrong),
        pieces: None,
    };
    let err = fetch(&srv.url, &out, checksums, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ChecksumMismatch(_)), "got {err:?}");
    assert!(!out.exists());
    assert!(!dir.join("out.bin.part").exists(), "bad data left behind");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_stream_checks_hashes_too() {
    let data = Arc::new(test_data(600_000, 14));
    let no_ranges = ServerOptions {
        no_ranges: true,
        ..Default::default()
    };
    let srv = serve(data.clone(), no_ranges.clone()).await;
    let dir = temp_dir("single");
    let good = Checksums {
        whole: Some(whole_of(&data)),
        pieces: Some(pieces_of(&data)),
    };
    let outcome = fetch(
        &srv.url,
        &dir.join("good.bin"),
        good.clone(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, Outcome::Completed(ref s) if s.verified && !s.segmented));

    let bad = serve(
        data.clone(),
        ServerOptions {
            corrupt: Some((300_000, 1)),
            ..no_ranges
        },
    )
    .await;
    let err = fetch(
        &bad.url,
        &dir.join("bad.bin"),
        good,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::ChecksumMismatch(_)), "got {err:?}");
    assert!(!dir.join("bad.bin").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_checks_pieces_already_on_disk() {
    // The first session runs without hashes, then the file on disk gets
    // damaged; the resumed session has hashes and must catch it.
    let data = Arc::new(test_data(4 << 20, 15));
    let srv = serve(
        data.clone(),
        ServerOptions {
            rate: Some(1 << 20),
            ..Default::default()
        },
    )
    .await;
    let dir = temp_dir("resume");
    let out = dir.join("out.bin");

    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        stopper.cancel();
    });
    let first = fetch(&srv.url, &out, Checksums::default(), cancel)
        .await
        .unwrap();
    assert!(
        matches!(first, Outcome::Paused { resumable: true }),
        "got {first:?}"
    );

    // Damage the first byte of the file, which the first connection fetched
    // straight away.
    let part = dir.join("out.bin.part");
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("out.bin.dmstate")).unwrap()).unwrap();
    let missing: Vec<(u64, u64)> = serde_json::from_value(state["segments"].clone()).unwrap();
    assert!(
        missing.iter().all(|&(p, _)| p >= PIECE),
        "piece 0 should be on disk: {missing:?}"
    );
    let mut bytes = std::fs::read(&part).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&part, bytes).unwrap();

    let checksums = Checksums {
        whole: Some(whole_of(&data)),
        pieces: Some(pieces_of(&data)),
    };
    let second = fetch(&srv.url, &out, checksums, CancellationToken::new())
        .await
        .unwrap();
    let Outcome::Completed(summary) = second else {
        panic!("expected completion, got {second:?}")
    };
    assert_eq!(summary.pieces_repaired, 1);
    assert!(summary.resumed_from > 0);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
}
