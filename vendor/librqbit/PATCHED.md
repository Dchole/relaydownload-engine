# Patched copy of librqbit 9.1.0

Used through `[patch.crates-io]` in the workspace `Cargo.toml`. librqbit is
by Igor Katson, <https://github.com/ikatson/rqbit>, under the Apache License
2.0 (see `LICENSE-APACHE` at the top of this repository). The web UI, tests'
data and examples are left out.

What differs:

- **Silent peers are kept** (`src/peer_connection.rs`, new option
  `idle_timeout`). Upstream drops a peer that says nothing for 10 seconds.
  Seeds that have us in their queue are silent for much longer, so it lost
  its place with them again and again, waiting longer each time before
  trying anew. Now it's 150 seconds.
- **What the 10 seconds used to cover for** (`src/torrent_state/live/mod.rs`):
  a choke drops our requests; a peer that owes us data and sends nothing for
  30 seconds has its pieces given to others; and with all slots taken, a
  peer that has given nothing for 3 minutes makes room for another.
- **Unfinished pieces are kept** (`src/piece_tracker.rs`,
  `src/chunk_tracker.rs`). When a piece changes hands, only the missing
  chunks are requested. If such a piece fails its hash check, no peer is
  blamed; it's downloaded again from one peer at a time.
- **Less data thrown away** (`src/piece_tracker.rs`). Peers took pieces over
  from slower ones all the time, and what the slower ones had already sent was
  dropped: about 14% in a big swarm. Now they do so only when no untouched
  pieces are left, and only if they'd be done in less than half the time.
- **Requests by speed** (`src/torrent_state/live/mod.rs`,
  `src/chunk_rate.rs`). Every peer was asked for 128 chunks at once, which a
  slow one takes minutes to send. Now it's 3 seconds' worth, up to 250.
- **Web seeds**, BEP 19 (`src/torrent_state/live/web_seed.rs`, options
  `web_seeds` and `web_seed_client`). When one redirects to several servers,
  the fastest is used.
- **A DHT node can be shared** between sessions (`shared_dht`). Each one
  used to start its own on the same saved port: on Windows the second failed
  to start, elsewhere it took over the first one's messages.

Drop this directory and the patch entry once upstream has these.
