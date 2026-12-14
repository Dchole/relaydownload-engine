use relay_ipc::{serve, AddLinks, Client, Endpoint, Request, Response};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn data_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("relay-ipc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn handler(request: Request) -> Response {
    match request {
        Request::Ping => Response {
            ok: true,
            version: Some("test".into()),
            pid: Some(std::process::id()),
            ..Response::default()
        },
        Request::Add(AddLinks { sources, .. }) if sources.is_empty() => Response::error("no links"),
        Request::Add(_) => Response {
            ok: true,
            id: Some(7),
            ..Response::default()
        },
        _ => Response::ok(),
    }
}

#[tokio::test]
async fn requests_and_answers() {
    let endpoint = Endpoint::for_data_dir(&data_dir("basic"));
    assert!(
        Client::connect(&endpoint).await.is_err(),
        "nothing is running yet"
    );
    let server = serve(&endpoint, handler).unwrap();

    let mut client = Client::connect(&endpoint).await.unwrap();
    let pong = client.send(&Request::Ping).await.unwrap();
    assert_eq!(pong.version.as_deref(), Some("test"));
    assert_eq!(pong.pid, Some(std::process::id()));
    // Several requests on one connection, answered in order.
    let added = client
        .send(&Request::Add(AddLinks {
            sources: vec!["https://example.com/a.zip".into()],
            ..AddLinks::default()
        }))
        .await
        .unwrap();
    assert_eq!(added.id, Some(7));
    let refused = client
        .send(&Request::Add(AddLinks::default()))
        .await
        .unwrap();
    assert!(!refused.ok);
    assert_eq!(refused.error.as_deref(), Some("no links"));

    // Many clients at once.
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let endpoint = endpoint.clone();
        tasks.push(tokio::spawn(async move {
            let mut c = Client::connect(&endpoint).await.unwrap();
            c.send(&Request::Show).await.unwrap().ok
        }));
    }
    for t in tasks {
        assert!(t.await.unwrap());
    }
    server.abort();
}

#[tokio::test]
async fn bad_requests_get_an_error() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let endpoint = Endpoint::for_data_dir(&data_dir("bad"));
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let server = serve(&endpoint, move |r| {
        counted.fetch_add(1, Ordering::SeqCst);
        handler(r)
    })
    .unwrap();

    // Speak the wire format directly.
    use interprocess::local_socket::tokio::{prelude::*, Stream};
    use interprocess::local_socket::{GenericFilePath, GenericNamespaced};
    let name = match &endpoint {
        Endpoint::Pipe(n) => n.as_str().to_ns_name::<GenericNamespaced>().unwrap(),
        Endpoint::Socket(p) => p.as_path().to_fs_name::<GenericFilePath>().unwrap(),
    };
    let mut stream = BufReader::new(Stream::connect(name).await.unwrap());
    stream
        .write_all(b"{\"cmd\":\"format_disk\"}\nnot json\n{\"cmd\":\"ping\"}\n")
        .await
        .unwrap();
    let mut answers = Vec::new();
    for _ in 0..3 {
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        answers.push(serde_json::from_str::<Response>(&line).unwrap());
    }
    assert!(!answers[0].ok && answers[0].error.as_ref().unwrap().contains("bad request"));
    assert!(!answers[1].ok);
    assert!(answers[2].ok);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the valid request ran"
    );

    // A line longer than the limit is refused without being kept in memory.
    let mut stream = BufReader::new(stream.into_inner());
    let big = vec![b'x'; (1 << 20) + 10];
    let _ = stream.write_all(&big).await;
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    let r: Response = serde_json::from_str(&line).unwrap();
    assert_eq!(r.error.as_deref(), Some("request too long"));
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn socket_is_private_and_a_stale_one_is_replaced() {
    use std::os::unix::fs::PermissionsExt;
    let dir = data_dir("stale");
    let endpoint = Endpoint::for_data_dir(&dir);
    let Endpoint::Socket(path) = &endpoint else {
        panic!()
    };
    // Left over from a crash: a socket file nobody listens on.
    drop(std::os::unix::net::UnixListener::bind(path).unwrap());
    assert!(path.exists());
    assert!(Client::connect(&endpoint).await.is_err());

    let server = serve(&endpoint, handler).unwrap();
    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let mut client = Client::connect(&endpoint).await.unwrap();
    assert!(client.send(&Request::Ping).await.unwrap().ok);
    server.abort();
}
