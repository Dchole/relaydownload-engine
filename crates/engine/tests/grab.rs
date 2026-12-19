//! A site grab over HTTP: following a small site's links within the limits.

use relay_engine::grab::{Rules, Scope};
use relay_engine::{build_client, grab, FoundKind, Grabbed};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn html(body: &str) -> (String, Vec<u8>, Option<String>) {
    (
        "text/html".into(),
        format!("<!doctype html><html>{body}</html>").into_bytes(),
        None,
    )
}

fn route(path: &str) -> Option<(String, Vec<u8>, Option<String>)> {
    Some(match path {
        "/robots.txt" => (
            "text/plain".into(),
            b"User-agent: *\nDisallow: /course/private/\n".to_vec(),
            None,
        ),
        "/course/" => html(
            r#"<title>Course</title>
            <a href="lesson-1.html">1</a> <a href="lesson-2.html">2</a> <a href="../blog/">Blog</a>
            <a href="logout">Sign out</a> <a href="private/secret.html">secret</a>
            <a href="slides.pdf">Slides</a> <a href="big.zip">all</a> <a href="tiny.zip">tiny</a>
            <a href="dl?id=7">Download pack</a> <a href="subs.srt">subtitles</a>
            <a href="notes.txt">notes</a> <a href="gone.pdf">moved away</a> <link rel="stylesheet" href="style.css">"#,
        ),
        "/course/lesson-1.html" => html(
            r#"<title>Lesson 1</title><a href="lesson-1.pdf">PDF</a> <a href="deeper.html">more</a>
            <a href="/course/">back</a>"#,
        ),
        "/course/deeper.html" => html(r#"<title>Deeper</title><a href="deep.pdf">deep</a>"#),
        "/course/lesson-2.html" => html(
            r#"<title>Lesson 2</title><a href="slides.pdf">same slides</a> <a href="clip.mp4">clip</a>"#,
        ),
        "/course/private/secret.html" => html(r#"<a href="secret.pdf">s</a>"#),
        "/course/logout" => html("signed out"),
        "/blog/" => html(r#"<title>Blog</title><a href="blog.pdf">b</a>"#),
        "/course/slides.pdf" => ("application/pdf".into(), vec![1; 4000], None),
        "/course/lesson-1.pdf" => ("application/pdf".into(), vec![1; 3000], None),
        "/course/deep.pdf" => ("application/pdf".into(), vec![1; 3000], None),
        "/course/private/secret.pdf" => ("application/pdf".into(), vec![1; 3000], None),
        "/blog/blog.pdf" => ("application/pdf".into(), vec![1; 3000], None),
        "/course/big.zip" => ("application/zip".into(), vec![2; 9000], None),
        "/course/tiny.zip" => ("application/zip".into(), vec![2; 100], None),
        "/course/dl?id=7" => (
            "application/octet-stream".into(),
            vec![3; 5000],
            Some("attachment; filename=\"pack.zip\"".into()),
        ),
        "/course/subs.srt" => ("text/plain".into(), vec![4; 2000], None),
        "/course/clip.mp4" => ("video/mp4".into(), vec![5; 6000], None),
        _ => return None,
    })
}

/// The site, and the requests it got ("GET /course/").
async fn serve() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let logged = log.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let log = logged.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let mut words = req.split_whitespace();
                let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                log.lock().unwrap().push(format!("{method} {path}"));
                let head = match route(path) {
                    Some((ctype, body, disposition)) => {
                        let extra = disposition
                            .map(|d| format!("Content-Disposition: {d}\r\n"))
                            .unwrap_or_default();
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = sock.write_all(&body).await;
                        }
                        return;
                    }
                    None => {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                };
                let _ = sock.write_all(head.as_bytes()).await;
            });
        }
    });
    (url, log)
}

async fn run(url: &str, rules: &Rules) -> Grabbed {
    let client = build_client(Duration::from_secs(5)).unwrap();
    grab(&client, url, rules, &|_| {}, &CancellationToken::new())
        .await
        .unwrap()
}

fn names(g: &Grabbed) -> Vec<&str> {
    g.files.iter().map(|f| f.found.name.as_str()).collect()
}

#[tokio::test]
async fn one_link_deep_in_the_section() {
    let (url, log) = serve().await;
    let rules = Rules {
        depth: 1,
        kinds: vec![FoundKind::Document, FoundKind::Archive],
        extensions: vec!["srt".into()],
        min_size: Some(1000),
        ..Rules::default()
    };
    let g = run(&format!("{url}/course/"), &rules).await;
    assert_eq!(g.title.as_deref(), Some("Course"));
    assert_eq!(
        names(&g),
        [
            "slides.pdf",
            "big.zip",
            "subs.srt",
            "lesson-1.pdf",
            "pack.zip"
        ],
        "{g:#?}"
    );
    let file = |name: &str| g.files.iter().find(|f| f.found.name == name).unwrap();
    assert_eq!(file("subs.srt").found.kind, FoundKind::Other);
    assert_eq!(file("pack.zip").found.kind, FoundKind::Archive);
    assert_eq!(file("big.zip").found.size, Some(9000));
    assert_eq!(file("pack.zip").found.size, Some(5000));
    // Found on the lesson's page: that's its referrer.
    assert!(file("lesson-1.pdf").page.ends_with("/course/lesson-1.html"));
    assert_eq!(file("lesson-1.pdf").page_title.as_deref(), Some("Lesson 1"));
    assert_eq!(g.small_skipped, 1, "tiny.zip");
    assert_eq!(g.missing, 1, "gone.pdf");
    assert_eq!(g.robots_skipped, 1, "the private page");
    // The course page, the two lessons and the download link.
    assert_eq!(g.pages, 3);
    assert!(!g.hit_limit && !g.stopped);
    let log = log.lock().unwrap().clone();
    for never in [
        "GET /course/logout",
        "GET /course/private/secret.html",
        "GET /blog/",
        "GET /course/deeper.html",
        "GET /course/style.css",
        "GET /course/notes.txt",
    ] {
        assert!(!log.contains(&never.to_string()), "{never} in {log:?}");
    }
    // Files are only asked about, never downloaded.
    assert!(!log.contains(&"GET /course/big.zip".to_string()));
}

#[tokio::test]
async fn deeper_and_the_whole_site() {
    let (url, _) = serve().await;
    let docs = Rules {
        depth: 2,
        kinds: vec![FoundKind::Document],
        ..Rules::default()
    };
    let g = run(&format!("{url}/course/"), &docs).await;
    assert_eq!(names(&g), ["slides.pdf", "lesson-1.pdf", "deep.pdf"]);
    let site = Rules {
        scope: Scope::Site,
        ..docs.clone()
    };
    let g = run(&format!("{url}/course/"), &site).await;
    assert!(names(&g).contains(&"blog.pdf"), "{:?}", names(&g));
    // Without the site's rules, the private page is read too.
    let rude = Rules {
        robots: false,
        ..docs
    };
    let g = run(&format!("{url}/course/"), &rude).await;
    assert!(names(&g).contains(&"secret.pdf"), "{:?}", names(&g));
    assert_eq!(g.robots_skipped, 0);
}

#[tokio::test]
async fn limits_and_stopping() {
    let (url, _) = serve().await;
    let two = Rules {
        depth: 3,
        max_pages: 2,
        ..Rules::default()
    };
    let g = run(&format!("{url}/course/"), &two).await;
    assert_eq!(g.pages, 2);
    assert!(g.hit_limit);
    // Only the start page: everything on it, videos too.
    let start_only = Rules {
        depth: 0,
        ..Rules::default()
    };
    let g = run(&format!("{url}/course/"), &start_only).await;
    assert_eq!(g.pages, 1);
    assert!(names(&g).contains(&"big.zip"));
    assert!(!names(&g).contains(&"lesson-1.pdf"));
    // Stopped: what was found until then.
    let client = build_client(Duration::from_secs(5)).unwrap();
    let stop = CancellationToken::new();
    stop.cancel();
    let g = grab(
        &client,
        &format!("{url}/course/"),
        &Rules::default(),
        &|_| {},
        &stop,
    )
    .await
    .unwrap();
    assert!(g.stopped);
    // A page that isn't there.
    let err = grab(
        &client,
        &format!("{url}/nothing/"),
        &Rules::default(),
        &|_| {},
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("404"), "{err}");
}
