//! Download engine: fetches one file over many HTTP connections at once.
//!
//! - **Probe** the server with a one-byte `Range` request to learn the size,
//!   whether ranges work, and a safe file name ([`probe`]).
//! - **Segment** the file; every connection downloads one segment and writes
//!   straight into its place in a preallocated `.part` file.
//! - **Dynamic segmentation**: a connection that finishes takes half of the
//!   largest unfinished segment, so a slow segment never holds up the end.
//! - **Connection reuse**: connections come from a keep-alive pool (HTTP/1.1)
//!   or are multiplexed (HTTP/2), so later segments skip TCP/TLS setup.
//! - **Resume**: progress is checkpointed to a `.dmstate` file; cancelling and
//!   calling [`download`] again continues where it stopped.
//! - **Fallback** to a single stream when the server has no `Range` support.

mod download;
mod error;
mod fileio;
mod probe;
mod schedule;
mod state;

pub use download::{download, Options, Outcome, Progress, Summary};
pub use error::{Error, Result};
pub use probe::{probe, RemoteFile};

use std::time::Duration;

/// An HTTP client set up for downloading: keep-alive pool, HTTP/2 when the
/// server offers it, the system's trusted certificates and proxy settings.
pub fn build_client(connect_timeout: Duration) -> Result<reqwest::Client> {
    // reqwest is built without a bundled crypto backend; use ring, which
    // compiles on every platform without extra C build tools. rustls marks it
    // deprecated because it lacks post-quantum key exchange; aws-lc-rs has it
    // but can need CMake/NASM on Windows. Revisit once Windows builds are verified.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    Ok(reqwest::Client::builder()
        .user_agent(concat!("dm/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(connect_timeout)
        .pool_max_idle_per_host(64)
        .build()?)
}
