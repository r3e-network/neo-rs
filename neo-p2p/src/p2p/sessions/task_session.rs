//! Session state mirrored from `Neo.Network.P2P.TaskSession`.
//!
//! Each remote peer tracked by the task manager maintains an independent view
//! of which inventories or indexes are currently being requested.  The C#
//! implementation stores this information inside `TaskSession`.  The
//! translation below keeps the same fields and behaviour so that the ported
//! `TaskManager` can rely on identical semantics.

use crate::p2p::payloads::{NodeCapability, VersionPayload};
use neo_primitives::UInt256;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
struct HeaderRequestState {
    start_index: u32,
    requested_at: Instant,
}

/// A pause between two delivered blocks longer than this is not a slow
/// answer but the peer moving on to its next request.
const STREAM_GAP_LIMIT: Duration = Duration::from_millis(500);

/// Longest silence accepted from a slow peer, however slowly it delivered.
/// Beyond this the task timeout ends its heights anyway.
const SLOW_ANSWER_CAP: Duration = Duration::from_secs(30);
/// Ticks a peer's pace is measured over.
const PACE_WINDOW: usize = 8;
/// Blocks per second a peer is taken to deliver until it has shown its pace:
/// on the slow side of what public testnet peers keep.
const ASSUMED_RATE: f64 = 25.0;

/// The `GetBlockByIndex` request a peer has not started to answer yet.
#[derive(Debug, Clone, Copy)]
struct UnansweredRequest {
    id: u64,
    start_height: u32,
    count: u32,
    sent_at: Instant,
}

/// Mirrors the per-peer bookkeeping performed by the C# task manager.
#[derive(Debug, Default)]
pub struct TaskSession {
    /// Inventory hashes currently requested from the peer.
    pub inv_tasks: HashMap<UInt256, Instant>,
    /// Header/block indexes currently requested from the peer.
    pub index_tasks: HashMap<u32, Instant>,
    /// Hashes that are available globally but owned by another session.
    pub available_tasks: HashSet<UInt256>,
    /// Hashes of blocks received but not yet persisted.
    ///
    /// Storing only the `UInt256` digest per height instead of the full
    /// deserialized `Block` caps per-session metadata at ~36 bytes/entry while
    /// preserving conflicting-block and persist-mismatch detection.
    pub received_block: HashMap<u32, UInt256>,
    /// Approximate bytes currently held in [`Self::received_block`].
    received_block_bytes: usize,
    /// Whether the remote peer advertised the full-node capability.
    pub is_full_node: bool,
    /// Highest block index reported by the peer.
    pub last_block_index: u32,
    /// Whether the peer has already been sent the mempool snapshot.
    pub mempool_sent: bool,
    /// Number of timed-out block (index) tasks, mirroring C#
    /// `TaskSession.BlockTaskTimeouts`; peers with fewer timeouts are
    /// preferred when the timer re-requests tasks.
    pub block_task_timeouts: u32,
    /// Tracks the last header range request issued to this peer.
    last_header_request: Option<HeaderRequestState>,
    /// Indexes of blocks dropped from [`Self::received_block`] without being
    /// persisted. Their index tasks stay tracked while the block is held, so
    /// the task manager drains this to release the ones no longer held.
    evicted_received: Vec<(u32, UInt256)>,
    /// Heights previously requested from this peer whose index task timed out,
    /// retained until persisted or supplied so genuine late replies can still
    /// be accepted while blocking unsolicited block hijacking.
    timed_out_heights: HashSet<u32>,
    /// Blocks this peer has delivered since it was registered.
    pub blocks_received: u32,
    /// When the peer last delivered a block; `None` until the first one.
    last_block_received: Option<Instant>,
    /// The block requests the peer has not started to answer, oldest first.
    ///
    /// A peer serves its requests strictly in order, so a request waits
    /// behind the answer that precedes it. The task manager keeps this queue
    /// short; nothing is dropped on the peer's side.
    unanswered_requests: VecDeque<UnansweredRequest>,
    /// Monotonic wire request ID so split ranges stay grouped as one request.
    next_request_id: u64,
    /// Times in a row the peer fell silent while it had requests.
    unanswered_strikes: u32,
    /// Until when no block request is sent: the peer fell silent with
    /// requests. Any block it delivers ends the pause at once.
    unresponsive_until: Option<Instant>,
    /// Blocks per second the peer delivered while it had work, smoothed over
    /// the last ticks; `0.0` until the peer has delivered anything.
    stream_rate: f64,
    /// Blocks per second the peer delivered on each of the last
    /// [`PACE_WINDOW`] ticks, with whether the peer had work on that
    /// tick; oldest entry first. The basis of [`Self::slow_answer_grace`].
    recent_delivered: [u32; PACE_WINDOW],
    recent_busy: [bool; PACE_WINDOW],
    /// Where the next tick is recorded in those two.
    recent_tick: usize,
    /// [`Self::blocks_received`] at the previous timer tick.
    received_at_last_tick: u32,
    /// Total and count of the short pauses between two blocks of one answer.
    stream_gap_sum: Duration,
    stream_gap_count: u32,
    /// Total and count of the long pauses between two blocks: the time the
    /// peer took before it started the answer that followed.
    dead_gap_sum: Duration,
    dead_gap_count: u32,
    /// Per-session `NotFound` restart flood budget window.
    not_found_window_start: Option<Instant>,
    not_found_window_count: usize,
}

const NOT_FOUND_RESTART_WINDOW: Duration = Duration::from_secs(60);
const MAX_NOT_FOUND_RESTARTS_PER_WINDOW: usize = 512;

impl TaskSession {
    /// Upper bound on outstanding tasks. The C# reference uses 100; a larger
    /// value keeps the pipelined range requests effective while still bounding
    /// per-peer amplification (the previous value was 50,000).
    pub const MAX_PENDING_TASKS: usize = 4096;

    /// Maximum serialized bytes of unverified blocks retained for a peer.
    ///
    /// Blocks are cached here *before* blockchain validation, so this budget is
    /// the primary defence against a peer pinning memory. It is intentionally
    /// lower than the full 1000-block request window: persistence advances the
    /// window and refills it.
    pub const MAX_RECEIVED_BLOCK_BYTES: usize = 64 * 1024 * 1024;

    /// Maximum number of unverified blocks retained for a peer.
    ///
    /// Must exceed `BLOCK_INDEX_PEER_PIPELINE`: every requested height a peer
    /// answers is held here until it is persisted, and a full buffer evicts the
    /// highest retained block, which is then requested again.
    pub const MAX_RECEIVED_BLOCKS: usize = 1024;

    /// Creates a new session for the supplied peer version payload.
    pub fn new(version: &VersionPayload) -> Self {
        let mut is_full_node = false;
        let mut last_block_index = 0u32;

        for capability in &version.capabilities {
            if let NodeCapability::FullNode { start_height } = capability {
                is_full_node = true;
                last_block_index = *start_height;
                break;
            }
        }

        Self {
            inv_tasks: HashMap::with_capacity(64),
            index_tasks: HashMap::with_capacity(64),
            available_tasks: HashSet::with_capacity(64),
            received_block: HashMap::with_capacity(64),
            received_block_bytes: 0,
            is_full_node,
            last_block_index,
            mempool_sent: false,
            block_task_timeouts: 0,
            last_header_request: None,
            evicted_received: Vec::new(),
            timed_out_heights: HashSet::new(),
            blocks_received: 0,
            last_block_received: None,
            unanswered_requests: VecDeque::new(),
            next_request_id: 0,
            unanswered_strikes: 0,
            unresponsive_until: None,
            stream_rate: 0.0,
            recent_delivered: [0; PACE_WINDOW],
            recent_busy: [false; PACE_WINDOW],
            recent_tick: 0,
            received_at_last_tick: 0,
            stream_gap_sum: Duration::ZERO,
            stream_gap_count: 0,
            dead_gap_sum: Duration::ZERO,
            dead_gap_count: 0,
            not_found_window_start: None,
            not_found_window_count: 0,
        }
    }

    pub(crate) fn allow_not_found_restart(&mut self, count: usize, now: Instant) -> bool {
        let reset = self
            .not_found_window_start
            .is_none_or(|start| now.saturating_duration_since(start) >= NOT_FOUND_RESTART_WINDOW);
        if reset {
            self.not_found_window_start = Some(now);
            self.not_found_window_count = 0;
        }
        let Some(next) = self.not_found_window_count.checked_add(count) else {
            return false;
        };
        if next > MAX_NOT_FOUND_RESTARTS_PER_WINDOW {
            return false;
        }
        self.not_found_window_count = next;
        true
    }

    /// Whether the peer has a block request it has not started to answer.
    pub fn has_unanswered_request(&self) -> bool {
        !self.unanswered_requests.is_empty()
    }

    /// The start height and count of the request the peer answers next.
    pub fn pending_index_request(&self) -> Option<(u32, u32)> {
        self.unanswered_requests
            .front()
            .map(|request| (request.start_height, request.count))
    }

    /// Number of distinct wire block requests the peer has not started to answer.
    pub fn queued_request_count(&self) -> usize {
        let mut distinct = 0usize;
        for (idx, req) in self.unanswered_requests.iter().enumerate() {
            if !self
                .unanswered_requests
                .iter()
                .take(idx)
                .any(|prev| prev.id == req.id)
            {
                distinct += 1;
            }
        }
        distinct
    }

    /// Records the block request just sent to the peer.
    pub fn note_index_request(&mut self, start_height: u32, count: u32) {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1);
        self.unanswered_requests.push_back(UnansweredRequest {
            id,
            start_height,
            count,
            sent_at: Instant::now(),
        });
    }

    /// Ends the request the delivered height belongs to. The request behind
    /// it, if any, is the one the peer serves next: its answer time is measured
    /// from now, like the one that just ended.
    ///
    /// A height below the first request belongs to an answer that is still
    /// streaming. The peer serves in order, so it has not reached that request
    /// yet and the request's answer time starts again with every such block.
    pub fn note_block_arrived(&mut self, height: u32) {
        let matched = self.unanswered_requests.iter().position(|request| {
            height >= request.start_height
                && height < request.start_height.saturating_add(request.count)
        });
        let answered_front = matched == Some(0);
        if let Some(position) = matched {
            let matched_id = self.unanswered_requests[position].id;
            self.unanswered_requests
                .retain(|request| request.id != matched_id);
        }
        if let Some(front) = self.unanswered_requests.front_mut()
            && (answered_front || height < front.start_height)
        {
            front.sent_at = Instant::now();
        }
    }

    /// Moves every queued request into the past, for tests of the timers.
    #[cfg(test)]
    pub fn age_unanswered_requests(&mut self, by: Duration) {
        for request in &mut self.unanswered_requests {
            request.sent_at -= by;
        }
    }

    /// Moves `last_block_received` into the past, for tests of silent peers.
    #[cfg(test)]
    pub fn age_last_block_received(&mut self, by: Duration) {
        if let Some(at) = self.last_block_received.as_mut() {
            *at -= by;
        }
    }

    /// The requests the peer has not started to answer, if it has delivered
    /// nothing at all for `timeout`, or for as long as it needs for a few
    /// blocks at the pace it kept while it had work (see
    /// [`Self::slow_answer_grace`]).
    ///
    /// A peer that is still actively streaming an earlier answer
    /// (`last_block_received` within `timeout`) has not dropped the requests
    /// waiting behind it. Once the peer goes silent for `timeout`, nothing it
    /// still holds is waited for.
    pub fn unanswered_requests_timed_out(&mut self, timeout: Duration) -> Vec<(u32, u32)> {
        let Some(front) = self.unanswered_requests.front() else {
            return Vec::new();
        };
        let timeout = timeout.max(self.slow_answer_grace().unwrap_or(Duration::ZERO));
        if front.sent_at.elapsed() < timeout
            || self
                .last_block_received
                .is_some_and(|at| at.elapsed() < timeout)
        {
            return Vec::new();
        }
        self.unanswered_requests
            .drain(..)
            .map(|request| (request.start_height, request.count))
            .collect()
    }

    /// Starts or extends the pause after the peer fell silent with requests.
    ///
    /// The pause doubles with every strike in a row. A peer that never answers
    /// is asked rarely, while one that answers again at once ends the pause.
    pub fn note_unanswered_timeout(&mut self, initial: Duration, maximum: Duration) -> Duration {
        self.unanswered_strikes = self.unanswered_strikes.saturating_add(1);
        let pause =
            initial.saturating_mul(1u32 << self.unanswered_strikes.saturating_sub(1).min(16));
        let pause = pause.min(maximum);
        self.unresponsive_until = Some(Instant::now() + pause);
        pause
    }

    /// Whether block requests to the peer are paused.
    pub fn is_unresponsive(&self) -> bool {
        self.unresponsive_until
            .is_some_and(|until| until > Instant::now())
    }

    /// Clears any active unresponsive pause (used by autonomous sync stall recovery).
    pub fn clear_unresponsive(&mut self) {
        self.unresponsive_until = None;
    }

    /// Feeds the timer tick that measures the peer's delivery rates: blocks it
    /// delivered per second while it still had heights to answer, smoothed
    /// over the last ticks, and what it delivered on each of the last
    /// `PACE_WINDOW` ticks that gave it work.
    pub fn note_tick(&mut self) {
        let delivered = self
            .blocks_received
            .saturating_sub(self.received_at_last_tick);
        self.received_at_last_tick = self.blocks_received;
        let busy = self.index_tasks.len() > self.received_block.len();
        if busy {
            self.stream_rate = 0.7 * self.stream_rate + 0.3 * delivered as f64;
        }
        self.recent_delivered[self.recent_tick] = delivered;
        self.recent_busy[self.recent_tick] = busy;
        self.recent_tick = (self.recent_tick + 1) % PACE_WINDOW;
    }

    /// Blocks per second the peer delivered while it had work; `0.0` while
    /// unknown.
    pub fn stream_rate(&self) -> f64 {
        self.stream_rate
    }

    /// Seconds the heights the peer owes take at the pace it kept: how long a
    /// request sent now waits behind its queue. `0.0` when it owes nothing.
    ///
    /// A peer answers strictly in order, so this and not the number of heights
    /// tells how soon it delivers a height it is asked for now. A peer that
    /// has not delivered yet is taken for an average one.
    #[must_use]
    pub fn drain_seconds(&self) -> f64 {
        let owed = self.unreceived_heights();
        if owed == 0 {
            return 0.0;
        }
        owed as f64 / self.stream_rate.max(ASSUMED_RATE)
    }

    /// How many heights the peer may owe at most: `seconds` of work at its
    /// pace, not less than `minimum` and not more than `maximum`.
    ///
    /// A peer asked for more than it answers in `seconds` is a queue every
    /// later request waits behind, and a height the chain is stuck behind is
    /// answered no sooner than the queue allows. A peer that has not delivered
    /// yet gets `maximum`: its pace is measured on the ticks that follow.
    #[must_use]
    pub fn pipeline_capacity(&self, seconds: f64, minimum: u32, maximum: u32) -> u32 {
        let paced = (self.stream_rate * seconds).ceil() as u32;
        if paced == 0 {
            maximum
        } else {
            paced.clamp(minimum, maximum)
        }
    }

    /// Sets the measured pace, for tests of the scheduling.
    #[cfg(test)]
    pub fn set_stream_rate(&mut self, rate: f64) {
        self.stream_rate = rate;
    }

    /// The silence that is still the peer's usual pace: the time it needed
    /// for three blocks over the last ticks that gave it work.
    ///
    /// A peer that uploads a run of large blocks delivers one block every few
    /// seconds. That is not a lost request: taken for silence, the peer was
    /// paused and its heights handed on, and one peer after the other was
    /// paused while the frontier waited for the run. A peer that stops
    /// delivering loses the pace with every tick, so a dead one is still
    /// noticed. `None` while it delivered nothing yet, and never more than
    /// `SLOW_ANSWER_CAP`.
    #[must_use]
    pub fn slow_answer_grace(&self) -> Option<Duration> {
        let busy = self.recent_busy.iter().filter(|busy| **busy).count();
        let delivered: u32 = self.recent_delivered.iter().sum();
        (busy > 0 && delivered > 0).then(|| {
            Duration::from_secs_f64(3.0 * busy as f64 / delivered as f64).min(SLOW_ANSWER_CAP)
        })
    }

    /// Takes `height` out of the requests the peer has not started to answer:
    /// another peer supplied it first. The peer still answers the request, but
    /// the height no longer counts as work the peer owes, so a round can hand
    /// it fresh heights sooner.
    pub fn note_height_supplied(&mut self, height: u32) {
        self.timed_out_heights.remove(&height);
        let mut position = 0;
        while position < self.unanswered_requests.len() {
            let request = self.unanswered_requests[position];
            let end = request.start_height.saturating_add(request.count);
            if height < request.start_height || height >= end {
                position += 1;
                continue;
            }
            let before = height - request.start_height;
            let after = end - height - 1;
            match (before, after) {
                (0, 0) => {
                    self.unanswered_requests.remove(position);
                }
                (0, _) => {
                    self.unanswered_requests[position].start_height += 1;
                    self.unanswered_requests[position].count = after;
                    position += 1;
                }
                (_, 0) => {
                    self.unanswered_requests[position].count = before;
                    position += 1;
                }
                (_, _) => {
                    self.unanswered_requests[position].count = before;
                    self.unanswered_requests.insert(
                        position + 1,
                        UnansweredRequest {
                            id: request.id,
                            start_height: height + 1,
                            count: after,
                            sent_at: request.sent_at,
                        },
                    );
                    position += 2;
                }
            }
        }
    }

    /// Removes all queued heights up to and including `persisted_index`.
    pub fn prune_unanswered_up_to(&mut self, persisted_index: u32) {
        self.timed_out_heights.retain(|&idx| idx > persisted_index);
        let mut position = 0;
        while position < self.unanswered_requests.len() {
            let request = self.unanswered_requests[position];
            if request.start_height > persisted_index {
                position += 1;
                continue;
            }
            let end = request.start_height.saturating_add(request.count);
            if end.saturating_sub(1) <= persisted_index || request.count == 0 {
                self.unanswered_requests.remove(position);
            } else {
                let trim = persisted_index - request.start_height + 1;
                self.unanswered_requests[position].start_height += trim;
                self.unanswered_requests[position].count -= trim;
                position += 1;
            }
        }
    }

    /// Number of heights requested from the peer that it has not delivered
    /// yet: the work a new request waits behind.
    pub fn unreceived_heights(&self) -> usize {
        self.index_tasks
            .keys()
            .filter(|index| !self.received_block.contains_key(index))
            .count()
    }

    /// Average pause in milliseconds between two blocks of one answer;
    /// `None` until the peer delivered two blocks.
    pub fn stream_gap_ms(&self) -> Option<u64> {
        (self.stream_gap_count != 0)
            .then(|| self.stream_gap_sum.as_millis() as u64 / self.stream_gap_count as u64)
    }

    /// Average pause in milliseconds before the peer started an answer;
    /// `None` until the peer answered twice.
    pub fn dead_gap_ms(&self) -> Option<u64> {
        (self.dead_gap_count != 0)
            .then(|| self.dead_gap_sum.as_millis() as u64 / self.dead_gap_count as u64)
    }

    /// Updates the remote peer's advertised block height.
    ///
    /// The height only ever grows. It is reported from `Version`, `Ping`,
    /// `Pong` and also from the last header of a `Headers` answer, which is
    /// far below the peer's real height while it is being asked for an older
    /// range. Overwriting the height with that value made every peer that
    /// answered one header request unusable for blocks as soon as the chain
    /// passed the end of that range, until the next ping.
    pub fn update_last_block_index(&mut self, last_block_index: u32) {
        self.last_block_index = self.last_block_index.max(last_block_index);
    }

    /// Returns `true` if the session is already saturated with work.
    pub fn has_too_many_tasks(&self) -> bool {
        self.inv_tasks.len() + self.index_tasks.len() >= Self::MAX_PENDING_TASKS
    }

    /// Records an inventory hash currently in-flight.
    pub fn register_inv_task(&mut self, hash: UInt256) {
        self.inv_tasks.insert(hash, Instant::now());
    }

    /// Records an index currently being retrieved.
    pub fn register_index_task(&mut self, index: u32) {
        self.index_tasks.insert(index, Instant::now());
    }

    /// Marks an inventory task as completed.
    pub fn complete_inv_task(&mut self, hash: &UInt256) -> bool {
        self.inv_tasks.remove(hash).is_some()
    }

    /// Marks an index task as completed.
    pub fn complete_index_task(&mut self, index: u32) -> bool {
        self.index_tasks.remove(&index).is_some()
    }

    /// Marks an index task as completed and returns when it was registered.
    pub fn complete_index_task_at(&mut self, index: u32) -> Option<Instant> {
        self.index_tasks.remove(&index)
    }

    /// Records a height whose request on this session expired so late copies
    /// from the same peer remain distinguishable from unsolicited blocks.
    pub fn record_timed_out_height(&mut self, height: u32) {
        const MAX_TIMED_OUT_HEIGHTS: usize = 4096;
        if self.timed_out_heights.len() < MAX_TIMED_OUT_HEIGHTS {
            self.timed_out_heights.insert(height);
        }
    }

    /// Clears timed-out tracking once a height has been supplied or persisted.
    pub fn clear_timed_out_height(&mut self, height: u32) {
        self.timed_out_heights.remove(&height);
    }

    /// Returns whether this peer is currently tracked or recently timed out
    /// for `height`, so unsolicited block payloads are rejected.
    #[must_use]
    pub fn was_height_requested(&self, height: u32) -> bool {
        self.index_tasks.contains_key(&height)
            || self.received_block.contains_key(&height)
            || self.timed_out_heights.contains(&height)
            || self.unanswered_requests.iter().any(|request| {
                height >= request.start_height
                    && height < request.start_height.saturating_add(request.count)
            })
    }

    /// Returns and clears the indexes of blocks evicted without persistence.
    pub fn drain_evicted_received_blocks(&mut self) -> Vec<(u32, UInt256)> {
        std::mem::take(&mut self.evicted_received)
    }

    /// Adds hashes that are available with other peers.
    pub fn add_available_tasks<I>(&mut self, hashes: I)
    where
        I: IntoIterator<Item = UInt256>,
    {
        self.available_tasks.extend(hashes);
    }

    const RECEIVED_BLOCK_ENTRY_BYTES: usize =
        std::mem::size_of::<u32>() + std::mem::size_of::<UInt256>();

    /// Returns true when another unverified block must not be retained.
    #[must_use]
    pub fn received_block_budget_exhausted(&self) -> bool {
        self.received_block.len() >= Self::MAX_RECEIVED_BLOCKS
            || self.received_block_bytes >= Self::MAX_RECEIVED_BLOCK_BYTES
    }

    /// Frees the receive buffer for `needed` when it is full of later blocks.
    ///
    /// Those later blocks cannot be persisted before `needed`. Holding them
    /// keeps the budget exhausted, so the next request is skipped and the
    /// frontier never comes back after its task times out.
    ///
    /// Returns false when the budget is still exhausted and every retained
    /// block is at or below `needed`.
    pub fn reserve_received_block_slot_for(&mut self, needed: u32) -> bool {
        if self.received_block.contains_key(&needed) {
            return true;
        }
        if self.received_block_budget_exhausted() {
            let later: Vec<u32> = self
                .received_block
                .keys()
                .copied()
                .filter(|index| *index > needed)
                .collect();
            for index in later {
                if let Some(hash) = self.remove_received_block(index) {
                    self.evicted_received.push((index, hash));
                }
            }
        }
        !self.received_block_budget_exhausted()
    }

    /// Stores a received block hash for later validation.
    ///
    /// Returns `false` when the per-peer block budget would be exceeded
    /// and no higher retained index can be evicted. The caller must not treat
    /// such a block as queued for persistence and must not ask for another
    /// range while the budget is exhausted.
    ///
    /// A block nearer the persist frontier displaces the highest retained
    /// index so the buffer cannot fill with later heights and stall the next
    /// block.
    pub fn store_received_block(&mut self, index: u32, block_hash: UInt256) -> bool {
        let size = Self::RECEIVED_BLOCK_ENTRY_BYTES;
        if let Some(existing) = self.received_block.get_mut(&index) {
            *existing = block_hash;
            self.note_block_received(false);
            return true;
        }

        if !self.received_block_fits(size) {
            let Some(evict_index) = self
                .received_block
                .keys()
                .copied()
                .filter(|candidate| *candidate > index)
                .max()
            else {
                return false;
            };
            if let Some(hash) = self.received_block.remove(&evict_index) {
                self.received_block_bytes = self.received_block_bytes.saturating_sub(size);
                self.evicted_received.push((evict_index, hash));
            }
            if !self.received_block_fits(size) {
                return false;
            }
        }

        self.received_block.insert(index, block_hash);
        self.received_block_bytes = self.received_block_bytes.saturating_add(size);
        self.note_block_received(true);
        true
    }

    fn note_block_received(&mut self, new_height: bool) {
        let now = Instant::now();
        // A pause longer than any reference peer needs between the blocks of
        // one answer ends that answer; what follows is the start of the next.
        if let Some(previous) = self.last_block_received {
            let gap = now.duration_since(previous);
            if gap <= STREAM_GAP_LIMIT {
                self.stream_gap_sum += gap;
                self.stream_gap_count += 1;
            } else {
                self.dead_gap_sum += gap;
                self.dead_gap_count += 1;
            }
        }
        self.last_block_received = Some(now);
        self.unanswered_strikes = 0;
        self.unresponsive_until = None;
        if new_height {
            self.blocks_received = self.blocks_received.saturating_add(1);
        }
    }

    fn received_block_fits(&self, size: usize) -> bool {
        self.received_block.len() < Self::MAX_RECEIVED_BLOCKS
            && self.received_block_bytes.saturating_add(size) <= Self::MAX_RECEIVED_BLOCK_BYTES
    }

    /// Removes a cached received block hash and updates the byte accounting.
    pub fn remove_received_block(&mut self, index: u32) -> Option<UInt256> {
        let block_hash = self.received_block.remove(&index)?;
        self.received_block_bytes = self
            .received_block_bytes
            .saturating_sub(Self::RECEIVED_BLOCK_ENTRY_BYTES);
        Some(block_hash)
    }

    /// Drops a cached received block that will not be persisted from here and
    /// releases the index task tracking it, so the height can be requested again.
    pub fn discard_received_block(&mut self, index: u32) {
        if let Some(hash) = self.remove_received_block(index) {
            self.evicted_received.push((index, hash));
        }
    }

    /// Retains only received blocks with an index greater than `persisted`.
    pub fn retain_received_blocks_after(&mut self, persisted: u32) {
        self.timed_out_heights.retain(|&idx| idx > persisted);
        self.received_block.retain(|&idx, _| idx > persisted);
        self.received_block_bytes = self
            .received_block
            .len()
            .saturating_mul(Self::RECEIVED_BLOCK_ENTRY_BYTES);
    }

    /// Returns the approximate serialized bytes held in `received_block`.
    #[must_use]
    pub fn received_block_bytes(&self) -> usize {
        self.received_block_bytes
    }

    /// Returns true if a header request should be issued for the supplied start index.
    ///
    /// This prevents flooding peers with the exact same `GetHeaders` range while
    /// the blockchain actor is still processing previously received headers.
    pub fn should_request_headers(&self, start_index: u32, retry_after: Duration) -> bool {
        self.last_header_request.as_ref().is_none_or(|state| {
            state.start_index != start_index || state.requested_at.elapsed() >= retry_after
        })
    }

    /// Records the most recent header request.
    pub fn record_header_request(&mut self, start_index: u32) {
        self.last_header_request = Some(HeaderRequestState {
            start_index,
            requested_at: Instant::now(),
        });
    }

    /// Removes and returns any inventory tasks that exceeded the timeout.
    pub fn prune_timed_out_inv_tasks(&mut self, timeout: Duration) -> Vec<UInt256> {
        Self::prune_tasks(&mut self.inv_tasks, timeout)
    }

    /// Removes and returns any index tasks that exceeded the timeout.
    pub fn prune_timed_out_index_tasks(&mut self, timeout: Duration) -> Vec<u32> {
        let expired = Self::prune_tasks(&mut self.index_tasks, timeout);
        for &height in &expired {
            self.note_height_supplied(height);
        }
        expired
    }

    /// How long the peer has gone without delivering a block.
    ///
    /// A peer that has not delivered anything yet is measured from its oldest
    /// request: it is given the same time to answer as a silent one.
    pub fn block_silence(&self) -> Option<Duration> {
        match self.last_block_received {
            Some(at) => Some(at.elapsed()),
            None => self.index_tasks.values().map(Instant::elapsed).max(),
        }
    }

    /// Records timed-out block (index) tasks, mirroring the capped
    /// `session.BlockTaskTimeouts++` per expired task in C#
    /// `TaskManager.OnTimer`.
    pub fn note_block_task_timeouts(&mut self, count: usize) {
        self.block_task_timeouts = self.block_task_timeouts.saturating_add(count as u32);
    }

    fn prune_tasks<T>(tasks: &mut HashMap<T, Instant>, timeout: Duration) -> Vec<T>
    where
        T: Eq + std::hash::Hash + Copy,
    {
        let now = Instant::now();
        let mut expired = Vec::new();
        tasks.retain(|key, started_at| {
            if now.duration_since(*started_at) >= timeout {
                expired.push(*key);
                false
            } else {
                true
            }
        });
        expired
    }

    /// Returns an iterator of hashes currently requested from the peer.
    pub fn pending_inventory_hashes(&self) -> impl Iterator<Item = UInt256> + '_ {
        self.inv_tasks.keys().copied()
    }

    /// Returns an iterator of indexes currently requested from the peer.
    pub fn pending_indexes(&self) -> impl Iterator<Item = u32> + '_ {
        self.index_tasks.keys().copied()
    }
}

#[cfg(test)]
mod tests;
