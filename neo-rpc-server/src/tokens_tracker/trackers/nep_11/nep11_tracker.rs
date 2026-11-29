//! NEP-11 tracker implementation.
//!
//! Tracks NEP-11 (non-fungible token) ownership and transfer history.

use super::super::tracker_base::{ContractCall, Tracker, TrackerBase, TransferRecord};
use super::nep11_balance_key::Nep11BalanceKey;
use super::nep11_transfer_key::Nep11TransferKey;
use neo_ledger::ApplicationExecuted;
use neo_native_contracts::native::contract_management::ContractManagement;
use neo_primitives::UInt160;
use neo_primitives::log_level::LogLevel;
use neo_storage::persistence::PersistenceDataCache;
use neo_system::NeoSystem;
use neo_vm::VmState as VMState;
use num_bigint::BigInt;
use num_traits::One;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

const NEP11_BALANCE_PREFIX: u8 = 0xf8;
const NEP11_TRANSFER_SENT_PREFIX: u8 = 0xf9;
const NEP11_TRANSFER_RECEIVED_PREFIX: u8 = 0xfa;

/// Gas limit for the `balanceOf` query engine.
const NEP11_BALANCE_OF_GAS: i64 = 34_000_000;

/// NEP-11 token tracker.
pub struct Nep11Tracker {
    base: TrackerBase,
}

impl Nep11Tracker {
    /// Creates a new NEP-11 tracker.
    pub fn new(
        db: Arc<dyn neo_storage::persistence::Store>,
        max_results: u32,
        should_track_history: bool,
        neo_system: Arc<NeoSystem>,
    ) -> Self {
        Self {
            base: TrackerBase::new(db, max_results, should_track_history, neo_system),
        }
    }

    /// Whether `asset` exposes the two-argument `balanceOf` of a divisible NFT.
    ///
    /// Returns `None` for a contract without any `balanceOf`.
    fn is_divisible(asset: &UInt160, snapshot: &PersistenceDataCache) -> Option<bool> {
        let contract = ContractManagement::get_contract_from_snapshot(snapshot, asset)
            .ok()
            .flatten()?;
        let abi = &contract.manifest.abi;
        let has_balance2 = abi.get_method_ref("balanceOf", 2).is_some();
        (has_balance2 || abi.get_method_ref("balanceOf", 1).is_some()).then_some(has_balance2)
    }

    /// Records the history of `record` and refreshes the ownership it changed.
    fn index_transfer(
        &mut self,
        record: &TransferRecord,
        container: Option<&Arc<dyn neo_primitives::Verifiable>>,
        snapshot: &PersistenceDataCache,
        divisibility: &mut HashMap<UInt160, bool>,
        transfer_index: &mut u32,
    ) {
        let Some(token_id) = record.token_id.clone() else {
            return;
        };

        self.base.record_transaction_transfer(
            container,
            NEP11_TRANSFER_SENT_PREFIX,
            NEP11_TRANSFER_RECEIVED_PREFIX,
            record,
            transfer_index,
            |user, timestamp_ms, xfer_index| {
                Nep11TransferKey::new(
                    user,
                    timestamp_ms,
                    record.asset,
                    token_id.clone(),
                    xfer_index,
                )
            },
        );

        let divisible = match divisibility.entry(record.asset) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let Some(divisible) = Self::is_divisible(&record.asset, snapshot) else {
                    TrackerBase::log(
                        self.track_name(),
                        "Contract does not expose balanceOf for NEP-11",
                        LogLevel::Warning,
                    );
                    return;
                };
                *entry.insert(divisible)
            }
        };

        if divisible {
            self.save_divisible_nft_balance(record, &token_id, snapshot);
        } else {
            self.save_nft_balance(record, &token_id);
        }
    }

    fn save_divisible_nft_balance(
        &mut self,
        record: &TransferRecord,
        token_id: &[u8],
        snapshot: &PersistenceDataCache,
    ) {
        // Both balances come from a single script, so the transfer costs one
        // engine setup: the answer for `from` is pushed first and therefore sits
        // deeper on the result stack.
        let Some(engine) = self.base.call_contract(
            snapshot,
            record.asset,
            NEP11_BALANCE_OF_GAS,
            &[
                ContractCall {
                    method: "balanceOf",
                    args: vec![record.from.to_bytes(), token_id.to_vec()],
                },
                ContractCall {
                    method: "balanceOf",
                    args: vec![record.to.to_bytes(), token_id.to_vec()],
                },
            ],
        ) else {
            TrackerBase::log(
                self.track_name(),
                "Divisible NEP-11 balanceOf fault",
                LogLevel::Warning,
            );
            return;
        };

        if engine.state().contains(VMState::FAULT) || engine.result_stack().len() != 2 {
            TrackerBase::log(
                self.track_name(),
                "Divisible NEP-11 balanceOf returned unexpected stack size",
                LogLevel::Warning,
            );
            return;
        }

        let Ok(to_item) = engine.result_stack().peek(0) else {
            return;
        };
        let Ok(from_item) = engine.result_stack().peek(1) else {
            return;
        };
        let Ok(to_balance) = to_item.as_integer() else {
            return;
        };
        let Ok(from_balance) = from_item.as_integer() else {
            return;
        };

        let key_to = Nep11BalanceKey::new(record.to, record.asset, token_id.to_vec());
        let key_from = Nep11BalanceKey::new(record.from, record.asset, token_id.to_vec());
        let value_to = self.base.token_balance(to_balance);
        let value_from = self.base.token_balance(from_balance);

        let _ = self.base.put(NEP11_BALANCE_PREFIX, &key_to, &value_to);
        let _ = self.base.put(NEP11_BALANCE_PREFIX, &key_from, &value_from);
    }

    fn save_nft_balance(&mut self, record: &TransferRecord, token_id: &[u8]) {
        if record.from != UInt160::zero() {
            let key_from = Nep11BalanceKey::new(record.from, record.asset, token_id.to_vec());
            let _ = self.base.delete(NEP11_BALANCE_PREFIX, &key_from);
        }

        if record.to != UInt160::zero() {
            let key_to = Nep11BalanceKey::new(record.to, record.asset, token_id.to_vec());
            let value = self.base.token_balance(BigInt::one());
            let _ = self.base.put(NEP11_BALANCE_PREFIX, &key_to, &value);
        }
    }

    /// Returns the database prefixes for RPC queries.
    pub fn rpc_prefixes() -> (u8, u8, u8) {
        (
            NEP11_BALANCE_PREFIX,
            NEP11_TRANSFER_SENT_PREFIX,
            NEP11_TRANSFER_RECEIVED_PREFIX,
        )
    }
}

impl Tracker for Nep11Tracker {
    fn track_name(&self) -> &str {
        "Nep11Tracker"
    }

    fn base_mut(&mut self) -> &mut TrackerBase {
        &mut self.base
    }

    fn index_block(
        &mut self,
        snapshot: &PersistenceDataCache,
        executed_list: &[ApplicationExecuted],
    ) {
        let mut divisibility: HashMap<UInt160, bool> = HashMap::new();
        TrackerBase::for_each_transfer(
            snapshot,
            executed_list,
            "NEP-11",
            4,
            |record, container, transfer_index| {
                self.index_transfer(
                    record,
                    container,
                    snapshot,
                    &mut divisibility,
                    transfer_index,
                );
            },
        );
    }
}
