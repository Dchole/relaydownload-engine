mod common;

use common::{serve, test_data, ServerOptions};
use relay_engine::{
    build_client, download, probe, ConnectionNews, Early, Error, Event, Options, Outcome, Progress,
    ServerLimits, Target,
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
    let room = match &opts.servers {
        Some(servers) => Some(servers.make_room(url).await),
        None => None,
    };
    let remote = probe(&client, url).await.unwrap();
    drop(room);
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
    let out = temp_dir("block").join("out.bin");
    let opts = Options {
        read_timeout: Duration::from_secs(1),
        ..remembering(&ServerLimits::in_memory())
    };
    for _ in 0..2 {
        let started = std::time::Instant::now();
        let outcome = fetch(&srv.url, &out, &opts, CancellationToken::new()).await;
        let took = started.elapsed();
        assert!(matches!(outcome, Outcome::Completed(_)), "got {outcome:?}");
        assert!(std::fs::read(&out).unwrap() == *data);
        std::fs::remove_file(&out).unwrap();
        assert!(took < Duration::from_secs(20), "took {took:?}");
        // The second time, it stays under what was too many.
        assert_eq!(srv.stats.blocks.load(Ordering::SeqCst), 1);
    }
}

/// Where the server limits the speed of each connection, more than the usual
/// 16 are opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn more_connections_where_each_one_adds_speed() {
    let data = Arc::new(test_data(64 << 20, 35));
    let opts = ServerOptions {
        rate: Some(1 << 20),
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let out = temp_dir("beyond").join("out.bin");
    let opts = remembering(&ServerLimits::in_memory());
    let outcome = fetch(&srv.url, &out, &opts, CancellationToken::new()).await;
    let Outcome::Completed(summary) = outcome else {
        panic!("got {outcome:?}");
    };
    assert!(std::fs::read(&out).unwrap() == *data);
    let most = summary.sources[0].peak_connections;
    assert!(most > 16, "{most} at most");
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

/// A file that can't fit is refused before anything is downloaded, and
/// leaves nothing behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_too_big_for_the_disk_is_refused_at_once() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/huge.bin", listener.local_addr().unwrap());
    let size = 1u64 << 60;
    tokio::spawn(async move {
        while let Ok((mut c, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let _ = c.read(&mut request).await;
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{size}\r\n\
                     Content-Length: 1\r\nETag: \"a\"\r\nConnection: close\r\n\r\nx"
                );
                let _ = c.write_all(head.as_bytes()).await;
            });
        }
    });
    let dir = temp_dir("too-big");
    let client = build_client(Duration::from_secs(5)).unwrap();
    let target = Target::new(probe(&client, &url).await.unwrap());
    let (tx, _rx) = watch::channel(Progress::default());
    let got = download(
        &client,
        &target,
        &dir.join("huge.bin"),
        &options(4),
        CancellationToken::new(),
        tx,
    )
    .await;
    let e = got.unwrap_err();
    assert!(
        matches!(e, Error::NoSpace { needed, .. } if needed == size),
        "{e:?}"
    );
    assert!(!e.is_transient());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
}

/// Options that use and update `servers`.
fn remembering(servers: &Arc<ServerLimits>) -> Options {
    Options {
        auto_connections: true,
        read_timeout: Duration::from_secs(5),
        servers: Some(servers.clone()),
        ..options(16)
    }
}

/// A server that lets only a few requests through and blocks whoever keeps
/// asking: the connections it accepted carry on to the end of the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_few_requests_are_enough() {
    for max in [3, 4] {
        let data = Arc::new(test_data(16 << 20, 44));
        let opts = ServerOptions {
            rate: Some(1 << 20),
            max_requests: Some(max),
            block_after_refusals: 8,
            ..Default::default()
        };
        let srv = serve(data.clone(), opts).await;
        let out = temp_dir(&format!("few-requests-{max}")).join("out.bin");
        let opts = remembering(&ServerLimits::in_memory());
        let get = fetch(&srv.url, &out, &opts, CancellationToken::new());
        let outcome = tokio::time::timeout(Duration::from_secs(40), get).await;
        let outcome = outcome.expect("it got stuck");
        assert!(matches!(outcome, Outcome::Completed { .. }), "{outcome:?}");
        assert!(std::fs::read(&out).unwrap() == *data);
        let refused = srv.stats.refused.load(Ordering::SeqCst);
        assert!(refused < 8, "refused {refused} times");
    }
}

/// The same with a limit that is known from before. A connection doesn't give
/// up data it asked for already before the request of the one that takes over
/// is accepted, and once it's clear that the server counts requests, it gets
/// just one for each connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_known_limit_needs_few_requests() {
    let data = Arc::new(test_data(12 << 20, 45));
    let servers = ServerLimits::in_memory();
    let strict = ServerOptions {
        rate: Some(1 << 20),
        max_requests: Some(3),
        refuse_after: Duration::from_millis(300),
        block_after_refusals: 8,
        ..Default::default()
    };
    let srv = serve(data.clone(), strict).await;
    for round in 0..3 {
        srv.stats.allow_again();
        let out = temp_dir(&format!("known-limit-{round}")).join("out.bin");
        let opts = remembering(&servers);
        let get = fetch(&srv.url, &out, &opts, CancellationToken::new());
        let outcome = tokio::time::timeout(Duration::from_secs(30), get).await;
        let outcome = outcome.expect("it got stuck");
        assert!(matches!(outcome, Outcome::Completed { .. }), "{outcome:?}");
        assert!(std::fs::read(&out).unwrap() == *data);
        assert_eq!(servers.get(&srv.url), Some(3));
        let refused = srv.stats.refused.load(Ordering::SeqCst);
        println!("round {round}: refused {refused} times");
        assert!(refused < 8, "refused {refused} times");
    }
    assert_eq!(srv.stats.refused.load(Ordering::SeqCst), 0);
}

/// What a server's limit is only has to be found out once: later downloads,
/// also several at the same time, are never refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_servers_limit_is_remembered() {
    let data = Arc::new(test_data(30 << 20, 41));
    let strict = |data: &Arc<Vec<u8>>| {
        let opts = ServerOptions {
            rate: Some(1 << 20),
            max_conns: Some(3),
            refuse_with: Some("429 Too Many Requests"),
            ..Default::default()
        };
        serve(data.clone(), opts)
    };
    let srv = strict(&data).await;
    let dir = temp_dir("remembered");
    let file = dir.join("servers.json");
    let get = |name: &str, servers: &Arc<ServerLimits>| {
        let (out, opts) = (dir.join(name), remembering(servers));
        let (url, data) = (srv.url.clone(), data.clone());
        async move {
            let outcome = fetch(&url, &out, &opts, CancellationToken::new()).await;
            assert!(matches!(outcome, Outcome::Completed(_)), "got {outcome:?}");
            assert_eq!(std::fs::read(&out).unwrap(), *data);
        }
    };
    let first = ServerLimits::open(&file);
    assert_eq!(first.get(&srv.url), None);
    get("first", &first).await;
    let refused = srv.stats.refused.load(Ordering::SeqCst);
    assert!(refused > 0);

    // Another program, later: two downloads at once share the three.
    let later = ServerLimits::open(&file);
    assert_eq!(later.get(&srv.url), Some(3));
    let started = std::time::Instant::now();
    tokio::join!(get("second", &later), async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        get("third", &later).await;
    });
    let took = started.elapsed();
    assert_eq!(srv.stats.refused.load(Ordering::SeqCst), refused);
    // With 3 connections all the time, 60 MB take 20 seconds.
    assert!(took < Duration::from_secs(26), "took {took:?}");
    assert_eq!(later.get(&srv.url), Some(3));
}

/// A download that finds all connections taken waits for its turn, and can
/// be paused meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn more_downloads_than_connections_take_turns() {
    let data = Arc::new(test_data(6 << 20, 42));
    let opts = ServerOptions {
        rate: Some(1 << 20),
        max_conns: Some(1),
        refuse_with: Some("429 Too Many Requests"),
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let dir = temp_dir("turns");
    let file = dir.join("servers.json");
    let host = srv.url.split('/').nth(2).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let known =
        format!(r#"{{"{host}": {{"limit": 1, "sure": true, "found": {now}, "times": 1}}}}"#);
    std::fs::write(&file, known).unwrap();
    let servers = ServerLimits::open(&file);
    let opts = remembering(&servers);
    let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c"));
    let pause = CancellationToken::new();
    // It is known already what is there: only the downloads themselves wait.
    let client = build_client(Duration::from_secs(5)).unwrap();
    let target = Target::new(probe(&client, &srv.url).await.unwrap());
    let start = |out: &std::path::Path, cancel| {
        let (client, target, opts) = (client.clone(), target.clone(), opts.clone());
        let (out, tx) = (out.to_owned(), watch::channel(Progress::default()).0);
        async move { download(&client, &target, &out, &opts, cancel, tx).await }
    };
    let (first, second, paused) = tokio::join!(
        start(&a, CancellationToken::new()),
        async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            start(&b, CancellationToken::new()).await
        },
        async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let stop = pause.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                stop.cancel();
            });
            start(&c, pause).await
        },
    );
    for (outcome, out) in [(first, &a), (second, &b)] {
        assert!(
            matches!(outcome, Ok(Outcome::Completed(_))),
            "got {outcome:?}"
        );
        assert_eq!(std::fs::read(out).unwrap(), *data);
    }
    assert!(
        matches!(paused, Ok(Outcome::Paused { resumable: true })),
        "got {paused:?}"
    );
    assert!(!c.exists());
    assert_eq!(srv.stats.refused.load(Ordering::SeqCst), 0);
    // One to see what is there, and one for each file.
    assert_eq!(srv.stats.requests.load(Ordering::SeqCst), 3);
}

/// A server that stops answering soon after a refusal: the next download
/// stays under the limit, though this one never got to be certain of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_after_a_refusal_is_remembered() {
    let data = Arc::new(test_data(40 << 20, 43));
    let opts = ServerOptions {
        rate: Some(1 << 20),
        max_conns: Some(3),
        refuse_with: Some("429 Too Many Requests"),
        block_after_refusals: 1,
        ..Default::default()
    };
    let srv = serve(data.clone(), opts).await;
    let servers = ServerLimits::in_memory();
    let out = temp_dir("blocked").join("out.bin");
    let (opts, stop) = (remembering(&servers), CancellationToken::new());
    let (outcome, ()) = tokio::join!(fetch(&srv.url, &out, &opts, stop.clone()), async {
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if servers.get(&srv.url).is_some() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_secs(12)).await;
        stop.cancel();
    });
    assert!(matches!(outcome, Outcome::Paused { .. }), "got {outcome:?}");
    assert_eq!(servers.get(&srv.url), Some(3));
}

/// Wait until the download shows its file, and read from `pos`.
async fn read_early(early: &Early, pos: u64) -> relay_engine::EarlyReader {
    for _ in 0..200 {
        if let Some(Ok(r)) = early.read_from(0, pos).await {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("nothing to read");
}

async fn read_some(early: &Early, pos: u64, len: usize) -> Vec<u8> {
    let mut r = read_early(early, pos).await;
    let mut got = Vec::new();
    while got.len() < len {
        let more = r.next(len - got.len()).await.unwrap();
        assert!(!more.is_empty(), "ended early");
        got.extend(more);
    }
    got
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_can_be_read_while_it_downloads() {
    // 24 MB at 1 MB/s for each of 4 connections: 6 s in all, and each
    // connection's part takes that long from its beginning.
    let data = Arc::new(test_data(24 << 20, 71));
    let limits = ServerOptions {
        rate: Some(1 << 20),
        ..Default::default()
    };
    let srv = serve(data.clone(), limits).await;
    let dir = temp_dir("early");
    let out = dir.join("film.mp4");
    let early = Early::new();
    let opts = Options {
        early: Some(early.clone()),
        ..options(4)
    };
    let (url, to) = (srv.url.clone(), out.clone());
    let started = std::time::Instant::now();
    let all = tokio::spawn(async move { fetch(&url, &to, &opts, CancellationToken::new()).await });

    // A player looks at the end first, then plays from the beginning: 5 MB
    // come sooner than one connection would bring them.
    let size = data.len();
    let tail = read_some(&early, size as u64 - 50_000, 50_000).await;
    assert_eq!(tail, data[size - 50_000..]);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(2), "the end took {took:?}");
    let from = std::time::Instant::now();
    assert_eq!(read_some(&early, 0, 5 << 20).await, data[..5 << 20]);
    let took = from.elapsed();
    assert!(took < Duration::from_secs(4), "the beginning took {took:?}");
    // Then skips ahead, and stays until the download is done.
    let skip = 17 << 20;
    let rest = read_some(&early, skip as u64, size - skip).await;
    assert_eq!(rest, data[skip..]);

    let Outcome::Completed(s) = all.await.unwrap() else {
        panic!("not completed")
    };
    assert!(s.segmented);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(9), "all of it took {took:?}");
    assert_eq!(std::fs::read(&out).unwrap(), *data);
    // Nothing was fetched twice but what was on its way.
    let sent = srv.stats.sent.load(Ordering::SeqCst);
    assert!(sent < size + (6 << 20), "{sent} bytes sent");
    // It can still be read.
    assert_eq!(read_some(&early, 1000, 1000).await, data[1000..2000]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_connection_can_be_read_from_too() {
    // With and without ranges.
    for no_ranges in [false, true] {
        let data = Arc::new(test_data(4 << 20, 72));
        let limits = ServerOptions {
            rate: Some(4 << 20),
            no_ranges,
            ..Default::default()
        };
        let srv = serve(data.clone(), limits).await;
        let dir = temp_dir(&format!("early-one-{no_ranges}"));
        let out = dir.join("film.mp4");
        let early = Early::new();
        let opts = Options {
            early: Some(early.clone()),
            ..options(1)
        };
        let (url, to) = (srv.url.clone(), out.clone());
        let all =
            tokio::spawn(async move { fetch(&url, &to, &opts, CancellationToken::new()).await });
        let end = data.len() - 1000;
        assert_eq!(read_some(&early, end as u64, 1000).await, data[end..]);
        assert_eq!(read_some(&early, 0, data.len()).await, *data);
        assert!(matches!(all.await.unwrap(), Outcome::Completed(_)));
        assert_eq!(std::fs::read(&out).unwrap(), *data);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_download_says_so_to_who_reads_it() {
    let data = Arc::new(test_data(8 << 20, 73));
    let limits = ServerOptions {
        rate: Some(1 << 20),
        ..Default::default()
    };
    let srv = serve(data.clone(), limits).await;
    let out = temp_dir("early-pause").join("film.mp4");
    let early = Early::new();
    let opts = Options {
        early: Some(early.clone()),
        ..options(2)
    };
    let cancel = CancellationToken::new();
    let (url, stop) = (srv.url.clone(), cancel.clone());
    let all = tokio::spawn(async move { fetch(&url, &out, &opts, stop).await });
    let mut r = read_early(&early, 7 << 20).await;
    r.next(1000).await.unwrap();
    cancel.cancel();
    assert!(matches!(all.await.unwrap(), Outcome::Paused { .. }));
    let e = loop {
        match r.next(1 << 20).await {
            Ok(more) => assert!(!more.is_empty()),
            Err(e) => break e,
        }
    };
    assert_eq!(e.kind(), std::io::ErrorKind::Interrupted);
    assert!(early.file().is_none());
}
