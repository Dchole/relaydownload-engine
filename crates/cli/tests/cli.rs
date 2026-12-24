//! Runs the `relay` program itself against a small local web server, and
//! against a stand-in for the app.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

struct Server {
    port: u16,
    /// Requests for each path.
    asked: Arc<Mutex<HashMap<String, usize>>>,
}

impl Server {
    /// Serves these files, with Range support.
    fn start(files: &[(&str, &[u8])]) -> Server {
        let files: Arc<HashMap<String, Vec<u8>>> = Arc::new(
            files
                .iter()
                .map(|(path, body)| (path.to_string(), body.to_vec()))
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let count = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (files, count) = (files.clone(), count.clone());
                std::thread::spawn(move || answer(stream, &files, &count));
            }
        });
        Server { port, asked }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn asked(&self, path: &str) -> usize {
        self.asked.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

fn answer(
    stream: TcpStream,
    files: &HashMap<String, Vec<u8>>,
    asked: &Mutex<HashMap<String, usize>>,
) {
    let mut lines = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    loop {
        let mut path = None;
        let mut range = None;
        loop {
            let mut line = String::new();
            if lines.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let line = line.trim_end().to_ascii_lowercase();
            if line.is_empty() {
                break;
            }
            if path.is_none() {
                path = line.split(' ').nth(1).map(str::to_owned);
            } else if let Some(r) = line.strip_prefix("range: bytes=") {
                let (a, b) = r.split_once('-').unwrap();
                range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().ok()));
            }
        }
        let path = path.unwrap();
        *asked.lock().unwrap().entry(path.clone()).or_default() += 1;
        let reply = match (files.get(&path), range) {
            (None, _) => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
            (Some(body), Some((from, to))) => {
                let to = to.unwrap_or(body.len() - 1).min(body.len() - 1);
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{to}/{}\r\n\
                     Content-Length: {}\r\n\r\n",
                    body.len(),
                    to - from + 1
                );
                [head.as_bytes(), &body[from..=to]].concat()
            }
            (Some(body), None) => {
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                [head.as_bytes(), body].concat()
            }
        };
        if stream.write_all(&reply).is_err() {
            return;
        }
    }
}

/// A new, empty folder for one test.
fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("relay-cli-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn relay(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_relay"));
    c.current_dir(dir)
        .env("RELAY_DATA_DIR", dir.join("data"))
        .stdin(Stdio::null());
    for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        c.env_remove(proxy).env_remove(proxy.to_lowercase());
    }
    c
}

fn run(dir: &Path, args: &[&str]) -> Output {
    relay(dir).args(args).output().unwrap()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn several_links_are_several_files_in_the_folder() {
    let dir = folder("several");
    let s = Server::start(&[
        ("/a.bin", b"first"),
        ("/b.bin", b"second"),
        ("/other/a.bin", b"another file"),
    ]);
    let (a, b, other) = (s.url("/a.bin"), s.url("/b.bin"), s.url("/other/a.bin"));
    let args = ["-d", "new/place", &a, &b, &other, &a];
    let o = run(&dir, &args);
    assert!(o.status.success(), "{}", err(&o));
    let at = |name: &str| dir.join("new/place").join(name);
    assert_eq!(read(at("a.bin")), "first");
    assert_eq!(read(at("b.bin")), "second");
    // Its own name, not over the first.
    assert_eq!(read(at("a (2).bin")), "another file");
    assert!(err(&o).contains("[3/3] a.bin"), "{}", err(&o));
    assert!(out(&o).contains("Downloaded 3 of 3 files"), "{}", out(&o));

    // Again: everything is there already.
    let o = run(&dir, &args);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).matches("is here already").count(), 3, "{}", out(&o));
    assert_eq!(std::fs::read_dir(dir.join("new/place")).unwrap().count(), 3);
}

#[test]
fn one_failure_doesnt_stop_the_rest() {
    let dir = folder("failure");
    let s = Server::start(&[("/b.bin", b"second")]);
    let o = run(&dir, &[&s.url("/gone.bin"), &s.url("/b.bin")]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(read(dir.join("b.bin")), "second");
    assert!(err(&o).contains("no file at this link"), "{}", err(&o));
    assert!(
        out(&o).contains("Downloaded 1 of 2 files; failed: gone.bin"),
        "{}",
        out(&o)
    );
}

#[test]
fn a_list_of_links_from_a_file_and_from_standard_input() {
    let dir = folder("list");
    let s = Server::start(&[("/a.bin", b"first"), ("/b.bin", b"second")]);
    let list = format!("# mine\n{}\n\n{}\n", s.url("/a.bin"), s.url("/b.bin"));
    std::fs::write(dir.join("links.txt"), &list).unwrap();
    let o = run(&dir, &["-i", "links.txt", "-d", "one"]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(read(dir.join("one/b.bin")), "second");

    let mut child = relay(&dir)
        .args(["-i", "-", "-d", "two"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(list.as_bytes()).unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert_eq!(read(dir.join("two/a.bin")), "first");

    let o = run(&dir, &["-i", "missing.txt"]);
    assert!(err(&o).contains("there's no such file"), "{}", err(&o));
}

#[test]
fn mirrors_are_one_file() {
    let dir = folder("mirrors");
    let body = vec![7u8; 300_000];
    let one = Server::start(&[("/a.bin", &body)]);
    let two = Server::start(&[("/copy.bin", &body)]);
    let o = run(
        &dir,
        &[
            &one.url("/a.bin"),
            "--mirror",
            &two.url("/copy.bin"),
            "-o",
            "x.bin",
        ],
    );
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(std::fs::read(dir.join("x.bin")).unwrap(), body);
    assert!(err(&o).contains("from 2 mirrors"), "{}", err(&o));
    assert!(two.asked("/copy.bin") > 0);
}

#[test]
fn the_name_and_the_folder() {
    let dir = folder("name");
    let s = Server::start(&[("/a.bin", b"first")]);
    let a = s.url("/a.bin");
    let o = run(&dir, &[&a, "-d", "sub", "-o", "mine.bin"]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(read(dir.join("sub/mine.bin")), "first");
    // A path in -o works too.
    let full = dir.join("deep/er/mine.bin");
    let o = run(&dir, &[&a, "-o", full.to_str().unwrap()]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(read(full), "first");

    for (args, says) in [
        (vec![a.as_str(), "-o", "sub"], "use -d for the folder"),
        (vec![&a, "http://127.0.0.1/b", "-o", "x"], "-o names one"),
        (vec!["x.torrent", "-o", "x"], "a torrent names its own"),
        (vec![&a, "http://127.0.0.1/b", "--mirror", &a], "--mirror"),
        (vec![&a, "http://localhost/b", "-u", "me:pw"], "-u would"),
    ] {
        let o = run(&dir, &args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(err(&o).contains(says), "{args:?}: {}", err(&o));
    }
}

#[test]
fn a_different_file_of_the_same_name_is_kept() {
    let dir = folder("kept");
    let s = Server::start(&[("/a.bin", b"first")]);
    std::fs::write(dir.join("a.bin"), "something of mine").unwrap();
    let o = run(&dir, &[&s.url("/a.bin")]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(read(dir.join("a.bin")), "something of mine");
    assert_eq!(read(dir.join("a (2).bin")), "first");
}

#[test]
fn errors_name_the_server_and_what_to_try() {
    let dir = folder("errors");
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let link = format!("http://127.0.0.1:{port}/a.bin");
    let o = run(&dir, &[&link]);
    assert_eq!(o.status.code(), Some(1));
    let text = err(&o);
    let want = format!("error: can't connect to 127.0.0.1:{port}");
    assert!(text.contains(&want), "{text}");
    assert!(text.contains("--proxy http://host:port"), "{text}");

    let o = run(&dir, &["ftp://example.com/a"]);
    assert!(err(&o).contains("can't download ftp://"), "{}", err(&o));
    let o = run(&dir, &["lsit"]);
    assert!(err(&o).contains("isn't a link or a command"), "{}", err(&o));
}

#[test]
fn without_a_link_it_shows_examples() {
    let dir = folder("nothing");
    let o = run(&dir, &[]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("Examples:"), "{}", err(&o));
    let o = run(&dir, &["--help"]);
    assert!(o.status.success());
    assert!(out(&o).contains("Examples:") && out(&o).contains("--no-upnp"));
    // The short help keeps to what's used most.
    let o = run(&dir, &["-h"]);
    assert!(!out(&o).contains("--no-upnp"));
}

mod app {
    use super::*;
    use relay_ipc::{serve, Endpoint, JobInfo, Request, Response};

    type Jobs = Arc<Mutex<Vec<(JobInfo, relay_ipc::AddLinks)>>>;

    /// Something that answers as the app does.
    fn app(dir: &Path) -> (tokio::runtime::Runtime, Jobs) {
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let jobs: Jobs = Arc::default();
        let list = jobs.clone();
        let _inside = rt.enter();
        serve(&Endpoint::for_data_dir(&data), move |request| {
            let list = list.clone();
            async move { answer(&list, request) }
        })
        .unwrap();
        drop(_inside);
        (rt, jobs)
    }

    fn answer(list: &Jobs, request: Request) -> Response {
        let mut list = list.lock().unwrap();
        let mut set = |id: u64, status: &str| {
            let job = list.iter_mut().find(|(j, _)| j.id == id).unwrap();
            job.0.status = status.into();
            Response::ok()
        };
        match request {
            Request::Add(add) => {
                let id = list.len() as u64 + 1;
                let job = JobInfo {
                    id,
                    name: add.sources[0].rsplit('/').next().unwrap().into(),
                    status: "downloading".into(),
                    size: Some(1000),
                    downloaded: 250,
                    speed: 1024.0,
                    path: None,
                    error: None,
                    queue: add.queue.clone(),
                };
                list.push((job, add));
                Response {
                    ok: true,
                    id: Some(id),
                    ..Response::default()
                }
            }
            Request::List => Response {
                ok: true,
                jobs: Some(list.iter().rev().map(|(j, _)| j.clone()).collect()),
                ..Response::default()
            },
            Request::Pause { id } => set(id, "paused"),
            Request::Resume { id } => set(id, "downloading"),
            _ => Response::error("not in this test"),
        }
    }

    #[test]
    fn add_list_pause_and_resume() {
        let dir = folder("app");
        let (_rt, jobs) = app(&dir);
        let o = run(
            &dir,
            &[
                "add",
                "https://example.com/a.zip",
                "example.com/b.zip",
                "-d",
                "here",
                "--queue",
                "Tonight",
            ],
        );
        assert!(o.status.success(), "{}", err(&o));
        assert!(out(&o).contains("Added to Tonight: a.zip"), "{}", out(&o));
        {
            let jobs = jobs.lock().unwrap();
            assert_eq!(jobs.len(), 2);
            assert_eq!(jobs[1].1.sources, ["https://example.com/b.zip"]);
            // The app is in another folder: it gets the whole path.
            let to = jobs[0].1.dir.clone().unwrap();
            assert!(to.is_absolute() && to.ends_with("here"), "{to:?}");
        }

        let o = run(&dir, &["list"]);
        assert!(out(&o).contains("downloading  25%"), "{}", out(&o));
        assert!(out(&o).contains("b.zip"), "{}", out(&o));

        let o = run(&dir, &["pause", "1"]);
        assert!(out(&o).contains("Paused: a.zip"), "{}", out(&o));
        assert_eq!(jobs.lock().unwrap()[0].0.status, "paused");
        let o = run(&dir, &["pause", "--all"]);
        assert_eq!(out(&o).matches("Paused:").count(), 1, "{}", out(&o));
        let o = run(&dir, &["resume", "--all"]);
        assert_eq!(out(&o).matches("Resumed:").count(), 2, "{}", out(&o));

        let o = run(&dir, &["pause", "99"]);
        assert_eq!(o.status.code(), Some(1));
        assert!(err(&o).contains("no download number 99"), "{}", err(&o));
        let o = run(&dir, &["pause"]);
        assert_eq!(o.status.code(), Some(2));

        let o = run(&dir, &["list", "--json"]);
        let list: Vec<JobInfo> = serde_json::from_str(&out(&o)).unwrap();
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn list_and_pause_say_when_it_isnt_running() {
        let dir = folder("app-off");
        for args in [&["list"][..], &["pause", "1"]] {
            let o = run(&dir, args);
            assert_eq!(o.status.code(), Some(1));
            assert!(err(&o).contains("Relay isn't running"), "{}", err(&o));
        }
    }
}

/// Small Linux systems come without certificates: say so, instead of blaming
/// the link.
#[cfg(target_os = "linux")]
#[test]
fn says_when_the_system_has_no_certificates() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_relay"))
        .arg("https://example.com/file.zip")
        .env("SSL_CERT_FILE", "/nowhere")
        .env("SSL_CERT_DIR", "/nowhere")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(said.contains("ca-certificates"), "{said}");
}
