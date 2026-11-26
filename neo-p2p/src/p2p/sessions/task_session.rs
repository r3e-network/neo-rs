//! Session state mirrored from `Neo.Network.P2P.TaskSession`.
//!
//! Each remote peer tracked by the task manager maintains an independent view
//! of which inventories or indexes are currently being requested.  The C#
//! implementation stores this information inside `TaskSession`.  The
//! translation below keeps the same fields and behaviour so that the ported
//! `TaskManager` can rely on identical semantics.

use crate::p2p::payloads::{NodeCapability, VersionPayload};
use neo_io_crate::Serializable;
use neo_primitives::UInt256;
use neo_protocol::payloads::Block;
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
    /// Blocks received but not yet persisted. This holds full block payloads while
    /// waiting for validation/persistence to complete.
    pub received_block: HashMap<u32, Block>,
    /// Approximate serialized bytes currently held in [`Self::received_block`].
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
    evicted_received: Vec<u32>,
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
}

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
            blocks_received: 0,
            last_block_received: None,
            unanswered_requests: VecDeque::new(),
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
        }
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

    /// Number of block requests the peer has not started to answer.
    pub fn queued_request_count(&self) -> usize {
        self.unanswered_requests.len()
    }

    /// Records the block request just sent to the peer.
    pub fn note_index_request(&mut self, start_height: u32, count: u32) {
        self.unanswered_requests.push_back(UnansweredRequest {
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
        let answered = self.unanswered_requests.iter().position(|request| {
            (request.start_height..request.start_height + request.count).contains(&height)
        });
        if answered == Some(0) {
            self.unanswered_requests.pop_front();
        } else if let Some(position) = answered {
            self.unanswered_requests.remove(position);
        }
        if let Some(front) = self.unanswered_requests.front_mut()
            && (answered == Some(0) || height < front.start_height)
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

    /// The requests the peer has not started to answer, if it has delivered
    /// nothing at all for `timeout`, or for as long as it needs for a few
    /// blocks at the pace it kept while it had work (see
    /// [`Self::slow_answer_grace`]).
    ///
    /// A peer that is still streaming an earlier answer has not dropped the
    /// requests waiting behind it, so its activity, not the age of a single
    /// request, tells a lost request. Once the peer is silent, nothing it still
    /// holds is waited for.
    pub fn unanswered_requests_timed_out(&mut self, timeout: Duration) -> Vec<(u32, u32)> {
        let Some(front) = self.unanswered_requests.front() else {
            return Vec::new();
        };
        let timeout = timeout.max(self.slow_answer_grace().unwrap_or(Duration::ZERO));
        if front.sent_at.elapsed() < timeout
            || self
                .last_block_received
                .is_some_and(|at| at > front.sent_at)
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
        let mut position = 0;
        while position < self.unanswered_requests.len() {
            let request = self.unanswered_requests[position];
            let end = request.start_height + request.count;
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

    /// Returns and clears the indexes of blocks evicted without persistence.
    pub fn drain_evicted_received_blocks(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.evicted_received)
    }

    /// Adds hashes that are available with other peers.
    pub fn add_available_tasks<I>(&mut self, hashes: I)
    where
        I: IntoIterator<Item = UInt256>,
    {
        self.available_tasks.extend(hashes);
    }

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
                self.remove_received_block(index);
                self.evicted_received.push(index);
            }
        }
        !self.received_block_budget_exhausted()
    }

    /// Stores a received block for later validation.
    ///
    /// Returns `false` when the per-peer byte/block budget would be exceeded
    /// and no higher retained index can be evicted. The caller must not treat
    /// such a block as queued for persistence and must not ask for another
    /// range while the budget is exhausted.
    ///
    /// A block nearer the persist frontier displaces the highest retained
    /// index so the buffer cannot fill with later heights and stall the next
    /// block.
    pub fn store_received_block(&mut self, index: u32, block: Block) -> bool {
        let size = block.size();
        let replaced = self.received_block.remove(&index);
        if let Some(old) = &replaced {
            self.received_block_bytes = self.received_block_bytes.saturating_sub(old.size());
        }

        if !self.received_block_fits(size) {
            let mut evicted = Vec::new();
            while !self.received_block_fits(size) {
                let Some(evict_index) = self
                    .received_block
                    .keys()
                    .copied()
                    .filter(|candidate| *candidate > index)
                    .max()
                else {
                    break;
                };
                let Some(removed) = self.received_block.remove(&evict_index) else {
                    break;
                };
                self.received_block_bytes =
                    self.received_block_bytes.saturating_sub(removed.size());
                evicted.push((evict_index, removed));
            }

            if self.received_block_fits(size) {
                self.received_block.insert(index, block);
                self.received_block_bytes = self.received_block_bytes.saturating_add(size);
                self.evicted_received
                    .extend(evicted.into_iter().map(|(index, _)| index));
                self.note_block_received(replaced.is_none());
                return true;
            }

            for (evict_index, removed) in evicted {
                let removed_size = removed.size();
                self.received_block.insert(evict_index, removed);
                self.received_block_bytes = self.received_block_bytes.saturating_add(removed_size);
            }
            if let Some(old) = replaced {
                let old_size = old.size();
                self.received_block.insert(index, old);
                self.received_block_bytes = self.received_block_bytes.saturating_add(old_size);
            }
            return false;
        }

        self.received_block.insert(index, block);
        self.received_block_bytes = self.received_block_bytes.saturating_add(size);
        self.note_block_received(replaced.is_none());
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

    /// Removes a cached received block and updates the byte accounting.
    pub fn remove_received_block(&mut self, index: u32) -> Option<Block> {
        let block = self.received_block.remove(&index)?;
        self.received_block_bytes = self.received_block_bytes.saturating_sub(block.size());
        Some(block)
    }

    /// Drops a cached received block that will not be persisted from here and
    /// releases the index task tracking it, so the height can be requested again.
    pub fn discard_received_block(&mut self, index: u32) {
        if self.remove_received_block(index).is_some() {
            self.evicted_received.push(index);
        }
    }

    /// Retains only received blocks with an index greater than `persisted`.
    pub fn retain_received_blocks_after(&mut self, persisted: u32) {
        self.received_block.retain(|&idx, _| idx > persisted);
        self.received_block_bytes = self
            .received_block
            .values()
            .map(Block::size)
            .fold(0usize, usize::saturating_add);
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
        self.prune_index_tasks(timeout)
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

    fn prune_index_tasks(&mut self, timeout: Duration) -> Vec<u32> {
        Self::prune_tasks(&mut self.index_tasks, timeout)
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
mod tests {
    use super::*;

    fn block_at(index: u32) -> Block {
        let mut block = Block::new();
        block.header.set_index(index);
        block
    }

    #[test]
    fn supplied_height_leaves_the_queued_requests() {
        let mut session = TaskSession::new(&VersionPayload::default());
        session.note_index_request(10, 3);
        session.note_index_request(20, 4);

        // The first height of a request moves its start, a middle height
        // splits it and the last height shortens it.
        session.note_height_supplied(10);
        session.note_height_supplied(22);
        assert_eq!(session.pending_index_request(), Some((11, 2)));
        assert_eq!(
            session.queued_request_count(),
            3,
            "the split request waits too"
        );
        session.note_height_supplied(23);
        assert_eq!(session.queued_request_count(), 2);
        assert_eq!(
            session.pending_index_request(),
            Some((11, 2)),
            "the request that ran empty leaves the queue"
        );

        // A height supplied at the end of the first request shortens it, the
        // first height removes it.
        session.note_height_supplied(12);
        assert_eq!(session.queued_request_count(), 2);
        assert_eq!(session.pending_index_request(), Some((11, 1)));
        session.note_height_supplied(11);
        assert_eq!(session.queued_request_count(), 1);
        assert_eq!(
            session.pending_index_request(),
            Some((20, 2)),
            "the request behind is waited for from its first height"
        );
        session.note_height_supplied(21);
        assert_eq!(session.pending_index_request(), Some((20, 1)));
    }

    #[test]
    fn received_block_budget_is_enforced_and_released() {
        let mut session = TaskSession::new(&VersionPayload::default());

        for index in 0..TaskSession::MAX_RECEIVED_BLOCKS as u32 {
            assert!(session.store_received_block(index, block_at(index)));
        }
        assert_eq!(
            session.received_block.len(),
            TaskSession::MAX_RECEIVED_BLOCKS
        );
        assert!(
            !session.store_received_block(
                TaskSession::MAX_RECEIVED_BLOCKS as u32,
                block_at(TaskSession::MAX_RECEIVED_BLOCKS as u32)
            ),
            "a full per-peer cache must reject new blocks"
        );

        let bytes_before = session.received_block_bytes();
        assert!(session.remove_received_block(0).is_some());
        assert!(session.received_block_bytes() < bytes_before);
        assert!(
            session.store_received_block(
                TaskSession::MAX_RECEIVED_BLOCKS as u32,
                block_at(TaskSession::MAX_RECEIVED_BLOCKS as u32)
            ),
            "space freed by persistence/removal must be reusable"
        );
    }

    #[test]
    fn full_received_block_cache_keeps_the_lower_index() {
        let mut session = TaskSession::new(&VersionPayload::default());
        let start = 1_000u32;
        for index in start..start + TaskSession::MAX_RECEIVED_BLOCKS as u32 {
            assert!(session.store_received_block(index, block_at(index)));
        }

        let bytes_before = session.received_block_bytes();
        let incoming = start - 1;
        assert!(
            session.store_received_block(incoming, block_at(incoming)),
            "a nearer block must displace the highest retained index"
        );
        let highest = start + TaskSession::MAX_RECEIVED_BLOCKS as u32 - 1;
        assert!(session.received_block.contains_key(&incoming));
        assert!(!session.received_block.contains_key(&highest));
        assert_eq!(
            session.received_block.len(),
            TaskSession::MAX_RECEIVED_BLOCKS
        );
        assert_eq!(session.received_block_bytes(), bytes_before);
        assert!(session.received_block_budget_exhausted());

        assert!(
            !session.store_received_block(highest, block_at(highest)),
            "a higher block must not displace the persist frontier"
        );
        assert!(session.received_block.contains_key(&incoming));
        assert_eq!(session.received_block_bytes(), bytes_before);
    }

    #[test]
    fn reserve_slot_drops_highest_block_above_the_needed_height() {
        let mut session = TaskSession::new(&VersionPayload::default());
        let start = 5_000u32;
        for index in start..start + TaskSession::MAX_RECEIVED_BLOCKS as u32 {
            assert!(session.store_received_block(index, block_at(index)));
        }
        assert!(session.reserve_received_block_slot_for(501));
        assert!(session.received_block.is_empty());
        assert!(!session.received_block_budget_exhausted());
        assert_eq!(session.received_block_bytes(), 0);
    }
}
