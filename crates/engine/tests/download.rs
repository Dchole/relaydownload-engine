mod common;

use common::{serve, test_data, ServerOptions};
use relay_engine::{
    build_client, download, probe, ConnectionNews, Event, Options, Outcome, Progress, Target,
};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("relay-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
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
    out: &std::path::Path,
    opts: &Options,
    cancel: CancellationToken,
) -> Outcome {
    let client = build_client(Duration::from_secs(5)).unwrap();
    let remote = probe(&client, url).await.unwrap();
    let (tx, _rx) = watch::channel(Progress::default());
    download(&client, &Target::new(remote), out, opts, cancel, tx)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_connections_produce_an_identical_file() {
    let data = Arc::new(test_data(8 << 20, 1));
    let srv = serve(data.clone(), ServerOptions::default()).await;
    let dir = temp_dir("many");
    let out = dir.join("out.bin");

    let client = build_client(Duration::from_secs(5)).unwrap();
    let remote = probe(&client, &srv.url).await.unwrap();
    assert!(remote.ranges);
    assert_eq!(remote.size, Some(data.len() as u64));
    assert_eq!(remote.filename, "file.bin");

    let outcome = fetch(&srv.url, &out, &options(8), CancellationToken::new()).await;
    let Outcome::Completed(summary) = outcome else {
        panic!("expected completion, got {outcome:?}")
    };
    assert!(summary.segmented);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    assert!(
        !dir.join("out.bin.part").exists(),
        "temporary file left behind"
    );
    assert!(
        !dir.join("out.bin.dmstate").exists(),
        "resume file left behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connections_are_reused() {
    // One segment is slow, so the connections that finish early keep taking
    // halves of it. Each of those requests should travel over a kept-alive
    // connection instead of a new one.
    let data = Arc::new(test_data(4 << 20, 2));
    let opts = ServerOptions {
        slow_request: Some((1, 512 * 1024)),
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let out = temp_dir("reuse").join("out.bin");

    fetch(&srv.url, &out, &options(4), CancellationToken::new()).await;
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    let (conns, reqs) = (
        srv.stats.connections.load(Ordering::SeqCst),
        srv.stats.requests.load(Ordering::SeqCst),
    );
    println!("{reqs} requests over {conns} TCP connections");
    assert!(reqs >= conns + 3, "expected kept-alive connections to carry several requests ({reqs} requests, {conns} connections)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_and_resume() {
    let data = Arc::new(test_data(4 << 20, 3));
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

    // ~1 MiB/s per connection x 4: pause well before the 4 MiB are done.
    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        stopper.cancel();
    });
    let first = fetch(&srv.url, &out, &options(4), cancel).await;
    assert!(
        matches!(first, Outcome::Paused { resumable: true }),
        "got {first:?}"
    );
    assert!(dir.join("out.bin.part").exists());
    assert!(dir.join("out.bin.dmstate").exists());
    assert!(!out.exists());

    let second = fetch(&srv.url, &out, &options(4), CancellationToken::new()).await;
    let Outcome::Completed(summary) = second else {
        panic!("expected completion, got {second:?}")
    };
    assert!(summary.resumed_from > 0, "nothing was resumed");
    assert!(summary.transferred < data.len() as u64);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn falls_back_to_one_stream_without_range_support() {
    let data = Arc::new(test_data(2 << 20, 4));
    let srv = serve(
        data.clone(),
        ServerOptions {
            no_ranges: true,
            ..Default::default()
        },
    )
    .await;
    let out = temp_dir("norange").join("out.bin");

    let client = build_client(Duration::from_secs(5)).unwrap();
    assert!(!probe(&client, &srv.url).await.unwrap().ranges);
    let outcome = fetch(&srv.url, &out, &options(8), CancellationToken::new()).await;
    let Outcome::Completed(summary) = outcome else {
        panic!("got {outcome:?}")
    };
    assert!(!summary.segmented);
    assert_eq!(std::fs::read(&out).unwrap(), *data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_stream_trusts_the_download_response_size() {
    // Dynamic pages differ in size between the probe and the download; the
    // download's own Content-Length is what counts.
    let data = Arc::new(test_data(10_000, 6));
    let srv = serve(
        data.clone(),
        ServerOptions {
            no_ranges: true,
            probe_shorter_by: 5,
            ..Default::default()
        },
    )
    .await;
    let out = temp_dir("dynamic").join("out.bin");
    let outcome = fetch(&srv.url, &out, &options(8), CancellationToken::new()).await;
    assert!(matches!(outcome, Outcome::Completed(_)), "got {outcome:?}");
    assert_eq!(std::fs::read(&out).unwrap(), *data);
}

/// A server that answers the first look at the file with 429 (too many
/// requests just now) is asked again a moment later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asks_a_busy_server_again_before_giving_up() {
    let data = Arc::new(test_data(256 << 10, 6));
    let opts = ServerOptions {
        too_many_probe: 2,
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let out = temp_dir("busy-probe").join("out.bin");

    let outcome = fetch(&srv.url, &out, &options(2), CancellationToken::new()).await;
    assert!(matches!(outcome, Outcome::Completed(_)), "got {outcome:?}");
    assert_eq!(std::fs::read(&out).unwrap(), *data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retries_connections_that_drop_mid_transfer() {
    let data = Arc::new(test_data(4 << 20, 5));
    let opts = ServerOptions {
        fail_responses: 3,
        cut_after: 100_000,
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let out = temp_dir("retry").join("out.bin");

    let outcome = fetch(&srv.url, &out, &options(4), CancellationToken::new()).await;
    assert!(matches!(outcome, Outcome::Completed(_)), "got {outcome:?}");
    assert_eq!(std::fs::read(&out).unwrap(), *data);
}

/// The network goes away for a few seconds mid-download (the laptop changes
/// Wi-Fi, the router restarts): the download waits and carries on, and its
/// progress says why it's waiting meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waits_out_a_network_outage() {
    use std::sync::atomic::AtomicBool;
    let data = Arc::new(test_data(3 << 20, 21));
    let offline = Arc::new(AtomicBool::new(false));
    let opts = ServerOptions {
        rate: Some(1 << 20),
        offline: Some(offline.clone()),
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let out = temp_dir("outage").join("out.bin");
    let client = build_client(Duration::from_secs(2)).unwrap();
    let remote = probe(&client, &srv.url).await.unwrap();
    let opts = Options {
        // Fewer retries than the outage lasts: each connection would have
        // failed the download before.
        max_retries: 1,
        patience: Duration::from_secs(60),
        ..options(4)
    };
    let (tx, mut rx) = watch::channel(Progress::default());
    let run = tokio::spawn(async move {
        download(
            &client,
            &Target::new(remote),
            &out,
            &opts,
            CancellationToken::new(),
            tx,
        )
        .await
        .map(|o| (o, out))
    });

    // Cut it off once some of it has arrived, for 5 seconds.
    while rx.borrow_and_update().downloaded < 500_000 {
        rx.changed().await.unwrap();
    }
    offline.store(true, Ordering::SeqCst);
    let mut waiting = None;
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < until {
        if let Some(e) = rx.borrow().retrying.clone() {
            waiting = Some(e);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    offline.store(false, Ordering::SeqCst);
    assert!(waiting.is_some(), "progress never said it was retrying");

    let (outcome, out) = run.await.unwrap().unwrap();
    assert!(matches!(outcome, Outcome::Completed(_)), "got {outcome:?}");
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    assert_eq!(rx.borrow().retrying, None);
}

/// With no data at all for longer than its patience, it does fail, with
/// the network error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gives_up_when_the_network_stays_down() {
    use std::sync::atomic::AtomicBool;
    let data = Arc::new(test_data(2 << 20, 22));
    let offline = Arc::new(AtomicBool::new(false));
    let opts = ServerOptions {
        rate: Some(1 << 20),
        offline: Some(offline.clone()),
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let out = temp_dir("down").join("out.bin");
    let client = build_client(Duration::from_secs(2)).unwrap();
    let remote = probe(&client, &srv.url).await.unwrap();
    offline.store(true, Ordering::SeqCst);
    let opts = Options {
        patience: Duration::from_secs(3),
        ..options(4)
    };
    let (tx, _rx) = watch::channel(Progress::default());
    let started = std::time::Instant::now();
    let err = download(
        &client,
        &Target::new(remote),
        &out,
        &opts,
        CancellationToken::new(),
        tx,
    )
    .await
    .unwrap_err();
    assert!(err.is_transient(), "{err}");
    assert!(started.elapsed() >= Duration::from_secs(3));
    assert!(started.elapsed() < Duration::from_secs(20));
}

/// Connections that keep breaking hand their part to the others instead of
/// failing the download, while data still arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connections_that_keep_failing_leave_the_work_to_others() {
    let data = Arc::new(test_data(4 << 20, 23));
    let opts = ServerOptions {
        fail_responses: 12,
        cut_after: 60_000,
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let out = temp_dir("leave").join("out.bin");
    let opts = Options {
        max_retries: 0,
        ..options(4)
    };
    let outcome = fetch(&srv.url, &out, &opts, CancellationToken::new()).await;
    assert!(matches!(outcome, Outcome::Completed(_)), "got {outcome:?}");
    assert_eq!(std::fs::read(&out).unwrap(), *data);
}

/// Runs a download with the number of connections tuned, and returns how
/// long it took.
async fn tuned(name: &str, data: &[u8], url: &str, read_timeout: Duration) -> Duration {
    let out = temp_dir(name).join("out.bin");
    let opts = Options {
        auto_connections: true,
        read_timeout,
        ..options(16)
    };
    let started = std::time::Instant::now();
    let outcome = fetch(url, &out, &opts, CancellationToken::new()).await;
    assert!(matches!(outcome, Outcome::Completed(_)), "got {outcome:?}");
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    started.elapsed()
}

/// One connection goes silent and stays open: the others finish its part,
/// instead of the download waiting for its timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_connection_does_not_hold_up_the_end() {
    let data = Arc::new(test_data(16 << 20, 31));
    let opts = ServerOptions {
        rate: Some(1 << 20),
        silent_request: Some((3, 200_000)),
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let took = tuned("silent", &data, &srv.url, Duration::from_secs(30)).await;
    assert!(took < Duration::from_secs(8), "took {took:?}");
}

/// The same with one that carries on, but far slower than the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crawling_connection_does_not_hold_up_the_end() {
    let data = Arc::new(test_data(16 << 20, 32));
    let opts = ServerOptions {
        rate: Some(1 << 20),
        slow_request: Some((3, 16 * 1024)),
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let took = tuned("crawl", &data, &srv.url, Duration::from_secs(30)).await;
    assert!(took < Duration::from_secs(8), "took {took:?}");
}

/// A server that ignores an address for opening too many connections: one
/// connection waits for it to answer again, and then there are fewer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn comes_back_with_fewer_connections_after_a_block() {
    let data = Arc::new(test_data(24 << 20, 33));
    let opts = ServerOptions {
        rate: Some(1 << 20),
        block_above: Some((12, Duration::from_secs(7))),
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let took = tuned("block", &data, &srv.url, Duration::from_secs(1)).await;
    assert_eq!(srv.stats.blocks.load(Ordering::SeqCst), 1);
    assert!(took < Duration::from_secs(30), "took {took:?}");
}

/// A server that takes 3 downloads at once, answers 429 to more, and stops
/// answering altogether after a few of those: Relay stays under its limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_strict_server_is_not_asked_again_and_again() {
    let data = Arc::new(test_data(30 << 20, 34));
    let opts = ServerOptions {
        rate: Some(1 << 20),
        max_conns: Some(3),
        refuse_with: Some("429 Too Many Requests"),
        block_after_refusals: 5,
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let out = temp_dir("strict").join("out.bin");
    let (tx, mut news) = tokio::sync::mpsc::unbounded_channel();
    let opts = Options {
        auto_connections: true,
        read_timeout: Duration::from_secs(5),
        events: Some(tx),
        ..options(16)
    };
    let started = std::time::Instant::now();
    let outcome = fetch(&srv.url, &out, &opts, CancellationToken::new()).await;
    let took = started.elapsed();
    assert!(matches!(outcome, Outcome::Completed(_)), "got {outcome:?}");
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    let refused = srv.stats.refused.load(Ordering::SeqCst);
    assert!((1..=3).contains(&refused), "{refused} refused");
    // 10 seconds with 3 connections all the time.
    assert!(took < Duration::from_secs(15), "took {took:?}");

    // It tells what it did, in order.
    drop(opts);
    let mut told = Vec::new();
    while let Some(event) = news.recv().await {
        if let Event::Connections { at, what, .. } = event {
            told.push((at, what));
        }
    }
    assert!(told.is_sorted_by_key(|(at, _)| *at), "{told:?}");
    let what: Vec<_> = told.into_iter().map(|(_, what)| what).collect();
    let refusals = what
        .iter()
        .filter(|w| **w == ConnectionNews::Refused(429))
        .count();
    assert_eq!(refusals, refused, "{what:?}");
    assert_eq!(what[0], ConnectionNews::Opening(4));
    assert_eq!(what[1], ConnectionNews::Refused(429));
    assert_eq!(what[2], ConnectionNews::TryingMore(1));
}
