//! Oracle work follows the complete designation at H + 1 on a committed H.
use super::{
    OracleService, OracleServiceError, OracleSigner, OracleSnapshot, OracleWallet,
    ResponseTxBuilder, SignatureVerifier, SnapshotFactory, TxRelay,
};
use neo_primitives::UInt160;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

impl<S, W, Sig, TB, R, V> OracleService<S, W, Sig, TB, R, V>
where
    S: SnapshotFactory + Send + Sync + 'static,
    W: OracleWallet + Send + Sync + 'static,
    Sig: OracleSigner + Send + Sync + 'static,
    TB: ResponseTxBuilder + Send + Sync + 'static,
    R: TxRelay + Send + Sync + 'static,
    V: SignatureVerifier + Send + Sync + 'static,
{
    pub(crate) fn with_signing_tip(
        mut self,
        current: impl Fn(u32) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.signing_tip = Some(Box::new(current));
        self
    }

    pub(super) fn at_tip(&self, snapshot: &dyn OracleSnapshot) -> bool {
        self.signing_tip.as_ref().is_none_or(|current| {
            snapshot
                .current_index()
                .is_ok_and(|h| h != u32::MAX && current(h))
        })
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub(super) fn live(&self, generation: u64) -> bool {
        !self.cancel.load(Ordering::SeqCst) && generation == self.generation()
    }

    // A request can span network and signer waits. A later activation must
    // never accept work from an aborted worker, even with the same wallet.
    pub(super) fn check_assignment(
        &self,
        generation: u64,
        snapshot: &dyn OracleSnapshot,
        account: Option<&UInt160>,
    ) -> Result<(), OracleServiceError> {
        if !self.live(generation) || !self.at_tip(snapshot) {
            return Err(OracleServiceError::Disabled);
        }
        if self.is_running() {
            let nodes = snapshot.designated_oracles(snapshot.ledger_height()?)?;
            if nodes != *self.assignment.read()
                || !self
                    .wallet
                    .read()
                    .as_ref()
                    .is_some_and(|wallet| match account {
                        Some(key) => wallet.oracle_accounts(&nodes).iter().any(|(a, _)| a == key),
                        None => wallet.has_oracle_account(&nodes),
                    })
            {
                return Err(OracleServiceError::Disabled);
            }
        }
        if !self.live(generation) {
            return Err(OracleServiceError::Disabled);
        }
        Ok(())
    }

    // The final catch-up commit may precede fast-sync exit, and dropping
    // a buffered header does not produce a commit. No wallet event needed.
    pub(super) fn ensure_activation_task_locked(self: &Arc<Self>) {
        if self.signing_tip.is_none() {
            return;
        }
        let mut task = self.activation_task.lock();
        if task.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return;
        }
        let Some(runtime) = self
            .runtime
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        else {
            return;
        };
        let service = Arc::downgrade(self);
        *task = Some(runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(service) = service.upgrade() else {
                    break;
                };
                service.handle_committed(service.settings.network);
            }
        }));
    }
}
