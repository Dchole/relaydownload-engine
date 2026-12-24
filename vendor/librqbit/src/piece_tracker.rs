//! Coordinates piece download state by wrapping ChunkTracker with inflight piece tracking.
//!
//! This module provides the [`PieceTracker`] type which encapsulates the relationship between
//! queued pieces (in ChunkTracker) and in-flight pieces (being downloaded by a peer).
//!
//! The key invariant maintained is: a piece is in exactly one state at any time:
//! - HAVE (completed)
//! - QUEUED (available to download)
//! - IN_FLIGHT (currently being downloaded)
//! - NOT_NEEDED (not selected for download)

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use buffers::ByteBuf;
use librqbit_core::lengths::{ChunkInfo, ValidPieceIndex};
use peer_binary_protocol::Piece;

use crate::{
    chunk_rate::ChunkRate,
    chunk_tracker::{ChunkMarkingResult, ChunkTracker},
    file_info::FileInfo,
    type_aliases::{FileInfos, FilePriorities, PeerHandle},
};

/// Tracks a piece currently being downloaded.
#[derive(Debug, Clone)]
pub struct InflightPiece {
    pub peer: PeerHandle,
    pub started: Instant,
}

/// Result of attempting to acquire a piece.
#[derive(Debug)]
pub enum AcquireResult {
    /// A new piece was reserved from the queue.
    Reserved(ValidPieceIndex),
    /// A piece was stolen from a slower peer.
    Stolen {
        piece: ValidPieceIndex,
        from_peer: PeerHandle,
    },
    /// No pieces are available for this peer.
    NoneAvailable,
}

/// Parameters for acquiring a piece.
pub struct AcquireRequest<'a, I, P, S>
where
    I: Iterator<Item = ValidPieceIndex>,
    P: Fn(ValidPieceIndex) -> bool,
    S: Fn(ValidPieceIndex) -> bool,
{
    /// The peer requesting a piece.
    pub peer: PeerHandle,
    /// The peer's average piece download time (for steal calculations).
    pub peer_avg_time: Option<Duration>,
    /// Priority pieces to check first (e.g., for streaming).
    pub priority_pieces: I,
    /// File download priority ordering.
    pub file_priorities: &'a FilePriorities,
    /// File metadata for iterating pieces.
    pub file_infos: &'a FileInfos,
    /// Returns true if the peer has the given piece.
    pub peer_has_piece: P,
    /// Returns true if the piece can be stolen (e.g., not locked for writing).
    pub can_steal: S,
}

/// Coordinates piece download state.
///
/// Wraps a [`ChunkTracker`] with tracking of which pieces are currently being downloaded
/// (in-flight) and by which peer. This ensures that:
///
/// - A piece is only assigned to one peer at a time (unless stolen)
/// - Pieces are properly requeued when a peer dies
/// - State transitions maintain invariants
pub struct PieceTracker {
    chunks: ChunkTracker,
    inflight: HashMap<ValidPieceIndex, InflightPiece>,
    // Unfinished pieces with chunks from more than one peer. If one fails its
    // hash check there's no telling who sent the bad data.
    mixed: HashSet<ValidPieceIndex>,
    // Pieces that failed that way. They are downloaded from one peer at a time,
    // so that the next failure has an owner.
    single_source: HashSet<ValidPieceIndex>,
    // How fast the peers with pieces in flight are, and when each last sent a chunk.
    speeds: HashMap<PeerHandle, PeerSpeed>,
}

struct PeerSpeed {
    rate: ChunkRate,
    // The last chunk, or when it got something to do.
    last_active: Instant,
}

// A peer this long silent is slower than it was measured to be.
const SILENCE: Duration = Duration::from_secs(2);

impl PieceTracker {
    // === CONSTRUCTION ===

    /// Create a new PieceTracker wrapping the given ChunkTracker.
    pub fn new(chunks: ChunkTracker) -> Self {
        Self {
            chunks,
            inflight: HashMap::new(),
            mixed: HashSet::new(),
            single_source: HashSet::new(),
            speeds: HashMap::new(),
        }
    }

    /// Read-only access to the underlying ChunkTracker.
    pub fn chunks(&self) -> &ChunkTracker {
        &self.chunks
    }

    /// Consume the PieceTracker, requeuing any in-flight pieces.
    ///
    /// This is used when pausing a torrent - any pieces that were being downloaded
    /// need to be put back in the queue so they can be re-downloaded on resume.
    pub fn into_chunks(mut self) -> ChunkTracker {
        // Requeue all in-flight pieces so they'll be re-downloaded on resume
        for piece in self.inflight.into_keys() {
            self.chunks.mark_piece_broken_if_not_have(piece);
        }
        self.chunks
    }

    // === PIECE ACQUISITION ===

    /// Attempt to acquire a piece for the requesting peer.
    ///
    /// The acquisition strategy is:
    /// 1. Priority pieces: reserve one, or steal it if it takes 10x as long
    /// 2. Reserve a piece from the queue
    /// 3. Nothing left there: steal a piece this peer would finish much sooner
    ///
    /// While there's other work, stealing gains nothing: what the slow peer has
    /// already sent is thrown away.
    ///
    /// If `Stolen` is returned, the caller MUST call `peers.on_steal()` to notify
    /// the old peer and update counters.
    pub fn acquire_piece<I, P, S>(&mut self, mut req: AcquireRequest<I, P, S>) -> AcquireResult
    where
        I: Iterator<Item = ValidPieceIndex>,
        P: Fn(ValidPieceIndex) -> bool,
        S: Fn(ValidPieceIndex) -> bool,
    {
        // 1. Pieces needed soon, e.g. for streaming.
        while let Some(piece) = req.priority_pieces.next() {
            if self.chunks.is_piece_have(piece) || !(req.peer_has_piece)(piece) {
                continue;
            }
            if !self.inflight.contains_key(&piece) {
                return self.reserve_piece(piece, req.peer);
            }
            if let Some(result) = self.steal_slow(&req, piece, 10.0) {
                return result;
            }
        }

        // 2. Naturally ordered queued pieces.
        // Note: iter_queued_pieces only returns pieces in queue_pieces (not in-flight)
        let queued = self
            .chunks
            .iter_queued_pieces(req.file_priorities, req.file_infos)
            .find(|p| (req.peer_has_piece)(*p));
        if let Some(piece) = queued {
            return self.reserve_piece(piece, req.peer);
        }

        // 3. Finish what slower peers would take long over.
        if let Some(result) = self.steal_to_finish(&req) {
            return result;
        }

        AcquireResult::NoneAvailable
    }

    /// For a web seed: reserve up to `max` neighbouring pieces, or else steal one.
    #[allow(clippy::too_many_arguments)]
    pub fn acquire_run(
        &mut self,
        peer: PeerHandle,
        peer_avg_time: Option<Duration>,
        file_priorities: &FilePriorities,
        file_infos: &FileInfos,
        max: usize,
        has_piece: impl Fn(ValidPieceIndex) -> bool,
        can_steal: impl Fn(ValidPieceIndex) -> bool,
    ) -> (Vec<ValidPieceIndex>, AcquireResult) {
        let result = self.acquire_piece(AcquireRequest {
            peer,
            peer_avg_time,
            priority_pieces: std::iter::empty(),
            file_priorities,
            file_infos,
            peer_has_piece: &has_piece,
            can_steal,
        });
        let mut run = Vec::new();
        match &result {
            AcquireResult::NoneAvailable => {}
            AcquireResult::Stolen { piece, .. } => run.push(*piece),
            AcquireResult::Reserved(first) => {
                run.push(*first);
                let lengths = *self.chunks.get_lengths();
                while run.len() < max {
                    let next = lengths.validate_piece_index(run[run.len() - 1].get() + 1);
                    match next {
                        Some(p) if self.chunks.is_piece_queued(p) && has_piece(p) => {
                            self.reserve_piece(p, peer);
                            run.push(p);
                        }
                        _ => break,
                    }
                }
            }
        }
        (run, result)
    }

    /// Count the time spent on this peer's pieces from now, as it does them one by
    /// one. Returns how many there are.
    pub fn restart_clock(&mut self, peer: PeerHandle) -> usize {
        let now = Instant::now();
        self.inflight
            .values_mut()
            .filter(|i| i.peer == peer)
            .map(|i| i.started = now)
            .count()
    }

    /// Reserve a piece: remove from queue, add to inflight.
    fn reserve_piece(&mut self, piece: ValidPieceIndex, peer: PeerHandle) -> AcquireResult {
        self.chunks.reserve_needed_piece(piece);
        self.on_new_work(peer);
        self.inflight.insert(
            piece,
            InflightPiece {
                peer,
                started: Instant::now(),
            },
        );
        AcquireResult::Reserved(piece)
    }

    /// Steal this piece if it's in flight for `threshold` times what the peer needs for
    /// one.
    fn steal_slow<I, P, S>(
        &mut self,
        req: &AcquireRequest<I, P, S>,
        piece: ValidPieceIndex,
        threshold: f64,
    ) -> Option<AcquireResult>
    where
        I: Iterator<Item = ValidPieceIndex>,
        P: Fn(ValidPieceIndex) -> bool,
        S: Fn(ValidPieceIndex) -> bool,
    {
        let max = req.peer_avg_time?.mul_f64(threshold);
        let info = self.inflight.get(&piece)?;
        if info.peer == req.peer || info.started.elapsed() < max || !(req.can_steal)(piece) {
            return None;
        }
        self.steal(piece, req.peer)
    }

    /// Steal a piece from the peer that will take the longest over its own, if this one
    /// would be done in less than half the time.
    fn steal_to_finish<I, P, S>(&mut self, req: &AcquireRequest<I, P, S>) -> Option<AcquireResult>
    where
        I: Iterator<Item = ValidPieceIndex>,
        P: Fn(ValidPieceIndex) -> bool,
        S: Fn(ValidPieceIndex) -> bool,
    {
        #[allow(clippy::cast_precision_loss)]
        let seconds = |chunks: usize, rate: f64| chunks as f64 / rate;

        let my_rate = self.speeds.get(&req.peer)?.rate.get()?;
        let mut missing: HashMap<PeerHandle, usize> = HashMap::new();
        for (piece, info) in &self.inflight {
            *missing.entry(info.peer).or_default() += self.chunks.missing_chunks(*piece);
        }
        let mine = missing.remove(&req.peer).unwrap_or(0);
        let now = Instant::now();

        // What a peer was asked for last comes last: the least of it is on its way.
        let (piece, _) = self
            .inflight
            .iter()
            .filter(|(_, info)| info.peer != req.peer)
            .filter(|(p, _)| (req.peer_has_piece)(**p))
            .filter_map(|(p, info)| {
                let theirs = seconds(*missing.get(&info.peer)?, self.rate_now(info.peer, now)?);
                let ours = seconds(mine + self.chunks.missing_chunks(*p), my_rate);
                (theirs > ours * 2.).then_some((*p, (theirs, info.started, p.get())))
            })
            .filter(|(p, _)| (req.can_steal)(*p))
            .max_by(|(_, a), (_, b)| a.0.total_cmp(&b.0).then((a.1, a.2).cmp(&(b.1, b.2))))?;
        self.steal(piece, req.peer)
    }

    /// Chunks per second, or None if it's too early to tell.
    fn rate_now(&self, peer: PeerHandle, now: Instant) -> Option<f64> {
        let speed = self.speeds.get(&peer)?;
        let silent = now.duration_since(speed.last_active);
        let rate = speed.rate.get();
        if silent < SILENCE {
            return rate;
        }
        let at_most = 1. / silent.as_secs_f64();
        Some(rate.map_or(at_most, |r| r.min(at_most)))
    }

    /// Change the owner of a piece that stays in flight.
    fn steal(&mut self, piece: ValidPieceIndex, peer: PeerHandle) -> Option<AcquireResult> {
        self.on_owner_gone(piece);
        self.on_new_work(peer);
        let info = self.inflight.get_mut(&piece)?;
        let from_peer = std::mem::replace(&mut info.peer, peer);
        info.started = Instant::now();
        Some(AcquireResult::Stolen { piece, from_peer })
    }

    /// Before a peer gets a piece.
    fn on_new_work(&mut self, peer: PeerHandle) {
        if self.inflight.values().any(|i| i.peer == peer) {
            return;
        }
        let now = Instant::now();
        let speed = self.speeds.entry(peer).or_insert_with(|| PeerSpeed {
            rate: ChunkRate::new(now),
            last_active: now,
        });
        speed.rate.resume(now);
        speed.last_active = now;
    }

    /// The peer downloading this piece won't finish it. Keep what it sent.
    fn on_owner_gone(&mut self, piece: ValidPieceIndex) {
        if !self.chunks.has_written_chunks(piece) {
            return;
        }
        if self.single_source.contains(&piece) {
            self.chunks.forget_written_chunks(piece);
        } else {
            self.mixed.insert(piece);
        }
    }

    // === PIECE COMPLETION ===

    /// Remove piece from inflight tracking (e.g., after all chunks received).
    ///
    /// Returns download duration if piece was in-flight.
    /// Note: Does NOT mark the piece as downloaded - caller should do hash check
    /// and then call `mark_piece_hash_ok` or `mark_piece_hash_failed`.
    pub fn take_inflight(&mut self, piece: ValidPieceIndex) -> Option<Duration> {
        let inflight = self.inflight.remove(&piece)?;
        Some(inflight.started.elapsed())
    }

    /// Mark piece as downloaded after successful hash verification.
    pub fn mark_piece_hash_ok(&mut self, piece: ValidPieceIndex) {
        self.mixed.remove(&piece);
        self.single_source.remove(&piece);
        self.chunks.mark_piece_downloaded(piece);
    }

    /// Mark piece as failed after hash verification failure - requeues the piece.
    ///
    /// Returns true if all of it came from the peer that finished it.
    pub fn mark_piece_hash_failed(&mut self, piece: ValidPieceIndex) -> bool {
        self.chunks.mark_piece_broken_if_not_have(piece);
        let mixed = self.mixed.remove(&piece);
        if mixed {
            self.single_source.insert(piece);
        }
        !mixed
    }

    /// The peer is gone.
    pub fn forget_speed(&mut self, peer: PeerHandle) {
        self.speeds.remove(&peer);
    }

    /// Release all pieces owned by a peer (when it dies, chokes us or stalls).
    ///
    /// Moves all pieces owned by the peer from IN_FLIGHT back to QUEUED, with the
    /// chunks received so far.
    /// Returns the number of pieces released.
    pub fn release_pieces_owned_by(&mut self, peer: PeerHandle) -> usize {
        // Collect pieces to release (can't modify while iterating)
        let pieces_to_release: Vec<_> = self
            .inflight
            .iter()
            .filter(|(_, info)| info.peer == peer)
            .map(|(p, _)| *p)
            .collect();

        let count = pieces_to_release.len();
        for piece in pieces_to_release {
            self.inflight.remove(&piece);
            self.on_owner_gone(piece);
            self.chunks.requeue_piece(piece);
        }
        count
    }

    // === QUERIES ===

    /// Is this chunk still missing, with `peer` in charge of its piece?
    /// None if the piece is no longer the peer's.
    pub fn should_request(&self, peer: PeerHandle, chunk: &ChunkInfo) -> Option<bool> {
        self.inflight
            .get(&chunk.piece_index)
            .filter(|i| i.peer == peer)
            .map(|_| !self.chunks.is_chunk_written(chunk))
    }

    /// Get the inflight info for a piece, if it's currently being downloaded.
    pub fn get_inflight(&self, piece: ValidPieceIndex) -> Option<&InflightPiece> {
        self.inflight.get(&piece)
    }

    /// Check if a piece is currently in-flight.
    #[allow(dead_code)]
    pub fn is_inflight(&self, piece: ValidPieceIndex) -> bool {
        self.inflight.contains_key(&piece)
    }

    /// Get the number of pieces currently in-flight.
    #[allow(dead_code)]
    pub fn inflight_count(&self) -> usize {
        self.inflight.len()
    }

    // === PASS-THROUGH METHODS ===

    /// Mark a chunk as downloaded. Returns the result indicating if the piece is complete.
    pub fn mark_chunk_downloaded(
        &mut self,
        piece: &Piece<ByteBuf<'_>>,
    ) -> Option<ChunkMarkingResult> {
        let result = self.chunks.mark_chunk_downloaded(piece);
        if matches!(
            result,
            Some(ChunkMarkingResult::Completed | ChunkMarkingResult::NotCompleted)
        ) && let Some(index) = self.chunks.get_lengths().validate_piece_index(piece.index)
            && let Some(info) = self.inflight.get(&index)
            && let Some(speed) = self.speeds.get_mut(&info.peer)
        {
            let now = Instant::now();
            speed.rate.on_chunk(now);
            speed.last_active = now;
        }
        result
    }

    /// Update which files are selected for download.
    pub fn update_only_files(
        &mut self,
        file_infos: &FileInfos,
        new_only_files: &HashSet<usize>,
    ) -> anyhow::Result<crate::chunk_tracker::HaveNeededSelected> {
        self.chunks.update_only_files(file_infos, new_only_files)
    }

    /// Update per-file have bytes when a piece completes. Returns remaining bytes for the file.
    pub fn update_file_have_on_piece_completed(
        &mut self,
        piece_id: ValidPieceIndex,
        file_id: usize,
        file_info: &FileInfo,
    ) -> u64 {
        self.chunks
            .update_file_have_on_piece_completed(piece_id, file_id, file_info)
    }

    /// Flush the have pieces bitfield to disk.
    pub fn flush_have_pieces(&mut self, flush_async: bool) -> anyhow::Result<()> {
        self.chunks.get_have_pieces_mut().flush(flush_async)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bitv::BitV as BitVTrait, type_aliases::BF};
    use librqbit_core::lengths::Lengths;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn peer(id: u8) -> PeerHandle {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, id)), 6881)
    }

    /// Create a simple ChunkTracker for testing.
    /// Creates a torrent with the specified number of pieces, all selected.
    fn make_test_chunk_tracker(num_pieces: u32) -> ChunkTracker {
        // Create a simple single-file torrent
        let piece_length = 16384u32; // 16KB pieces
        let total_length = piece_length as u64 * num_pieces as u64;

        let lengths = Lengths::new(total_length, piece_length).unwrap();

        let bf_len = lengths.piece_bitfield_bytes();

        // No pieces downloaded yet (empty have)
        let have = BF::from_boxed_slice(vec![0u8; bf_len].into_boxed_slice());

        // All pieces selected
        let mut selected = BF::from_boxed_slice(vec![0u8; bf_len].into_boxed_slice());
        for i in 0..num_pieces as usize {
            selected.set(i, true);
        }

        // Single file spanning all pieces
        let file_infos = vec![crate::file_info::FileInfo {
            relative_filename: "test.dat".into(),
            offset_in_torrent: 0,
            len: total_length,
            piece_range: 0..num_pieces,
            attrs: Default::default(),
        }];

        ChunkTracker::new(have.into_dyn(), selected, lengths, &file_infos).unwrap()
    }

    fn make_test_file_infos(num_pieces: u32) -> FileInfos {
        let piece_length = 16384u64;
        vec![crate::file_info::FileInfo {
            relative_filename: "test.dat".into(),
            offset_in_torrent: 0,
            len: piece_length * num_pieces as u64,
            piece_range: 0..num_pieces,
            attrs: Default::default(),
        }]
    }

    fn make_default_file_priorities(file_infos: &FileInfos) -> FilePriorities {
        (0..file_infos.len()).collect()
    }

    #[test]
    fn test_new_piece_tracker() {
        let chunks = make_test_chunk_tracker(10);
        let tracker = PieceTracker::new(chunks);
        assert_eq!(tracker.inflight_count(), 0);
    }

    #[test]
    fn test_reserve_piece_from_queue() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true, // Peer has all pieces
            can_steal: |_| true,
        });

        // Should reserve piece 0 (first in queue)
        match result {
            AcquireResult::Reserved(piece) => {
                assert_eq!(piece.get(), 0);
                assert!(tracker.is_inflight(piece));
                assert_eq!(tracker.inflight_count(), 1);
            }
            _ => panic!("Expected Reserved, got {:?}", result),
        }
    }

    #[test]
    fn test_reserve_filters_by_peer_has_piece() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Peer only has piece 2 and later
        // Note: iter_queued_pieces iterates in order: first, last, middle
        // So for 0..5: 0, 4, 1, 2, 3
        // With filter >= 2, we get 4 first (skips 0, takes 4)
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |p| p.get() >= 2,
            can_steal: |_| true,
        });

        match result {
            AcquireResult::Reserved(piece) => {
                // Got piece 4 (first one peer has in iteration order)
                assert!(piece.get() >= 2, "Should have gotten a piece >= 2");
            }
            _ => panic!("Expected Reserved, got {:?}", result),
        }
    }

    #[test]
    fn test_complete_piece() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Reserve a piece first
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        let piece = match result {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        // Complete the piece (take_inflight + hash check + mark_piece_hash_ok)
        let duration = tracker.take_inflight(piece);
        assert!(duration.is_some());
        assert!(!tracker.is_inflight(piece));
        // Simulate successful hash check
        tracker.mark_piece_hash_ok(piece);
        assert!(tracker.chunks().is_piece_have(piece));
    }

    #[test]
    fn test_fail_piece_requeues() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Reserve piece 0
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        let piece = match result {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        assert!(tracker.is_inflight(piece));

        // Fail the piece (take_inflight + hash check fails + mark_piece_hash_failed)
        let duration = tracker.take_inflight(piece);
        assert!(duration.is_some());
        // Simulate failed hash check
        tracker.mark_piece_hash_failed(piece);

        // Should no longer be in-flight
        assert!(!tracker.is_inflight(piece));
        // Should not be in have
        assert!(!tracker.chunks().is_piece_have(piece));
        // Should be back in queue - verify by trying to reserve it again
        let result2 = tracker.acquire_piece(AcquireRequest {
            peer: peer(2),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |p| p == piece, // Only has the failed piece
            can_steal: |_| true,
        });

        match result2 {
            AcquireResult::Reserved(p) => assert_eq!(p, piece),
            _ => panic!("Expected piece to be re-reservable after fail"),
        }
    }

    #[test]
    fn test_release_pieces_owned_by_peer() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        let peer_a = peer(1);
        let peer_b = peer(2);

        // Peer A reserves first two pieces (order: 0, 4, 1, 2, 3)
        // So peer A gets pieces 0 and 4
        let piece_a1 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };
        let piece_a2 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        // Peer B reserves next piece
        let piece_b = match tracker.acquire_piece(AcquireRequest {
            peer: peer_b,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        assert_eq!(tracker.inflight_count(), 3);
        assert!(tracker.is_inflight(piece_a1));
        assert!(tracker.is_inflight(piece_a2));
        assert!(tracker.is_inflight(piece_b));

        // Peer A dies
        let released = tracker.release_pieces_owned_by(peer_a);
        assert_eq!(released, 2);
        assert_eq!(tracker.inflight_count(), 1); // Only peer B's piece remains

        // Verify peer B's piece is still in-flight
        assert!(tracker.is_inflight(piece_b));
        // Verify peer A's pieces are no longer in-flight
        assert!(!tracker.is_inflight(piece_a1));
        assert!(!tracker.is_inflight(piece_a2));
    }

    #[test]
    fn test_into_chunks_requeues_inflight() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Reserve pieces 0 and 1
        tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        assert_eq!(tracker.inflight_count(), 2);

        // Convert back to chunks (simulates pause)
        let chunks = tracker.into_chunks();

        // Create a new tracker and verify pieces are back in queue
        let mut new_tracker = PieceTracker::new(chunks);
        let result = new_tracker.acquire_piece(AcquireRequest {
            peer: peer(2),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        // Should get piece 0 again (was requeued)
        match result {
            AcquireResult::Reserved(p) => assert_eq!(p.get(), 0),
            _ => panic!("Expected to reserve piece 0 after into_chunks"),
        }
    }

    #[test]
    fn test_priority_pieces_checked_first() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Priority pieces: piece 3, then piece 2
        let piece3 = tracker
            .chunks()
            .get_lengths()
            .validate_piece_index(3)
            .unwrap();
        let piece2 = tracker
            .chunks()
            .get_lengths()
            .validate_piece_index(2)
            .unwrap();
        let priority = vec![piece3, piece2];

        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: priority.into_iter(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        // Should get piece 3 (first priority piece)
        match result {
            AcquireResult::Reserved(p) => assert_eq!(p.get(), 3),
            _ => panic!("Expected Reserved(3), got {:?}", result),
        }
    }

    #[test]
    fn test_none_available_when_no_pieces() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Peer has no pieces
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| false, // Peer has nothing
            can_steal: |_| true,
        });

        match result {
            AcquireResult::NoneAvailable => {}
            _ => panic!("Expected NoneAvailable, got {:?}", result),
        }
    }

    #[test]
    fn test_take_inflight_nonexistent_piece_returns_none() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);
        let piece = tracker
            .chunks()
            .get_lengths()
            .validate_piece_index(0)
            .unwrap();

        // Try to take a piece that's not in-flight
        let result = tracker.take_inflight(piece);
        assert!(result.is_none());
    }

    #[test]
    fn test_steal_only_pieces_peer_has() {
        // This test verifies the fix for a bug where try_steal didn't check
        // if the stealing peer actually has the piece in their bitfield.
        // Without this check, a peer could "steal" a piece they can't download,
        // leaving it stuck in inflight forever.

        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        let peer_a = peer(1);
        let peer_b = peer(2);

        // Peer A reserves pieces 0 and 4 (first two in iteration order)
        let piece_0 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => {
                assert_eq!(p.get(), 0);
                p
            }
            _ => panic!("Expected Reserved"),
        };

        let piece_4 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => {
                assert_eq!(p.get(), 4);
                p
            }
            _ => panic!("Expected Reserved"),
        };

        set_rate(&mut tracker, peer_a, 0.1);
        set_rate(&mut tracker, peer_b, 10.);
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer_b,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |p| p.get() == 4, // Peer B only has piece 4
            can_steal: |_| true,
        });

        // Should steal piece 4 (which peer B has), NOT piece 0 (which peer B doesn't have)
        match result {
            AcquireResult::Stolen { piece, from_peer } => {
                assert_eq!(piece, piece_4, "Should steal piece 4 (the one peer B has)");
                assert_eq!(from_peer, peer_a);
                // Verify piece 0 is still owned by peer A (wasn't stolen)
                assert_eq!(tracker.get_inflight(piece_0).unwrap().peer, peer_a);
            }
            _ => panic!("Expected Stolen, got {:?}", result),
        }
    }

    fn set_rate(tracker: &mut PieceTracker, peer: PeerHandle, rate: f64) {
        let now = Instant::now();
        tracker.speeds.insert(
            peer,
            PeerSpeed {
                rate: ChunkRate::with_rate(now, rate),
                last_active: now,
            },
        );
    }

    fn acquire(tracker: &mut PieceTracker, n: u32, peer: PeerHandle) -> AcquireResult {
        let file_infos = make_test_file_infos(n);
        tracker.acquire_piece(AcquireRequest {
            peer,
            peer_avg_time: Some(Duration::from_nanos(1)),
            priority_pieces: std::iter::empty(),
            file_priorities: &make_default_file_priorities(&file_infos),
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        })
    }

    #[test]
    fn test_steal_only_to_finish_sooner() {
        let (slow, slower, fast) = (peer(1), peer(2), peer(3));
        let mut tracker = PieceTracker::new(make_test_chunk_tracker(5));
        for p in [slow, slower, slower] {
            assert!(matches!(
                acquire(&mut tracker, 5, p),
                AcquireResult::Reserved(_)
            ));
        }
        set_rate(&mut tracker, slow, 1.);
        set_rate(&mut tracker, slower, 0.5);
        set_rate(&mut tracker, fast, 1.);

        // Two are left that nobody works on. However slow the others are, those come first.
        for _ in 0..2 {
            assert!(matches!(
                acquire(&mut tracker, 5, fast),
                AcquireResult::Reserved(_)
            ));
        }
        // It has two seconds of work now, and another piece would make it three. The
        // slowest needs four: not worth throwing away what it has sent.
        set_rate(&mut tracker, fast, 1.);
        assert!(matches!(
            acquire(&mut tracker, 5, fast),
            AcquireResult::NoneAvailable
        ));
        // At ten times the speed it is. First the last piece of the slowest, then as that
        // one has as much to do as the other, but is slower, its other piece.
        set_rate(&mut tracker, fast, 10.);
        for _ in 0..2 {
            match acquire(&mut tracker, 5, fast) {
                AcquireResult::Stolen { from_peer, .. } => assert_eq!(from_peer, slower),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn test_steal_from_silent_peer() {
        let (silent, other) = (peer(1), peer(2));
        let mut tracker = PieceTracker::new(make_test_chunk_tracker(1));
        acquire(&mut tracker, 1, silent);
        set_rate(&mut tracker, silent, 100.);
        set_rate(&mut tracker, other, 1.);
        assert!(matches!(
            acquire(&mut tracker, 1, other),
            AcquireResult::NoneAvailable
        ));
        // It was fast, but has sent nothing for ten seconds.
        tracker.speeds.get_mut(&silent).unwrap().last_active -= Duration::from_secs(10);
        assert!(matches!(
            acquire(&mut tracker, 1, other),
            AcquireResult::Stolen { .. }
        ));
    }
}
