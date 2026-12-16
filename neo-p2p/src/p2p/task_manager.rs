//! Task manager actor: tracks peer sessions, inventory requests, and retries.
//!
//! The actor-facing state stays in this module. Actor-independent decisions and
//! flow helpers are split into focused child modules:
//!
//! - `scheduling`: header and block-index request planning.
//! - `request_flow`: request dispatch and peer task selection.
//! - `completion_flow`: inventory completion and persistence callbacks.
//! - `block_validation`: block/hash consistency checks.
//! - `restart_flow` and `timeout_pruning`: restart and timer cleanup paths.
//! - `state`, `session_lifecycle`, and `peer_commands`: small support modules.
//!
//! This keeps protocol behavior centralized while separating pure scheduling
//! decisions from mailbox delivery.
//
// Copyright (C) 2015-2025 The Neo Project.
//
// task_manager.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::payloads::{
    VersionPayload,
    block::Block,
    inv_payload::{InvPayload, MAX_HASHES_COUNT},
};
use super::sessions::task_session::TaskSession;
use crate::p2p::P2PContext;
use async_trait::async_trait;
use neo_actors::{
    Actor, ActorContext, ActorRef, ActorResult, ActorRuntimeError, EventStreamHandle, Props,
    ScheduleHandle, SupervisorDirective, Terminated,
};
use neo_codec::HashSetCache;
use neo_ledger::{PersistCompleted, PersistFailed};
use neo_primitives::UInt256;
use scheduling::TaskCounter;
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

mod block_validation;
mod completion_flow;
mod handle;
mod peer_commands;
mod request_flow;
mod restart_flow;
mod scheduling;
mod session_lifecycle;
mod state;
mod timeout_pruning;
use peer_commands::send_mempool;

pub use handle::TaskManagerHandle;

/// Interval for task manager housekeeping.
///
/// A missing frontier block costs its whole duration until it is re-requested,
/// and the pass itself only walks the per-peer task maps, so it runs every
/// second instead of making a slow peer stall the chain for several ticks.
const TIMER_INTERVAL: Duration = Duration::from_secs(1);
/// Timeout applied to in-flight inventory requests.
const TASK_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a peer may stay silent while it holds block requests.
///
/// A peer answers requests strictly in order, so a request that waits behind
/// an answer still streaming is not lost; only a peer that delivers nothing
/// at all for this long has dropped what it was asked. Its heights are then
/// released so the next round asks for them again instead of waiting for
/// `TASK_TIMEOUT`.
const BLOCK_INDEX_ANSWER_TIMEOUT: Duration = Duration::from_secs(8);
/// Pause after a peer fell silent with block requests (`BLOCK_INDEX_ANSWER_TIMEOUT`).
///
/// A silent peer would be given the lowest free heights again at once, and the
/// chain waits for whoever holds them. The pause doubles with every strike in
/// a row up to `UNRESPONSIVE_MAX_BACKOFF`; any block the peer delivers ends it.
const UNRESPONSIVE_BACKOFF: Duration = Duration::from_secs(15);
const UNRESPONSIVE_MAX_BACKOFF: Duration = Duration::from_secs(300);
/// A healthy persistence pipeline advances many times per second. Reopen only
/// its exact frontier after ten seconds; other in-flight tasks keep TASK_TIMEOUT.
const PERSISTENCE_FRONTIER_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum concurrent sessions that may share the same inventory hash task.
/// Matches C# `MaxConCurrentTasks = 3`.  Keeping this low ensures that only
/// a few peers request headers concurrently; the rest fall through to block
/// index requests, preventing header fetching from starving block sync.
const MAX_CONCURRENT_TASKS: u32 = 3;
/// Maximum number of sequential block heights requested in a single getblkbyidx round.
///
/// Neo peers cap this response at `MaxBlocksCount` (`MAX_HASHES_COUNT`, 500).
/// Requesting more leaves phantom index tasks for blocks the peer will never
/// send, and can repeatedly pin the sliding window at exactly 500 persisted blocks.
const MAX_BLOCK_INDEX_BATCH: u32 = MAX_HASHES_COUNT as u32;
/// Maximum heights assigned to one peer in a single request.
///
/// Peers stream the answer as fast as they can, so one request already fills
/// the connection; smaller ranges let several peers share a window instead of
/// idling behind one slow or lossy connection. The request round also leaves
/// every other provider's run to that provider, so consecutive runs near the
/// frontier are served by different peers.
const BLOCK_INDEX_REQUEST_BATCH: u32 = 100;
/// Heights one peer may have requested or be holding for persistence.
///
/// In-flight heights are what bounds the download rate: blocks per second are
/// at most in-flight divided by the request round trip (about 0.5-1 s on a
/// wide-area link). A pipeline of 200 let a node with two useful peers keep
/// only the frontier span in flight and capped it near 500 blocks/s. This keeps
/// the global window reachable with a few peers; `TaskSession::MAX_RECEIVED_BLOCKS`
/// and its byte budget bound what one peer can pin in memory.
///
/// It is an upper bound, not a target: a peer holds few block requests at a
/// time (`BLOCK_INDEX_MAX_QUEUED_REQUESTS`), so the answer of a request
/// arrives within seconds, not after a whole queue, and a peer that delivers
/// slowly owes no more than `BLOCK_INDEX_PIPELINE_SECONDS` of work.
const BLOCK_INDEX_PEER_PIPELINE: u32 = 1000;
/// Seconds of work a peer may owe at the pace it delivers at.
///
/// A peer answers strictly in order, so a height it is asked for now comes
/// after everything it owes. On public testnet every peer owed up to the
/// whole pipeline whatever its pace, and a frontier height hedged onto the
/// fastest queue still waited 10-20 s behind it, while the node held thousands
/// of later blocks. Bounding the debt by time keeps every queue short at the
/// peer's own pace and hands the rest to the peers that answer sooner.
const BLOCK_INDEX_PIPELINE_SECONDS: f64 = 8.0;
/// Heights a peer may owe however slowly it delivers.
///
/// A slow peer is still kept busy, and one that has just been asked shows its
/// pace on the ticks that follow. Below this a peer's requests were answered
/// one by one and it idled between them.
const BLOCK_INDEX_MIN_PIPELINE: u32 = 200;
/// Block requests a peer may have waiting at once.
///
/// A peer answers in order, and a busy peer streams an answer for several
/// seconds. Its next request should wait at the peer, ready to be answered the
/// moment the stream ends, instead of being sent after the first block of the
/// previous one has crossed the network: that gap idled every busy peer for a
/// round trip per request. A longer queue only delays each answer behind the
/// ones before it.
const BLOCK_INDEX_MAX_QUEUED_REQUESTS: usize = 2;
/// Shortest run of free heights worth a request while blocks are in flight.
///
/// Persistence frees window slots one block at a time. Requesting each slot
/// as it frees turns the steady state into a per-block request/response cycle
/// bound by round-trip time; waiting for a run amortizes one round trip over
/// many blocks. Must not exceed `BLOCK_INDEX_PEER_PIPELINE`.
const BLOCK_INDEX_MIN_REQUEST_RUN: u32 = 16;
/// A free height this close to the persistence frontier is requested at once.
///
/// Such a height is a hole left by a timeout or a dropped peer. It blocks the
/// heights behind it, so it must not wait for run coalescing, and it is outside
/// the per-peer pipeline: a peer whose pipeline is full of later blocks must
/// still be able to fill a frontier hole. A request inside the span is never
/// dropped for being slow: it gets another source instead (see
/// `FRONTIER_REDUNDANT_DELAY`).
const BLOCK_INDEX_URGENT_SPAN: u32 = 256;
/// Height range behind a stalled frontier that gets a second source.
///
/// Every other download is wasted until the next height arrives, so the
/// heights the slow source was asked for are requested again as whole runs.
/// The span covers more than one protocol batch: a peer that stalls leaves a
/// whole run unanswered, and re-requesting only its head made the chain crawl
/// at one request per tick. It is re-requested only while the frontier height
/// itself is missing, so a chain that advances spends nothing on it.
const BLOCK_INDEX_REDUNDANT_SPAN: u32 = 128;
/// How long every source of a height behind the frontier may have had it
/// before another peer is asked for it, up to `MAX_CONCURRENT_TASKS` sources.
///
/// Peers answer strictly in the order asked and nothing asked can be taken
/// back, so a slow source is never abandoned: its answer still counts when it
/// arrives. Dropping the request and re-asking elsewhere only put the height
/// at the back of another queue, and once every queue was deeper than the
/// timeout the frontier could not be answered at all while the re-requests
/// piled up on the peers.
const FRONTIER_REDUNDANT_DELAY: Duration = Duration::from_millis(1500);
/// How long both sources of a height behind the frontier may have had it
/// before it gets a third.
///
/// Two sources cover a slow or a lost request. A third only multiplies what
/// the peers upload for the same heights, and a run of large blocks is
/// bounded by exactly that: every connection is then better spent on a
/// height nobody is sending.
const FRONTIER_EXTRA_SOURCE_DELAY: Duration = BLOCK_INDEX_ANSWER_TIMEOUT;
/// Number of protocol batches to keep in flight globally.
///
/// The rate is the heights still unanswered divided by the answer time, and
/// most of a window that is only a few thousand high ends up holding blocks
/// that wait for persistence. Four thousand heights kept about 500-900 in
/// flight and the chain near 600-900 blocks/s with a dozen peers. Holding
/// more heights than a full set of peer pipelines lets the in-flight part
/// grow with it; memory stays bounded by the per-peer block budgets and by
/// the unverified block cache.
const BLOCK_INDEX_WINDOW_MULTIPLIER: u32 = 32;
/// How far ahead of the persisted height block downloads and fast-sync
/// forwarding may run. Remote nodes must use this same span so a requested
/// block is not discarded as too far ahead.
pub(crate) const BLOCK_INDEX_LOOKAHEAD: u32 = MAX_BLOCK_INDEX_BATCH * BLOCK_INDEX_WINDOW_MULTIPLIER;
const HEADER_TASK_HASH: UInt256 = UInt256::zero();
struct SessionEntry {
    actor: ActorRef,
    session: TaskSession,
}

fn request_mempool_once(actor: &ActorRef, session: &mut TaskSession) -> bool {
    if session.mempool_sent {
        return false;
    }

    session.mempool_sent = true;
    if let Err(error) = send_mempool(actor) {
        warn!(
            target: "neo",
            actor = %actor.path(),
            %error,
            "failed to request mempool from peer"
        );
    }
    true
}

/// Actor-independent state for the task manager.
pub struct TaskManager {
    system: Option<Arc<dyn P2PContext>>,
    sessions: HashMap<String, SessionEntry>,
    known_hashes: HashSetCache<UInt256>,
    event_stream: Option<EventStreamHandle>,
    last_seen_persisted_index: u32,
    last_persisted_at: std::time::Instant,
    global_inv_tasks: TaskCounter<UInt256>,
    global_index_tasks: TaskCounter<u32>,
    /// Download counters reported by, and reset after, each timer tick.
    tick: TickStats,
    timer_interval: Duration,
    task_timeout: Duration,
    answer_timeout: Duration,
}

impl std::fmt::Debug for TaskManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskManager")
            .field("sessions", &self.sessions.len())
            .field("last_seen_persisted_index", &self.last_seen_persisted_index)
            .field("timer_interval", &self.timer_interval)
            .finish_non_exhaustive()
    }
}

/// Download counters for one timer interval.
#[derive(Default)]
struct TickStats {
    /// Height reported by the previous tick; `None` until the first one.
    persisted_index: Option<u32>,
    requests: u32,
    requested_heights: u32,
    latency_sum: Duration,
    latency_count: u32,
    latency_max: Duration,
}

impl Default for TaskManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskManager {
    /// Creates empty task-manager state; call [`Self::props`] for actors.
    pub fn new() -> Self {
        Self {
            system: None,
            sessions: HashMap::with_capacity(32),
            known_hashes: HashSetCache::new(1024),
            event_stream: None,
            last_seen_persisted_index: 0,
            last_persisted_at: std::time::Instant::now(),
            global_inv_tasks: TaskCounter::with_capacity(256),
            global_index_tasks: TaskCounter::with_capacity(BLOCK_INDEX_LOOKAHEAD as usize),
            tick: TickStats::default(),
            timer_interval: TIMER_INTERVAL,
            task_timeout: TASK_TIMEOUT,
            answer_timeout: BLOCK_INDEX_ANSWER_TIMEOUT,
        }
    }

    /// Builds actor `Props` spawning a `TaskManagerActor`.
    pub fn props() -> Props {
        Props::new(|| TaskManagerActor::new(Self::new()))
    }
}

// neo_core::impl_default_via_new! - macro removed(TaskManager);

/// Actor-runtime wrapper around [`TaskManager`].
#[derive(Debug)]
pub struct TaskManagerActor {
    state: TaskManager,
    timer: Option<ScheduleHandle>,
}

#[derive(Debug, Clone, Copy)]
struct TaskManagerTick;

enum TaskManagerMessage {
    Command(TaskManagerCommand),
    PersistCompleted(PersistCompleted),
    PersistFailed(PersistFailed),
    RelayResult(neo_ledger::RelayResult<()>),
    Terminated(Terminated),
    TimerTick,
}

impl TaskManagerMessage {
    fn from_envelope(envelope: Box<dyn Any + Send>) -> Result<Self, Box<dyn Any + Send>> {
        match envelope.downcast::<TaskManagerCommand>() {
            Ok(command) => Ok(Self::Command(*command)),
            Err(envelope) => match envelope.downcast::<PersistCompleted>() {
                Ok(persist) => Ok(Self::PersistCompleted(*persist)),
                Err(envelope) => match envelope.downcast::<PersistFailed>() {
                    Ok(persist) => Ok(Self::PersistFailed(*persist)),
                    Err(envelope) => match envelope.downcast::<neo_ledger::RelayResult<()>>() {
                        Ok(result) => Ok(Self::RelayResult(*result)),
                        Err(envelope) => match envelope.downcast::<Terminated>() {
                            Ok(terminated) => Ok(Self::Terminated(*terminated)),
                            Err(envelope) => match envelope.downcast::<TaskManagerTick>() {
                                Ok(_) => Ok(Self::TimerTick),
                                Err(envelope) => Err(envelope),
                            },
                        },
                    },
                },
            },
        }
    }
}

impl TaskManagerActor {
    /// Wraps `state` into the actor shell.
    pub fn new(state: TaskManager) -> Self {
        Self { state, timer: None }
    }

    fn schedule_timer(&mut self, ctx: &mut ActorContext) {
        if self.timer.is_some() {
            return;
        }
        let cancelable = ctx.schedule_tell_repeatedly_cancelable(
            self.state.timer_interval,
            self.state.timer_interval,
            &ctx.self_ref(),
            TaskManagerTick,
            None,
        );
        self.timer = Some(cancelable);
    }

    fn cancel_timer(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.cancel();
        }
    }

    fn handle_message(&mut self, message: TaskManagerMessage, ctx: &mut ActorContext) {
        match message {
            TaskManagerMessage::Command(command) => match command {
                TaskManagerCommand::AttachSystem { context } => {
                    self.state.attach_system(context, ctx);
                    self.schedule_timer(ctx);
                }
                TaskManagerCommand::Register { peer, version } => {
                    self.state.register_session(peer, version, ctx);
                }
                TaskManagerCommand::Update {
                    peer,
                    last_block_index,
                } => {
                    self.state.update_session(&peer, last_block_index);
                }
                TaskManagerCommand::NewTasks { peer, payload } => {
                    self.state.on_new_tasks(&peer, payload);
                }
                TaskManagerCommand::RestartTasks { peer, payload } => {
                    self.state.on_restart_tasks(&peer, payload);
                }
                TaskManagerCommand::BroadcastRestartTasks { payload } => {
                    self.state.broadcast_restart_tasks(payload);
                }
                TaskManagerCommand::InventoryCompleted {
                    peer,
                    hash,
                    block,
                    block_index,
                } => {
                    self.state
                        .complete_inventory(&peer, hash, *block, block_index);
                }
                TaskManagerCommand::InventoryDuplicate {
                    peer,
                    hash,
                    block_index,
                } => {
                    self.state
                        .complete_inventory_duplicate(&peer, hash, block_index);
                }
                TaskManagerCommand::Headers { peer } => {
                    self.state.on_headers(&peer);
                }
                TaskManagerCommand::ForgetHash { hash } => {
                    self.state.forget_hash(&hash);
                }
            },
            TaskManagerMessage::PersistCompleted(persist) => {
                let payload_block = persist.block.to_payload_block();
                self.state.on_persist_completed(&payload_block);
            }
            TaskManagerMessage::PersistFailed(persist) => {
                self.state.on_persist_failed(persist.block.index());
            }
            TaskManagerMessage::RelayResult(result) => {
                self.state.on_relay_result(&result);
            }
            TaskManagerMessage::Terminated(terminated) => {
                self.state.remove_session_by_ref(&terminated.actor);
            }
            TaskManagerMessage::TimerTick => {
                self.handle_timer_tick();
            }
        }
    }

    fn handle_timer_tick(&mut self) {
        self.state.prune_timeouts();
    }
}

impl Default for TaskManagerActor {
    fn default() -> Self {
        Self::new(TaskManager::new())
    }
}

#[async_trait]
impl Actor for TaskManagerActor {
    async fn handle(
        &mut self,
        envelope: Box<dyn Any + Send>,
        ctx: &mut ActorContext,
    ) -> ActorResult {
        let message_type_id = envelope.as_ref().type_id();

        match TaskManagerMessage::from_envelope(envelope) {
            Ok(message) => self.handle_message(message, ctx),
            Err(other) => {
                warn!(
                    target: "neo",
                    message_type_id = ?message_type_id,
                    "unknown message routed to task manager actor"
                );
                drop(other);
            }
        }
        Ok(())
    }

    async fn post_stop(&mut self, ctx: &mut ActorContext) -> ActorResult {
        self.cancel_timer();
        if let Some(stream) = self.state.event_stream.take() {
            stream.unsubscribe_all(&ctx.self_ref());
        }
        Ok(())
    }

    async fn on_failure(
        &mut self,
        _ctx: &mut ActorContext,
        error: &ActorRuntimeError,
    ) -> SupervisorDirective {
        warn!(target: "neo", error = %error, "task manager actor failed; restarting");
        SupervisorDirective::Restart
    }
}

/// Message variants handled by [`TaskManagerActor`].
#[derive(Debug, Clone)]
pub enum TaskManagerCommand {
    /// Binds the manager to the node's system context.
    AttachSystem {
        /// Shared system context with ledger and protocol settings.
        context: Arc<dyn P2PContext>,
    },
    /// Registers a peer after handshake with its advertised version.
    Register {
        /// The peer actor.
        peer: ActorRef,
        /// The peer's version payload.
        version: VersionPayload,
    },
    /// Updates a peer's advertised last block index.
    Update {
        /// The peer actor.
        peer: ActorRef,
        /// The peer's latest block index.
        last_block_index: u32,
    },
    /// Requests task scheduling for inventories announced by a peer.
    NewTasks {
        /// The announcing peer.
        peer: ActorRef,
        /// The announced inventory payload.
        payload: InvPayload,
    },
    /// Re-requests inventories from one peer (e.g. after a timeout).
    RestartTasks {
        /// The peer to re-request from.
        peer: ActorRef,
        /// The inventory payload to restart.
        payload: InvPayload,
    },
    /// Re-requests inventories from every connected peer.
    BroadcastRestartTasks {
        /// The inventory payload to restart.
        payload: InvPayload,
    },
    /// Reports a fetched inventory item as processed.
    InventoryCompleted {
        /// The peer that delivered the item.
        peer: ActorRef,
        /// The item's hash.
        hash: UInt256,
        /// The fetched block, if the inventory was a block.
        block: Box<Option<Block>>,
        /// The block index, when known.
        block_index: Option<u32>,
    },
    /// Releases a single peer's duplicate block task without cancelling other
    /// sessions' tasks for that height.
    InventoryDuplicate {
        /// The peer that delivered the duplicate block.
        peer: ActorRef,
        /// The block's hash.
        hash: UInt256,
        /// The block's height.
        block_index: u32,
    },
    /// Triggers a headers sync toward a peer.
    Headers {
        /// The peer to request headers from.
        peer: ActorRef,
    },
    /// Forgets an inventory hash after processing failed before acceptance.
    ForgetHash {
        /// The hash to forget.
        hash: UInt256,
    },
}

#[cfg(test)]
mod tests;
