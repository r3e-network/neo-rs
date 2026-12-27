//! GAS-per-block and candidate registration fee governance helpers for `NeoToken`.

use super::*;
use crate::native::helpers::{decode_bigint, encode_bigint};
use num_bigint::BigInt;
use num_traits::{Signed, ToPrimitive};

/// Outcome of the last GAS-per-block resolution, kept for the next block.
struct GasPerBlockMemo {
    store_token: usize,
    block_hash: neo_primitives::UInt256,
    resolved_index: u32,
    record_index: u32,
    record_gas: Option<BigInt>,
}

static GAS_PER_BLOCK_MEMO: parking_lot::RwLock<Option<GasPerBlockMemo>> =
    parking_lot::RwLock::new(None);

/// Hits served from the memo, so tests can prove which path ran.
#[cfg(test)]
pub(in super::super) static GAS_PER_BLOCK_MEMO_HITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Serializes tests that assert on the process-wide memo.
#[cfg(test)]
pub(in super::super) static GAS_PER_BLOCK_MEMO_TEST_LOCK: parking_lot::Mutex<()> =
    parking_lot::Mutex::new(());

impl NeoToken {
    /// `getGasPerBlock` - returns current GAS generation rate per block.
    pub(in super::super) fn get_gas_per_block(
        &self,
        engine: &mut ApplicationEngine,
    ) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        let ledger = LedgerContract::new();
        let current_index = ledger.current_index(snapshot.as_ref())?;
        let gas_per_block =
            self.get_gas_per_block_internal(snapshot.as_ref(), current_index.saturating_add(1));
        Ok(encode_bigint(&gas_per_block))
    }

    /// Internal helper to get GAS per block at a specific height.
    pub(in super::super) fn get_gas_per_block_internal<S>(&self, snapshot: &S, index: u32) -> BigInt
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let records = self.get_sorted_gas_records(snapshot, index);
        records
            .first()
            .map_or_else(|| BigInt::from(5_00000000i64), |(_, gas)| gas.clone()) // Default 5 GAS per block
    }

    /// Public snapshot lookup returning the GAS per block active at `index`.
    pub fn get_gas_per_block_snapshot<S>(&self, snapshot: &S, index: u32) -> BigInt
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        self.get_gas_per_block_internal(snapshot, index)
    }

    /// Returns `true` if any future `PREFIX_GAS_PER_BLOCK` governance record exists after `after_index`.
    pub fn has_gas_per_block_record_after<S>(&self, snapshot: &S, after_index: u32) -> bool
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let prefix = StorageKey::create(Self::ID, Self::PREFIX_GAS_PER_BLOCK);
        snapshot
            .find(Some(&prefix), neo_storage::SeekDirection::Forward)
            .any(|(key, _)| {
                let suffix = key.suffix();
                key.id == Self::ID
                    && suffix.first().copied() == Some(Self::PREFIX_GAS_PER_BLOCK)
                    && suffix.len() >= 5
                    && u32::from_be_bytes([
                        suffix[suffix.len() - 4],
                        suffix[suffix.len() - 3],
                        suffix[suffix.len() - 2],
                        suffix[suffix.len() - 1],
                    ]) > after_index
            })
    }

    /// Returns `true` if any `PREFIX_GAS_PER_BLOCK` governance record exists at `index`.
    #[inline]
    pub fn has_gas_per_block_record_at<S>(&self, snapshot: &S, index: u32) -> bool
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        snapshot.try_get(&Self::gas_per_block_key(index)).is_some()
    }

    /// Storage key of the GAS-per-block record written for `index`.
    fn gas_per_block_key(index: u32) -> StorageKey {
        StorageKey::create_with_bytes(Self::ID, Self::PREFIX_GAS_PER_BLOCK, &index.to_be_bytes())
    }

    /// GAS per block for the post-persist step of `block`; `index` is the record
    /// index that applies to it, as passed to [`Self::get_gas_per_block_internal`].
    ///
    /// `setGasPerBlock` only writes the record of the persisting block, so a
    /// chain normally resolves to the same record for many blocks. The last
    /// resolution is kept process-wide and the reverse scan (a RocksDB iterator
    /// per block) is skipped when the caller proves it continues that
    /// resolution:
    ///
    /// * the same store, and `block` directly extends the memoized block;
    /// * `index` is exactly one past the memoized range and no higher than the
    ///   record `block` itself can write, so every lower record was covered by
    ///   the memoized scan;
    /// * no record exists at `index`, and the record that decided the memoized
    ///   value still holds that value.
    ///
    /// Anything else, or a store without identity, takes the full scan.
    pub(in super::super) fn get_gas_per_block_for_block<S>(
        &self,
        snapshot: &S,
        block: &neo_protocol::payloads::Block,
        index: u32,
    ) -> BigInt
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let store_token = snapshot.store_token();
        let mut decided = None;
        if store_token != 0 {
            let memo = GAS_PER_BLOCK_MEMO.read();
            if let Some(memo) = memo.as_ref()
                && memo.store_token == store_token
                && memo.block_hash == *block.prev_hash()
                && index == memo.resolved_index.wrapping_add(1)
                && index <= block.index().saturating_add(1)
                && snapshot.try_get(&Self::gas_per_block_key(index)).is_none()
                && snapshot
                    .try_get(&Self::gas_per_block_key(memo.record_index))
                    .map(|item| item.to_bigint())
                    == memo.record_gas
            {
                decided = Some((memo.record_index, memo.record_gas.clone()));
                #[cfg(test)]
                GAS_PER_BLOCK_MEMO_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let (record_index, record_gas) = decided.unwrap_or_else(|| {
            self.get_sorted_gas_records(snapshot, index)
                .into_iter()
                .next()
                .map_or((0, None), |(index, gas)| (index, Some(gas)))
        });
        if store_token != 0 {
            *GAS_PER_BLOCK_MEMO.write() = Some(GasPerBlockMemo {
                store_token,
                // The block hash is its header hash; calling `try_hash()` directly
                // hits `Header`'s cached hash instead of re-serializing it.
                block_hash: block
                    .header
                    .try_hash()
                    .unwrap_or_else(|_| neo_primitives::UInt256::zero()),
                resolved_index: index,
                record_index,
                record_gas: record_gas.clone(),
            });
        }
        record_gas.unwrap_or_else(|| BigInt::from(5_00000000i64))
    }

    /// Drops the process-wide GAS-per-block memo after an offline state import
    /// replaces the persisted `PREFIX_GAS_PER_BLOCK` records.
    pub fn clear_gas_per_block_memo() {
        *GAS_PER_BLOCK_MEMO.write() = None;
    }

    /// Advances the process-wide `GAS_PER_BLOCK_MEMO` forward across contiguous
    /// fast-path blocks that already verified no `setGasPerBlock` activation
    /// occurred in the interval, so the next canonical `NeoToken::post_persist`
    /// hits the memo in O(1) instead of running a full MDBX prefix scan.
    pub fn advance_gas_per_block_memo(
        store_token: usize,
        block_hash: neo_primitives::UInt256,
        resolved_index: u32,
    ) {
        if store_token == 0 {
            return;
        }
        let mut memo = GAS_PER_BLOCK_MEMO.write();
        if let Some(entry) = memo.as_mut()
            && entry.store_token == store_token
            && entry.resolved_index < resolved_index
        {
            entry.block_hash = block_hash;
            entry.resolved_index = resolved_index;
        }
    }

    /// `getRegisterPrice` - returns current candidate registration price.
    pub(in super::super) fn get_register_price(
        &self,
        engine: &mut ApplicationEngine,
    ) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        let price = self.get_register_price_snapshot(snapshot.as_ref());
        Ok(encode_bigint(&price))
    }

    /// Candidate registration price in datoshi, with the same fallback as `getRegisterPrice`.
    pub fn get_register_price_snapshot<S>(&self, snapshot: &S) -> BigInt
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = StorageKey::create(Self::ID, Self::PREFIX_REGISTER_PRICE);
        snapshot.try_get(&key).map_or_else(
            || BigInt::from(Self::DEFAULT_REGISTER_PRICE),
            |item| item.to_bigint(),
        )
    }

    /// `setGasPerBlock` - sets GAS generation rate (committee only).
    pub(in super::super) fn set_gas_per_block(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        NativeHelpers::require_committee_witness(engine, "setGasPerBlock")?;
        let gas_per_block =
            Self::committee_amount_arg(engine, args, "setGasPerBlock", "gasPerBlock")?;
        if gas_per_block.is_negative() || gas_per_block > BigInt::from(10_00000000i64) {
            return Err(CoreError::native_contract(
                "Invalid gasPerBlock value (must be 0-10 GAS)".to_string(),
            ));
        }

        let snapshot = engine.snapshot_cache();
        let ledger = LedgerContract::new();
        let fallback_index = ledger
            .current_index(snapshot.as_ref())
            .unwrap_or(0)
            .saturating_add(1);
        let index = engine
            .persisting_block()
            .map_or(fallback_index, |b| b.index().saturating_add(1));

        let context = engine.get_native_storage_context(&self.hash())?;
        // Create key with block index suffix on the stack (zero heap allocation).
        let mut key_data = [0u8; 1 + std::mem::size_of::<u32>()];
        key_data[0] = Self::PREFIX_GAS_PER_BLOCK;
        key_data[1..].copy_from_slice(&index.to_be_bytes());

        engine.put_storage_item(&context, &key_data, &encode_bigint(&gas_per_block))?;
        Ok(vec![])
    }

    /// `setRegisterPrice` - sets candidate registration price (committee only).
    pub(in super::super) fn set_register_price(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        let price_bigint = Self::committee_amount_arg(engine, args, "setRegisterPrice", "price")?;
        let price = price_bigint.to_i64().ok_or_else(|| {
            CoreError::native_contract("Register price must fit in Int64".to_string())
        })?;
        if price <= 0 {
            return Err(CoreError::native_contract(
                "Register price must be positive".to_string(),
            ));
        }

        let context = engine.get_native_storage_context(&self.hash())?;
        engine.put_storage_item(
            &context,
            &[Self::PREFIX_REGISTER_PRICE],
            &encode_bigint(&BigInt::from(price)),
        )?;
        Ok(vec![])
    }

    /// Checks the committee witness that the setter `method` requires and
    /// decodes its single amount argument, named `arg` in error messages.
    fn committee_amount_arg(
        engine: &ApplicationEngine,
        args: &[Vec<u8>],
        method: &str,
        arg: &str,
    ) -> CoreResult<BigInt> {
        NativeHelpers::require_committee_witness(engine, method)?;
        if args.is_empty() {
            return Err(CoreError::native_contract(format!(
                "{method} expects {arg} argument"
            )));
        }
        Ok(decode_bigint(&args[0]))
    }
}
