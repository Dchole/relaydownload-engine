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
//! - **Verification**: with piece hashes (e.g. from a Metalink), every piece
//!   is hashed as soon as it is on disk and fetched again if it is damaged;
//!   a whole-file hash is checked at the end ([`Checksums`]).
//! - **Fallback** to a single stream when the server has no `Range` support.

mod download;
mod error;
mod fileio;
pub mod metalink;
mod probe;
mod schedule;
mod state;
mod verify;

pub use download::{download, Options, Outcome, Progress, Summary};
pub use error::{Error, Result};
pub use probe::{probe, RemoteFile};
/// The HTTP client library the engine uses, for callers that need its types.
pub use reqwest;
pub use verify::{Algorithm, Checksum, Checksums, Hasher, Pieces};

use std::time::Duration;

/// An HTTP client set up for downloading: keep-alive pool, HTTP/2 when the
/// server offers it, the system's trusted certificates and proxy settings.
pub fn build_client(connect_timeout: Duration) -> Result<reqwest::Client> {
    // reqwest is built without a bundled crypto backend; install the one this
    // build was compiled with. Ignore the error if one is already installed.
    let _ = crypto_provider().install_default();
    Ok(reqwest::Client::builder()
        .user_agent(concat!("dm/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(connect_timeout)
        .pool_max_idle_per_host(64)
        .build()?)
}

/// aws-lc: post-quantum hybrid key exchange (X25519MLKEM768) preferred.
#[cfg(feature = "aws-lc")]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// ring: the fallback for machines that cannot build aws-lc. rustls marks it
/// deprecated because it has no post-quantum key exchange.
#[cfg(all(feature = "ring", not(feature = "aws-lc")))]
#[allow(deprecated)]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[cfg(not(any(feature = "aws-lc", feature = "ring")))]
compile_error!("enable a TLS backend: the `aws-lc` (default) or `ring` feature");
