//! Download one file, over many connections. Several links are mirrors of
//! the same file.
//!
//! ```text
//! cargo run --release -p relay-engine --example download -- https://example.com/file.zip
//! ```

use relay_engine::{build_client, download, plan, Options, Outcome, Progress, Request};
use std::path::Path;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> relay_engine::Result<()> {
    let timeout = Duration::from_secs(30);
    let client = build_client(timeout)?;

    // Ask the server about the file: its name, size, mirrors and checksums.
    let request = Request {
        urls: std::env::args().skip(1).collect(),
        metalink: None,
        checksum: None,
        discover: true,
        timeout,
    };
    let plan = plan(&client, &request).await?;

    // Ctrl+C pauses: the next run goes on from there.
    let pause = CancellationToken::new();
    let on_ctrl_c = pause.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        on_ctrl_c.cancel();
    });

    let (progress, mut news) = watch::channel(Progress::default());
    tokio::spawn(async move {
        while news.changed().await.is_ok() {
            let p = news.borrow_and_update().clone();
            eprint!("\r{} of {} bytes", p.downloaded, p.total.unwrap_or(0));
        }
    });

    let out = Path::new(&plan.name);
    let options = Options::default();
    match download(&client, &plan.target, out, &options, pause, progress).await? {
        Outcome::Completed(done) => println!("\nSaved {}", done.path.display()),
        Outcome::Paused { .. } => println!("\nPaused"),
    }
    Ok(())
}
