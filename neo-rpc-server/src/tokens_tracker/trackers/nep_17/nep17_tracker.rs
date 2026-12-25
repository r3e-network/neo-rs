//! NEP-17 tracker implementation.
//!
//! Tracks NEP-17 (fungible token) balances and transfer history.

use super::super::tracker_base::{
    BalanceContext, ContractCall, Tracker, TrackerBase, TransferRecord,
};
use super::nep17_balance_key::Nep17BalanceKey;
use super::nep17_transfer_key::Nep17TransferKey;
use crate::tokens_tracker::service::native_balance;
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::native::{GasToken, NeoToken, fungible_token::PREFIX_ACCOUNT};
use neo_primitives::UInt160;
use neo_storage::StorageKey;
use neo_storage::persistence::PersistenceDataCache;
use neo_system::NeoSystem;
use neo_vm::VmState;
use num_traits::Zero;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::warn;

const NEP17_BALANCE_PREFIX: u8 = 0xe8;
const NEP17_TRANSFER_SENT_PREFIX: u8 = 0xe9;
const NEP17_TRANSFER_RECEIVED_PREFIX: u8 = 0xea;

/// Gas limit for the `balanceOf` query engine.
const NEP17_BALANCE_OF_GAS: i64 = 17_000_000;

#[derive(Hash, Eq, PartialEq)]
struct BalanceChangeRecord {
    user: UInt160,
    asset: UInt160,
}

/// NEP-17 token tracker.
#[derive(Debug)]
pub struct Nep17Tracker {
    base: TrackerBase,
}

impl Nep17Tracker {
    /// Creates a new NEP-17 tracker.
    pub fn new(
        db: Arc<dyn neo_storage::persistence::Store>,
        max_results: u32,
        should_track_history: bool,
        neo_system: Arc<NeoSystem>,
    ) -> Self {
        Self::with_retention(db, max_results, should_track_history, None, neo_system)
    }

    /// Creates a new NEP-17 tracker with an optional sliding-window transfer history limit.
    pub fn with_retention(
        db: Arc<dyn neo_storage::persistence::Store>,
        max_results: u32,
        should_track_history: bool,
        retention_blocks: Option<u32>,
        neo_system: Arc<NeoSystem>,
    ) -> Self {
        Self::with_limits(
            db,
            max_results,
            should_track_history,
            retention_blocks,
            None,
            neo_system,
        )
    }

    /// Creates a new NEP-17 tracker with optional block-window and per-account
    /// transfer history limits.
    pub fn with_limits(
        db: Arc<dyn neo_storage::persistence::Store>,
        max_results: u32,
        should_track_history: bool,
        retention_blocks: Option<u32>,
        max_transfers_per_account: Option<u32>,
        neo_system: Arc<NeoSystem>,
    ) -> Self {
        Self {
            base: TrackerBase::new(db, max_results, should_track_history, neo_system)
                .with_retention_blocks(retention_blocks, NEP17_TRANSFER_SENT_PREFIX)
                .with_max_transfers_per_account(max_transfers_per_account),
        }
    }

    fn handle_notification(
        &mut self,
        record: &TransferRecord,
        container: Option<&Arc<dyn neo_primitives::Verifiable>>,
        balance_records: &mut HashSet<BalanceChangeRecord>,
        transfer_index: &mut u32,
    ) {
        for user in [record.from, record.to] {
            if user != UInt160::zero() {
                balance_records.insert(BalanceChangeRecord {
                    user,
                    asset: record.asset,
                });
            }
        }

        self.base.record_block_or_transaction_transfer(
            container,
            NEP17_TRANSFER_SENT_PREFIX,
            NEP17_TRANSFER_RECEIVED_PREFIX,
            record,
            transfer_index,
            |user, timestamp_ms, xfer_index| {
                Nep17TransferKey::new(user, timestamp_ms, record.asset, xfer_index)
            },
        );
    }

    fn save_balance(
        &mut self,
        record: &BalanceChangeRecord,
        balances: &BalanceContext<'_>,
        [gas_ready, neo_ready]: &mut [Option<bool>; 2],
    ) {
        let key = Nep17BalanceKey::new(record.user, record.asset);

        // The native fast path must preserve the same failures as balanceOf:
        // an absent account is zero, a malformed account keeps its last good row.
        let native = if record.asset == GasToken::contract_hash() {
            Some((GasToken::ID, gas_ready))
        } else if record.asset == NeoToken::contract_hash() {
            Some((NeoToken::ID, neo_ready))
        } else {
            None
        };
        let balance = if let Some((id, ready)) = native {
            if !*ready.get_or_insert_with(|| balances.can_call_native(&self.base, &record.asset)) {
                return;
            }
            let account = StorageKey::create_with_uint160(id, PREFIX_ACCOUNT, &record.user);
            if let Some(item) = balances.snapshot.get(&account) {
                let Some(amount) = native_balance(&item.value_bytes(), id == GasToken::ID) else {
                    return;
                };
                amount
            } else {
                num_bigint::BigInt::zero()
            }
        } else {
            let Some(engine) = balances.call(
                &self.base,
                record.asset,
                NEP17_BALANCE_OF_GAS,
                &[ContractCall {
                    method: "balanceOf",
                    args: vec![record.user.to_bytes()],
                }],
            ) else {
                return;
            };

            if engine.state().contains(VmState::FAULT) || engine.result_stack().is_empty() {
                warn!(
                    target: "neo::tokens_tracker",
                    track = self.track_name(),
                    "balanceOf faulted or returned empty stack"
                );
                return;
            }

            let Ok(balance_item) = engine.result_stack().peek(0) else {
                return;
            };
            let neo_vm::StackItem::Integer(balance) = balance_item else {
                warn!(
                    target: "neo::tokens_tracker",
                    track = self.track_name(),
                    "balanceOf returned non-integer"
                );
                return;
            };
            balance.to_bigint()
        };

        if balance.is_zero() {
            let _ = self.base.delete(NEP17_BALANCE_PREFIX, &key);
            return;
        }

        let value = self.base.token_balance(balance);
        let _ = self.base.put(NEP17_BALANCE_PREFIX, &key, &value);
    }

    /// Returns the database prefixes for RPC queries.
    pub fn rpc_prefixes() -> (u8, u8, u8) {
        (
            NEP17_BALANCE_PREFIX,
            NEP17_TRANSFER_SENT_PREFIX,
            NEP17_TRANSFER_RECEIVED_PREFIX,
        )
    }
}

impl Tracker for Nep17Tracker {
    fn track_name(&self) -> &str {
        "Nep17Tracker"
    }

    fn base_mut(&mut self) -> &mut TrackerBase {
        &mut self.base
    }

    fn try_reset_batch(&mut self) -> Result<(), String> {
        self.base.try_reset_batch()
    }

    fn index_block(
        &mut self,
        _block: Option<&neo_protocol::payloads::Block>,
        snapshot: &PersistenceDataCache,
        executed_list: &[ApplicationExecuted],
    ) {
        let balances = BalanceContext::new(snapshot);
        let mut balance_records: HashSet<BalanceChangeRecord> = HashSet::new();
        TrackerBase::for_each_transfer(
            snapshot,
            executed_list,
            "NEP-17",
            3,
            |record, container, transfer_index| {
                self.handle_notification(record, container, &mut balance_records, transfer_index);
            },
        );

        let mut native_ready = [None; 2];
        for record in balance_records {
            self.save_balance(&record, &balances, &mut native_ready);
        }
    }
}
