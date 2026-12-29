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
use crate::p2p::ports::{PersistCompleted, PersistFailed};
use crate::p2p::{P2PContext, PeerId, PeerRef, RemoteNodeCommand};
use neo_primitives::UInt256;
use neo_primitives::codec::HashSetCache;
use scheduling::TaskCounter;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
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
const FRONTIER_REDUNDANT_DELAY: Duration = Duration::from_millis(500);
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
    peer: PeerRef,
    session: TaskSession,
}

fn request_mempool_once(peer: &PeerRef, session: &mut TaskSession) -> bool {
    if session.mempool_sent {
        return false;
    }

    session.mempool_sent = true;
    if let Err(error) = send_mempool(peer) {
        warn!(
            target: "neo",
            peer = %peer.id(),
            %error,
            "failed to request mempool from peer"
        );
    }
    true
}

/// Task manager state: tracks peer sessions, inventory requests, and retries.
pub struct TaskManager {
    system: Option<Arc<dyn P2PContext>>,
    sessions: HashMap<PeerId, SessionEntry>,
    known_hashes: HashSetCache<UInt256>,
    last_seen_persisted_index: u32,
    last_persisted_at: std::time::Instant,
    global_inv_tasks: TaskCounter<UInt256>,
    global_index_tasks: TaskCounter<u32>,
    /// Non-frontier heights whose eviction/duplicate release waits until tip advances.
    deferred_block_heights: std::collections::HashSet<u32>,
    /// Download counters reported by, and reset after, each timer tick.
    tick: TickStats,
    timer_interval: Duration,
    task_timeout: Duration,
    answer_timeout: Duration,
    memory_pressure: crate::memory_pressure::MemoryPressureController,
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
    /// Creates empty task-manager state; call [`Self::spawn`] to start its loop.
    pub fn new() -> Self {
        Self {
            system: None,
            sessions: HashMap::with_capacity(32),
            known_hashes: HashSetCache::new(1024),
            last_seen_persisted_index: 0,
            last_persisted_at: std::time::Instant::now(),
            global_inv_tasks: TaskCounter::with_capacity(256),
            global_index_tasks: TaskCounter::with_capacity(BLOCK_INDEX_LOOKAHEAD as usize),
            deferred_block_heights: std::collections::HashSet::new(),
            tick: TickStats::default(),
            timer_interval: TIMER_INTERVAL,
            task_timeout: TASK_TIMEOUT,
            answer_timeout: BLOCK_INDEX_ANSWER_TIMEOUT,
            memory_pressure: crate::memory_pressure::MemoryPressureController::from_env_and_host(),
        }
    }

    /// Spawns the typed Tokio task manager loop.
    pub fn spawn(shutdown: CancellationToken) -> (TaskManagerHandle, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel(crate::p2p::runtime::P2P_MAILBOX_CAPACITY);
        let handle = TaskManagerHandle::new(tx);
        let task = tokio::spawn(run_task_manager(Self::new(), rx, shutdown));
        (handle, task)
    }

    fn handle_command(&mut self, command: TaskManagerCommand) {
        match command {
            TaskManagerCommand::AttachSystem { context } => {
                self.attach_system(context);
            }
            TaskManagerCommand::Register { peer, version } => {
                self.register_session(peer, version);
            }
            TaskManagerCommand::Update {
                peer,
                last_block_index,
            } => {
                self.update_session(&peer, last_block_index);
            }
            TaskManagerCommand::NewTasks { peer, payload } => {
                self.on_new_tasks(&peer, payload);
            }
            TaskManagerCommand::RestartTasks { peer, payload } => {
                self.on_restart_tasks(&peer, payload);
            }
            TaskManagerCommand::BroadcastRestartTasks { payload } => {
                self.broadcast_restart_tasks(payload);
            }
            TaskManagerCommand::InventoryCompleted {
                peer,
                hash,
                block,
                block_index,
            } => {
                self.complete_inventory(&peer, hash, block, block_index);
            }
            TaskManagerCommand::ReleaseBlockHeights { heights } => {
                self.release_block_heights(&heights);
            }
            TaskManagerCommand::RecoverStalledSync => {
                self.recover_stalled_sync();
            }
            TaskManagerCommand::InventoryDuplicate {
                peer,
                hash,
                block_index,
            } => {
                self.complete_inventory_duplicate(&peer, hash, block_index);
            }
            TaskManagerCommand::Headers { peer } => {
                self.on_headers(&peer);
            }
            TaskManagerCommand::ForgetHash { hash } => {
                self.forget_hash(&hash);
            }
            TaskManagerCommand::ForgetTimedOutTransactionHash { hash } => {
                // A replacement may have arrived or been committed since eviction.
                // Release only cached receipts, never restart in-flight requests.
                if self
                    .system
                    .as_ref()
                    .is_some_and(|system| !system.contains_transaction(&hash).exists())
                {
                    self.forget_hash(&hash);
                    for entry in self.sessions.values() {
                        if let Err(error) = entry
                            .peer
                            .try_send(RemoteNodeCommand::ForgetTimedOutTransactionHash { hash })
                        {
                            warn!(target: "neo::task_manager", peer = %entry.peer.id(), %error,
                                "failed to release timed-out transaction from the session cache");
                        }
                    }
                }
            }
            TaskManagerCommand::PeerTerminated { peer_id } => {
                self.remove_session_by_id(peer_id);
            }
        }
    }
}

async fn run_task_manager(
    mut state: TaskManager,
    mut rx: mpsc::Receiver<TaskManagerCommand>,
    shutdown: CancellationToken,
) {
    let mut persist_completed_rx: Option<broadcast::Receiver<PersistCompleted>> = None;
    let mut persist_failed_rx: Option<broadcast::Receiver<PersistFailed>> = None;
    let mut tick = tokio::time::interval(state.timer_interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                if let TaskManagerCommand::AttachSystem { ref context } = cmd {
                    persist_completed_rx = Some(context.subscribe_persist_completed());
                    persist_failed_rx = Some(context.subscribe_persist_failed());
                }
                state.handle_command(cmd);
            }
            evt = async {
                match persist_completed_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => match evt {
                Ok(persist) => {
                    let mut batch = vec![persist.block];
                    if let Some(rx) = persist_completed_rx.as_mut() {
                        while batch.len() < 512 {
                            match rx.try_recv() {
                                Ok(more) => batch.push(more.block),
                                Err(_) => break,
                            }
                        }
                    }
                    state.on_persist_completed_batch(&batch);
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(target: "neo", skipped, "task manager persist_completed receiver lagged; resyncing from ledger tip");
                    state.on_persist_lagged();
                }
                Err(broadcast::error::RecvError::Closed) => {
                    persist_completed_rx = None;
                }
            },
            evt = async {
                match persist_failed_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => match evt {
                Ok(persist) => {
                    state.on_persist_failed(persist.block.index());
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(target: "neo", skipped, "task manager persist_failed receiver lagged");
                }
                Err(broadcast::error::RecvError::Closed) => {
                    persist_failed_rx = None;
                }
            },
            _ = tick.tick(), if state.system.is_some() => {
                state.prune_timeouts();
            }
        }
    }
}

/// Message variants handled by the task manager loop.
#[derive(Debug, Clone)]
pub enum TaskManagerCommand {
    /// Binds the manager to the node's system context.
    AttachSystem {
        /// Shared system context with ledger and protocol settings.
        context: Arc<dyn P2PContext>,
    },
    /// Registers a peer after handshake with its advertised version.
    Register {
        /// The peer handle.
        peer: PeerRef,
        /// The peer's version payload.
        version: VersionPayload,
    },
    /// Updates a peer's advertised last block index.
    Update {
        /// The peer handle.
        peer: PeerRef,
        /// The peer's latest block index.
        last_block_index: u32,
    },
    /// Requests task scheduling for inventories announced by a peer.
    NewTasks {
        /// The announcing peer.
        peer: PeerRef,
        /// The announced inventory payload.
        payload: InvPayload,
    },
    /// Re-requests inventories from one peer (e.g. after a timeout).
    RestartTasks {
        /// The peer to re-request from.
        peer: PeerRef,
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
        peer: PeerRef,
        /// The item's hash.
        hash: UInt256,
        /// The fetched block, if the inventory was a block.
        block: Option<Arc<Block>>,
        /// The block index, when known.
        block_index: Option<u32>,
    },
    /// Releases heights dropped or evicted by the blockchain's unverified cache
    /// so they are re-requested immediately instead of stalling the frontier.
    ReleaseBlockHeights {
        /// Heights to release from every session's received-block cache.
        heights: Vec<u32>,
    },
    /// Triggers immediate persistence-frontier recovery and clears stale peer backoffs.
    RecoverStalledSync,
    /// Releases a single peer's duplicate block task without cancelling other
    /// sessions' tasks for that height.
    InventoryDuplicate {
        /// The peer that delivered the duplicate block.
        peer: PeerRef,
        /// The block's hash.
        hash: UInt256,
        /// The block's height.
        block_index: u32,
    },
    /// Triggers a headers sync toward a peer.
    Headers {
        /// The peer to request headers from.
        peer: PeerRef,
    },
    /// Forgets an inventory hash after processing failed before acceptance.
    ForgetHash {
        /// The hash to forget.
        hash: UInt256,
    },
    /// Invalidate local deduplication after eviction of a timed-out witness.
    ForgetTimedOutTransactionHash {
        /// The transaction ID whose alternative encodings may be requested again.
        hash: UInt256,
    },
    /// Notifies the task manager that a peer session task has stopped.
    PeerTerminated {
        /// Identifier of the stopped session.
        peer_id: PeerId,
    },
}

#[cfg(test)]
mod tests;
