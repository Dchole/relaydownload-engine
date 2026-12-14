//! Telling pages from files, and what's found on a page, over HTTP.

use relay_engine::{build_client, inspect, FoundKind, Inspection};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PAGE: &str = r#"<!doctype html><html><head><title>Lecture 4</title></head><body>
<video controls><source src="lecture4.mp4" type="video/mp4"></video>
<a href="slides.pdf">Slides</a> <a href="/other">Other page</a></body></html>"#;

/// A server with a page, the files it links to, and a file without an
/// extension. Counts the GET requests for files.
async fn serve() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let gets = Arc::new(AtomicUsize::new(0));
    let counted = gets.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let gets = counted.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let mut words = req.split_whitespace();
                let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                let (ctype, body): (&str, Vec<u8>) = match path {
                    "/talk" => ("text/html; charset=utf-8", PAGE.as_bytes().to_vec()),
                    "/lecture4.mp4" => ("video/mp4", vec![7; 3000]),
                    "/slides.pdf" => ("application/pdf", vec![1; 1234]),
                    "/get" => ("application/octet-stream", vec![2; 5000]),
                    _ => ("text/plain", b"not found".to_vec()),
                };
                if method == "GET" && path != "/talk" {
                    gets.fetch_add(1, Ordering::SeqCst);
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                if method != "HEAD" {
                    let _ = sock.write_all(&body).await;
                }
            });
        }
    });
    (url, gets)
}

#[tokio::test]
async fn a_page_and_what_it_links_to() {
    let (url, gets) = serve().await;
    let client = build_client(Duration::from_secs(5)).unwrap();
    let Inspection::Page(page) = inspect(&client, &format!("{url}/talk")).await.unwrap() else {
        panic!("not read as a page");
    };
    assert_eq!(page.title.as_deref(), Some("Lecture 4"));
    let found: Vec<(&str, FoundKind, bool, Option<u64>)> = page
        .found
        .iter()
        .map(|f| (f.name.as_str(), f.kind, f.main, f.size))
        .collect();
    assert_eq!(
        found,
        [
            ("lecture4.mp4", FoundKind::Video, true, Some(3000)),
            ("slides.pdf", FoundKind::Document, false, Some(1234)),
        ]
    );
    // Sizes came from HEAD: nothing was downloaded.
    assert_eq!(gets.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_file_is_a_file() {
    let (url, _) = serve().await;
    let client = build_client(Duration::from_secs(5)).unwrap();
    let what = inspect(&client, &format!("{url}/get")).await.unwrap();
    assert_eq!(
        what,
        Inspection::File {
            content_type: Some("application/octet-stream".into()),
            size: Some(5000),
        }
    );
}

#[tokio::test]
async fn youtube_is_not_fetched() {
    // No network needed: the address alone decides.
    let client = build_client(Duration::from_secs(1)).unwrap();
    let Inspection::Page(page) = inspect(&client, "https://www.youtube.com/watch?v=x")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(page.unsupported, Some("YouTube"));
    assert!(page.found.is_empty());
}
