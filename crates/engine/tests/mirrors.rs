//! Several sources: choosing them, sharing the work, dropping bad ones,
//! discovering mirrors, and tuning connection counts.

mod common;

use common::{serve, test_data, ServerOptions, TestServer};
use relay_engine::{
    build_client, download, plan, probe, select_sources, Algorithm, Checksums, Event, Options,
    Outcome, Pieces, Progress, Request, Summary, Target,
};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

const PIECE: u64 = 128 * 1024;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("relay-mirrors-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixed(connections: usize) -> Options {
    Options {
        connections,
        auto_connections: false,
        min_split: 64 * 1024,
        read_timeout: Duration::from_secs(5),
        checkpoint_every: Duration::from_millis(100),
        ..Options::default()
    }
}

fn pieces_of(data: &[u8]) -> Pieces {
    Pieces {
        algorithm: Algorithm::Sha256,
        length: PIECE,
        digests: data
            .chunks(PIECE as usize)
            .map(|c| {
                let mut h = Algorithm::Sha256.hasher();
                h.update(c);
                h.finalize()
            })
            .collect(),
    }
}

/// Download from `servers` (the first is the reference) and return the
/// summary and every event.
async fn run(
    name: &str,
    servers: &[&TestServer],
    checksums: Checksums,
    mut opts: Options,
) -> (relay_engine::Result<Outcome>, Vec<Event>, PathBuf) {
    let client = build_client(Duration::from_secs(5)).unwrap();
    let mut target = Target::new(probe(&client, &servers[0].url).await.unwrap());
    target.sources = servers.iter().map(|s| s.url.clone()).collect();
    target.checksums = checksums;
    let (etx, mut erx) = mpsc::unbounded_channel();
    opts.events = Some(etx);
    let out = temp_dir(name).join("out.bin");
    let (tx, _rx) = watch::channel(Progress::default());
    let result = download(&client, &target, &out, &opts, CancellationToken::new(), tx).await;
    drop(opts);
    let mut events = Vec::new();
    while let Ok(e) = erx.try_recv() {
        events.push(e);
    }
    (result, events, out)
}

fn completed(result: relay_engine::Result<Outcome>) -> Summary {
    match result {
        Ok(Outcome::Completed(s)) => s,
        other => panic!("expected completion, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pieces_come_from_every_mirror() {
    let data = Arc::new(test_data(4 << 20, 21));
    let slow = ServerOptions {
        rate: Some(2 << 20),
        ..Default::default()
    };
    let a = serve(data.clone(), slow.clone()).await;
    let b = serve(data.clone(), slow).await;
    let (result, _, out) = run("both", &[&a, &b], Checksums::default(), fixed(2)).await;
    let summary = completed(result);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    assert_eq!(summary.sources.len(), 2);
    for s in &summary.sources {
        assert!(s.downloaded > 512 * 1024, "{} did little: {s:?}", s.url);
    }
    let total: u64 = summary.sources.iter().map(|s| s.downloaded).sum();
    assert_eq!(total, data.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mirrors_serving_something_else_are_rejected() {
    let data = Arc::new(test_data(1 << 20, 22));
    let good = serve(data.clone(), ServerOptions::default()).await;
    let twin = serve(data.clone(), ServerOptions::default()).await;
    let other = serve(Arc::new(test_data(1 << 20, 99)), ServerOptions::default()).await;
    let short = serve(Arc::new(test_data(1000, 22)), ServerOptions::default()).await;
    let dead = {
        // A port nothing listens on.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/file.bin", l.local_addr().unwrap())
    };
    let client = build_client(Duration::from_secs(2)).unwrap();
    let candidates = [
        dead.clone(),
        good.url.clone(),
        other.url.clone(),
        short.url.clone(),
        twin.url.clone(),
    ];
    let sel = select_sources(&client, &candidates, None, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(sel.reference.url, good.url);
    assert_eq!(sel.sources, [good.url.clone(), twin.url.clone()]);
    let reason = |u: &str| {
        sel.rejected
            .iter()
            .find(|r| r.url == u)
            .map(|r| r.reason.clone())
            .unwrap_or_default()
    };
    assert!(reason(&dead).contains("unreachable"), "{:?}", sel.rejected);
    assert!(
        reason(&other.url).contains("different content"),
        "{:?}",
        sel.rejected
    );
    assert!(reason(&short.url).contains("size"), "{:?}", sel.rejected);

    // An expected size picks the reference that matches it.
    let sel = select_sources(&client, &candidates, Some(1000), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(sel.sources, std::slice::from_ref(&short.url));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_mirror_is_dropped() {
    let data = Arc::new(test_data(4 << 20, 23));
    // Throttled, so the download lasts long enough for the broken mirror to
    // be tried.
    let good = serve(
        data.clone(),
        ServerOptions {
            rate: Some(2 << 20),
            ..Default::default()
        },
    )
    .await;
    let broken = serve(
        data.clone(),
        ServerOptions {
            fail_responses: usize::MAX,
            cut_after: 1000,
            ..Default::default()
        },
    )
    .await;
    let (result, events, out) =
        run("failing", &[&good, &broken], Checksums::default(), fixed(3)).await;
    let summary = completed(result);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    assert!(
        summary.sources[1].dropped.is_some(),
        "{:?}",
        summary.sources
    );
    assert!(summary.sources[0].dropped.is_none());
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::SourceDropped { url, .. } if *url == broken.url)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_sending_damaged_pieces_is_dropped() {
    let data = Arc::new(test_data(4 << 20, 24));
    let throttled = ServerOptions {
        rate: Some(2 << 20),
        ..Default::default()
    };
    let good = serve(data.clone(), throttled.clone()).await;
    let bad = serve(
        data.clone(),
        ServerOptions {
            corrupt_every: Some(100_000),
            ..throttled
        },
    )
    .await;
    let checksums = Checksums {
        whole: None,
        pieces: Some(pieces_of(&data)),
    };
    let (result, events, out) = run("damaging", &[&good, &bad], checksums, fixed(3)).await;
    let summary = completed(result);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    let bad_status = &summary.sources[1];
    assert!(
        bad_status
            .dropped
            .as_deref()
            .is_some_and(|r| r.contains("damaged")),
        "{bad_status:?}"
    );
    assert!(summary.sources[0].dropped.is_none());
    assert!(summary.pieces_repaired >= 3);
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::PieceFailed { .. })));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finds_mirrors_and_checksum_the_server_advertises() {
    let data = Arc::new(test_data(1 << 20, 25));
    let mirror = serve(data.clone(), ServerOptions::default()).await;
    let origin = serve(
        data.clone(),
        ServerOptions {
            links: vec![format!("<{}>; rel=duplicate; pri=1", mirror.url)],
            digest: true,
            ..Default::default()
        },
    )
    .await;
    let client = build_client(Duration::from_secs(5)).unwrap();
    let request = Request {
        urls: vec![origin.url.clone()],
        metalink: None,
        checksum: None,
        discover: true,
        timeout: Duration::from_secs(5),
    };
    let plan = plan(&client, &request).await.unwrap();
    assert_eq!(
        plan.target.sources,
        [origin.url.clone(), mirror.url.clone()]
    );
    assert!(plan.target.checksums.whole.is_some(), "{:?}", plan.notes);
    assert_eq!(plan.name, "file.bin");

    // Without discovery, only the given URL.
    let plain = relay_engine::plan(
        &client,
        &Request {
            discover: false,
            ..request
        },
    )
    .await
    .unwrap();
    assert_eq!(plain.target.sources, std::slice::from_ref(&origin.url));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follows_a_metalink_the_server_links_to() {
    let data = Arc::new(test_data(1 << 20, 26));
    let mirror = serve(data.clone(), ServerOptions::default()).await;
    let hex = |d: &[u8]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let pieces = pieces_of(&data);
    let xml = format!(
        r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="real-name.bin">
             <size>{}</size>
             <pieces length="{PIECE}" type="sha-256">{}</pieces>
             <url priority="1">{}</url>
           </file></metalink>"#,
        data.len(),
        pieces
            .digests
            .iter()
            .map(|d| format!("<hash>{}</hash>", hex(d)))
            .collect::<String>(),
        mirror.url
    );
    let meta = serve(Arc::new(xml.into_bytes()), ServerOptions::default()).await;
    let origin = serve(
        data.clone(),
        ServerOptions {
            links: vec![format!(
                r#"<{}>; rel=describedby; type="application/metalink4+xml""#,
                meta.url
            )],
            ..Default::default()
        },
    )
    .await;
    let client = build_client(Duration::from_secs(5)).unwrap();
    let plan = plan(
        &client,
        &Request {
            urls: vec![origin.url.clone()],
            metalink: None,
            checksum: None,
            discover: true,
            timeout: Duration::from_secs(5),
        },
    )
    .await
    .unwrap();
    assert_eq!(plan.name, "real-name.bin");
    assert_eq!(plan.target.checksums.pieces.as_ref(), Some(&pieces));
    assert_eq!(
        plan.target.sources,
        [origin.url.clone(), mirror.url.clone()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn learns_a_servers_connection_limit() {
    let data = Arc::new(test_data(2 << 20, 27));
    let srv = serve(
        data.clone(),
        ServerOptions {
            rate: Some(1 << 20),
            max_conns: Some(3),
            ..Default::default()
        },
    )
    .await;
    let (result, events, out) = run("limit", &[&srv], Checksums::default(), fixed(6)).await;
    let summary = completed(result);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    assert!(
        srv.stats.refused.load(Ordering::SeqCst) > 0,
        "the limit was never hit"
    );
    let limit = summary.sources[0].limit.expect("a learned limit");
    assert!((1..=3).contains(&limit), "limit {limit}");
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::ConnectionLimit { .. })));
}

/// Some servers answer a burst of requests with 429 Too Many Requests: that
/// is about how fast requests come, not a limit on connections. The refused
/// connections try again a little later and every one of them is used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_429s_is_not_a_connection_limit() {
    let data = Arc::new(test_data(2 << 20, 28));
    let srv = serve(
        data.clone(),
        ServerOptions {
            rate: Some(1 << 20),
            too_many_first: 4,
            ..Default::default()
        },
    )
    .await;
    let (result, _events, out) = run("burst", &[&srv], Checksums::default(), fixed(6)).await;
    let summary = completed(result);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    assert!(
        srv.stats.too_many.load(Ordering::SeqCst) > 4,
        "the 429s were never sent"
    );
    assert_eq!(summary.sources[0].limit, None, "a burst taken as a limit");
    assert_eq!(summary.sources[0].peak_connections, 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spaces_out_requests_to_a_server_that_says_they_come_too_fast() {
    // Only one request each 150 ms is let through. Retrying each refused
    // request on its own clock would keep hitting the limit; spacing them
    // all out gets every connection going with few refusals.
    let data = Arc::new(test_data(4 << 20, 28));
    let srv = serve(
        data.clone(),
        ServerOptions {
            rate: Some(1 << 20),
            min_request_gap: Some(Duration::from_millis(150)),
            ..Default::default()
        },
    )
    .await;
    let (result, _events, out) = run("too-soon", &[&srv], Checksums::default(), fixed(8)).await;
    completed(result);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    let refused = srv.stats.too_soon.load(Ordering::SeqCst);
    let requests = srv.stats.requests.load(Ordering::SeqCst);
    assert!(refused > 0, "the limit was never hit");
    assert!(
        refused <= 12,
        "{refused} of {requests} requests refused: not spaced out"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adds_connections_while_that_adds_speed() {
    // Each connection is limited to 512 KiB/s, so more connections are faster.
    let data = Arc::new(test_data(6 << 20, 28));
    let srv = serve(
        data.clone(),
        ServerOptions {
            rate: Some(512 * 1024),
            ..Default::default()
        },
    )
    .await;
    let opts = Options {
        connections: 2,
        auto_connections: true,
        max_per_source: 8,
        ..fixed(2)
    };
    let (result, events, out) = run("tune", &[&srv], Checksums::default(), opts).await;
    let summary = completed(result);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    let peak = summary.sources[0].peak_connections;
    assert!(peak >= 4, "never ramped up: peak {peak}, events {events:?}");
    assert!(peak <= 8, "went over the cap: {peak}");
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Tuned { from: 2, to: 4, .. })));
}
