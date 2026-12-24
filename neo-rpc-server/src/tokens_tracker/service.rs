//! Tokens tracker service handle for RPC queries.

use neo_storage::persistence::{store::Store, with_exclusive_snapshot};
use std::collections::BTreeMap;
use std::sync::Arc;

use super::TokensTracker;
use super::TokensTrackerSettings;

/// Lightweight service wrapper exposing tracker settings, store, and optional runtime batch handle.
#[derive(Clone)]
pub struct TokensTrackerService {
    settings: TokensTrackerSettings,
    store: Arc<dyn Store>,
    runtime: Option<Arc<TokensTracker>>,
}

impl std::fmt::Debug for TokensTrackerService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokensTrackerService")
            .field("settings", &self.settings)
            .field("has_runtime", &self.runtime.is_some())
            .finish_non_exhaustive()
    }
}

impl TokensTrackerService {
    /// Creates a service handle from tracker settings and the backing store.
    pub fn new(settings: TokensTrackerSettings, store: Arc<dyn Store>) -> Self {
        Self {
            settings,
            store,
            runtime: None,
        }
    }

    /// Creates a service handle attached to its live [`TokensTracker`] runtime.
    pub fn with_runtime(
        settings: TokensTrackerSettings,
        store: Arc<dyn Store>,
        runtime: Arc<TokensTracker>,
    ) -> Self {
        Self {
            settings,
            store,
            runtime: Some(runtime),
        }
    }

    /// Returns the tracker settings in effect.
    pub fn settings(&self) -> &TokensTrackerSettings {
        &self.settings
    }

    /// Returns a handle to the backing store.
    pub fn store(&self) -> Arc<dyn Store> {
        Arc::clone(&self.store)
    }

    /// Flushes the underlying token tracker store to disk.
    pub fn flush(&self) {
        self.store.flush();
    }

    /// Begins a multi-block batch commit session on the attached tracker runtime.
    pub fn begin_batch_session(&self) {
        if let Some(runtime) = &self.runtime {
            runtime.begin_batch_session();
        }
    }

    /// Flushes pending batched tracker writes without leaving batch mode.
    pub fn flush_batch_session(&self) -> Result<(), String> {
        if let Some(runtime) = &self.runtime {
            runtime.flush_batch_session()?;
        }
        Ok(())
    }

    /// Flushes pending batched tracker writes and exits batch mode.
    pub fn end_batch_session(&self) -> Result<(), String> {
        if let Some(runtime) = &self.runtime {
            runtime.end_batch_session()?;
        }
        Ok(())
    }

    /// Applies pre-computed coalesced `(key -> Option<value>)` deltas in one
    /// store transaction (used by the ordered committer during parallel offline
    /// replay).
    pub fn commit_external_deltas(
        &self,
        deltas: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> Result<(), String> {
        if deltas.is_empty() {
            return Ok(());
        }
        let mut snapshot = self.store.snapshot();
        with_exclusive_snapshot(&mut snapshot, "tokens tracker external deltas", |snap| {
            for (key, value) in deltas {
                match value {
                    Some(bytes) => snap
                        .put(key, bytes)
                        .map_err(|err| format!("tokens tracker external put failed: {err}"))?,
                    None => snap
                        .delete(key)
                        .map_err(|err| format!("tokens tracker external delete failed: {err}"))?,
                }
            }
            snap.try_commit()
                .map_err(|err| format!("tokens tracker external commit failed: {err}"))
        })
    }

    /// Rebuilds native NEO and GAS NEP-17 balance records directly from the
    /// live chain state snapshot (used after state-first `NCSP v2` imports).
    pub fn bootstrap_native_balances_from_snapshot(
        &self,
        snapshot: &neo_storage::persistence::PersistenceDataCache,
        tip_height: u32,
    ) -> Result<usize, String> {
        use super::trackers::nep_17::nep17_balance_key::Nep17BalanceKey;
        use super::trackers::token_balance::TokenBalance;
        use neo_execution::native::{
            GasToken, NativeContract, NeoToken, fungible_token::PREFIX_ACCOUNT,
        };
        use neo_primitives::UInt160;
        use neo_primitives::codec::SerializableExtensions as _;
        use neo_storage::StorageKey;
        use neo_storage::persistence::SeekDirection;
        use num_traits::Zero;

        const NEP17_BALANCE_PREFIX: u8 = 0xe8;
        if !self.settings.enabled_nep17() {
            return Ok(0);
        }

        let gas = GasToken::new();
        let neo = NeoToken::new();
        let mut writes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();

        for (contract_id, asset_hash, is_gas) in [
            (GasToken::ID, gas.hash(), true),
            (NeoToken::ID, neo.hash(), false),
        ] {
            let prefix = StorageKey::create(contract_id, PREFIX_ACCOUNT);
            for (storage_key, _) in snapshot.find(Some(&prefix), SeekDirection::Forward) {
                let suffix = storage_key.suffix();
                if suffix.len() != 21 || suffix[0] != PREFIX_ACCOUNT {
                    continue;
                }
                let Ok(user) = UInt160::from_bytes(&suffix[1..21]) else {
                    continue;
                };
                let balance = if is_gas {
                    gas.balance_of_snapshot(snapshot, &user)
                } else {
                    neo.balance_of_snapshot(snapshot, &user).unwrap_or_default()
                };
                if balance.is_zero() {
                    continue;
                }
                let bal_key = Nep17BalanceKey::new(user, asset_hash);
                let mut raw_key = Vec::with_capacity(1 + 40);
                raw_key.push(NEP17_BALANCE_PREFIX);
                raw_key.extend_from_slice(&bal_key.to_array().map_err(|e| e.to_string())?);
                let val = TokenBalance {
                    balance,
                    last_updated_block: tip_height,
                };
                let raw_val = val.to_array().map_err(|e| e.to_string())?;
                writes.push((raw_key, raw_val));
            }
        }

        let count = writes.len();
        if count == 0 {
            return Ok(0);
        }
        let mut store_snap = self.store.snapshot();
        with_exclusive_snapshot(&mut store_snap, "tokens tracker native bootstrap", |snap| {
            for (k, v) in writes {
                snap.put(k, v)
                    .map_err(|err| format!("tokens tracker bootstrap put failed: {err}"))?;
            }
            snap.try_commit()
                .map_err(|err| format!("tokens tracker bootstrap commit failed: {err}"))
        })?;
        Ok(count)
    }
}
