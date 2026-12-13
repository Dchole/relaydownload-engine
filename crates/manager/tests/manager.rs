//! The manager against the engine's local test server.

#[path = "../../engine/tests/common/mod.rs"]
mod common;

use common::{serve, test_data, ServerOptions};
use dm_manager::{AddRequest, Job, JobId, Manager, Settings, Status};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Handle;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dm-manager-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(work: &Path) -> Manager {
    Manager::open(
        &work.join("data"),
        work.join("downloads"),
        Handle::current(),
    )
    .unwrap()
}

fn add(m: &Manager, url: &str) -> JobId {
    m.add(AddRequest {
        sources: vec![url.into()],
        ..Default::default()
    })
    .unwrap()
}

/// Wait until the job satisfies `done`, or fail after `secs`.
async fn wait_for(m: &Manager, id: JobId, secs: u64, done: impl Fn(&Job) -> bool) -> Job {
    let mut changes = m.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(j) = m.job(id) {
            if done(&j) {
                return j;
            }
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            panic!("timed out; job is {:?}", m.job(id));
        }
        let _ = tokio::time::timeout(left, changes.changed()).await;
    }
}

fn completed(j: &Job) -> bool {
    assert_ne!(j.status, Status::Failed, "failed: {:?}", j.error);
    j.status == Status::Completed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_and_remembers_the_list() {
    let work = temp_dir("basic");
    let data = Arc::new(test_data(3_000_000, 1));
    let server = serve(data.clone(), ServerOptions::default()).await;
    let m = open(&work);
    let id = add(&m, &server.url);
    let job = wait_for(&m, id, 30, completed).await;
    let path = work.join("downloads").join("file.bin");
    assert_eq!(job.path.as_deref(), Some(path.as_path()));
    assert_eq!(job.name.as_deref(), Some("file.bin"));
    assert_eq!(job.downloaded, 3_000_000);
    assert_eq!(std::fs::read(&path).unwrap(), *data);

    // The list survives a restart.
    m.shutdown(Duration::from_secs(5)).await;
    drop(m);
    let m = open(&work);
    let jobs = m.jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, Status::Completed);
    assert_eq!(jobs[0].path.as_deref(), Some(path.as_path()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_runs_a_limited_number_at_once() {
    let work = temp_dir("queue");
    let data = Arc::new(test_data(1_000_000, 2));
    let slow = ServerOptions {
        rate: Some(1_000_000),
        ..Default::default()
    };
    let a = serve(data.clone(), slow.clone()).await;
    let b = serve(data.clone(), slow).await;
    let m = open(&work);
    m.set_settings(Settings {
        max_active: 1,
        connections: Some(2),
        ..m.settings()
    });
    let first = add(&m, &a.url);
    let second = add(&m, &b.url);
    wait_for(&m, first, 10, |j| j.status == Status::Downloading).await;
    assert_eq!(m.job(second).unwrap().status, Status::Queued);
    wait_for(&m, first, 30, completed).await;
    let job = wait_for(&m, second, 30, completed).await;
    // Same name from two servers: the second gets a free one.
    assert_eq!(job.name.as_deref(), Some("file (2).bin"));
    assert_eq!(std::fs::read(job.path.unwrap()).unwrap(), *data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pauses_and_resumes() {
    let work = temp_dir("pause");
    let data = Arc::new(test_data(3_000_000, 3));
    let server = serve(
        data.clone(),
        ServerOptions {
            rate: Some(500_000),
            ..Default::default()
        },
    )
    .await;
    let m = open(&work);
    let id = add(&m, &server.url);
    wait_for(&m, id, 10, |j| j.downloaded > 300_000).await;
    m.pause(id);
    let job = wait_for(&m, id, 10, |j| j.status == Status::Paused).await;
    assert!(job.downloaded < 3_000_000);
    let part = work.join("downloads").join("file.bin.part");
    assert!(part.exists());
    m.resume(id);
    let job = wait_for(&m, id, 60, completed).await;
    assert_eq!(std::fs::read(job.path.unwrap()).unwrap(), *data);
    assert!(!part.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_running_at_exit_resume_on_the_next_start() {
    let work = temp_dir("restart");
    let data = Arc::new(test_data(3_000_000, 4));
    let server = serve(
        data.clone(),
        ServerOptions {
            rate: Some(500_000),
            ..Default::default()
        },
    )
    .await;
    let m = open(&work);
    let id = add(&m, &server.url);
    wait_for(&m, id, 10, |j| j.downloaded > 300_000).await;
    m.shutdown(Duration::from_secs(5)).await;
    drop(m);

    let m = open(&work);
    let job = m.job(id).unwrap();
    assert!(job.downloaded > 0, "progress was saved");
    let job = wait_for(&m, id, 60, completed).await;
    assert_eq!(std::fs::read(job.path.unwrap()).unwrap(), *data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removes_a_running_download_and_its_files() {
    let work = temp_dir("remove");
    let data = Arc::new(test_data(3_000_000, 5));
    let server = serve(
        data,
        ServerOptions {
            rate: Some(500_000),
            ..Default::default()
        },
    )
    .await;
    let m = open(&work);
    let id = add(&m, &server.url);
    wait_for(&m, id, 10, |j| j.downloaded > 100_000).await;
    let part = work.join("downloads").join("file.bin.part");
    assert!(part.exists());
    m.remove(id, true);
    assert!(m.job(id).is_none(), "hidden at once");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while part.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!part.exists());
    assert!(m.jobs().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failures_are_reported_and_can_be_retried() {
    let work = temp_dir("fail");
    // A port with nothing listening.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let m = open(&work);
    m.set_settings(Settings {
        timeout_secs: 2,
        ..m.settings()
    });
    let url = format!("http://127.0.0.1:{port}/x.bin");
    let id = add(&m, &url);
    let job = wait_for(&m, id, 30, |j| j.status == Status::Failed).await;
    assert!(job.error.is_some());

    assert!(m
        .add(AddRequest {
            sources: vec![url],
            ..Default::default()
        })
        .unwrap_err()
        .contains("already in the list"));
    assert!(m.add(AddRequest::default()).is_err());
    assert!(m
        .add(AddRequest {
            sources: vec!["ftp://example.com/x".into()],
            ..Default::default()
        })
        .is_err());

    // Retrying queues it again. (With the only slot taken by a download
    // that hangs, it stays queued long enough to look at.)
    let hang = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    m.set_settings(Settings {
        max_active: 1,
        ..m.settings()
    });
    let blocker = add(&m, &format!("http://{}/h.bin", hang.local_addr().unwrap()));
    assert_eq!(m.job(blocker).unwrap().status, Status::Starting);
    m.resume(id);
    let job = m.job(id).unwrap();
    assert_eq!(job.status, Status::Queued);
    assert_eq!(job.error, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sends_the_browsers_cookies_and_forgets_them_when_done() {
    use dm_manager::{BrowserContext, Cookie};
    let work = temp_dir("browser");
    let data = Arc::new(test_data(1_500_000, 7));
    let opts = ServerOptions {
        require: vec![
            "cookie: sid=secret-session".into(),
            "referer: http://127.0.0.1/page".into(),
        ],
        ..Default::default()
    };
    let server = serve(data.clone(), opts).await;
    let m = open(&work);

    // Without the browser's cookies the server refuses.
    let plain = add(&m, &server.url);
    let job = wait_for(&m, plain, 30, |j| j.status == Status::Failed).await;
    let error = job.error.unwrap();
    assert!(error.contains("refused access (HTTP 403)"), "{error}");
    m.remove(plain, false);

    let id = m
        .add(AddRequest {
            sources: vec![server.url.clone()],
            browser: Some(BrowserContext {
                referrer: Some("http://127.0.0.1/page".into()),
                user_agent: None,
                cookies: vec![Cookie {
                    name: "sid".into(),
                    value: "secret-session".into(),
                    domain: "127.0.0.1".into(),
                    host_only: true,
                    path: "/".into(),
                    secure: false,
                }],
            }),
            ..Default::default()
        })
        .unwrap();
    let job = wait_for(&m, id, 30, completed).await;
    assert_eq!(std::fs::read(job.path.unwrap()).unwrap(), *data);

    m.shutdown(Duration::from_secs(5)).await;
    let saved = std::fs::read_to_string(work.join("data").join("downloads.json")).unwrap();
    assert!(saved.contains("http://127.0.0.1/page"));
    assert!(
        !saved.contains("secret-session"),
        "cookies kept after completion"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(work.join("data").join("downloads.json")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }
}
