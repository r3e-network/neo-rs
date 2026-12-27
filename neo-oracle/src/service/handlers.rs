//! Host-node event hooks.
//!
//! Mirrors the reference implementation's `service/handlers.rs`, which wires
//! `OracleService` into neo-core's `CommittingHandler` and `WalletChangedHandler`
//! event traits. Those traits live in the host node, so here the same logic is
//! exposed as plain methods that the integration layer calls from its own
//! handler implementations.

use super::{
    OracleService, OracleSigner, OracleSnapshot, OracleStatus, OracleWallet, ResponseTxBuilder,
    SignatureVerifier, SnapshotFactory, TxRelay,
};
use std::sync::Arc;

impl<S, W, Sig, TB, R, V> OracleService<S, W, Sig, TB, R, V>
where
    S: SnapshotFactory + Send + Sync + 'static,
    S::Snapshot: OracleSnapshot,
    W: OracleWallet + Send + Sync + 'static,
    Sig: OracleSigner + Send + Sync + 'static,
    TB: ResponseTxBuilder + Send + Sync + 'static,
    R: TxRelay + Send + Sync + 'static,
    V: SignatureVerifier + Send + Sync + 'static,
{
    /// Existing integrations that supply only a network id read the store view.
    pub fn handle_committing(&self, system_network: u32) {
        if system_network != self.settings.network {
            return;
        }
        if self.is_running() {
            self.handle_committing_with_snapshot(system_network, &self.snapshots.snapshot());
            if !self.is_running() {
                return;
            }
        }
        self.handle_committed(system_network);
    }

    /// A pending revocation stops work immediately. Never launch a new worker
    /// from an uncommitted designation whose persistence could still fail.
    pub fn handle_committing_with_snapshot(
        &self,
        system_network: u32,
        snapshot: &dyn OracleSnapshot,
    ) {
        if system_network != self.settings.network || !self.is_running() {
            return;
        }
        let _lifecycle = self.lifecycle_lock.lock();
        if !self.is_running() {
            return;
        }
        let eligible = snapshot
            .ledger_height()
            .and_then(|height| snapshot.designated_oracles(height))
            .is_ok_and(|oracles| {
                !oracles.is_empty()
                    && self
                        .wallet
                        .read()
                        .as_ref()
                        .is_some_and(|wallet| wallet.has_oracle_account(&oracles))
            });
        if !eligible {
            self.stop_locked(self.settings.auto_start);
        }
    }

    /// Reconcile only against committed assignments, including a rotation
    /// that keeps this wallet but changes its co-signers.
    pub fn handle_committed(&self, system_network: u32) {
        if system_network != self.settings.network {
            return;
        }
        let _lifecycle = self.lifecycle_lock.lock();
        if self.is_running()
            || (self.settings.auto_start && self.status() == OracleStatus::Unstarted)
        {
            self.try_activate_locked();
        }
    }

    fn try_activate_locked(&self) {
        // Drop the read guard before start_locked updates the bound wallet.
        let wallet = self.wallet.read().clone();
        if let (Some(wallet), Some(service)) = (wallet, self.self_ref.read().upgrade()) {
            if self.settings.auto_start {
                service.ensure_activation_task_locked();
            }
            service.start_locked(wallet);
        }
    }

    /// Wallet replacements and block notifications take the same lifecycle lock.
    pub fn handle_wallet_changed(&self, wallet: Option<Arc<W>>) {
        let _lifecycle = self.lifecycle_lock.lock();
        if self.is_running() || wallet.is_none() {
            self.stop_locked(false);
        }
        if wallet.is_some() {
            *self.wallet.write() = wallet;
            if self.settings.auto_start {
                self.status.store(
                    OracleStatus::Unstarted.as_u8(),
                    std::sync::atomic::Ordering::SeqCst,
                );
                self.try_activate_locked();
            }
        }
    }
}
