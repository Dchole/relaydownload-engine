//! Send one request to the running app and print the answer.
//!
//! ```text
//! cargo run -p relay-ipc --example relayctl -- '{"cmd":"list"}'
//! cargo run -p relay-ipc --example relayctl -- '{"cmd":"add","sources":["https://…"]}'
//! ```
//!
//! The data folder is the app's default, or `RELAY_DATA_DIR`.

use relay_ipc::{Client, Endpoint, Request};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Some(json) = std::env::args().nth(1) else {
        eprintln!("usage: relayctl '{{\"cmd\":\"ping\"}}'");
        std::process::exit(2);
    };
    let request: Request = match serde_json::from_str(&json) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("bad request: {e}");
            std::process::exit(2);
        }
    };
    let data_dir = relay_ipc::data_dir().expect("a data folder");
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
