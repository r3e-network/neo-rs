//! NEP-11 tracker implementation.
//!
//! Tracks NEP-11 (non-fungible token) ownership and transfer history.

use super::super::tracker_base::{
    BalanceContext, ContractCall, Tracker, TrackerBase, TransferRecord,
};
use super::nep11_balance_key::Nep11BalanceKey;
use super::nep11_transfer_key::Nep11TransferKey;
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::native::contract_management::ContractManagement;
use neo_primitives::UInt160;
use neo_storage::persistence::PersistenceDataCache;
use neo_system::NeoSystem;
use neo_vm::VmState as VMState;
use num_bigint::BigInt;
use num_traits::{One, Zero};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use tracing::warn;

const NEP11_BALANCE_PREFIX: u8 = 0xf8;
const NEP11_TRANSFER_SENT_PREFIX: u8 = 0xf9;
const NEP11_TRANSFER_RECEIVED_PREFIX: u8 = 0xfa;

/// Gas limit for the `balanceOf` query engine.
const NEP11_BALANCE_OF_GAS: i64 = 34_000_000;

/// NEP-11 token tracker.
#[derive(Debug)]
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
        Self::with_retention(db, max_results, should_track_history, None, neo_system)
    }

    /// Creates a new NEP-11 tracker with an optional sliding-window transfer history limit.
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

    /// Creates a new NEP-11 tracker with optional block-window and per-account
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
                .with_retention_blocks(retention_blocks, NEP11_TRANSFER_SENT_PREFIX)
                .with_max_transfers_per_account(max_transfers_per_account),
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
        balances: &BalanceContext<'_>,
        divisibility: &mut HashMap<UInt160, bool>,
        transfer_index: &mut u32,
    ) {
        let Some(token_id) = record.token_id.as_ref() else {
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
                let Some(divisible) = Self::is_divisible(&record.asset, balances.snapshot) else {
                    warn!(
                        target: "neo::tokens_tracker",
                        track = self.track_name(),
                        "Contract does not expose balanceOf for NEP-11"
                    );
                    return;
                };
                *entry.insert(divisible)
            }
        };

        if divisible {
            self.save_divisible_nft_balance(record, token_id, balances);
        } else {
            self.save_nft_balance(record, token_id);
        }
    }

    fn save_divisible_nft_balance(
        &mut self,
        record: &TransferRecord,
        token_id: &[u8],
        balances: &BalanceContext<'_>,
    ) {
        // Mint and burn use a zero sentinel, not a holder. Calling balanceOf
        // on it can fault the entire script and hide the actual user's balance.
        let users = [record.from, record.to];
        let holders = if record.from == UInt160::zero() {
            if record.to == UInt160::zero() {
                return;
            }
            &users[1..]
        } else if record.to == UInt160::zero() || record.to == record.from {
            &users[..1]
        } else {
            &users[..]
        };
        let calls: Vec<_> = holders
            .iter()
            .map(|owner| ContractCall {
                method: "balanceOf",
                args: vec![owner.to_bytes(), token_id.to_vec()],
            })
            .collect();

        // Both balances come from a single script when two accounts are
        // affected, so the transfer costs one engine setup: the earlier call's
        // answer sits deeper on the result stack.
        let Some(engine) = balances.call(&self.base, record.asset, NEP11_BALANCE_OF_GAS, &calls)
        else {
            warn!(
                target: "neo::tokens_tracker",
                track = self.track_name(),
                "Divisible NEP-11 balanceOf fault"
            );
            return;
        };

        let expected = calls.len();
        if engine.state().contains(VMState::FAULT) || engine.result_stack().len() != expected {
            warn!(
                target: "neo::tokens_tracker",
                track = self.track_name(),
                "Divisible NEP-11 balanceOf returned unexpected stack size"
            );
            return;
        }

        let mut updates = Vec::with_capacity(expected);
        for (idx, account) in holders.iter().enumerate() {
            let stack_depth = expected - 1 - idx;
            let Ok(item) = engine.result_stack().peek(stack_depth) else {
                return;
            };
            let neo_vm::StackItem::Integer(balance) = item else {
                return;
            };
            updates.push((*account, balance.to_bigint()));
        }

        for (account, balance) in updates {
            let key = Nep11BalanceKey::new(account, record.asset, token_id.to_vec());
            if balance <= BigInt::zero() {
                let _ = self.base.delete(NEP11_BALANCE_PREFIX, &key);
            } else {
                let value = self.base.token_balance(balance);
                let _ = self.base.put(NEP11_BALANCE_PREFIX, &key, &value);
            }
        }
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
                    &balances,
                    &mut divisibility,
                    transfer_index,
                );
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{store_contract_state, test_system};
    use crate::tokens_tracker::{TokenBalance, find_prefix};
    use neo_execution::contract_state::{ContractState, NefFile};
    use neo_execution::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
    };
    use neo_primitives::ContractParameterType;
    use neo_storage::persistence::{StoreProvider, providers::MemoryStoreProvider};
    use neo_vm::{OpCode, ScriptBuilder};

    /// Builds a divisible NEP-11 mock contract whose `balanceOf(owner, tokenId)`
    /// faults on `UInt160::zero()` and returns `alice_bal` for `alice`,
    /// `bob_bal` for any other non-zero account.
    fn build_divisible_nep11_contract(
        alice: UInt160,
        alice_bal: i64,
        bob_bal: i64,
    ) -> ContractState {
        let mut script = ScriptBuilder::new();
        // Stack on entry: [tokenId (depth 1), owner (depth 0)]
        script.emit_opcode(OpCode::SWAP);
        script.emit_opcode(OpCode::DROP); // Drop tokenId; stack: [owner]
        script.emit_opcode(OpCode::DUP);
        script.emit_push(&UInt160::zero().to_bytes());
        script.emit_opcode(OpCode::EQUAL);
        let not_zero_jump = 3i32;
        script
            .emit_jump(OpCode::JMPIFNOT, not_zero_jump)
            .expect("jump");
        script.emit_opcode(OpCode::ABORT);

        // If owner == alice -> return alice_bal else return bob_bal.
        script.emit_push(alice.as_byte_slice());
        script.emit_opcode(OpCode::EQUAL);
        let else_jump = 4i32;
        script.emit_jump(OpCode::JMPIFNOT, else_jump).expect("jump");
        script.emit_push_int(alice_bal);
        script.emit_opcode(OpCode::RET);
        script.emit_push_int(bob_bal);
        script.emit_opcode(OpCode::RET);

        let nef = NefFile::new("divisible-nep11".to_string(), script.to_array());
        let mut manifest = ContractManifest::new("DivisibleNep11".to_string());
        manifest.supported_standards.push("NEP-11".to_string());
        let p_owner =
            ContractParameterDefinition::new("owner".to_string(), ContractParameterType::Hash160)
                .expect("owner param");
        let p_token = ContractParameterDefinition::new(
            "tokenId".to_string(),
            ContractParameterType::ByteArray,
        )
        .expect("token param");
        let method = ContractMethodDescriptor::new(
            "balanceOf".to_string(),
            vec![p_owner, p_token],
            ContractParameterType::Integer,
            0,
            true,
        )
        .expect("method");
        manifest.abi = ContractAbi::new(vec![method], Vec::new());
        let hash = ContractState::calculate_hash(&UInt160::zero(), nef.checksum, &manifest.name);
        ContractState::new(1, hash, nef, manifest)
    }

    fn read_balance(
        store: &Arc<dyn neo_storage::persistence::Store>,
        user: UInt160,
        asset: UInt160,
        token_id: &[u8],
    ) -> Option<BigInt> {
        let mut prefix = Vec::with_capacity(1 + UInt160::LENGTH);
        prefix.push(NEP11_BALANCE_PREFIX);
        prefix.extend_from_slice(user.as_byte_slice());
        find_prefix::<Nep11BalanceKey, TokenBalance>(store.as_ref(), &prefix, 100)
            .expect("find prefix")
            .into_iter()
            .find(|(key, _)| key.asset_script_hash == asset && key.token == token_id)
            .map(|(_, value)| value.balance)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn divisible_nep11_skips_zero_address_and_deletes_zero_balances() {
        let system = test_system();
        let store = MemoryStoreProvider::new()
            .get_store("nep11")
            .expect("memory store");
        let alice = UInt160::from_bytes(&[0x11; 20]).expect("alice");
        let bob = UInt160::from_bytes(&[0x22; 20]).expect("bob");
        let token_id = vec![0x01, 0x02];

        // 1. Mint (from == zero) -> only queries bob (must not call balanceOf(zero)).
        let contract = build_divisible_nep11_contract(alice, 0, 5);
        let asset = contract.hash;
        store_contract_state(&mut system.context().store_snapshot_cache(), &contract);
        let snapshot = system.store_cache().data_cache().clone();
        let mut tracker = Nep11Tracker::new(Arc::clone(&store), 100, false, Arc::clone(&system));
        tracker.base_mut().reset_batch();
        tracker.save_divisible_nft_balance(
            &TransferRecord {
                asset,
                from: UInt160::zero(),
                to: bob,
                token_id: Some(token_id.clone()),
                amount: BigInt::from(5),
            },
            &token_id,
            &BalanceContext::new(&snapshot),
        );
        tracker.base_mut().commit().expect("commit");
        assert_eq!(
            read_balance(&store, UInt160::zero(), asset, &token_id),
            None
        );
        assert_eq!(
            read_balance(&store, bob, asset, &token_id),
            Some(BigInt::from(5))
        );

        // 2. Full transfer alice -> bob where alice now has 0 and bob has 5:
        //    seed alice with an existing balance first and verify it is deleted.
        let key_alice = Nep11BalanceKey::new(alice, asset, token_id.clone());
        let seed_two = tracker.base_mut().token_balance(BigInt::from(2));
        tracker.base_mut().reset_batch();
        tracker
            .base_mut()
            .put(NEP11_BALANCE_PREFIX, &key_alice, &seed_two)
            .expect("seed alice");
        tracker.base_mut().commit().expect("commit seed");
        assert_eq!(
            read_balance(&store, alice, asset, &token_id),
            Some(BigInt::from(2))
        );

        tracker.base_mut().reset_batch();
        tracker.save_divisible_nft_balance(
            &TransferRecord {
                asset,
                from: alice,
                to: bob,
                token_id: Some(token_id.clone()),
                amount: BigInt::from(2),
            },
            &token_id,
            &BalanceContext::new(&snapshot),
        );
        tracker.base_mut().commit().expect("commit transfer");
        assert_eq!(read_balance(&store, alice, asset, &token_id), None);
        assert_eq!(
            read_balance(&store, bob, asset, &token_id),
            Some(BigInt::from(5))
        );

        // 3. Burn (to == zero) where alice has 0 -> deletes alice without calling balanceOf(zero).
        let seed_one = tracker.base_mut().token_balance(BigInt::from(1));
        tracker.base_mut().reset_batch();
        tracker
            .base_mut()
            .put(NEP11_BALANCE_PREFIX, &key_alice, &seed_one)
            .expect("re-seed alice");
        tracker.base_mut().commit().expect("commit re-seed");

        tracker.base_mut().reset_batch();
        tracker.save_divisible_nft_balance(
            &TransferRecord {
                asset,
                from: alice,
                to: UInt160::zero(),
                token_id: Some(token_id.clone()),
                amount: BigInt::from(1),
            },
            &token_id,
            &BalanceContext::new(&snapshot),
        );
        tracker.base_mut().commit().expect("commit burn");
        assert_eq!(read_balance(&store, alice, asset, &token_id), None);
        assert_eq!(
            read_balance(&store, UInt160::zero(), asset, &token_id),
            None
        );
    }
}
