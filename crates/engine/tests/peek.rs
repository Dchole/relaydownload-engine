//! Looking at links before downloading them, and fetching small pictures.

use relay_engine::{build_client, fetch_small, peek, Error};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A file that answers `HEAD`, a download link that refuses it, a page, a
/// missing file and a picture. Counts the GET requests.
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
                let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                let mut words = req.split_whitespace();
                let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                let ranged = req.contains("\r\nrange: bytes=0-0");
                if method == "get" {
                    gets.fetch_add(1, Ordering::SeqCst);
                }
                let (status, headers, body): (&str, String, Vec<u8>) = match (method, path) {
                    (_, "/files/holiday%20video.mp4") => (
                        "200 OK",
                        "Content-Type: video/mp4\r\nAccept-Ranges: bytes\r\n".into(),
                        vec![7; 3000],
                    ),
                    ("head", "/get?id=7") => ("405 Method Not Allowed", String::new(), vec![]),
                    ("get", "/get?id=7") if ranged => (
                        "206 Partial Content",
                        "Content-Type: application/pdf; charset=binary\r\n\
                         Content-Disposition: attachment; filename=\"Report 2026.pdf\"\r\n\
                         Content-Range: bytes 0-0/1234\r\n"
                            .into(),
                        vec![1],
                    ),
                    (_, "/") => (
                        "200 OK",
                        "Content-Type: text/html; charset=utf-8\r\n".into(),
                        b"<title>Home</title>".to_vec(),
                    ),
                    (_, "/cover.jpg") => (
                        "200 OK",
                        "Content-Type: image/jpeg\r\n".into(),
                        vec![9; 2000],
                    ),
                    _ => ("404 Not Found", String::new(), b"gone".to_vec()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                if method != "head" {
                    let _ = sock.write_all(&body).await;
                }
            });
        }
    });
    (url, gets)
}

#[tokio::test]
async fn links_are_looked_at_without_downloading_them() {
    let (url, gets) = serve().await;
    let client = build_client(Duration::from_secs(5)).unwrap();

    // HEAD is enough: no GET at all.
    let p = peek(&client, &format!("{url}/files/Holiday%20video.mp4"))
        .await
        .unwrap();
    assert_eq!(p.name.as_deref(), Some("Holiday video.mp4"));
    assert_eq!(p.size, Some(3000));
    assert_eq!(p.content_type.as_deref(), Some("video/mp4"));
    assert!(p.resumable && !p.page);
    assert_eq!(gets.load(Ordering::SeqCst), 0);

    // HEAD refused: the first byte is asked for instead.
    let p = peek(&client, &format!("{url}/get?id=7")).await.unwrap();
    assert_eq!(p.name.as_deref(), Some("Report 2026.pdf"));
    assert_eq!(p.size, Some(1234));
    assert_eq!(p.content_type.as_deref(), Some("application/pdf"));
    assert!(p.resumable && !p.page);
    assert_eq!(gets.load(Ordering::SeqCst), 1);

    // A site's front page: a page, with no file name.
    let p = peek(&client, &format!("{url}/")).await.unwrap();
    assert!(p.page);
    assert_eq!(p.name, None);

    // A missing file is reported at once, without asking again.
    let before = gets.load(Ordering::SeqCst);
    let e = peek(&client, &format!("{url}/missing.zip"))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Status(404)), "{e}");
    assert_eq!(gets.load(Ordering::SeqCst), before);
}

#[tokio::test]
async fn small_files_only() {
    let (url, _) = serve().await;
    let client = build_client(Duration::from_secs(5)).unwrap();
    let cover = format!("{url}/cover.jpg");
    assert_eq!(
        fetch_small(&client, &cover, 4000).await.unwrap().len(),
        2000
    );
    assert!(fetch_small(&client, &cover, 1000).await.is_err());
    assert!(fetch_small(&client, &format!("{url}/nothing.jpg"), 4000)
        .await
        .is_err());
}
