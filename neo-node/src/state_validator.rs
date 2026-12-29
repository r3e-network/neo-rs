//! Opt-in N3 StateService validator. The existing passive verification
//! service remains available without authorizing any outbound signatures.
mod round;
mod signing;
#[cfg(test)]
mod tests;

use self::round::{Round, WINDOW};
use crate::startup::BackgroundTasks;
use anyhow::{Context, Result, ensure};
use neo_cryptography::ECPoint;
use neo_execution::{
    Contract, LedgerContract, Role, RoleManagement,
    ledger::{BlockchainCommand, RelayReply},
};
use neo_keystore::signing::TrustedSignerClient;
use neo_primitives::{
    InventoryType, UInt160, VerifyResult,
    constants::{MAINNET_MAGIC, TESTNET_MAGIC},
};
use neo_protocol::payloads::extensible::Extensible;
use neo_storage::persistence::PersistenceDataCache;
use neo_system::{
    NeoSystem,
    state_service::{StateServiceVerification, commit_handlers::read_state_root_record},
};
use parking_lot::RwLock;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{
    sync::{broadcast, oneshot},
    time::{Instant, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// A moving ledger tip invalidates a prior observation. Retry from a fresh
/// snapshot without turning normal block arrival into a signing incident.
#[derive(Debug, thiserror::Error)]
#[error("state vote requires a fresh chain snapshot")]
struct TipChanged;

/// Configuration checks and the voting loop must agree on this gate.
pub(crate) const fn minimum_sync_peers(network: u32) -> usize {
    if matches!(network, MAINNET_MAGIC | TESTNET_MAGIC) {
        3
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub(crate) struct Progress {
    pub active: bool,
    pub synchronized: bool,
    /// Persisted root in the current assignment's voting window, even when
    /// the quorum has already validated it and there is no pending round.
    pub local_root: Option<u32>,
    pub last_vote: Option<u32>,
    pub last_announcement: Option<u32>,
    pub last_validated: Option<u32>,
    pub pending: usize,
    pub signing_error: bool,
}

impl Progress {
    /// Successful submissions remain historical facts. A failed observation
    /// cannot report the previous sample's readiness or store cursors.
    pub(crate) fn unavailable(&mut self, signing_error: bool) {
        *self = Self {
            last_vote: self.last_vote,
            last_announcement: self.last_announcement,
            signing_error,
            ..Self::default()
        };
    }

    fn observe(&mut self, synced: bool, root: Option<u32>, validated: Option<u32>, pending: usize) {
        self.synchronized = synced;
        self.local_root = root;
        self.last_validated = validated;
        self.pending = pending;
        if pending == 0 {
            self.signing_error = false;
        }
        self.active = synced && root.is_some() && !self.signing_error;
    }
}

/// Use the same account checks as startup. A hardware-backed account can
/// sign without ever exposing an exportable private key.
pub(crate) fn account_available(system: &NeoSystem, account: &UInt160) -> bool {
    let wallet = system.context().current_wallet.read().clone();
    wallet
        .and_then(|w| w.get_account(account))
        .is_some_and(|a| !a.is_locked() && a.has_key())
}

/// Asynchronous state computation can trail the ledger. During a handover,
/// an old root is ineligible even when this account belongs to both sets.
pub(crate) fn root_is_current(
    cache: &PersistenceDataCache,
    height: u32,
    index: u32,
    validators: &[ECPoint],
) -> Result<bool> {
    if index == 0 || validators.is_empty() || height.checked_sub(index).is_none_or(|d| d >= WINDOW)
    {
        return Ok(false);
    }
    Ok(index == height
        || RoleManagement::new().get_designated_by_role_at(cache, Role::StateValidator, index)?
            == validators)
}

pub(crate) struct StateVoter {
    stop: CancellationToken,
    finished: CancellationToken,
    progress: RwLock<Progress>,
}

impl StateVoter {
    pub(crate) fn stopped(&self) -> bool {
        self.stop.is_cancelled() || self.finished.is_cancelled()
    }

    pub(crate) fn progress(&self) -> Progress {
        let mut state = *self.progress.read();
        if self.stopped() {
            state.unavailable(false);
        }
        state
    }
    pub(crate) async fn stop(&self) {
        self.stop.cancel();
        if tokio::time::timeout(Duration::from_secs(5), self.finished.cancelled())
            .await
            .is_err()
        {
            warn!(target:"neo::state","state voter is still shutting down");
        }
    }
}

struct Signer {
    system: Arc<NeoSystem>,
    control: Arc<StateVoter>,
    verifier: Arc<StateServiceVerification>,
    client: TrustedSignerClient,
    key: ECPoint,
    account: UInt160,
}

pub(crate) fn start(
    tasks: &BackgroundTasks,
    system: &Arc<NeoSystem>,
    key: ECPoint,
    client: TrustedSignerClient,
) -> Result<()> {
    let account = Contract::create_signature_contract(key.clone()).script_hash();
    let verifier = system
        .get_service::<StateServiceVerification>()?
        .context("state verifier unavailable")?;
    ensure!(
        verifier.is_armed() && account_available(system, &account),
        "state verifier requires its unlocked wallet account"
    );
    ensure!(system.state_store()?.is_some(), "missing local state store");
    let control = Arc::new(StateVoter {
        stop: tasks.cancellation_token().child_token(),
        finished: CancellationToken::new(),
        progress: RwLock::default(),
    });
    let signer = Signer {
        system: Arc::clone(system),
        control: Arc::clone(&control),
        verifier,
        client,
        key,
        account,
    };
    system.add_service::<StateVoter, _>(Arc::clone(&control))?;
    tasks.spawn("state validator", async move {
        let _finished = control.finished.clone().drop_guard();
        tokio::select! {
            biased;
            () = control.stop.cancelled() => {},
            () = signer.run() => {},
        }
    });
    Ok(())
}

impl Signer {
    fn authorized(&self) -> bool {
        !self.control.stopped()
            && self.verifier.is_armed()
            && account_available(&self.system, &self.account)
    }

    async fn run(self) {
        let mut events = self.system.event_bus().subscribe_relay_outcome();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut rounds = BTreeMap::<u32, Round>::new();
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Err(error) = self.advance(&mut rounds).await {
                        let mut state = self.control.progress.write();
                        let changed = error.is::<TipChanged>();
                        if !changed && !state.signing_error {
                            warn!(target: "neo::state", %error, "state signing suspended");
                        }
                        let failed = !changed || state.signing_error;
                        state.unavailable(failed);
                    }
                }
                event = events.recv() => match event {
                    Ok(event) if event.inventory_type == InventoryType::Extensible
                        && event.result == VerifyResult::Succeed && !rounds.is_empty() => {
                        let context = self.system.context();
                        if let Some(payload) = context.try_get_relay_extensible(&event.hash)
                            .or_else(|| context.try_get_extensible(&event.hash))
                            && let Some(round) = rounds.get_mut(&payload.valid_block_start)
                        {
                            let _ = round.receive(&payload, self.system.settings().network);
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        }
    }

    async fn advance(&self, rounds: &mut BTreeMap<u32, Round>) -> Result<()> {
        let minimum = minimum_sync_peers(self.system.settings().network);
        let synced =
            self.authorized() && crate::consensus::synchronized(&self.system, minimum).await;
        let height = self.system.current_block_index();
        let store = self.system.state_store()?.context("state store offline")?;
        let (local, validated) = store.root_indices();
        let (validators, me, eligible, local_root) = if synced && height != 0 {
            let snap = self.system.try_read_snapshot()?;
            let cache = snap.data_cache();
            ensure!(
                LedgerContract::new().current_index(cache)? == height,
                TipChanged
            );
            let validators = RoleManagement::new().get_designated_by_role_at(
                cache,
                Role::StateValidator,
                height,
            )?;
            let me = validators.iter().position(|k| k == &self.key);
            let eligible = match (me, local) {
                (Some(_), Some(index))
                    if validated.is_none_or(|v| v <= index)
                        && root_is_current(cache, height, index, &validators)? =>
                {
                    Some(index)
                }
                _ => None,
            };
            let local_root = match (me, eligible) {
                (Some(_), Some(index)) => read_state_root_record(&snap, index)
                    .map_err(|e| anyhow::anyhow!(e))
                    .context("invalid persisted local state root")?,
                _ => None,
            };
            (validators, me, eligible, local_root)
        } else {
            (Vec::new(), None, None, None)
        };
        // Header delivery can briefly lead persistence on every block.
        // Pause in that gap, retaining only the bounded set of recent
        // rounds. Recheck the whole designation before resuming them.
        let paused = !synced && self.authorized() && !self.system.context().is_fast_sync_mode();
        rounds.retain(|&h, round| {
            height.checked_sub(h).is_some_and(|d| d < WINDOW)
                && validated.is_none_or(|v| v < h)
                && (paused || round.matches(&validators))
        });
        let now = Instant::now();
        if let (Some(i), Some(index)) = (me, eligible) {
            let root = local_root.context("missing persisted local state root")?;
            ensure!(
                root.index == index && root.witness.is_none() && root.version == 0,
                "invalid persisted local state root"
            );
            if let Some(round) = rounds.get(&index) {
                ensure!(
                    round.root.root_hash == root.root_hash,
                    "local state root changed"
                );
            } else if validated != Some(index) {
                rounds.insert(index, Round::new(root, validators, i, now)?);
            }
        }
        self.control
            .progress
            .write()
            .observe(synced, eligible, validated, rounds.len());
        if eligible.is_none() {
            return Ok(());
        }
        for round in rounds.values_mut() {
            if round.next <= now {
                if let Err(e) = self.on_timer(round, now).await {
                    if e.is::<TipChanged>() {
                        round.next = now;
                    }
                    return Err(e);
                }
            } else if round.notice_ready() && !self.control.progress.read().signing_error {
                // A newly received quorum can complete a round between
                // timer ticks. Do not advance the sender rotation here.
                self.post_root(round).await?;
            }
        }
        Ok(())
    }

    async fn on_timer(&self, round: &mut Round, now: Instant) -> Result<()> {
        let interval = self.system.time_per_block()?;
        round.next = now + interval;
        let vote = round.vote(self).await?;
        self.submit(round, vote).await?;
        {
            let mut state = self.control.progress.write();
            let height = round.root.index;
            state.last_vote = Some(height.max(state.last_vote.unwrap_or_default()));
        }
        if round.due_for_notice() {
            self.post_root(round).await?;
        }
        round.retry_after(interval);
        let mut state = self.control.progress.write();
        state.signing_error = false;
        state.active = true;
        Ok(())
    }

    async fn post_root(&self, round: &mut Round) -> Result<()> {
        let notice = round.announce(self).await?;
        self.submit(round, notice).await?;
        let index = round.root.index;
        let mut state = self.control.progress.write();
        state.last_announcement = Some(index.max(state.last_announcement.unwrap_or_default()));
        state.signing_error = false;
        state.active = true;
        info!(target: "neo::state", index, "submitted signed state root to blockchain");
        Ok(())
    }

    async fn submit(&self, round: &Round, payload: Extensible) -> Result<()> {
        self.check(&round.root)?;
        // Report locally accepted submissions separately from persistence
        // (last_validated). Queueing alone is not successful verification.
        let (tx, rx) = oneshot::channel();
        self.system
            .blockchain_handle()
            .try_send(BlockchainCommand::InventoryExtensible {
                payload,
                relay: true,
                reply: Some(RelayReply::Oneshot(tx)),
            })
            .map_err(anyhow::Error::msg)?;
        let accepted = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .context("state inventory validation timed out")??;
        ensure!(
            accepted.result == VerifyResult::Succeed,
            "state inventory rejected: {:?}",
            accepted.result
        );
        Ok(())
    }
}
