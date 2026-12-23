//! A download queue that's kept between runs: add the links given, and wait
//! until the queue is done.
//!
//! ```text
//! cargo run --release -p relay-manager --example queue -- LINK LINK
//! ```

use relay_manager::{AddRequest, Manager, Status};
use tokio::runtime::Handle;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manager = Manager::open("queue-data".as_ref(), "downloads".into(), Handle::current())?;
    for link in std::env::args().skip(1) {
        manager.add(AddRequest {
            sources: vec![link],
            ..AddRequest::default()
        })?;
    }

    // Changes each time something about a download does.
    let mut changes = manager.subscribe();
    loop {
        let jobs = manager.jobs();
        if jobs
            .iter()
            .all(|j| matches!(j.status, Status::Completed | Status::Failed))
        {
            for j in jobs {
                println!("{:?}  {}", j.status, j.name.unwrap_or_default());
            }
            return Ok(());
        }
        changes.changed().await?;
    }
}
