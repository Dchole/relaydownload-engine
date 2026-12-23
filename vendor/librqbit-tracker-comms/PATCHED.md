# Patched copy of librqbit-tracker-comms 9.1.0

Used through `[patch.crates-io]` in the workspace `Cargo.toml`.

Two changes. Trackers are asked for 200 peers; without a number most send 50.
The other is in `UdpTrackerClient::new` (`src/tracker_comms_udp.rs`).
Upstream always binds its UDP socket to `[::]:0`. On a machine with IPv6
turned off that fails, and every librqbit session fails with it, even with
trackers disabled. The patch falls back to `0.0.0.0:0`.

Drop this directory and the patch entry once upstream handles it.
