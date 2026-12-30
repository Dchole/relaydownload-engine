//! The manager against the engine's local test server.

#[path = "../../engine/tests/common/mod.rs"]
mod common;

use common::{serve, test_data, ServerOptions};
use relay_manager::{
    AddRequest, Category, Damage, Damaged, Job, JobId, Kind, Manager, Schedule, Settings, Status,
    Whereabouts,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("relay-manager-{name}-{}", std::process::id()));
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
async fn a_name_asked_for_replaces_the_servers() {
    let work = temp_dir("named");
    let data = Arc::new(test_data(200_000, 9));
    let server = serve(data.clone(), ServerOptions::default()).await;
    let m = open(&work);
    let id = m
        .add(AddRequest {
            sources: vec![server.url.clone()],
            name: Some("Lecture 4 – notes.html".into()),
            ..Default::default()
        })
        .unwrap();
    let job = wait_for(&m, id, 30, completed).await;
    let path = work
        .join("downloads/Documents")
        .join("Lecture 4 – notes.html");
    assert_eq!(job.path.as_deref(), Some(path.as_path()));
    assert_eq!(job.name.as_deref(), Some("Lecture 4 – notes.html"));
    assert_eq!(std::fs::read(&path).unwrap(), *data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_are_sorted_into_folders_by_type() {
    let work = temp_dir("sorted");
    let downloads = work.join("downloads");
    let data = Arc::new(test_data(100_000, 4));
    let server = |filename: &str, content_type: Option<&str>| {
        serve(
            data.clone(),
            ServerOptions {
                filename: Some(filename.into()),
                content_type: content_type.map(Into::into),
                ..Default::default()
            },
        )
    };
    let m = open(&work);
    let run = |url: String, dir: Option<PathBuf>| {
        let id = m
            .add(AddRequest {
                sources: vec![url],
                dir,
                ..Default::default()
            })
            .unwrap();
        wait_for(&m, id, 30, completed)
    };

    // By the name the server gives, not the link's.
    let film = server("Film (2024).mkv", None).await;
    let job = run(film.url.clone(), None).await;
    assert_eq!(job.path, Some(downloads.join("Video/Film (2024).mkv")));
    assert_eq!(job.category, Some(Category::Video));
    assert!(!job.sort);
    // No extension: what the server says it is.
    let setup = server("", Some("application/x-msdownload")).await;
    let job = run(setup.url.replace("file.bin", "get"), None).await;
    assert_eq!(job.path, Some(downloads.join("Programs/get")));
    // Neither: the download folder itself.
    let job = run(server("data", None).await.url, None).await;
    assert_eq!(job.path, Some(downloads.join("data")));
    // A folder chosen for it wins.
    let job = run(server("b.zip", None).await.url, Some(work.join("mine"))).await;
    assert_eq!(job.path, Some(work.join("mine/b.zip")));

    // A type's folder can be moved; sorting can be turned off.
    let mut s = m.settings();
    s.type_folders
        .insert(Category::Archives, work.join("all archives"));
    m.set_settings(s.clone()).unwrap();
    let job = run(server("c.zip", None).await.url, None).await;
    assert_eq!(job.path, Some(work.join("all archives/c.zip")));
    m.set_settings(Settings {
        sort_by_type: false,
        ..s
    })
    .unwrap();
    let job = run(server("d.mp3", None).await.url, None).await;
    assert_eq!(job.path, Some(downloads.join("d.mp3")));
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
    })
    .unwrap();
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
            rate: Some(100_000),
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
            rate: Some(100_000),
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

/// A list that a power cut damaged comes back from its second copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_list_is_restored() {
    let work = temp_dir("damaged");
    let data = Arc::new(test_data(300_000, 4));
    let server = serve(data.clone(), ServerOptions::default()).await;
    let m = open(&work);
    assert_eq!(m.damaged(), Damaged::default());
    let id = add(&m, &server.url);
    wait_for(&m, id, 10, completed).await;
    let copy = work.join("data/downloads.json.bak");
    for _ in 0..100 {
        if copy.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    m.shutdown(Duration::from_secs(5)).await;
    drop(m);

    std::fs::write(work.join("data/downloads.json"), [0u8; 500]).unwrap();
    let m = open(&work);
    assert_eq!(m.damaged().list, Some(Damage::Restored));
    assert_eq!(m.damaged().settings, None);
    assert_eq!(
        m.job(id).unwrap().sources,
        std::slice::from_ref(&server.url)
    );
    m.shutdown(Duration::from_secs(5)).await;
    drop(m);
    assert_eq!(open(&work).damaged(), Damaged::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removes_a_running_download_and_its_files() {
    let work = temp_dir("remove");
    let data = Arc::new(test_data(3_000_000, 5));
    let server = serve(
        data,
        ServerOptions {
            rate: Some(100_000),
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
        auto_retries: 2,
        ..m.settings()
    })
    .unwrap();
    let url = format!("http://127.0.0.1:{port}/x.bin");
    let id = add(&m, &url);

    // A network failure: it waits to be tried again by itself, a minute
    // later, then five; resuming tries at once. The error stays meanwhile.
    let job = wait_for(&m, id, 30, |j| j.retry_at.is_some()).await;
    assert_eq!(job.status, Status::Queued);
    assert_eq!(job.retries, 1);
    // Windows takes a few seconds to find that nothing listens.
    let wait = job.retry_at.unwrap() - job.added;
    assert!((59..=75).contains(&wait), "{wait}");
    assert!(job.error.is_some());
    m.resume(id);
    let job = wait_for(&m, id, 30, |j| j.retries == 2 && j.retry_at.is_some()).await;
    assert_eq!(job.status, Status::Queued);
    let wait = job.retry_at.unwrap() - relay_manager_now();
    assert!((295..=301).contains(&wait), "{wait}");
    // Out of retries: it fails.
    m.resume(id);
    let job = wait_for(&m, id, 30, |j| j.status == Status::Failed).await;
    assert!(job.error.is_some());
    assert_eq!(job.retry_at, None);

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
    })
    .unwrap();
    let blocker = add(&m, &format!("http://{}/h.bin", hang.local_addr().unwrap()));
    assert_eq!(m.job(blocker).unwrap().status, Status::Starting);
    m.resume(id);
    let job = m.job(id).unwrap();
    assert_eq!(job.status, Status::Queued);
    assert_eq!(job.retries, 0);
    // The reason stays in view until it completes.
    assert!(job.error.is_some());
}

fn relay_manager_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sends_the_browsers_cookies_and_forgets_them_when_done() {
    use relay_manager::{BrowserContext, Cookie};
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

/// A schedule that allows nothing: no day is chosen.
fn closed() -> Schedule {
    Schedule {
        enabled: true,
        days: [false; 7],
        ..Schedule::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_schedule_holds_the_queue() {
    let work = temp_dir("schedule");
    let data = Arc::new(test_data(400_000, 7));
    let server = serve(data.clone(), ServerOptions::default()).await;
    let m = open(&work);
    m.set_settings(Settings {
        schedule: closed(),
        ..m.settings()
    })
    .unwrap();
    let mut done = m.queue_done();
    let id = add(&m, &server.url);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(m.job(id).unwrap().status, Status::Queued);

    // Started by hand, it runs anyway.
    m.start_now(id);
    wait_for(&m, id, 30, completed).await;
    tokio::time::timeout(Duration::from_secs(5), done.changed())
        .await
        .expect("the queue ran out")
        .unwrap();

    // Others wait until the schedule allows them.
    let second = serve(data.clone(), ServerOptions::default()).await;
    let id = add(&m, &second.url);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(m.job(id).unwrap().status, Status::Queued);
    m.set_settings(Settings {
        schedule: Schedule::default(),
        ..m.settings()
    })
    .unwrap();
    let job = wait_for(&m, id, 30, completed).await;
    assert_eq!(std::fs::read(job.path.unwrap()).unwrap(), *data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_schedule_ending_sends_downloads_back_to_the_queue() {
    let work = temp_dir("schedule-end");
    let data = Arc::new(test_data(3_000_000, 8));
    let server = serve(
        data.clone(),
        ServerOptions {
            rate: Some(100_000),
            ..Default::default()
        },
    )
    .await;
    let m = open(&work);
    let id = add(&m, &server.url);
    wait_for(&m, id, 10, |j| j.downloaded > 300_000).await;
    m.set_settings(Settings {
        schedule: closed(),
        ..m.settings()
    })
    .unwrap();
    let job = wait_for(&m, id, 10, |j| !j.status.is_running()).await;
    assert_eq!(job.status, Status::Queued);
    assert!(job.downloaded < 3_000_000);
    m.set_settings(Settings {
        schedule: Schedule::default(),
        ..m.settings()
    })
    .unwrap();
    let job = wait_for(&m, id, 60, completed).await;
    assert_eq!(std::fs::read(job.path.unwrap()).unwrap(), *data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_speed_limit_for_all_downloads() {
    let work = temp_dir("limit");
    let data = Arc::new(test_data(600_000, 9));
    let a = serve(data.clone(), ServerOptions::default()).await;
    let b = serve(data.clone(), ServerOptions::default()).await;
    let m = open(&work);
    m.set_settings(Settings {
        speed_limit: Some(400_000),
        ..m.settings()
    })
    .unwrap();
    let started = std::time::Instant::now();
    let (x, y) = (add(&m, &a.url), add(&m, &b.url));
    wait_for(&m, x, 30, completed).await;
    wait_for(&m, y, 30, completed).await;
    // 1.2 MB at 400 kB/s, less the first burst.
    let secs = started.elapsed().as_secs_f64();
    assert!(secs > 2.3, "too fast: {secs:.1}s");

    // Lifting it takes effect at once.
    m.set_settings(Settings {
        speed_limit: None,
        ..m.settings()
    })
    .unwrap();
    let c = serve(Arc::new(test_data(2_000_000, 10)), ServerOptions::default()).await;
    let started = std::time::Instant::now();
    let z = add(&m, &c.url);
    wait_for(&m, z, 30, completed).await;
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn named_queues_keep_their_own_hours_numbers_and_speed() {
    let work = temp_dir("queues");
    let data = Arc::new(test_data(600_000, 11));
    // Slow enough to be still running, at 16 connections, while the work
    // queue's downloads start and finish.
    let slow = ServerOptions {
        rate: Some(15_000),
        ..Default::default()
    };
    let main_server = serve(data.clone(), slow).await;
    let (c, d) = (
        serve(data.clone(), ServerOptions::default()).await,
        serve(data.clone(), ServerOptions::default()).await,
    );
    let night_server = serve(data.clone(), ServerOptions::default()).await;
    let m = open(&work);
    m.set_settings(Settings {
        max_active: 1,
        ..m.settings()
    })
    .unwrap();
    let night = m.add_queue("Night").unwrap();
    let work_q = m.add_queue("Work").unwrap();
    assert_ne!(night, work_q);
    // Names are its own.
    assert!(m.add_queue("night").is_err());
    assert!(m.add_queue("Main queue").is_err());
    assert!(m.add_queue("  ").is_err());
    let mut settings = m.settings();
    for q in &mut settings.queues {
        if q.id == night {
            q.schedule = closed();
        } else {
            q.max_active = 2;
            q.speed_limit = Some(300_000);
        }
    }
    m.set_settings(settings).unwrap();
    assert_eq!(m.settings().queue_named("work"), Some(Some(work_q)));

    let in_queue = |url: &str, queue: Option<u32>| {
        m.add(AddRequest {
            sources: vec![url.into()],
            queue,
            ..Default::default()
        })
        .unwrap()
    };
    // The main queue's one slot doesn't hold up the others'.
    let main_job = in_queue(&main_server.url, None);
    wait_for(&m, main_job, 10, |j| j.status == Status::Downloading).await;
    let started = std::time::Instant::now();
    let (x, y) = (
        in_queue(&c.url, Some(work_q)),
        in_queue(&d.url, Some(work_q)),
    );
    let late = in_queue(&night_server.url, Some(night));
    wait_for(&m, x, 10, |j| {
        j.status.is_running() || j.status == Status::Completed
    })
    .await;
    wait_for(&m, y, 10, |j| {
        j.status.is_running() || j.status == Status::Completed
    })
    .await;
    assert_eq!(m.job(x).unwrap().queue, Some(work_q));
    wait_for(&m, x, 30, completed).await;
    wait_for(&m, y, 30, completed).await;
    // 1.2 MB within the queue's 300 kB/s, less the first burst.
    let secs = started.elapsed().as_secs_f64();
    assert!(secs > 3.3, "too fast for the queue's limit: {secs:.1}s");
    // The night queue's hours haven't come.
    assert_eq!(m.job(late).unwrap().status, Status::Queued);

    // Stopped and started as a whole.
    m.stop_queue(Some(night));
    assert_eq!(m.job(late).unwrap().status, Status::Paused);
    m.start_queue(Some(night));
    assert_eq!(m.job(late).unwrap().status, Status::Queued);

    // Moved to the main queue, it goes when the main queue has room.
    m.move_to_queue(&[late], None).unwrap();
    wait_for(&m, main_job, 30, completed).await;
    wait_for(&m, late, 30, completed).await;

    // Moved while running, to a queue whose hours haven't come: it goes
    // back in line.
    let moved = in_queue(&main_server.url, None);
    wait_for(&m, moved, 10, |j| j.status == Status::Downloading).await;
    m.move_to_queue(&[moved], Some(night)).unwrap();
    wait_for(&m, moved, 10, |j| j.status == Status::Queued).await;
    assert_eq!(m.job(moved).unwrap().queue, Some(night));

    // A removed queue's downloads are in the main one, after a restart too.
    let mut settings = m.settings();
    settings.queues.retain(|q| q.id != work_q);
    m.set_settings(settings).unwrap();
    assert_eq!(m.job(x).unwrap().queue, None);
    assert!(m.move_to_queue(&[x], Some(work_q)).is_err());
    m.move_to_queue(&[x], Some(night)).unwrap();
    m.shutdown(Duration::from_secs(5)).await;
    drop(m);
    let m = open(&work);
    assert_eq!(m.job(x).unwrap().queue, Some(night));
    assert_eq!(m.settings().queue_name(Some(night)), "Night");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refuses_a_proxy_it_cannot_use() {
    let work = temp_dir("proxy");
    let m = open(&work);
    let err = m
        .set_settings(Settings {
            proxy: Some("ftp://proxy.example:21".into()),
            ..m.settings()
        })
        .unwrap_err();
    assert!(err.contains("proxy"), "{err}");
    assert_eq!(m.settings().proxy, None);
}

/// A server for a small HLS stream: a playlist and three parts of a
/// transport stream.
async fn serve_stream(parts: Vec<Vec<u8>>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n");
    for i in 0..parts.len() {
        playlist.push_str(&format!("#EXTINF:4.0,\npart{i}.ts\n"));
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    let parts = Arc::new(parts);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let (parts, playlist) = (parts.clone(), playlist.clone());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (kind, body) = if path == "/show/master.m3u8" {
                    ("application/vnd.apple.mpegurl", playlist.into_bytes())
                } else if let Some(i) = path
                    .strip_prefix("/show/part")
                    .and_then(|p| p.strip_suffix(".ts"))
                    .and_then(|i| i.parse::<usize>().ok())
                    .filter(|i| *i < parts.len())
                {
                    ("video/mp2t", parts[i].clone())
                } else {
                    let _ = sock
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });
    format!("{base}/show/master.m3u8")
}

/// Bytes that look like a transport stream: a sync byte every 188.
fn ts_part(seed: u8) -> Vec<u8> {
    (0..188 * 50)
        .map(|i| if i % 188 == 0 { 0x47 } else { (i as u8) ^ seed })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_a_video_stream() {
    let work = temp_dir("stream");
    let parts: Vec<Vec<u8>> = (1..=3).map(ts_part).collect();
    let url = serve_stream(parts.clone()).await;
    let m = open(&work);
    // No ffmpeg: the stream is kept as it comes.
    m.set_settings(Settings {
        ffmpeg: Some(work.join("no-ffmpeg")),
        ..m.settings()
    })
    .unwrap();
    let id = add(&m, &url);
    assert_eq!(m.job(id).unwrap().kind, Kind::Media);
    assert_eq!(m.job(id).unwrap().name.as_deref(), Some("show"));
    let job = wait_for(&m, id, 30, completed).await;
    let path = work.join("downloads/Video").join("show.ts");
    assert_eq!(job.path.as_deref(), Some(path.as_path()));
    assert_eq!(job.name.as_deref(), Some("show.ts"));
    assert_eq!(std::fs::read(&path).unwrap(), parts.concat());
    assert_eq!(job.downloaded, parts.concat().len() as u64);

    // A name of its own, made safe for a file.
    let id = m
        .add(AddRequest {
            sources: vec![url.clone()],
            name: Some("Live: AC/DC".into()),
            ..Default::default()
        })
        .unwrap();
    let job = wait_for(&m, id, 30, completed).await;
    assert_eq!(job.name.as_deref(), Some("Live AC-DC.ts"));

    // Removing it with its files leaves nothing behind.
    m.remove(id, true);
    assert!(!work.join("downloads").join("Live AC-DC.ts").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_file_can_be_downloaded_again() {
    let work = temp_dir("again");
    let data = Arc::new(test_data(400_000, 5));
    let server = serve(data.clone(), ServerOptions::default()).await;
    let m = open(&work);
    let id = add(&m, &server.url);
    let job = wait_for(&m, id, 30, completed).await;
    let path = job.path.unwrap();

    // With its folder too. It comes back in the same place.
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    m.download_again(id);
    let job = wait_for(&m, id, 30, completed).await;
    assert_eq!(job.path.as_ref(), Some(&path));
    assert_eq!(std::fs::read(&path).unwrap(), *data);
    assert_eq!(m.jobs().len(), 1);

    // Another file took its name: that one isn't touched.
    std::fs::write(&path, "mine").unwrap();
    m.download_again(id);
    let job = wait_for(&m, id, 30, completed).await;
    assert_eq!(std::fs::read(&path).unwrap(), b"mine");
    assert_eq!(job.name.as_deref(), Some("file (2).bin"));

    // A stream keeps its name.
    let parts: Vec<Vec<u8>> = (1..=2).map(ts_part).collect();
    m.set_settings(Settings {
        ffmpeg: Some(work.join("no-ffmpeg")),
        ..m.settings()
    })
    .unwrap();
    let id = add(&m, &serve_stream(parts.clone()).await);
    let first = wait_for(&m, id, 30, completed).await;
    let path = first.path.unwrap();
    std::fs::remove_file(&path).unwrap();
    m.download_again(id);
    let job = wait_for(&m, id, 30, completed).await;
    assert_eq!(job.path.as_ref(), Some(&path));
    assert_eq!(std::fs::read(&path).unwrap(), parts.concat());
}

/// The app notes what a finished file can be known by in the background.
async fn marked(work: &Path) {
    for _ in 0..200 {
        let list = std::fs::read_to_string(work.join("data/downloads.json")).unwrap_or_default();
        if list.contains("\"mark\"") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the finished file was never marked");
}

#[tokio::test]
async fn a_moved_file_is_followed() {
    let work = temp_dir("follow");
    let data = Arc::new(test_data(300_000, 6));
    let server = serve(data.clone(), ServerOptions::default()).await;
    let m = open(&work);
    let id = add(&m, &server.url);
    let path = wait_for(&m, id, 30, completed).await.path.unwrap();
    marked(&work).await;
    assert_eq!(m.find_file(id), Whereabouts::There(path.clone()));

    // Renamed; then the app is closed and opened, and it's renamed again.
    let renamed = path.with_file_name("my film.bin");
    std::fs::rename(&path, &renamed).unwrap();
    assert_eq!(m.find_file(id), Whereabouts::Moved(renamed.clone()));
    let job = m.job(id).unwrap();
    assert_eq!(job.name.as_deref(), Some("my film.bin"));
    assert_eq!(job.path, Some(renamed.clone()));
    m.shutdown(Duration::from_secs(5)).await;
    drop(m);
    let m = open(&work);
    std::fs::rename(&renamed, &path).unwrap();
    assert_eq!(m.find_file(id), Whereabouts::Moved(path.clone()));

    // Saved by a program that writes a new file and swaps it in.
    std::fs::write(path.with_extension("new"), "edited").unwrap();
    std::fs::rename(path.with_extension("new"), &path).unwrap();
    assert_eq!(m.find_file(id), Whereabouts::There(path.clone()));

    // Gone, and shown by the user.
    let elsewhere = work.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(m.find_file(id), Whereabouts::Gone);
    std::fs::write(elsewhere.join("copy.bin"), "copy").unwrap();
    m.file_is_at(id, &elsewhere.join("copy.bin"));
    let there = Whereabouts::There(elsewhere.join("copy.bin"));
    assert_eq!(m.find_file(id), there);
    assert_eq!(m.job(id).unwrap().dir, elsewhere);
}

#[tokio::test]
async fn a_finished_file_can_be_moved() {
    let work = temp_dir("move");
    let data = Arc::new(test_data(3_000_000, 7));
    let server = serve(data.clone(), ServerOptions::default()).await;
    let m = open(&work);
    let id = add(&m, &server.url);
    let path = wait_for(&m, id, 30, completed).await.path.unwrap();

    // A file with its name is there already: that one stays.
    let shelf = work.join("shelf");
    std::fs::create_dir_all(&shelf).unwrap();
    let name = path.file_name().unwrap();
    std::fs::write(shelf.join(name), "mine").unwrap();
    let moved = m.move_file(id, shelf.clone()).await.unwrap();
    assert!(!moved.left_behind);
    let job = m.job(id).unwrap();
    let now = job.path.unwrap();
    assert_eq!(now, shelf.join("file (2).bin"));
    assert!(!path.exists());
    assert_eq!(std::fs::read(&now).unwrap(), *data);
    assert_eq!(std::fs::read(shelf.join(name)).unwrap(), b"mine");
    assert_eq!(job.live.moving, None);

    // To another drive, where there is one.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let shm = Path::new("/dev/shm");
        let other = |d: std::fs::Metadata| d.dev() != std::fs::metadata(&work).unwrap().dev();
        if shm.metadata().is_ok_and(other) {
            let drive = shm.join(format!("relay-move-{}", std::process::id()));
            m.move_file(id, drive.clone()).await.unwrap();
            assert!(!now.exists());
            let there = m.job(id).unwrap().path.unwrap();
            assert_eq!(there, drive.join("file (2).bin"));
            assert_eq!(std::fs::read(&there).unwrap(), *data);
            assert_eq!(std::fs::read_dir(&drive).unwrap().count(), 1);
            m.move_file(id, shelf.clone()).await.unwrap();
            std::fs::remove_dir(&drive).unwrap();
        }
    }

    std::fs::remove_file(m.job(id).unwrap().path.unwrap()).unwrap();
    let e = m.move_file(id, work.join("x")).await.unwrap_err();
    assert_eq!(e, "it isn't there any more");
}

/// A vault in memory; `broken` refuses everything.
#[derive(Default)]
struct MemoryVault {
    secrets: std::sync::Mutex<std::collections::HashMap<String, String>>,
    broken: bool,
    /// Each write takes this long, like a vault waiting to be unlocked.
    slow: Duration,
}

impl relay_manager::Vault for MemoryVault {
    fn get(&self, name: &str) -> Result<Option<String>, String> {
        if self.broken {
            return Err("no vault".into());
        }
        Ok(self.secrets.lock().unwrap().get(name).cloned())
    }
    fn set(&self, name: &str, secret: &str) -> Result<(), String> {
        std::thread::sleep(self.slow);
        if self.broken {
            return Err("no vault".into());
        }
        self.secrets
            .lock()
            .unwrap()
            .insert(name.into(), secret.into());
        Ok(())
    }
    fn delete(&self, name: &str) -> Result<(), String> {
        self.secrets.lock().unwrap().remove(name);
        Ok(())
    }
}

fn open_vaulted(work: &Path, vault: Arc<MemoryVault>) -> Manager {
    Manager::open_with_vault(
        &work.join("data"),
        work.join("downloads"),
        Handle::current(),
        vault,
    )
    .unwrap()
}

fn settings_file(work: &Path) -> String {
    std::fs::read_to_string(work.join("data/settings.json")).unwrap()
}

fn login(site: &str, user: &str, password: &str) -> relay_manager::Login {
    relay_manager::Login {
        site: site.into(),
        username: user.into(),
        password: password.into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn passwords_live_in_the_vault() {
    let work = temp_dir("vault");
    let vault = Arc::new(MemoryVault::default());
    let m = open_vaulted(&work, vault.clone());
    m.set_settings(Settings {
        logins: vec![
            login("example.com", "ann", "hunter2"),
            login("x.org", "bob", "pw-b"),
        ],
        proxy: Some("socks5://ann:s3cret@127.0.0.1:1080".into()),
        ..m.settings()
    })
    .unwrap();
    m.save_now();
    let file = settings_file(&work);
    for secret in ["hunter2", "pw-b", "s3cret"] {
        assert!(!file.contains(secret), "{secret} in {file}");
    }
    assert!(file.contains("socks5://ann@127.0.0.1:1080"), "{file}");
    assert_eq!(vault.secrets.lock().unwrap().len(), 3);
    drop(m);

    // Back with their passwords.
    let m = open_vaulted(&work, vault.clone());
    let s = m.settings();
    assert_eq!(s.logins[0].password, "hunter2");
    assert_eq!(s.logins[1].password, "pw-b");
    assert_eq!(
        s.proxy.as_deref(),
        Some("socks5://ann:s3cret@127.0.0.1:1080")
    );

    // A login removed and a password changed: the vault follows.
    m.set_settings(Settings {
        logins: vec![login("example.com", "ann", "new-pw")],
        proxy: None,
        ..m.settings()
    })
    .unwrap();
    m.save_now();
    let names: Vec<String> = vault.secrets.lock().unwrap().keys().cloned().collect();
    assert_eq!(names, ["login example.com ann"]);
    assert_eq!(
        vault.secrets.lock().unwrap()["login example.com ann"],
        "new-pw"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn passwords_move_out_of_the_file() {
    let work = temp_dir("vault-move");
    // Saved before there was a vault.
    let m = open(&work);
    m.set_settings(Settings {
        logins: vec![login("example.com", "ann", "hunter2")],
        ..m.settings()
    })
    .unwrap();
    m.save_now();
    drop(m);
    assert!(settings_file(&work).contains("hunter2"));

    let vault = Arc::new(MemoryVault::default());
    let m = open_vaulted(&work, vault.clone());
    assert_eq!(m.settings().logins[0].password, "hunter2");
    m.save_now();
    assert!(!settings_file(&work).contains("hunter2"));
    assert_eq!(
        vault.secrets.lock().unwrap()["login example.com ann"],
        "hunter2"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_working_vault_passwords_stay_in_the_file() {
    let work = temp_dir("vault-broken");
    let vault = Arc::new(MemoryVault {
        broken: true,
        ..Default::default()
    });
    let m = open_vaulted(&work, vault);
    m.set_settings(Settings {
        logins: vec![login("example.com", "ann", "hunter2")],
        ..m.settings()
    })
    .unwrap();
    m.save_now();
    assert!(settings_file(&work).contains("hunter2"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_vault_does_not_hold_up_the_caller() {
    let work = temp_dir("vault-slow");
    let vault = Arc::new(MemoryVault {
        slow: Duration::from_millis(800),
        ..Default::default()
    });
    let m = open_vaulted(&work, vault.clone());
    let started = Instant::now();
    // Typed one letter at a time: only the last one needs writing.
    for pw in ["h", "hu", "hunter2"] {
        m.set_settings(Settings {
            logins: vec![login("example.com", "ann", pw)],
            ..m.settings()
        })
        .unwrap();
    }
    assert!(started.elapsed() < Duration::from_millis(400));
    m.save_now();
    assert!(started.elapsed() < Duration::from_millis(2500));
    assert!(!settings_file(&work).contains("hunter2"));
    assert_eq!(
        vault.secrets.lock().unwrap()["login example.com ann"],
        "hunter2"
    );
}

/// A stand-in for yt-dlp: answers what a YouTube page offers (one whole
/// MP4 and a sound track) and "downloads" them, as the real one reports.
#[cfg(unix)]
const FAKE_YTDLP: &str = r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
log = open(__file__ + ".log", "a")
log.write(" ".join(args) + "\n")
import os
log.write("ENCODING " + os.environ.get("PYTHONIOENCODING", "") + "\n")
if "--version" in args:
    print("2026.01.01"); sys.exit(0)
if "--update" in args:
    print("yt-dlp is up to date"); sys.exit(0)
if "--cookies" in args:
    log.write("COOKIES " + open(args[args.index("--cookies") + 1]).read().replace("\n", "|") + "\n")
if "--dump-single-json" in args:
    print(json.dumps({"title": "A Talk: Part 1/2", "duration": 60, "extractor_key": "Youtube",
        "thumbnail": "https://i.ytimg.com/vi/x/hq.jpg", "webpage_url": args[-1], "formats": [
        {"format_id": "140", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2", "filesize": 2000},
        {"format_id": "18", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a.40.2", "height": 360, "filesize": 3000}]}))
    sys.exit(0)
formats = args[args.index("-f") + 1].split(",")
template = args[args.index("-o") + 1]
for f in formats:
    ext = "m4a" if f == "140" else "mp4"
    path = template.replace("%(format_id)s", f).replace("%(ext)s", ext).replace("%%", "%")
    size = 2000 if f == "140" else 3000
    if os.path.exists(__file__ + ".slow"):
        # In pieces, as from YouTube, and never done.
        for end in [".part", ".ytdl", ".part-Frag1", ".part-Frag12.part"]:
            open(path + end, "wb").write(b"x" * 100)
        if f != formats[-1]:
            open(path, "wb").write(b"x" * 100)
            continue
        print(f"RELAY|{f}|downloading|{size // 2}|{size}|NA", flush=True)
        import time; time.sleep(60)
    print(f"RELAY|{f}|downloading|{size // 2}|{size}|NA", flush=True)
    with open(path, "wb") as out:
        out.write(b"\0\0\0\x18ftypisom" + bytes([ord(f[0])]) * (size - 12))
    print(f"RELAY|{f}|finished|{size}|{size}|NA", flush=True)
    # As on Windows: the path in the ANSI code page, so “ and — aren't UTF-8.
    sys.stdout.buffer.write(f"RELAYFILE|{f}|{path}\n".encode("cp1252", "replace"))
    sys.stdout.flush()
"#;

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn videos_on_sites_go_through_ytdlp() {
    use std::os::unix::fs::PermissionsExt;
    let work = temp_dir("site");
    let m = open(&work);
    let page = "https://www.youtube.com/watch?v=abc";

    // Without yt-dlp: said so, plainly.
    m.set_settings(Settings {
        ytdlp: Some(work.join("nowhere")),
        ..m.settings()
    })
    .unwrap();
    if m.ytdlp().is_none() {
        assert_eq!(
            m.media_info(page, None).await.unwrap_err(),
            relay_manager::NEEDS_YTDLP
        );
    }

    let fake = work.join("yt-dlp");
    std::fs::write(&fake, FAKE_YTDLP).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    m.set_settings(Settings {
        ytdlp: Some(fake.clone()),
        ffmpeg: Some(work.join("no-ffmpeg")),
        ..m.settings()
    })
    .unwrap();
    assert_eq!(m.ytdlp(), Some(fake.clone()));
    // Without Deno (YouTube needs it): asked for too.
    if m.deno().is_none() {
        assert_eq!(
            m.media_info(page, None).await.unwrap_err(),
            relay_manager::NEEDS_YTDLP
        );
    }
    let deno = m.tools_dir().join(relay_manager::DENO);
    std::fs::create_dir_all(m.tools_dir()).unwrap();
    std::fs::write(&deno, "").unwrap();
    assert_eq!(m.deno(), Some(deno.clone()));
    let browser = relay_manager::BrowserContext {
        cookies: vec![relay_manager::Cookie {
            name: "SID".into(),
            value: "secret".into(),
            domain: ".youtube.com".into(),
            host_only: false,
            path: "/".into(),
            secure: true,
        }],
        ..Default::default()
    };
    let info = m.media_info(page, Some(&browser)).await.unwrap();
    assert_eq!(info.kind, relay_manager::StreamKind::Site);
    assert_eq!(info.title.as_deref(), Some("A Talk: Part 1/2"));
    assert_eq!(info.variants[0].id, "18");
    assert!(info.variants[0].has_audio);
    let log = std::fs::read_to_string(work.join("yt-dlp.log")).unwrap();
    assert!(log.contains("COOKIES # Netscape HTTP Cookie File|.youtube.com\tTRUE\t/\tTRUE\t"));
    assert!(log.contains(&format!("--js-runtimes deno:{}", deno.display())));
    // The cookie file is gone afterwards.
    assert!(!std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .flatten()
        .any(|e| e
            .file_name()
            .to_string_lossy()
            .starts_with(&format!("relay-cookies-{}-", std::process::id()))));

    // Added without a choice: a video all the same, named after its title.
    let id = m
        .add(AddRequest {
            sources: vec![page.into()],
            browser: Some(browser.clone()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(m.job(id).unwrap().kind, Kind::Media);
    let job = wait_for(&m, id, 30, completed).await;
    let path = work.join("downloads/Video").join("A Talk Part 1-2.mp4");
    assert_eq!(job.path.as_deref(), Some(path.as_path()), "{:?}", job.path);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 3000);
    assert_eq!(
        job.image.as_deref(),
        Some("https://i.ytimg.com/vi/x/hq.jpg")
    );
    assert!(
        job.live.notes.iter().any(|n| n.contains("360p")),
        "{:?}",
        job.live.notes
    );

    // Only the sound.
    let id = m
        .add(AddRequest {
            sources: vec![page.into()],
            name: Some("talk".into()),
            media: Some(relay_manager::MediaPick {
                choice: relay_manager::MediaChoice {
                    video: None,
                    audio: Some("140".into()),
                },
                site: true,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let job = wait_for(&m, id, 30, completed).await;
    let path = work.join("downloads/Music").join("talk.m4a");
    assert_eq!(job.path.as_deref(), Some(path.as_path()), "{:?}", job.path);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 2000);
    // yt-dlp's part files are gone.
    let left: Vec<String> = std::fs::read_dir(work.join("downloads/Music"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, ["talk.m4a"]);

    // A name with “ and —: its file is found all the same.
    let name = "Says “Free Will”—Then";
    let id = m
        .add(AddRequest {
            sources: vec![page.into()],
            name: Some(name.into()),
            media: Some(relay_manager::MediaPick {
                choice: relay_manager::MediaChoice {
                    video: None,
                    audio: Some("140".into()),
                },
                site: true,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let job = wait_for(&m, id, 30, completed).await;
    let path = work.join("downloads/Music").join(format!("{name}.m4a"));
    assert_eq!(job.path.as_deref(), Some(path.as_path()), "{:?}", job.path);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 2000);
    let log = std::fs::read_to_string(work.join("yt-dlp.log")).unwrap();
    assert!(log.contains("ENCODING utf-8"));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unfinished_video_is_deleted_with_all_its_pieces() {
    use std::os::unix::fs::PermissionsExt;
    let work = temp_dir("pieces");
    let m = open(&work);
    let fake = work.join("yt-dlp");
    std::fs::write(&fake, FAKE_YTDLP).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    m.set_settings(Settings {
        ytdlp: Some(fake.clone()),
        ffmpeg: Some(work.join("no-ffmpeg")),
        ..m.settings()
    })
    .unwrap();
    std::fs::create_dir_all(m.tools_dir()).unwrap();
    std::fs::write(m.tools_dir().join(relay_manager::DENO), "").unwrap();
    let slow = work.join("yt-dlp.slow");
    std::fs::write(&slow, "").unwrap();

    let dir = work.join("downloads/Video");
    let names = || {
        let mut v: Vec<String> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    // The user's own files, with names much like the pieces'.
    let own = [
        "A Talk Part 1-2 (2).part-18.mp4.part",
        "A Talk Part 1-2.part-2.mp4",
        "A Talk Part 1-2.part-two.notes.part",
        "A Talk Part 1-2.srt",
    ];
    std::fs::create_dir_all(&dir).unwrap();
    for f in own {
        std::fs::write(dir.join(f), b"mine").unwrap();
    }
    let video = || {
        m.add(AddRequest {
            sources: vec!["https://www.youtube.com/watch?v=abc".into()],
            ..Default::default()
        })
        .unwrap()
    };
    let has_pieces = |j: &Job| j.status == Status::Downloading && j.downloaded > 0;
    let all_gone = || async {
        for _ in 0..100 {
            if names() == own {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("left behind: {:?}", names());
    };

    // Paused first.
    let id = video();
    wait_for(&m, id, 30, has_pieces).await;
    assert_eq!(names().len(), own.len() + 4);
    m.pause(id);
    wait_for(&m, id, 30, |j| j.status == Status::Paused).await;
    m.remove(id, true);
    all_gone().await;

    // While it runs.
    let id = video();
    wait_for(&m, id, 30, has_pieces).await;
    m.remove(id, true);
    all_gone().await;

    // One fetched again after its file was deleted.
    std::fs::remove_file(&slow).unwrap();
    let id = video();
    let job = wait_for(&m, id, 30, completed).await;
    std::fs::remove_file(job.path.unwrap()).unwrap();
    std::fs::write(&slow, "").unwrap();
    m.download_again(id);
    wait_for(&m, id, 30, has_pieces).await;
    m.pause(id);
    wait_for(&m, id, 30, |j| j.status == Status::Paused).await;
    m.remove(id, true);
    all_gone().await;

    // Only taken off the list: the pieces stay, as asked.
    let id = video();
    wait_for(&m, id, 30, has_pieces).await;
    m.remove(id, false);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(names().len(), own.len() + 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_cannot_be_deleted_yet_is_tried_again() {
    let work = temp_dir("busy");
    let server = serve(Arc::new(test_data(300_000, 5)), ServerOptions::default()).await;
    let m = open(&work);
    let dir = work.join("downloads");
    let id = add(&m, &server.url);
    wait_for(&m, id, 30, completed).await;
    // A folder stands in for a file that another program holds open: it
    // can't be deleted as a file.
    let busy = dir.join("file.bin.dmstate");
    std::fs::create_dir(&busy).unwrap();
    m.remove(id, true);
    assert!(!dir.join("file.bin").exists());

    // Until it's gone, the name isn't given to another download, whose
    // files would then be deleted.
    let id = add(&m, &server.url);
    let next = wait_for(&m, id, 30, completed).await;
    assert_eq!(next.name.as_deref(), Some("file (2).bin"));

    std::fs::remove_dir(&busy).unwrap();
    std::fs::write(&busy, b"x").unwrap();
    for _ in 0..50 {
        if !busy.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!busy.exists());
    assert!(next.path.unwrap().exists());
}

/// A server for `data` whose link can be made to expire (403) at will.
async fn expiring(data: &Arc<Vec<u8>>, rate: Option<u64>) -> (common::TestServer, Arc<AtomicBool>) {
    let expired = Arc::new(AtomicBool::new(false));
    let server = serve(
        data.clone(),
        ServerOptions {
            rate,
            expired: Some(expired.clone()),
            ..Default::default()
        },
    )
    .await;
    (server, expired)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_link_takes_a_new_one_and_goes_on() {
    let work = temp_dir("expired");
    let data = Arc::new(test_data(3_000_000, 21));
    let (old, expired) = expiring(&data, Some(400_000)).await;
    let m = open(&work);
    let id = add(&m, &old.url);
    wait_for(&m, id, 20, |j| j.downloaded > 600_000).await;
    expired.store(true, Ordering::SeqCst);
    let job = wait_for(&m, id, 60, |j| j.status == Status::Failed).await;
    assert!(job.link_expired, "{job:?}");
    assert!(
        job.error.as_deref().unwrap().contains("HTTP 403"),
        "{:?}",
        job.error
    );
    let done = job.downloaded;
    assert!(done > 600_000);

    // A link to another file (another size) is turned down.
    let other = serve(Arc::new(test_data(1_000, 1)), ServerOptions::default()).await;
    let e = m.use_new_link(id, &other.url, None).await.unwrap_err();
    assert!(e.contains("another file"), "{e}");
    // So is one that has expired too.
    let e = m.use_new_link(id, &old.url, None).await.unwrap_err();
    assert!(e.contains("doesn't work either"), "{e}");

    // The browser hands over a new link to the same file (the same name):
    // it's taken as this download's, which goes on where it stopped, though
    // the server tags the file differently there.
    let new = serve(
        data.clone(),
        ServerOptions {
            etag: Some("\"elsewhere\"".into()),
            ..Default::default()
        },
    )
    .await;
    let req = AddRequest {
        sources: vec![new.url.clone()],
        ..Default::default()
    };
    assert_eq!(m.download_for_new_link(&req), Some(id));
    m.use_new_link(id, &new.url, None).await.unwrap();
    let job = wait_for(&m, id, 60, completed).await;
    assert!(!job.link_expired && job.error.is_none());
    assert_eq!(job.sources, vec![new.url.clone()]);
    assert_eq!(std::fs::read(job.path.unwrap()).unwrap(), *data);
    let sent = new.stats.sent.load(Ordering::SeqCst);
    assert!(
        sent <= data.len() - done as usize + 64 * 1024,
        "sent {sent} of {}",
        data.len()
    );
    // Done: nothing waits for a link any more.
    assert_eq!(m.download_for_new_link(&req), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_link_from_the_browser_is_taken_when_waiting_for_one() {
    let work = temp_dir("awaiting");
    let data = Arc::new(test_data(500_000, 22));
    let (old, expired) = expiring(&data, None).await;
    expired.store(true, Ordering::SeqCst);
    let m = open(&work);
    let id = add(&m, &old.url);
    let job = wait_for(&m, id, 30, |j| j.status == Status::Failed).await;
    assert!(job.link_expired);
    // Another name: not matched by itself…
    let req = AddRequest {
        sources: vec!["https://example.com/get?id=7".into()],
        ..Default::default()
    };
    assert_eq!(m.download_for_new_link(&req), None);
    // …but taken when the user asked for its new link from the browser.
    m.wait_for_new_link(id);
    assert_eq!(m.download_for_new_link(&req), Some(id));
    assert_eq!(m.waiting_for_new_link(), Some(id));
    let new = serve(data.clone(), ServerOptions::default()).await;
    m.use_new_link(id, &new.url, None).await.unwrap();
    assert_eq!(m.waiting_for_new_link(), None);
    let job = wait_for(&m, id, 30, completed).await;
    assert_eq!(std::fs::read(job.path.unwrap()).unwrap(), *data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finds_a_new_link_on_the_page_it_came_from() {
    let work = temp_dir("relink");
    let data = Arc::new(test_data(2_000_000, 23));
    // Pages list files of the kinds people download (a .zip, not a .bin).
    let expired = Arc::new(AtomicBool::new(false));
    let zip = |expired: Option<Arc<AtomicBool>>, rate| ServerOptions {
        filename: Some("file.zip".into()),
        expired,
        rate,
        ..Default::default()
    };
    // Slow enough that the link expires halfway: over a second with 16.
    let old = serve(data.clone(), zip(Some(expired.clone()), Some(100_000))).await;
    let new = serve(data.clone(), zip(None, None)).await;
    let new_url = new.url.replace("file.bin", "file.zip");
    let page = serve(
        Arc::new(Vec::new()),
        ServerOptions {
            page: Some(format!(
                "<html><body><a href=\"{new_url}\">Download</a></body></html>"
            )),
            ..Default::default()
        },
    )
    .await;
    let m = open(&work);
    let id = m
        .add(AddRequest {
            sources: vec![old.url.clone()],
            browser: Some(relay_manager::BrowserContext {
                referrer: Some(page.page.clone()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    wait_for(&m, id, 20, |j| j.downloaded > 400_000).await;
    expired.store(true, Ordering::SeqCst);
    let job = wait_for(&m, id, 60, completed).await;
    assert_eq!(job.sources, vec![new_url]);
    assert!(
        job.live
            .notes
            .iter()
            .any(|n| n.contains("new one was found")),
        "{:?}",
        job.live.notes
    );
    assert_eq!(std::fs::read(job.path.unwrap()).unwrap(), *data);
    assert!(new.stats.sent.load(Ordering::SeqCst) < data.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_that_now_leads_to_a_page_is_not_saved_as_the_file() {
    let work = temp_dir("signin");
    let page = serve(
        Arc::new(b"<html>Please sign in</html>".to_vec()),
        ServerOptions {
            content_type: Some("text/html; charset=utf-8".into()),
            filename: Some(String::new()),
            ..Default::default()
        },
    )
    .await;
    let m = open(&work);
    let id = m
        .add(AddRequest {
            sources: vec![page.url.replace("file.bin", "movie.mkv")],
            ..Default::default()
        })
        .unwrap();
    let job = wait_for(&m, id, 30, |j| j.status == Status::Failed).await;
    assert!(job.link_expired);
    assert!(job.error.unwrap().contains("web page"));
    assert!(!work
        .join("downloads")
        .join("Video")
        .join("movie.mkv")
        .exists());
    assert!(!work.join("downloads").join("movie.mkv").exists());
}

/// Downloads in the list share what is known about a server: once its limit
/// is found, it never has to refuse one of them, whenever they start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_from_a_strict_server_share_its_connections() {
    let work = temp_dir("strict");
    let srv = serve(
        Arc::new(test_data(20 << 20, 51)),
        ServerOptions {
            rate: Some(1 << 20),
            max_conns: Some(2),
            refuse_with: Some("429 Too Many Requests"),
            ..Default::default()
        },
    )
    .await;
    let host = srv.url.split('/').nth(2).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::create_dir_all(work.join("data")).unwrap();
    std::fs::write(
        work.join("data").join(relay_manager::SERVERS),
        format!(r#"{{"{host}": {{"limit": 2, "sure": true, "found": {now}, "times": 1}}}}"#),
    )
    .unwrap();
    let m = open(&work);
    let one = add(&m, &srv.url);
    let running = |j: &Job| j.status == Status::Downloading && j.downloaded > 0;
    wait_for(&m, one, 10, running).await;
    let two = add(&m, &format!("{}?2", srv.url));
    wait_for(&m, two, 10, running).await;
    // Both connections are taken: the third says that it waits.
    let three = add(&m, &format!("{}?3", srv.url));
    wait_for(&m, three, 10, |j| j.live.detail.contains("other downloads")).await;
    m.remove(one, true);
    wait_for(&m, three, 10, running).await;
    for id in [two, three] {
        wait_for(&m, id, 40, completed).await;
    }
    assert_eq!(srv.stats.refused.load(Ordering::SeqCst), 0);
}

/// Ask for `path` of a playback server the way a player does: its answer's
/// head, and the body up to `max` bytes.
async fn ask(url: &str, method: &str, more: &str, max: usize) -> (String, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_once('/').unwrap();
    let mut sock = tokio::net::TcpStream::connect(host).await.unwrap();
    let host = if more.contains("Host:") {
        String::new()
    } else {
        format!("Host: {host}\r\n")
    };
    let request = format!("{method} /{path} HTTP/1.1\r\n{host}{more}\r\n");
    sock.write_all(request.as_bytes()).await.unwrap();
    let mut got = Vec::new();
    let mut buf = vec![0; 1 << 16];
    let head_end = loop {
        let n = sock.read(&mut buf).await.unwrap();
        assert!(n > 0, "no answer: {:?}", String::from_utf8_lossy(&got));
        got.extend_from_slice(&buf[..n]);
        if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8(got[..head_end].to_vec()).unwrap();
    let mut body = got.split_off(head_end);
    while body.len() < max {
        let n = sock.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(max);
    (head, body)
}

fn film_server_options(rate: u64) -> ServerOptions {
    ServerOptions {
        rate: Some(rate),
        filename: Some("A film.mp4".into()),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plays_a_video_while_it_downloads() {
    let work = temp_dir("play");
    let mut data = test_data(16 << 20, 91);
    data[4..12].copy_from_slice(b"ftypisom");
    let data = Arc::new(data);
    let server = serve(data.clone(), film_server_options(1 << 20)).await;
    let m = open(&work);
    m.set_settings(Settings {
        connections: Some(4),
        ..m.settings()
    })
    .unwrap();
    let id = add(&m, &server.url);
    wait_for(&m, id, 10, Job::can_play).await;
    let p = m.play(id).await.unwrap().unwrap();
    assert_eq!(p.name, "A film.mp4");
    assert!(p.url.ends_with("/A%20film.mp4"), "{}", p.url);
    assert_eq!(m.play(id).await.unwrap().unwrap(), p, "the same again");

    let (head, body) = ask(&p.url, "HEAD", "", 1).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.contains("Content-Length: 16777216\r\n"), "{head}");
    assert!(head.contains("Content-Type: video/mp4\r\n"), "{head}");
    assert!(body.is_empty());
    // The end, then the middle, soon; the download takes 4 s in all.
    let size = data.len();
    let since = Instant::now();
    let (head, body) = ask(&p.url, "GET", "Range: bytes=-1000\r\n", usize::MAX).await;
    assert!(head.starts_with("HTTP/1.1 206"), "{head}");
    assert!(
        head.contains("Content-Range: bytes 16776216-16777215/16777216\r\n"),
        "{head}"
    );
    assert_eq!(body, data[size - 1000..]);
    let (_, body) = ask(&p.url, "GET", "Range: bytes=7000000-\r\n", 300_000).await;
    assert_eq!(body, data[7_000_000..7_300_000]);
    assert!(since.elapsed() < Duration::from_secs(2));
    assert_eq!(m.job(id).unwrap().status, Status::Downloading);

    // Others get nothing: a web page with its own name, or one that guesses.
    let (head, _) = ask(&p.url, "GET", "Host: evil.example\r\n", 1).await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    let (origin, _) = p.page.trim_end_matches('/').rsplit_once('/').unwrap();
    let (head, _) = ask(&format!("{origin}/0/A%20film.mp4"), "GET", "", 1).await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    let (head, _) = ask(&p.url, "POST", "", 1).await;
    assert!(head.starts_with("HTTP/1.1 405"), "{head}");
    let (head, _) = ask(&p.url, "GET", "Range: bytes=16777216-\r\n", 1).await;
    assert!(head.starts_with("HTTP/1.1 416"), "{head}");
    let (head, body) = ask(&p.page, "GET", "", usize::MAX).await;
    assert!(head.contains("text/html"), "{head}");
    assert!(String::from_utf8(body).unwrap().contains("<video"));

    // Someone who watches all of it gets all of it, also when it's paused
    // meanwhile, and past the moment it's complete.
    let url = p.url.clone();
    let all = tokio::spawn(async move { ask(&url, "GET", "", usize::MAX).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    m.pause(id);
    wait_for(&m, id, 5, |j| j.status == Status::Paused).await;
    assert!(!m.job(id).unwrap().can_play());
    m.resume(id);
    wait_for(&m, id, 20, completed).await;
    assert_eq!(all.await.unwrap().1, *data);
    assert_eq!(
        std::fs::read(m.job(id).unwrap().path.unwrap()).unwrap(),
        *data
    );
    let (_, body) = ask(&p.url, "GET", "Range: bytes=5-9\r\n", 9).await;
    assert_eq!(body, data[5..10]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_player_is_let_go_when_the_download_is_deleted() {
    let work = temp_dir("play-deleted");
    let data = Arc::new(test_data(8 << 20, 92));
    let server = serve(data.clone(), film_server_options(200_000)).await;
    let m = open(&work);
    let id = add(&m, &server.url);
    wait_for(&m, id, 10, Job::can_play).await;
    let p = m.play(id).await.unwrap().unwrap();
    let url = p.url.clone();
    let all = tokio::spawn(async move { ask(&url, "GET", "", usize::MAX).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    m.remove(id, true);
    let left = tokio::time::timeout(Duration::from_secs(5), all).await;
    assert!(left.unwrap().unwrap().1.len() < data.len());
    let (head, _) = ask(&p.url, "GET", "", 1).await;
    assert!(head.starts_with("HTTP/1.1 410"), "{head}");
    assert!(m.play(id).await.unwrap().is_none());
    // Nothing of it stays behind.
    let folder = work.join("downloads").join("Video");
    let mut left = Vec::new();
    for _ in 0..100 {
        left = std::fs::read_dir(&folder).map_or(vec![], |d| d.flatten().collect());
        if left.is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("left behind: {left:?}");
}
