//! Send one request to the running app and print the answer.
//!
//! ```text
//! cargo run -p dm-ipc --example dmctl -- '{"cmd":"list"}'
//! cargo run -p dm-ipc --example dmctl -- '{"cmd":"add","sources":["https://…"]}'
//! ```
//!
//! The data folder is the app's default, or `DM_DATA_DIR`.

use dm_ipc::{Client, Endpoint, Request};
use std::path::PathBuf;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Some(json) = std::env::args().nth(1) else {
        eprintln!("usage: dmctl '{{\"cmd\":\"ping\"}}'");
        std::process::exit(2);
    };
    let request: Request = match serde_json::from_str(&json) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("bad request: {e}");
            std::process::exit(2);
        }
    };
    let data_dir = std::env::var_os("DM_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|d| d.join("DownloadManager")))
        .expect("a data folder");
    let endpoint = Endpoint::for_data_dir(&data_dir);
    let mut client = match Client::connect(&endpoint).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("The app isn't running ({e}).");
            std::process::exit(1);
        }
    };
    match client.send(&request).await {
        Ok(r) => {
            println!("{}", serde_json::to_string_pretty(&r).unwrap());
            std::process::exit(if r.ok { 0 } else { 1 });
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
