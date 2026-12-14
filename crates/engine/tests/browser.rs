//! Downloads with the browser's cookies, referrer and user agent.

mod common;

use common::{serve, test_data, ServerOptions};
use relay_engine::{
    build_browser_client, build_client, download, plan, BrowserContext, Cookie, Options, Outcome,
    Progress, Request,
};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

fn request(url: &str) -> Request {
    Request {
        urls: vec![url.to_owned()],
        metalink: None,
        checksum: None,
        discover: false,
        timeout: Duration::from_secs(5),
    }
}

fn cookie(name: &str, value: &str, domain: &str) -> Cookie {
    Cookie {
        name: name.into(),
        value: value.into(),
        domain: domain.into(),
        host_only: true,
        path: "/".into(),
        secure: false,
    }
}

async fn fetch(client: &relay_engine::reqwest::Client, url: &str, name: &str) -> Vec<u8> {
    let plan = plan(client, &request(url)).await.unwrap();
    let dir = std::env::temp_dir().join(format!("relay-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("out.bin");
    let opts = Options {
        connections: 4,
        auto_connections: false,
        min_split: 64 * 1024,
        read_timeout: Duration::from_secs(5),
        ..Options::default()
    };
    let (tx, _rx) = watch::channel(Progress::default());
    let outcome = download(
        client,
        &plan.target,
        &out,
        &opts,
        CancellationToken::new(),
        tx,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, Outcome::Completed(_)), "{outcome:?}");
    let bytes = std::fs::read(&out).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cookies_referrer_and_user_agent_are_sent() {
    let data = Arc::new(test_data(1 << 20, 41));
    let opts = ServerOptions {
        require: vec![
            "cookie: sid=abc123".into(),
            "referer: http://127.0.0.1/downloads/page".into(),
            "user-agent: testbrowser/1.0".into(),
        ],
        ..ServerOptions::default()
    };
    let srv = serve(data.clone(), opts).await;

    // Without them the server refuses.
    let plain = build_client(Duration::from_secs(5)).unwrap();
    assert!(plan(&plain, &request(&srv.url)).await.is_err());
    let refused = srv.stats.requests.load(Ordering::SeqCst);

    let ctx = BrowserContext {
        referrer: Some("http://127.0.0.1/downloads/page".into()),
        user_agent: Some("TestBrowser/1.0".into()),
        cookies: vec![
            cookie("sid", "abc123", "127.0.0.1"),
            // Another site's cookie isn't sent here.
            cookie("other", "x", "example.com"),
        ],
    };
    let client = build_browser_client(Duration::from_secs(5), &ctx).unwrap();
    assert_eq!(fetch(&client, &srv.url, "browser").await, *data);
    // Every request, the probe and all the ranges, carried the cookie.
    let s = &srv.stats;
    assert_eq!(
        s.with_cookie.load(Ordering::SeqCst),
        s.requests.load(Ordering::SeqCst) - refused
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cookies_stay_with_their_site_across_redirects() {
    let data = Arc::new(test_data(1 << 20, 42));
    let cdn = serve(data.clone(), ServerOptions::default()).await;
    // The same server under another host name, as a CDN would be.
    let elsewhere = cdn.url.replace("127.0.0.1", "localhost");
    let site = serve(
        data.clone(),
        ServerOptions {
            redirect: Some(elsewhere),
            ..ServerOptions::default()
        },
    )
    .await;

    let ctx = BrowserContext {
        cookies: vec![cookie("sid", "abc123", "127.0.0.1")],
        ..BrowserContext::default()
    };
    let client = build_browser_client(Duration::from_secs(5), &ctx).unwrap();
    assert_eq!(fetch(&client, &site.url, "redirect").await, *data);
    assert!(site.stats.with_cookie.load(Ordering::SeqCst) > 0);
    assert_eq!(cdn.stats.with_cookie.load(Ordering::SeqCst), 0);
    assert!(cdn.stats.requests.load(Ordering::SeqCst) > 1);
}
