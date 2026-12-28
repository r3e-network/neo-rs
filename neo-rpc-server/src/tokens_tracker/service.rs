//! Tokens tracker service handle for RPC queries.

use neo_execution::native::{GasToken, NeoToken, fungible_token::PREFIX_ACCOUNT};
use neo_primitives::{UInt160, UInt256};
use neo_storage::StorageKey;
use neo_storage::persistence::{
    SeekDirection, StoreSnapshot, store::Store, with_exclusive_snapshot,
};
use num_bigint::BigInt;
use num_traits::Zero;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub(crate) use super::checkpoint::NcspBalanceSeed;
use super::coverage::{self, IndexUpdate, Indexes};
use super::{
    Nep11Tracker, Nep17Tracker, TokensTracker, TokensTrackerSettings, TrackerBase,
    TrackerCheckpoint,
};

mod snapshot;

/// Lightweight service wrapper exposing tracker settings, store, and optional runtime batch handle.
#[derive(Clone)]
pub struct TokensTrackerService {
    settings: TokensTrackerSettings,
    store: Arc<dyn Store>,
    runtime: Option<Arc<TokensTracker>>,
    external_indexed_height: Arc<AtomicU64>,
    watermark_loaded: Arc<AtomicBool>,
}

struct ExternalRange {
    first: Option<u32>,
    height: u32,
    hash: Option<UInt256>,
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
            external_indexed_height: Arc::new(AtomicU64::new(0)),
            watermark_loaded: Arc::new(AtomicBool::new(false)),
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
            external_indexed_height: Arc::new(AtomicU64::new(0)),
            watermark_loaded: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns `true` when the attached runtime disabled itself after an error.
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.runtime
            .as_ref()
            .is_some_and(|runtime| runtime.is_disabled())
    }

    /// Returns total tracker commit/persist errors observed by the attached runtime.
    #[must_use]
    pub fn error_count(&self) -> u64 {
        self.runtime
            .as_ref()
            .map_or(0, |runtime| runtime.error_count())
    }

    /// Reads the committed cursor using a fresh snapshot. Startup checks must
    /// see the store as it is now, even after a previous in-process observation.
    pub fn try_persisted_height(&self) -> Result<Option<u32>, String> {
        let snapshot = self.store.try_snapshot().map_err(|err| err.to_string())?;
        TrackerCheckpoint::load_height(snapshot.as_ref())
    }

    /// Reads the durable cursor and its optional chain binding together.
    /// Opening a legacy database never infers a hash from the local ledger.
    pub fn try_persisted_checkpoint(&self) -> Result<Option<TrackerCheckpoint>, String> {
        let snapshot = self.store.try_snapshot().map_err(|err| err.to_string())?;
        TrackerCheckpoint::load(snapshot.as_ref())
    }

    /// Read the cursor and reject known omissions affecting this configuration.
    /// Absence of recorded omissions does not prove complete historical data.
    pub fn try_required_checkpoint(&self) -> Result<Option<TrackerCheckpoint>, String> {
        let snapshot = self.store.try_snapshot().map_err(|err| err.to_string())?;
        let tip = TrackerCheckpoint::load(snapshot.as_ref())?;
        coverage::check_required(snapshot.as_ref(), &self.settings, tip)?;
        Ok(tip)
    }

    /// Returns the highest block height indexed by either the live runtime or
    /// external replay/bootstrap commits, if known.
    #[must_use]
    pub fn last_indexed_height(&self) -> Option<u32> {
        if !self.watermark_loaded.swap(true, Ordering::AcqRel)
            && let Some(persisted) = TrackerBase::load_persisted_height(self.store.as_ref())
        {
            self.record_external_indexed_height(persisted);
        }
        let live = self
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.last_indexed_height());
        let external = self
            .external_indexed_height
            .load(Ordering::Acquire)
            .checked_sub(1)
            .and_then(|h| u32::try_from(h).ok());
        match (live, external) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn record_external_indexed_height(&self, height: u32) {
        self.external_indexed_height
            .fetch_max(u64::from(height) + 1, Ordering::AcqRel);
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

    /// Wipes every persisted key from the token tracker store, flushes durably,
    /// and resets in-memory indexed height watermarks (used on NCSP rollback).
    pub fn reset_store_after_rollback(&self) -> Result<(), String> {
        if let Some(runtime) = &self.runtime {
            runtime.reset_after_rollback();
        }
        neo_storage::persistence::store_snapshot::clear_store_for_recovery(
            self.store.as_ref(),
            None,
        )?;
        self.external_indexed_height.store(0, Ordering::Release);
        self.watermark_loaded.store(false, Ordering::Release);
        Ok(())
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

    /// Finish a serial import only if pending rows end at the last accepted
    /// block. A physical write-back error can follow several logical commits.
    pub fn end_batch_session_at(&self, height: u32, hash: UInt256) -> Result<(), String> {
        if let Some(runtime) = &self.runtime {
            runtime.finish_batch(Some((height, hash)))?;
        }
        Ok(())
    }

    /// Apply coalesced deltas without advancing the retained range.
    pub fn commit_external_deltas(
        &self,
        deltas: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> Result<(), String> {
        self.apply_deltas(deltas, None, None)
    }

    /// Apply one ordered replay range. Even a range with no transfers can
    /// advance the window enough to expire records from previous ranges.
    pub fn commit_external_deltas_at(
        &self,
        deltas: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
        end_height: u32,
    ) -> Result<(), String> {
        self.commit_external_deltas_with_tip(deltas, end_height, None)
    }

    /// Publish a replay range with its own final block. The ledger may already
    /// have advanced while parallel workers were indexing this range.
    pub fn commit_external_deltas_with_tip(
        &self,
        deltas: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
        end_height: u32,
        end_hash: Option<UInt256>,
    ) -> Result<(), String> {
        self.commit_external_range(deltas, None, end_height, end_hash)
    }

    /// Publish an ordered range, including empty ranges. Older callers that
    /// supply only an end height leave the first height unknown.
    pub fn commit_external_range(
        &self,
        deltas: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
        first: Option<u32>,
        end_height: u32,
        end_hash: Option<UInt256>,
    ) -> Result<(), String> {
        if first.is_some_and(|height| height > end_height) {
            return Err("token index replay range ends before its first block".to_owned());
        }
        let cutoff = self
            .settings
            .retention_blocks
            .filter(|&w| w > 0 && self.settings.track_history)
            .and_then(|w| end_height.checked_sub(w));
        let range = ExternalRange {
            first,
            height: end_height,
            hash: end_hash,
        };
        self.apply_deltas(deltas, cutoff, Some(range))?;
        self.record_external_indexed_height(end_height);
        Ok(())
    }

    fn apply_deltas(
        &self,
        deltas: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
        cutoff: Option<u32>,
        tip: Option<ExternalRange>,
    ) -> Result<(), String> {
        const TRANSFER_MIN_KEY_LEN: usize = 1 + UInt160::LENGTH + 8 + UInt160::LENGTH + 4;
        let nep11_prefixes = self.settings.enabled_nep11().then(|| {
            let (_, sent, recv) = Nep11Tracker::rpc_prefixes();
            (sent, recv)
        });
        let nep17_prefixes = self.settings.enabled_nep17().then(|| {
            let (_, sent, recv) = Nep17Tracker::rpc_prefixes();
            (sent, recv)
        });
        let tags = [
            nep11_prefixes.map(|(s, _)| s),
            nep17_prefixes.map(|(s, _)| s),
        ];
        let cutoff = cutoff.filter(|_| tags.iter().any(Option::is_some));
        let account_cap = self
            .settings
            .max_transfers_per_account
            .filter(|&n| n > 0 && self.settings.track_history);
        let is_enabled_transfer_prefix = |p: u8| {
            nep11_prefixes.is_some_and(|(s, r)| p == s || p == r)
                || nep17_prefixes.is_some_and(|(s, r)| p == s || p == r)
        };
        let has_deltas = !deltas.is_empty();
        if !has_deltas && cutoff.is_none() && tip.is_none() {
            return Ok(());
        }
        let mut touched_accounts: std::collections::HashSet<(u8, [u8; UInt160::LENGTH])> =
            std::collections::HashSet::new();
        let mut snapshot = self
            .store
            .try_snapshot()
            .map_err(|err| format!("tokens tracker external snapshot failed: {err}"))?;
        with_exclusive_snapshot(&mut snapshot, "tokens tracker external deltas", |snap| {
            for (key, value) in deltas {
                if TrackerCheckpoint::is_reserved_key(&key) {
                    return Err("tokens tracker deltas cannot supply checkpoint records".to_owned());
                }
                match value {
                    Some(bytes) => {
                        if account_cap.is_some()
                            && key.len() >= TRANSFER_MIN_KEY_LEN
                            && is_enabled_transfer_prefix(key[0])
                            && let Ok(user) =
                                <[u8; UInt160::LENGTH]>::try_from(&key[1..1 + UInt160::LENGTH])
                        {
                            touched_accounts.insert((key[0], user));
                        }
                        snap.put(key, bytes)
                            .map_err(|err| format!("tokens tracker external put failed: {err}"))?;
                    }
                    None => snap
                        .delete(key)
                        .map_err(|err| format!("tokens tracker external delete failed: {err}"))?,
                }
            }
            if let Some(cutoff) = cutoff {
                let pruned =
                    TrackerBase::prune_history(snap, cutoff, |tag| tags.contains(&Some(tag)))?;
                if !has_deltas && !pruned && tip.is_none() {
                    return Ok(());
                }
            }
            if let Some(limit) = account_cap
                && !touched_accounts.is_empty()
            {
                for (prefix, user) in &touched_accounts {
                    TrackerBase::prune_account_transfers(snap, *prefix, user, limit)?;
                }
            }
            if let Some(ExternalRange {
                first,
                height,
                hash,
            }) = tip
            {
                let update = IndexUpdate::Blocks {
                    indexes: self
                        .runtime
                        .as_ref()
                        .map_or_else(|| Indexes::configured(&self.settings), |r| r.indexes),
                    first,
                    skipped_through: None,
                };
                TrackerCheckpoint::write(
                    snap,
                    self.settings.network,
                    height,
                    hash,
                    has_deltas,
                    Some(update),
                )?;
            } else if has_deltas && let Some(previous) = TrackerCheckpoint::load(snap)? {
                previous.remove_binding(snap)?;
            }
            snap.try_commit()
                .map_err(|err| format!("tokens tracker external commit failed: {err}"))
        })
    }

    /// Compacts an existing token tracker store so every `(direction, account)`
    /// retains at most `max_transfers_per_account` newest transfer records,
    /// preserving exact Neo C# descending transfer ordering and never modifying
    /// account balance entries.
    pub fn compact_transfers_to_account_limit(&self) -> Result<usize, String> {
        let Some(limit) = self
            .settings
            .max_transfers_per_account
            .filter(|&n| n > 0 && self.settings.track_history)
        else {
            return Ok(0);
        };
        let mut prefixes = Vec::with_capacity(4);
        if self.settings.enabled_nep17() {
            let (_, sent, recv) = Nep17Tracker::rpc_prefixes();
            prefixes.push(sent);
            prefixes.push(recv);
        }
        if self.settings.enabled_nep11() {
            let (_, sent, recv) = Nep11Tracker::rpc_prefixes();
            prefixes.push(sent);
            prefixes.push(recv);
        }
        if prefixes.is_empty() {
            return Ok(0);
        }

        const ACCOUNTS_PER_BATCH: usize = 256;
        let mut total_deleted = 0usize;
        for prefix in prefixes {
            let prefix_slice = [prefix];
            let mut cursor: Option<Vec<u8>> = None;
            loop {
                let mut accounts = Vec::with_capacity(ACCOUNTS_PER_BATCH);
                {
                    let read_snap = self.store.try_snapshot().map_err(|err| {
                        format!("tokens tracker compact read snapshot failed: {err}")
                    })?;
                    while accounts.len() < ACCOUNTS_PER_BATCH {
                        let page = read_snap.seek_limited_bytes(
                            Some(&prefix_slice),
                            cursor.as_deref(),
                            SeekDirection::Forward,
                            1,
                        );
                        let Some((key, _)) = page.into_iter().next() else {
                            cursor = None;
                            break;
                        };
                        if key.len() < 1 + UInt160::LENGTH {
                            cursor = Some(key);
                            continue;
                        }
                        let mut user = [0u8; UInt160::LENGTH];
                        user.copy_from_slice(&key[1..1 + UInt160::LENGTH]);
                        accounts.push(user);
                        // Advance directly past every remaining key for this account.
                        let mut next_user = user;
                        let mut carry = true;
                        for byte in next_user.iter_mut().rev() {
                            if carry {
                                let (sum, overflow) = byte.overflowing_add(1);
                                *byte = sum;
                                carry = overflow;
                            }
                        }
                        if carry {
                            cursor = None;
                            break;
                        }
                        let mut next_cursor = Vec::with_capacity(1 + UInt160::LENGTH);
                        next_cursor.push(prefix);
                        next_cursor.extend_from_slice(&next_user);
                        cursor = Some(next_cursor);
                    }
                }
                if accounts.is_empty() {
                    break;
                }
                let mut write_snap = self.store.try_snapshot().map_err(|err| {
                    format!("tokens tracker compact write snapshot failed: {err}")
                })?;
                let batch_deleted =
                    with_exclusive_snapshot(&mut write_snap, "tokens tracker compact", |snap| {
                        let mut deleted = 0usize;
                        for user in &accounts {
                            deleted +=
                                TrackerBase::prune_account_transfers(snap, prefix, user, limit)?;
                        }
                        if deleted > 0 {
                            snap.try_commit().map_err(|err| {
                                format!("tokens tracker compact commit failed: {err}")
                            })?;
                        }
                        Ok(deleted)
                    })?;
                total_deleted += batch_deleted;
                if cursor.is_none() {
                    break;
                }
            }
        }
        Ok(total_deleted)
    }

    /// Upsert nonzero balances from a possibly partial view.
    /// A missing row in an overlay is not proof that an old balance is stale.
    pub fn bootstrap_native_balances_from_snapshot(
        &self,
        snapshot: &neo_storage::persistence::PersistenceDataCache,
        tip_height: u32,
    ) -> Result<usize, String> {
        use neo_storage::persistence::ReadOnlyStore;

        if !self.settings.enabled_nep17() {
            return Ok(0);
        }

        const PAGE: usize = 64;
        let assets = [
            (GasToken::ID, GasToken::contract_hash()),
            (NeoToken::ID, NeoToken::contract_hash()),
        ];
        let mut rows = assets
            .into_iter()
            .flat_map(|(id, asset)| {
                let prefix = StorageKey::create(id, PREFIX_ACCOUNT);
                let mut cursor = None;
                let mut done = false;
                // Keep pending writes and tombstones in the caller's view.
                std::iter::from_fn(move || {
                    if done {
                        return None;
                    }
                    let page = snapshot.seek_limited(
                        Some(&prefix),
                        cursor.as_ref(),
                        SeekDirection::Forward,
                        PAGE,
                    );
                    done = page.len() < PAGE;
                    if !done {
                        cursor = Some(page.last()?.0.clone());
                    }
                    Some(page)
                })
                .flatten()
                .filter_map(move |(key, item)| {
                    let suffix = key.suffix();
                    if suffix.len() != 1 + UInt160::LENGTH || suffix[0] != PREFIX_ACCOUNT {
                        return None;
                    }
                    let account = UInt160::from_bytes(&suffix[1..]).ok()?;
                    let amount = native_balance(&item.value_bytes(), id == GasToken::ID)?;
                    (!amount.is_zero()).then_some((account, asset, amount))
                })
            })
            .peekable();
        if rows.peek().is_none() {
            return Ok(0);
        }
        self.write_native_balances(rows, tip_height, None)
    }

    /// Reconcile NEO and GAS after a complete NCSP import. For each requested
    /// prefix, supply every entry in that range in strict key order.
    /// Count only written balances, as for the snapshot-based bootstrap.
    pub fn bootstrap_native_balances_from_import<'a>(
        &self,
        tip_height: u32,
        range: impl Fn(&[u8]) -> &'a [(Vec<u8>, Vec<u8>)],
    ) -> Result<usize, String> {
        if !self.settings.enabled_nep17() {
            return Ok(0);
        }
        let load = |id, asset| {
            let prefix = StorageKey::create(id, PREFIX_ACCOUNT).to_array();
            let entries = range(&prefix);
            if !entries.is_sorted_by(|a, b| a.0 < b.0)
                || entries.iter().any(|(key, _)| !key.starts_with(&prefix))
            {
                return Err("invalid native balance import range".to_owned());
            }
            Ok(ImportedAccounts {
                asset,
                gas: id == GasToken::ID,
                entries,
            })
        };
        let accounts = [
            load(GasToken::ID, GasToken::contract_hash())?,
            load(NeoToken::ID, NeoToken::contract_hash())?,
        ];
        let rows = accounts.iter().flat_map(ImportedAccounts::balances);
        self.write_native_balances(rows, tip_height, Some(&accounts))
    }

    fn write_native_balances(
        &self,
        rows: impl Iterator<Item = (UInt160, UInt160, BigInt)>,
        tip_height: u32,
        imported: Option<&[ImportedAccounts<'_>]>,
    ) -> Result<usize, String> {
        use super::trackers::nep_17::nep17_balance_key::Nep17BalanceKey;
        use super::trackers::token_balance::TokenBalance;
        use neo_primitives::codec::{BinaryWriter, Serializable, SerializableExtensions as _};

        let mut store_snap = self
            .store
            .try_snapshot()
            .map_err(|err| format!("tokens tracker bootstrap snapshot failed: {err}"))?;
        let count =
            with_exclusive_snapshot(&mut store_snap, "tokens tracker native bootstrap", |snap| {
                let mut changed = match imported {
                    Some(accounts) => remove_absent_balances(snap, accounts)?,
                    None => false,
                };
                let mut count = 0;
                for (account, asset, balance) in rows {
                    let key = Nep17BalanceKey::new(account, asset);
                    let mut writer = BinaryWriter::with_capacity(1 + key.size());
                    writer
                        .write_u8(Nep17Tracker::rpc_prefixes().0)
                        .and_then(|()| key.serialize(&mut writer))
                        .map_err(|err| err.to_string())?;
                    if balance.is_zero() {
                        let key = writer.into_bytes();
                        if snap.has_record_bytes(&key) {
                            snap.delete(key).map_err(|err| {
                                format!("tokens tracker bootstrap delete failed: {err}")
                            })?;
                            changed = true;
                        }
                        continue;
                    }
                    let raw_val = TokenBalance {
                        balance,
                        last_updated_block: tip_height,
                    }
                    .to_array()
                    .map_err(|err| err.to_string())?;
                    snap.put(writer.into_bytes(), raw_val)
                        .map_err(|err| format!("tokens tracker bootstrap put failed: {err}"))?;
                    count += 1;
                }
                if changed || count != 0 {
                    TrackerCheckpoint::write(
                        snap,
                        self.settings.network,
                        tip_height,
                        None,
                        true,
                        None,
                    )?;
                    snap.try_commit()
                        .map_err(|err| format!("tokens tracker bootstrap commit failed: {err}"))?;
                }
                Ok(count)
            })?;
        self.record_external_indexed_height(tip_height);
        Ok(count)
    }

    /// Persists cryptographically verified non-native NEP-17 and NEP-11 account
    /// balances stamped at `cutoff_height` (used during `NCSP v3` Phase 2 after
    /// re-executing `balanceOf` / `ownerOf` in NeoVM against the verified cutoff
    /// state root). Zero or negative amounts are strictly ignored.
    pub fn write_verified_cutoff_balances(
        &self,
        nep17: &[(UInt160, UInt160, BigInt)],
        nep11: &[(UInt160, UInt160, Vec<u8>, BigInt)],
        cutoff_height: u32,
    ) -> Result<usize, String> {
        self.write_verified_cutoff_balances_with_tip(nep17, nep11, cutoff_height, None)
    }

    /// Bind the final NCSP cutoff to the verified header, even with no hints.
    pub fn write_verified_cutoff_balances_with_tip(
        &self,
        nep17: &[(UInt160, UInt160, BigInt)],
        nep11: &[(UInt160, UInt160, Vec<u8>, BigInt)],
        cutoff_height: u32,
        cutoff_hash: Option<UInt256>,
    ) -> Result<usize, String> {
        self.write_cutoff_balances(nep17, nep11, cutoff_height, cutoff_hash, None)
    }

    /// Publish the verified rows and the original Section 6 input count
    /// together. An empty output alone cannot tell us whether hints existed.
    pub fn write_verified_ncsp_cutoff_balances(
        &self,
        nep17: &[(UInt160, UInt160, BigInt)],
        nep11: &[(UInt160, UInt160, Vec<u8>, BigInt)],
        cutoff_height: u32,
        cutoff_hash: UInt256,
        holder_hints: usize,
    ) -> Result<usize, String> {
        self.write_cutoff_balances(
            nep17,
            nep11,
            cutoff_height,
            Some(cutoff_hash),
            Some(holder_hints),
        )
    }

    fn write_cutoff_balances(
        &self,
        nep17: &[(UInt160, UInt160, BigInt)],
        nep11: &[(UInt160, UInt160, Vec<u8>, BigInt)],
        cutoff_height: u32,
        cutoff_hash: Option<UInt256>,
        holder_hints: Option<usize>,
    ) -> Result<usize, String> {
        use super::trackers::nep_11::nep11_balance_key::Nep11BalanceKey;
        use super::trackers::nep_17::nep17_balance_key::Nep17BalanceKey;
        use super::trackers::token_balance::TokenBalance;
        use neo_primitives::codec::{BinaryWriter, Serializable, SerializableExtensions as _};
        use num_traits::Signed;

        if !self.settings.enabled_nep17() && !self.settings.enabled_nep11() {
            return Ok(0);
        }
        let write_17 = self.settings.enabled_nep17() && !nep17.is_empty();
        let write_11 = self.settings.enabled_nep11() && !nep11.is_empty();

        let mut store_snap = self
            .store
            .try_snapshot()
            .map_err(|err| format!("tokens tracker cutoff snapshot failed: {err}"))?;
        let written =
            with_exclusive_snapshot(&mut store_snap, "tokens tracker cutoff balances", |snap| {
                if holder_hints.is_some()
                    && TrackerCheckpoint::load(snap)?.is_some_and(|old| old.height > cutoff_height)
                {
                    return Err("NCSP cutoff is behind the token index".to_owned());
                }
                let mut written = 0usize;
                if write_17 {
                    let prefix = Nep17Tracker::rpc_prefixes().0;
                    for (account, asset, balance) in nep17 {
                        if !balance.is_positive() {
                            continue;
                        }
                        let key = Nep17BalanceKey::new(*account, *asset);
                        let mut writer = BinaryWriter::with_capacity(1 + key.size());
                        writer
                            .write_u8(prefix)
                            .and_then(|()| key.serialize(&mut writer))
                            .map_err(|err| err.to_string())?;
                        let raw_val = TokenBalance {
                            balance: balance.clone(),
                            last_updated_block: cutoff_height,
                        }
                        .to_array()
                        .map_err(|err| err.to_string())?;
                        snap.put(writer.into_bytes(), raw_val).map_err(|err| {
                            format!("tokens tracker cutoff nep17 put failed: {err}")
                        })?;
                        written += 1;
                    }
                }
                let nep17_verified_rows = written;
                if write_11 {
                    let prefix = Nep11Tracker::rpc_prefixes().0;
                    for (account, asset, token_id, balance) in nep11 {
                        if !balance.is_positive() {
                            continue;
                        }
                        let key = Nep11BalanceKey::new(*account, *asset, token_id.clone());
                        let mut writer = BinaryWriter::with_capacity(1 + key.size());
                        writer
                            .write_u8(prefix)
                            .and_then(|()| key.serialize(&mut writer))
                            .map_err(|err| err.to_string())?;
                        let raw_val = TokenBalance {
                            balance: balance.clone(),
                            last_updated_block: cutoff_height,
                        }
                        .to_array()
                        .map_err(|err| err.to_string())?;
                        snap.put(writer.into_bytes(), raw_val).map_err(|err| {
                            format!("tokens tracker cutoff nep11 put failed: {err}")
                        })?;
                        written += 1;
                    }
                }
                // Always stamp the durable height watermark at `cutoff_height` so
                // restart/health probes see the cutoff height even on NEP-11-only
                // nodes or when zero non-native balances were written.
                TrackerCheckpoint::write(
                    snap,
                    self.settings.network,
                    cutoff_height,
                    cutoff_hash,
                    written != 0,
                    holder_hints.map(|_| IndexUpdate::Cutoff(Indexes::configured(&self.settings))),
                )?;
                if let (Some(hash), Some(hints)) = (cutoff_hash, holder_hints) {
                    if written > hints {
                        return Err("more verified token rows than NCSP holder hints".to_owned());
                    }
                    NcspBalanceSeed {
                        network: self.settings.network,
                        cutoff_height,
                        cutoff_hash: hash,
                        holder_hints: hints as u64,
                        nep17_verified_rows: nep17_verified_rows as u64,
                    }
                    .write(snap)?;
                } else {
                    NcspBalanceSeed::clear(snap)?;
                }
                snap.try_commit()
                    .map_err(|err| format!("tokens tracker cutoff commit failed: {err}"))?;
                Ok(written)
            })?;
        self.record_external_indexed_height(cutoff_height);
        Ok(written)
    }
}

/// One contiguous native account range in the imported state section.
struct ImportedAccounts<'a> {
    asset: UInt160,
    gas: bool,
    entries: &'a [(Vec<u8>, Vec<u8>)],
}

impl ImportedAccounts<'_> {
    const PREFIX_LEN: usize = size_of::<i32>() + 1;

    fn balances(&self) -> impl Iterator<Item = (UInt160, UInt160, BigInt)> + '_ {
        self.entries.iter().filter_map(|(key, bytes)| {
            let account = key.get(Self::PREFIX_LEN..)?;
            if account.len() != UInt160::LENGTH {
                return None;
            }
            let amount = native_balance(bytes, self.gas)?;
            Some((UInt160::from_bytes(account).ok()?, self.asset, amount))
        })
    }
}

fn remove_absent_balances(
    snap: &mut dyn StoreSnapshot,
    accounts: &[ImportedAccounts<'_>],
) -> Result<bool, String> {
    const PAGE: usize = 64;
    let prefix = [Nep17Tracker::rpc_prefixes().0];
    let mut cursor = None;
    let mut changed = false;
    loop {
        let page = snap.seek_limited_bytes(
            Some(&prefix),
            cursor.as_deref(),
            SeekDirection::Forward,
            PAGE,
        );
        let full = page.len() == PAGE;
        if full {
            cursor = Some(page[PAGE - 1].0.clone());
        }
        for (key, _) in page {
            if key.len() != 1 + UInt160::LENGTH * 2 {
                continue;
            }
            let (account, asset) = key[1..].split_at(UInt160::LENGTH);
            let Some(source) = accounts.iter().find(|a| a.asset.as_bytes() == asset) else {
                continue;
            };
            // Presence is enough here. A malformed account is a read failure,
            // so keep its last good row. Explicit zeroes are handled on write.
            if source
                .entries
                .binary_search_by(|(k, _)| k[ImportedAccounts::PREFIX_LEN..].cmp(account))
                .is_err()
            {
                snap.delete(key)
                    .map_err(|err| format!("tokens tracker bootstrap delete failed: {err}"))?;
                changed = true;
            }
        }
        if !full {
            return Ok(changed);
        }
    }
}

// Canonical native account rows need no VM object graph. Fall back to the
// regular serializer for votes, additional fields and other integer encodings.
fn canonical_balance(bytes: &[u8], gas: bool) -> Option<num_bigint::BigInt> {
    use neo_vm::StackItemType;

    fn integer(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
        use super::trackers::token_balance::MAX_AMOUNT_BYTES;
        use neo_primitives::codec::var_int::read_var_int_prefix;
        let (&kind, tail) = bytes.split_first()?;
        if kind != StackItemType::Integer.to_byte() {
            return None;
        }
        let (len, start) = read_var_int_prefix(tail)?;
        if len > MAX_AMOUNT_BYTES as u64 {
            return None;
        }
        tail[start..].split_at_checked(len as usize)
    }

    let [tag, count, fields @ ..] = bytes else {
        return None;
    };
    if *tag != StackItemType::Struct.to_byte() || *count != if gas { 1 } else { 4 } {
        return None;
    }
    let (amount, tail) = integer(fields)?;
    if !gas {
        let (height, tail) = integer(tail)?;
        let (&vote, last) = tail.split_first()?;
        if height.len() > 4
            || height.last().is_some_and(|byte| byte & 0x80 != 0)
            || vote != StackItemType::Any.to_byte()
        {
            return None;
        }
        integer(last)?;
    }
    // v3.11.6 consumes a single serialized value and permits trailing bytes.
    // Most balances fit in one signed limb. Sign-extend directly to avoid a temporary heap buffer.
    if amount.len() <= 8 {
        let fill = if amount.last().is_some_and(|byte| byte & 0x80 != 0) {
            0xff
        } else {
            0
        };
        let mut bytes = [fill; 8];
        bytes[..amount.len()].copy_from_slice(amount);
        return Some(i64::from_le_bytes(bytes).into());
    }
    Some(num_bigint::BigInt::from_signed_bytes_le(amount))
}

pub(crate) fn native_balance(bytes: &[u8], gas: bool) -> Option<num_bigint::BigInt> {
    use neo_vm::{StackValue, binary_serializer::BinarySerializer};
    use num_traits::ToPrimitive;

    // v3.11.6 GetInteger accepts ByteString and Boolean, but not Buffer.
    fn integer(field: &StackValue) -> Option<num_bigint::BigInt> {
        match field {
            StackValue::Buffer(_) => None,
            _ => field.to_bigint(),
        }
    }

    if let Some(balance) = canonical_balance(bytes, gas) {
        return Some(balance);
    }
    let StackValue::Struct(fields) = BinarySerializer::deserialize_stack_value(bytes).ok()? else {
        return None;
    };
    let amount = integer(fields.first()?)?;
    if !gas {
        integer(fields.get(1)?)?.to_u32()?;
        match fields.get(2)? {
            StackValue::Null => {}
            StackValue::ByteString(vote) | StackValue::Buffer(vote) => {
                neo_cryptography::ECPoint::decode_compressed_with_curve(
                    neo_cryptography::ECCurve::Secp256r1,
                    vote,
                )
                .ok()?;
            }
            _ => return None,
        }
        integer(fields.get(3)?)?;
    }
    Some(amount)
}

#[cfg(test)]
mod bootstrap_tests {
    use super::*;
    use neo_storage::StorageItem;
    use neo_storage::persistence::{StoreCache, providers::MemoryStore};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn canonical_accounts_preserve_signed_amounts_and_varint_bounds() {
        use super::super::trackers::token_balance::MAX_AMOUNT_BYTES;
        for gas in [true, false] {
            for len in 0..=MAX_AMOUNT_BYTES + 1 {
                for high in [0, 0x7f, 0x80, 0xff] {
                    let mut raw = vec![0x5a; len];
                    if let Some(last) = raw.last_mut() {
                        *last = high;
                    }
                    let expected =
                        (len <= MAX_AMOUNT_BYTES).then(|| BigInt::from_signed_bytes_le(&raw));
                    for (marker, width) in [(0, 0), (0xfd, 2), (0xfe, 4), (0xff, 8)] {
                        let mut bytes = vec![0x41, if gas { 1 } else { 4 }, 0x21];
                        if marker == 0 {
                            bytes.push(len as u8);
                        } else {
                            bytes.push(marker);
                            bytes.extend_from_slice(&(len as u64).to_le_bytes()[..width]);
                        }
                        bytes.extend_from_slice(&raw);
                        if !gas {
                            bytes.extend_from_slice(&[0x21, 1, 0, 0, 0x21, 1, 0]);
                        }
                        assert_eq!(canonical_balance(&bytes, gas), expected);
                        for end in 0..bytes.len() {
                            assert!(canonical_balance(&bytes[..end], gas).is_none());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn native_balance_validates_struct_and_required_fields() {
        // v3.11.6 AccountState reads the first field only. NeoAccountState
        // also consumes an unsigned height, vote and LastGasPerVote.
        let full = [0x41, 4, 0x21, 1, 17, 0x21, 1, 7, 0, 0x21, 1, 5];
        assert_eq!(native_balance(&full, false), Some(17.into()));
        assert_eq!(native_balance(&full, true), Some(17.into()));
        // The serializer reads one complete value, leaving trailing bytes alone.
        let mut padded = full.to_vec();
        padded.push(0x63);
        assert_eq!(native_balance(&padded, false), Some(17.into()));
        assert_eq!(native_balance(&padded, true), Some(17.into()));
        for cut in 0..full.len() {
            assert!(native_balance(&full[..cut], true).is_none());
            assert!(native_balance(&full[..cut], false).is_none());
        }
        for raw in [
            &[0x21, 1, 17][..],
            &[0x28, 1, 17],
            &[0x40, 1, 0x21, 1, 17],
            &[0x41, 1, 0x30, 1, 17],
        ] {
            assert!(native_balance(raw, true).is_none());
            assert!(native_balance(raw, false).is_none());
        }
        let mut negative_height = full;
        negative_height[7] = 0xff;
        let mut missing_last = full[..10].to_vec();
        missing_last[9] = 0;
        let mut too_high = vec![0x41, 4, 0x21, 1, 17, 0x21, 5, 0, 0, 0, 0, 1];
        too_high.extend_from_slice(&full[8..]);
        for raw in [&negative_height[..], &missing_last, &too_high] {
            assert!(native_balance(raw, false).is_none());
            assert_eq!(native_balance(raw, true), Some(17.into()));
        }
        let maximum = [
            0x41, 4, 0x21, 1, 17, 0x21, 5, 255, 255, 255, 255, 0, 0, 0x21, 0,
        ];
        let extra = [0x41, 5, 0x28, 1, 17, 0x20, 1, 0, 0x28, 1, 5, 0];
        for raw in [&maximum[..], &extra] {
            assert_eq!(native_balance(raw, false), Some(17.into()));
        }
        let mut buffered = full;
        buffered[2] = 0x30;
        assert!(native_balance(&buffered, false).is_none());
        assert!(native_balance(&buffered, true).is_none());
        assert_eq!(native_balance(&[0x41, 1, 0x20, 1], true), Some(1.into()));
        assert_eq!(
            native_balance(&[0x41, 1, 0x21, 1, 255], true),
            Some((-1).into())
        );
    }

    #[test]
    fn bootstrap_uses_one_lazy_batch_and_the_supplied_overlay() {
        let index = Arc::new(MemoryStore::new());
        let opens = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&opens);
        index.on_new_snapshot(Box::new(move |_, _| {
            observed.fetch_add(1, Ordering::Relaxed);
        }));
        let settings = TokensTrackerSettings {
            enabled_trackers: vec!["NEP-17".into()],
            ..Default::default()
        };
        let service = TokensTrackerService::new(settings, index.clone());
        let chain = MemoryStore::new();
        let mut base = StoreCache::new_from_snapshot(chain.snapshot());
        let key = |n| {
            StorageKey::create_with_uint160(GasToken::ID, PREFIX_ACCOUNT, &UInt160::from([n; 20]))
        };
        let item = |n| StorageItem::from_bytes(vec![0x41, 1, 0x21, 1, n]);
        base.try_add(key(0), item(0)).unwrap();
        base.try_add(key(66), StorageItem::from_bytes(vec![0x41]))
            .unwrap();
        // No legacy scalar or incomplete NEO struct should trigger a write.
        base.try_add(key(68), StorageItem::from_bytes(vec![0x21, 1, 17]))
            .unwrap();
        base.try_add(
            StorageKey::create_with_uint160(NeoToken::ID, PREFIX_ACCOUNT, &UInt160::from([69; 20])),
            StorageItem::from_bytes(vec![0x41, 4, 0x21, 1, 17, 0x21]),
        )
        .unwrap();
        assert_eq!(
            service
                .bootstrap_native_balances_from_snapshot(base.data_cache(), 7)
                .unwrap(),
            0
        );
        assert_eq!(opens.load(Ordering::Relaxed), 0);
        for n in 1..=65 {
            base.try_add(key(n), item(1)).unwrap();
        }
        base.try_commit().unwrap();
        let view = StoreCache::new_from_snapshot(chain.snapshot());
        let overlay = view.data_cache();
        overlay.delete(&key(1));
        overlay.update(key(2), item(9));
        overlay.add(key(67), item(7));
        assert_eq!(
            service
                .bootstrap_native_balances_from_snapshot(overlay, u32::MAX)
                .unwrap(),
            65
        );
        assert_eq!(opens.load(Ordering::Relaxed), 1);
        let cursor = service.try_persisted_checkpoint().unwrap().unwrap();
        assert_eq!((cursor.height, cursor.binding), (u32::MAX, None));
        let prefix = [Nep17Tracker::rpc_prefixes().0];
        let rows =
            index
                .snapshot()
                .seek_limited_bytes(Some(&prefix), None, SeekDirection::Forward, 66);
        assert_eq!(rows.len(), 65);
        assert_eq!(rows[0].0[1], 2);
        assert_eq!(rows[0].1, [1, 9, 255, 255, 255, 255]);
        assert_eq!(rows[64].0[1], 67);
        assert_eq!(rows[64].1, [1, 7, 255, 255, 255, 255]);
    }

    #[test]
    fn full_import_removes_missing_or_zero_native_balances_in_a_reused_index() {
        let index = Arc::new(MemoryStore::new());
        let settings = TokensTrackerSettings {
            enabled_trackers: vec!["NEP-17".into()],
            ..Default::default()
        };
        let service = TokensTrackerService::new(settings, index.clone());
        let gas_key = |n| {
            StorageKey::create_with_uint160(GasToken::ID, PREFIX_ACCOUNT, &UInt160::from([n; 20]))
                .to_array()
        };
        let gas_prefix = StorageKey::create(GasToken::ID, PREFIX_ACCOUNT).to_array();
        let import = |entries: &[(Vec<u8>, Vec<u8>)]| {
            service.bootstrap_native_balances_from_import(41, |prefix| {
                if prefix == gas_prefix { entries } else { &[] }
            })
        };
        let initial: Vec<_> = (1..=67)
            .map(|n| (gas_key(n), vec![0x41, 1, 0x21, 1, 23]))
            .collect();
        assert_eq!(import(&initial).unwrap(), 67);
        // Keep one old row on a failed read, update one and explicitly clear one.
        // The other 64 are absent. The last page must still be visited after deletes.
        let replacement = [
            (gas_key(1), vec![0x41]),
            (gas_key(2), vec![0x41, 1, 0x21, 1, 17]),
            (gas_key(3), vec![0x41, 1, 0x21, 0]),
        ];
        let rows = || {
            index.snapshot().seek_limited_bytes(
                Some(&[Nep17Tracker::rpc_prefixes().0]),
                None,
                SeekDirection::Forward,
                70,
            )
        };
        for _ in 0..2 {
            assert_eq!(import(&replacement).unwrap(), 1);
            let present = rows();
            assert_eq!(present.len(), 2);
            assert_eq!(present[0].0[1], 1);
            assert_eq!(present[0].1, [1, 23, 41, 0, 0, 0]);
            assert_eq!(present[1].0[1], 2);
            assert_eq!(present[1].1, [1, 17, 41, 0, 0, 0]);
        }
        let previous = rows();
        let mut unordered = replacement;
        unordered.swap(0, 1);
        assert!(import(&unordered).is_err());
        assert!(
            service
                .bootstrap_native_balances_from_import(42, |_| &initial)
                .is_err()
        );
        assert_eq!(rows(), previous);
        assert_eq!(import(&[]).unwrap(), 0);
        assert!(rows().is_empty());
    }

    fn make_nep17_transfer_kv(
        prefix: u8,
        user: UInt160,
        timestamp_ms: u64,
        asset: UInt160,
        notif_idx: u32,
        block_index: u32,
    ) -> (Vec<u8>, Vec<u8>) {
        use super::super::trackers::nep_17::nep17_transfer_key::Nep17TransferKey;
        use super::super::trackers::token_transfer::TokenTransfer;
        use neo_primitives::UInt256;
        use neo_primitives::codec::{BinaryWriter, Serializable, SerializableExtensions as _};
        let key = Nep17TransferKey::new(user, timestamp_ms, asset, notif_idx);
        let mut writer = BinaryWriter::with_capacity(1 + key.size());
        writer.write_u8(prefix).unwrap();
        key.serialize(&mut writer).unwrap();
        let val = TokenTransfer {
            amount: BigInt::from(100),
            user_script_hash: UInt160::from([0x22; 20]),
            block_index,
            tx_hash: UInt256::from([block_index as u8; 32]),
        }
        .to_array()
        .unwrap();
        (writer.into_bytes(), val)
    }

    fn make_nep17_balance_kv(user: UInt160, asset: UInt160, amount: i64) -> (Vec<u8>, Vec<u8>) {
        use super::super::trackers::nep_17::nep17_balance_key::Nep17BalanceKey;
        use super::super::trackers::token_balance::TokenBalance;
        use neo_primitives::codec::{BinaryWriter, Serializable, SerializableExtensions as _};
        let key = Nep17BalanceKey::new(user, asset);
        let mut writer = BinaryWriter::with_capacity(1 + key.size());
        writer.write_u8(Nep17Tracker::rpc_prefixes().0).unwrap();
        key.serialize(&mut writer).unwrap();
        let val = TokenBalance {
            balance: BigInt::from(amount),
            last_updated_block: 99,
        }
        .to_array()
        .unwrap();
        (writer.into_bytes(), val)
    }

    #[test]
    fn per_account_cap_keeps_newest_independently_per_direction_and_preserves_balances() {
        let index = Arc::new(MemoryStore::new());
        let settings = TokensTrackerSettings {
            enabled_trackers: vec!["NEP-17".into()],
            track_history: true,
            max_transfers_per_account: Some(10),
            ..Default::default()
        };
        let service = TokensTrackerService::new(settings, index.clone());
        let (bal_p, sent_p, recv_p) = Nep17Tracker::rpc_prefixes();
        let alice = UInt160::from([0x11; 20]);
        let bob = UInt160::from([0xff; 20]);
        let asset = GasToken::contract_hash();

        let mut deltas = BTreeMap::new();
        let (bk, bv) = make_nep17_balance_kv(alice, asset, 123_456);
        deltas.insert(bk.clone(), Some(bv.clone()));
        for i in 0..25u32 {
            let (sk, sv) =
                make_nep17_transfer_kv(sent_p, alice, 1_000 + u64::from(i) * 10, asset, 0, i);
            deltas.insert(sk, Some(sv));
            let (rk, rv) =
                make_nep17_transfer_kv(recv_p, alice, 2_000 + u64::from(i) * 10, asset, 0, i);
            deltas.insert(rk, Some(rv));
        }
        // Bob sits at the maximum [0xff; 20] account boundary.
        for i in 0..14u32 {
            let (sk, sv) =
                make_nep17_transfer_kv(sent_p, bob, 5_000 + u64::from(i) * 10, asset, 0, i);
            deltas.insert(sk, Some(sv));
        }
        service.commit_external_deltas_at(deltas, 100).unwrap();

        let snap = index.snapshot();
        // Balance entry untouched.
        assert_eq!(snap.try_get_bytes(&bk).as_deref(), Some(bv.as_slice()));
        let count_for = |prefix: u8, user: UInt160| {
            let mut p = vec![prefix];
            p.extend_from_slice(user.as_byte_slice());
            snap.seek_limited_bytes(Some(&p), None, SeekDirection::Forward, 100)
        };
        let alice_sent = count_for(sent_p, alice);
        let alice_recv = count_for(recv_p, alice);
        let bob_sent = count_for(sent_p, bob);
        assert_eq!(alice_sent.len(), 10);
        assert_eq!(alice_recv.len(), 10);
        assert_eq!(bob_sent.len(), 10);
        // Oldest surviving timestamp for Alice sent is 1_000 + 15 * 10 = 1_150.
        let oldest_ts = u64::from_be_bytes(alice_sent[0].0[21..29].try_into().unwrap());
        let newest_ts = u64::from_be_bytes(alice_sent[9].0[21..29].try_into().unwrap());
        assert_eq!(oldest_ts, 1_150);
        assert_eq!(newest_ts, 1_240);
        assert_eq!(
            snap.seek_limited_bytes(Some(&[bal_p]), None, SeekDirection::Forward, 10)
                .len(),
            1
        );
    }

    #[test]
    fn per_account_cap_matches_csharp_boundary_timestamp_notification_index_ordering() {
        let index = Arc::new(MemoryStore::new());
        let settings = TokensTrackerSettings {
            enabled_trackers: vec!["NEP-17".into()],
            track_history: true,
            max_transfers_per_account: Some(5),
            ..Default::default()
        };
        let service = TokensTrackerService::new(settings, index.clone());
        let (_, sent_p, _) = Nep17Tracker::rpc_prefixes();
        let alice = UInt160::from([0x33; 20]);
        let asset_a = UInt160::from([0x01; 20]);
        let asset_b = UInt160::from([0xfe; 20]);

        let mut deltas = BTreeMap::new();
        // 2 transfers at ts=300 (must both survive).
        for idx in 0..2u32 {
            let (k, v) = make_nep17_transfer_kv(sent_p, alice, 300, asset_a, idx, 3);
            deltas.insert(k, Some(v));
        }
        // 6 transfers at boundary ts=200 across two assets; only the 3 highest
        // `block_xfer_notification_index` values (5, 4, 3) may survive!
        for idx in 0..6u32 {
            let asset = if idx % 2 == 0 { asset_b } else { asset_a };
            let (k, v) = make_nep17_transfer_kv(sent_p, alice, 200, asset, idx, 2);
            deltas.insert(k, Some(v));
        }
        // 3 older transfers at ts=100 (all must be pruned).
        for idx in 0..3u32 {
            let (k, v) = make_nep17_transfer_kv(sent_p, alice, 100, asset_b, idx + 10, 1);
            deltas.insert(k, Some(v));
        }
        service.commit_external_deltas(deltas).unwrap();

        let snap = index.snapshot();
        let mut p = vec![sent_p];
        p.extend_from_slice(alice.as_byte_slice());
        let surviving = snap.seek_limited_bytes(Some(&p), None, SeekDirection::Forward, 32);
        assert_eq!(surviving.len(), 5);
        let mut ts_and_idx: Vec<(u64, u32)> = surviving
            .iter()
            .map(|(k, _)| {
                let ts = u64::from_be_bytes(k[21..29].try_into().unwrap());
                let idx = u32::from_le_bytes(k[49..53].try_into().unwrap());
                (ts, idx)
            })
            .collect();
        ts_and_idx.sort_unstable();
        assert_eq!(
            ts_and_idx,
            vec![(200, 3), (200, 4), (200, 5), (300, 0), (300, 1)]
        );
    }

    #[test]
    fn compact_transfers_to_account_limit_trims_existing_store_and_preserves_balances() {
        let index = Arc::new(MemoryStore::new());
        let asset = GasToken::contract_hash();
        let (_, sent_p, recv_p) = Nep17Tracker::rpc_prefixes();
        let u1 = UInt160::from([0x01; 20]);
        let u2 = UInt160::from([0x7f; 20]);
        let u3 = UInt160::from([0xff; 20]);

        // Populate store BEFORE enabling max_transfers_per_account.
        let uncapped = TokensTrackerService::new(
            TokensTrackerSettings {
                enabled_trackers: vec!["NEP-17".into()],
                track_history: true,
                max_transfers_per_account: None,
                ..Default::default()
            },
            index.clone(),
        );
        let mut deltas = BTreeMap::new();
        let (bk, bv) = make_nep17_balance_kv(u1, asset, 999);
        deltas.insert(bk.clone(), Some(bv.clone()));
        for (user, count) in [(u1, 15u32), (u2, 4), (u3, 12)] {
            for i in 0..count {
                let (sk, sv) =
                    make_nep17_transfer_kv(sent_p, user, 10_000 + u64::from(i), asset, 0, i);
                deltas.insert(sk, Some(sv));
                let (rk, rv) =
                    make_nep17_transfer_kv(recv_p, user, 20_000 + u64::from(i), asset, 0, i);
                deltas.insert(rk, Some(rv));
            }
        }
        uncapped.commit_external_deltas(deltas).unwrap();

        // Compact down to 6 per direction per account:
        // u1: 15-6=9 sent + 9 recv = 18; u2: 0; u3: 12-6=6 sent + 6 recv = 12 => 30 total.
        let capped = TokensTrackerService::new(
            TokensTrackerSettings::default()
                .with_max_transfers_per_account(Some(6))
                .with_retention_blocks(None),
            index.clone(),
        );
        let mut capped_settings = capped.settings().clone();
        capped_settings.enabled_trackers = vec!["NEP-17".into()];
        let capped = TokensTrackerService::new(capped_settings, index.clone());

        assert_eq!(capped.compact_transfers_to_account_limit().unwrap(), 30);
        // Second compaction is a zero-delete idempotent no-op.
        assert_eq!(capped.compact_transfers_to_account_limit().unwrap(), 0);
        assert_eq!(
            index.snapshot().try_get_bytes(&bk).as_deref(),
            Some(bv.as_slice())
        );
    }

    #[test]
    fn settings_from_config_parses_max_transfers_per_account_and_normalizes_zero() {
        let json = serde_json::json!({
            "PluginConfiguration": {
                "EnabledTrackers": ["NEP-17", "NEP-11"],
                "RetentionBlocks": 500000,
                "MaxTransfersPerAccount": 20
            }
        });
        let settings = TokensTrackerSettings::from_config(&json);
        assert_eq!(settings.retention_blocks, Some(500_000));
        assert_eq!(settings.max_transfers_per_account, Some(20));

        let zero_json = serde_json::json!({
            "PluginConfiguration": {
                "max_transfers_per_account": 0
            }
        });
        assert_eq!(
            TokensTrackerSettings::from_config(&zero_json).max_transfers_per_account,
            None
        );
    }

    #[test]
    fn bound_checkpoint_survives_reopen_and_only_the_final_cutoff_can_bind_native_rows() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let settings = TokensTrackerSettings {
            enabled_trackers: vec!["NEP-17".into()],
            network: 123,
            ..TokensTrackerSettings::default()
        };
        let service = TokensTrackerService::new(settings.clone(), store.clone());
        service
            .write_native_balances(
                std::iter::once((UInt160::zero(), GasToken::contract_hash(), BigInt::from(4))),
                22,
                None,
            )
            .unwrap();
        assert_eq!(
            service.try_persisted_checkpoint().unwrap().unwrap().binding,
            None
        );
        let hash = UInt256::from([9; 32]);
        service
            .write_verified_cutoff_balances_with_tip(&[], &[], 22, Some(hash))
            .unwrap();
        let reopened = TokensTrackerService::new(settings, store.clone());
        let cursor = || reopened.try_persisted_checkpoint().unwrap().unwrap();
        assert!(cursor().verifies(123, 22, hash));
        // A conflicting range must leave both the old checkpoint and the
        // balance rows untouched, even after staging a nonempty delta.
        let other = UInt256::from([7; 32]);
        let (key, value) =
            make_nep17_balance_kv(UInt160::from([3; 20]), GasToken::contract_hash(), 12);
        let rows = BTreeMap::from([(key.clone(), Some(value))]);
        assert!(
            reopened
                .commit_external_deltas_with_tip(rows, 22, Some(other))
                .is_err()
        );
        assert!(!store.try_snapshot().unwrap().has_record_bytes(&key));
        assert!(cursor().verifies(123, 22, hash));
        // Empty ranges advance progress. A legacy writer advancing without
        // the end hash must drop the prior binding in that same transaction.
        reopened
            .commit_external_deltas_with_tip(BTreeMap::new(), 33, Some(other))
            .unwrap();
        assert!(cursor().verifies(123, 33, other));
        reopened
            .commit_external_deltas_at(BTreeMap::new(), 30)
            .unwrap();
        assert!(cursor().verifies(123, 33, other));
        reopened
            .commit_external_deltas_at(BTreeMap::new(), 34)
            .unwrap();
        assert_eq!((cursor().height, cursor().binding), (34, None));
        for byte in [0xfc, 0xfd] {
            let writes = BTreeMap::from([(vec![byte], None)]);
            assert!(reopened.commit_external_deltas(writes).is_err());
        }
        assert_eq!(cursor().height, 34);
    }

    #[test]
    fn ncsp_seed_commits_with_rows_and_survives_only_bound_progress() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let settings = TokensTrackerSettings {
            enabled_trackers: vec!["NEP-17".into(), "NEP-11".into()],
            network: 123,
            ..Default::default()
        };
        let service = TokensTrackerService::new(settings.clone(), store.clone());
        let seed = || NcspBalanceSeed::load(store.try_snapshot().unwrap().as_ref());
        let hash = UInt256::from([9; 32]);
        let user = UInt160::from([1; 20]);
        let asset = UInt160::from([2; 20]);
        let row = [(user, asset, BigInt::from(7))];
        let (key, _) = make_nep17_balance_kv(user, asset, 7);
        // A bare 0xfe key is not our versioned record.
        service
            .commit_external_deltas(BTreeMap::from([(vec![0xfe], Some(vec![42]))]))
            .unwrap();
        assert!(seed().is_none());
        // Reject impossible counts even after staging the row and checkpoint.
        assert!(
            service
                .write_verified_ncsp_cutoff_balances(&row, &[], 22, hash, 0)
                .is_err()
        );
        assert!(service.try_persisted_checkpoint().unwrap().is_none());
        assert!(!store.try_snapshot().unwrap().has_record_bytes(&key));
        assert!(seed().is_none());

        let nft = [(user, asset, vec![1], BigInt::from(1))];
        assert!(
            service
                .write_verified_ncsp_cutoff_balances(&row, &nft, 22, hash, 1)
                .is_err()
        );
        assert!(service.try_persisted_checkpoint().unwrap().is_none());
        service
            .write_verified_ncsp_cutoff_balances(&row, &nft, 22, hash, 3)
            .unwrap();
        let expected = NcspBalanceSeed {
            network: 123,
            cutoff_height: 22,
            cutoff_hash: hash,
            holder_hints: 3,
            nep17_verified_rows: 1,
        };
        assert_eq!(seed(), Some(expected));
        assert_eq!(
            store
                .try_snapshot()
                .unwrap()
                .try_get_bytes(&[0xfe])
                .unwrap()
                .as_slice(),
            &[42]
        );
        let reopened = TokensTrackerService::new(settings, store.clone());
        reopened
            .commit_external_deltas_with_tip(BTreeMap::new(), 23, Some(UInt256::from([8; 32])))
            .unwrap();
        assert_eq!(seed(), Some(expected));
        assert!(
            reopened
                .write_verified_ncsp_cutoff_balances(&[], &[], 22, hash, 0)
                .is_err()
        );
        for value in [None, Some(vec![0])] {
            let delta = BTreeMap::from([(b"\xfeNCSP\x01".to_vec(), value)]);
            assert!(reopened.commit_external_deltas(delta).is_err());
        }
        assert_eq!(seed(), Some(expected));
        reopened
            .commit_external_deltas_at(BTreeMap::new(), 24)
            .unwrap();
        assert!(seed().is_none());
        reopened
            .commit_external_deltas_with_tip(BTreeMap::new(), 25, Some(hash))
            .unwrap();
        assert!(seed().is_none());
        reopened
            .write_verified_ncsp_cutoff_balances(&[], &[], 26, hash, 0)
            .unwrap();
        assert_eq!(seed().unwrap().holder_hints, 0);
        reopened
            .write_verified_cutoff_balances_with_tip(&[], &[], 27, Some(hash))
            .unwrap();
        assert!(seed().is_none());
        reopened
            .write_verified_ncsp_cutoff_balances(&[], &[], 28, hash, 0)
            .unwrap();
        reopened.reset_store_after_rollback().unwrap();
        assert!(seed().is_none());
    }

    #[test]
    fn deltas_without_an_end_block_keep_the_height_but_cannot_vouch_for_changed_balances() {
        let service = TokensTrackerService::new(Default::default(), Arc::new(MemoryStore::new()));
        let cursor = || service.try_persisted_checkpoint().unwrap().unwrap();
        service
            .commit_external_deltas_with_tip(BTreeMap::new(), 77, Some(UInt256::from([5; 32])))
            .unwrap();
        service.commit_external_deltas(BTreeMap::new()).unwrap();
        assert!(cursor().binding.is_some());
        let (key, value) =
            make_nep17_balance_kv(UInt160::from([6; 20]), GasToken::contract_hash(), 3);
        service
            .commit_external_deltas(BTreeMap::from([(key.clone(), Some(value))]))
            .unwrap();
        assert!(
            service
                .store()
                .try_snapshot()
                .unwrap()
                .has_record_bytes(&key)
        );
        assert_eq!(cursor().height, 77);
        assert!(cursor().binding.is_none());
        let hash = UInt256::from([9; 32]);
        service
            .commit_external_deltas_with_tip(BTreeMap::new(), 78, Some(hash))
            .unwrap();
        service
            .commit_external_deltas_at(BTreeMap::new(), 78)
            .unwrap();
        assert!(cursor().binding.is_some());
        service
            .commit_external_deltas_at(BTreeMap::from([(key, None)]), 76)
            .unwrap();
        assert_eq!(cursor().height, 78);
        assert!(cursor().binding.is_none());
    }

    #[test]
    fn durable_height_watermark_persists_across_service_restarts() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let settings = TokensTrackerSettings {
            enabled_trackers: vec!["NEP-17".into()],
            ..TokensTrackerSettings::default()
        };

        let service = TokensTrackerService::new(settings.clone(), Arc::clone(&store));
        assert_eq!(service.last_indexed_height(), None);

        service
            .commit_external_deltas_at(BTreeMap::new(), 123_456)
            .expect("commit height watermark");
        assert_eq!(service.last_indexed_height(), Some(123_456));

        // Simulate a clean node restart opening the same underlying store.
        let restarted = TokensTrackerService::new(settings, store);
        assert_eq!(
            restarted.last_indexed_height(),
            Some(123_456),
            "persisted 0xfc watermark must restore indexed height immediately after restart"
        );
        assert_eq!(
            restarted
                .try_persisted_checkpoint()
                .unwrap()
                .unwrap()
                .binding,
            None
        );
        assert!(
            !restarted
                .store()
                .try_snapshot()
                .unwrap()
                .has_record_bytes(&[0xfd])
        );
    }
}
