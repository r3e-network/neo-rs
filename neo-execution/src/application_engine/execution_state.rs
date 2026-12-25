//! Typed transaction execution state shared with native persistence.
use crate::error::CoreResult as Result;
use neo_primitives::UInt256;
use neo_protocol::transaction::Transaction;
use neo_vm::VmState as VMState;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// A transaction persisted on-chain together with its containing block index and
/// VM execution state (C# `TransactionState`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedTransactionState {
    block_index: u32,
    vm_state: u8,
    transaction: Transaction,
}

impl PersistedTransactionState {
    /// Creates a persisted state for `tx` recorded in the block at `block_index`.
    pub fn new(tx: &Transaction, block_index: u32) -> Self {
        Self {
            block_index,
            vm_state: VMState::NONE.to_byte(),
            transaction: tx.clone(),
        }
    }

    /// Creates a persisted state taking ownership of `transaction` without cloning.
    pub fn from_owned(transaction: Transaction, block_index: u32, vm_state: VMState) -> Self {
        Self {
            block_index,
            vm_state: vm_state.to_byte(),
            transaction,
        }
    }

    /// Consumes this persisted state and returns the owned transaction without cloning.
    pub fn into_transaction(self) -> Transaction {
        self.transaction
    }

    /// Returns the index of the block containing the transaction.
    pub fn block_index(&self) -> u32 {
        self.block_index
    }

    /// Returns the raw VM state byte stored on-chain.
    pub fn vm_state_raw(&self) -> u8 {
        self.vm_state
    }

    /// Returns the VM execution state (`HALT`/`FAULT`) of the transaction.
    pub fn vm_state(&self) -> VMState {
        VMState::from_byte(self.vm_state)
    }

    /// Updates the persisted VM execution state of the transaction.
    pub fn set_vm_state(&mut self, vm_state: VMState) {
        self.vm_state = vm_state.to_byte();
    }

    /// Returns a reference to the stored transaction.
    pub fn transaction(&self) -> &Transaction {
        &self.transaction
    }

    /// Returns a mutable reference to the stored transaction.
    pub fn transaction_mut(&mut self) -> &mut Transaction {
        &mut self.transaction
    }

    /// Returns the transaction hash, panicking if it cannot be computed.
    pub fn transaction_hash(&self) -> UInt256 {
        self.try_transaction_hash()
            .expect("persisted transaction hash must be serializable")
    }

    /// Returns the transaction hash, or an error if it cannot be computed.
    pub fn try_transaction_hash(&self) -> Result<UInt256> {
        self.transaction
            .try_hash()
            .map_err(crate::error::CoreError::from)
    }
}

#[derive(Debug, Clone)]
enum LedgerTransactionStatesInner {
    Full {
        states: Arc<Vec<PersistedTransactionState>>,
        index: Option<Arc<rustc_hash::FxHashMap<UInt256, usize>>>,
    },
    HashOnly {
        /// `(tx_hash, vm_state_raw, already_persisted_in_snapshot)` triples in block order.
        entries: Arc<Vec<(UInt256, u8, bool)>>,
        /// Count of entries whose VM state has not yet been written to the outer snapshot.
        unpersisted_count: usize,
        next_hint: usize,
        index: Option<Arc<rustc_hash::FxHashMap<UInt256, usize>>>,
    },
}

/// An ordered collection of persisted transaction states for a block.
#[derive(Debug, Clone)]
pub struct LedgerTransactionStates {
    inner: LedgerTransactionStatesInner,
}

impl Default for LedgerTransactionStates {
    fn default() -> Self {
        Self::from_hashes(Vec::new())
    }
}

impl LedgerTransactionStates {
    /// Creates a collection from the given transaction states.
    pub fn new(states: Vec<PersistedTransactionState>) -> Self {
        Self {
            inner: LedgerTransactionStatesInner::Full {
                states: Arc::new(states),
                index: None,
            },
        }
    }

    /// Creates a compact hash-only tracker for block transaction VM states,
    /// avoiding cloning full `Transaction` payloads or re-hashing on commit.
    pub fn from_hashes(hashes: Vec<UInt256>) -> Self {
        let initial_state = VMState::NONE.to_byte();
        let unpersisted_count = hashes.len();
        let entries = hashes
            .into_iter()
            .map(|hash| (hash, initial_state, false))
            .collect();
        Self {
            inner: LedgerTransactionStatesInner::HashOnly {
                entries: Arc::new(entries),
                unpersisted_count,
                next_hint: 0,
                index: None,
            },
        }
    }

    /// Returns the contained full transaction states in order (empty for hash-only trackers).
    pub fn states(&self) -> &[PersistedTransactionState] {
        match &self.inner {
            LedgerTransactionStatesInner::Full { states, .. } => states,
            LedgerTransactionStatesInner::HashOnly { .. } => &[],
        }
    }

    fn ensure_index(&mut self) {
        match &mut self.inner {
            LedgerTransactionStatesInner::Full { states, index } => {
                if index.is_some() {
                    return;
                }
                let mut built = rustc_hash::FxHashMap::with_capacity_and_hasher(
                    states.len(),
                    Default::default(),
                );
                for (position, state) in states.iter().enumerate() {
                    match state.try_transaction_hash() {
                        Ok(hash) => {
                            built.entry(hash).or_insert(position);
                        }
                        Err(error) => {
                            tracing::warn!(
                                target: "neo",
                                block_index = state.block_index(),
                                %error,
                                "skipping transaction VM-state index because transaction hash failed"
                            );
                        }
                    }
                }
                *index = Some(Arc::new(built));
            }
            LedgerTransactionStatesInner::HashOnly { entries, index, .. } => {
                if index.is_some() {
                    return;
                }
                let mut built = rustc_hash::FxHashMap::with_capacity_and_hasher(
                    entries.len(),
                    Default::default(),
                );
                for (position, &(hash, _, _)) in entries.iter().enumerate() {
                    built.entry(hash).or_insert(position);
                }
                *index = Some(Arc::new(built));
            }
        }
    }

    /// Sets the VM state of the transaction with `hash`, returning whether a match was found.
    pub fn mark_vm_state(&mut self, hash: &UInt256, vm_state: VMState) -> bool {
        self.mark_vm_state_with_persisted(hash, vm_state, false)
    }

    /// Sets the VM state of the transaction with `hash` and records that it has
    /// already been written into the outer block snapshot (avoiding redundant
    /// `LedgerContract::post_persist` point lookups under `HF_Huyao`).
    pub fn mark_vm_state_persisted(&mut self, hash: &UInt256, vm_state: VMState) -> bool {
        self.mark_vm_state_with_persisted(hash, vm_state, true)
    }

    fn mark_vm_state_with_persisted(
        &mut self,
        hash: &UInt256,
        vm_state: VMState,
        already_persisted: bool,
    ) -> bool {
        match &mut self.inner {
            LedgerTransactionStatesInner::Full { .. } => {
                self.ensure_index();
                let LedgerTransactionStatesInner::Full { states, index } = &mut self.inner else {
                    unreachable!();
                };
                let Some(position) = index.as_ref().and_then(|map| map.get(hash).copied()) else {
                    return false;
                };
                Arc::make_mut(states)[position].set_vm_state(vm_state);
                true
            }
            LedgerTransactionStatesInner::HashOnly {
                entries,
                unpersisted_count,
                next_hint,
                index,
            } => {
                let position = if entries
                    .get(*next_hint)
                    .is_some_and(|(entry_hash, _, _)| entry_hash == hash)
                {
                    *next_hint
                } else if let Some(prev) = next_hint.checked_sub(1)
                    && entries
                        .get(prev)
                        .is_some_and(|(entry_hash, _, _)| entry_hash == hash)
                {
                    prev
                } else if let Some(map) = index.as_ref() {
                    let Some(pos) = map.get(hash).copied() else {
                        return false;
                    };
                    pos
                } else if entries.len() <= 16 {
                    let Some(pos) = entries
                        .iter()
                        .position(|(entry_hash, _, _)| entry_hash == hash)
                    else {
                        return false;
                    };
                    pos
                } else {
                    let mut built = rustc_hash::FxHashMap::with_capacity_and_hasher(
                        entries.len(),
                        Default::default(),
                    );
                    for (pos, &(entry_hash, _, _)) in entries.iter().enumerate() {
                        built.entry(entry_hash).or_insert(pos);
                    }
                    let found = built.get(hash).copied();
                    *index = Some(Arc::new(built));
                    let Some(pos) = found else {
                        return false;
                    };
                    pos
                };
                let raw = vm_state.to_byte();
                {
                    let slot = &entries[position];
                    let was_persisted = slot.2;
                    let now_persisted = already_persisted || (was_persisted && slot.1 == raw);
                    if slot.1 == raw && now_persisted == was_persisted {
                        *next_hint = position + 1;
                        return true;
                    }
                }
                let slot = &mut Arc::make_mut(entries)[position];
                let was_persisted = slot.2;
                let now_persisted = already_persisted || (was_persisted && slot.1 == raw);
                slot.1 = raw;
                slot.2 = now_persisted;
                if !was_persisted && now_persisted {
                    *unpersisted_count = unpersisted_count.saturating_sub(1);
                } else if was_persisted && !now_persisted {
                    *unpersisted_count = unpersisted_count.saturating_add(1);
                }
                *next_hint = position + 1;
                true
            }
        }
    }

    /// Consumes the collection into `(hash, VM state)` pairs, panicking if any hash cannot be computed.
    pub fn into_updates(self) -> Vec<(UInt256, VMState)> {
        self.try_into_updates()
            .expect("persisted transaction hashes must be serializable")
    }

    /// Consumes the collection into `(hash, VM state)` pairs, failing if any hash cannot be computed.
    pub fn try_into_updates(self) -> Result<Vec<(UInt256, VMState)>> {
        match self.inner {
            LedgerTransactionStatesInner::Full { states, .. } => states
                .iter()
                .map(|state| {
                    let hash = state.try_transaction_hash()?;
                    Ok((hash, state.vm_state()))
                })
                .collect(),
            LedgerTransactionStatesInner::HashOnly { entries, .. } => Ok(entries
                .iter()
                .map(|&(hash, vm_state, _)| (hash, VMState::from_byte(vm_state)))
                .collect()),
        }
    }

    /// Consumes the collection into only the `(hash, VM state)` pairs not yet
    /// persisted into the outer block snapshot.
    pub fn try_into_unpersisted_updates(self) -> Result<Vec<(UInt256, VMState)>> {
        match self.inner {
            LedgerTransactionStatesInner::Full { .. } => self.try_into_updates(),
            LedgerTransactionStatesInner::HashOnly {
                entries,
                unpersisted_count,
                ..
            } => {
                if unpersisted_count == 0 {
                    return Ok(Vec::new());
                }
                Ok(entries
                    .iter()
                    .filter(|&&(_, _, persisted)| !persisted)
                    .map(|&(hash, vm_state, _)| (hash, VMState::from_byte(vm_state)))
                    .collect())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_transaction_states_shares_buffers_until_mutated() {
        let mut tx = Transaction::new();
        tx.set_script(vec![0x40]);
        let hash = tx.hash();
        let mut original =
            LedgerTransactionStates::new(vec![PersistedTransactionState::new(&tx, 7)]);
        original.ensure_index();

        let mut cloned = original.clone();
        match (&original.inner, &cloned.inner) {
            (
                LedgerTransactionStatesInner::Full {
                    states: orig_states,
                    index: orig_index,
                },
                LedgerTransactionStatesInner::Full {
                    states: cloned_states,
                    index: cloned_index,
                },
            ) => {
                assert!(Arc::ptr_eq(orig_states, cloned_states));
                assert!(Arc::ptr_eq(
                    orig_index.as_ref().expect("index"),
                    cloned_index.as_ref().expect("index"),
                ));
            }
            _ => panic!("expected Full storage"),
        }

        assert!(cloned.mark_vm_state(&hash, VMState::HALT));
        match (&original.inner, &cloned.inner) {
            (
                LedgerTransactionStatesInner::Full {
                    states: orig_states,
                    ..
                },
                LedgerTransactionStatesInner::Full {
                    states: cloned_states,
                    ..
                },
            ) => {
                assert!(!Arc::ptr_eq(orig_states, cloned_states));
            }
            _ => panic!("expected Full storage"),
        }
        assert_eq!(original.states()[0].vm_state(), VMState::NONE);
        assert_eq!(cloned.states()[0].vm_state(), VMState::HALT);
    }

    #[test]
    fn hash_only_tracks_sequential_and_out_of_order_updates() {
        let hashes: Vec<UInt256> = (0u8..20).map(|i| UInt256::from([i; 32])).collect();
        let mut seq = LedgerTransactionStates::from_hashes(hashes.clone());
        for (idx, hash) in hashes.iter().enumerate() {
            let state = if idx % 2 == 0 {
                VMState::HALT
            } else {
                VMState::FAULT
            };
            assert!(seq.mark_vm_state(hash, state));
        }
        // Sequential path never needed to allocate a HashMap index.
        assert!(matches!(
            seq.inner,
            LedgerTransactionStatesInner::HashOnly { index: None, .. }
        ));
        let updates = seq.try_into_updates().unwrap();
        assert_eq!(updates.len(), hashes.len());
        for (idx, (hash, state)) in updates.into_iter().enumerate() {
            assert_eq!(hash, hashes[idx]);
            assert_eq!(
                state,
                if idx % 2 == 0 {
                    VMState::HALT
                } else {
                    VMState::FAULT
                }
            );
        }

        // Out-of-order updates also resolve accurately.
        let mut ooo = LedgerTransactionStates::from_hashes(hashes.clone());
        assert!(ooo.mark_vm_state(&hashes[19], VMState::FAULT));
        assert!(ooo.mark_vm_state(&hashes[0], VMState::HALT));
        assert!(!ooo.mark_vm_state(&UInt256::from([0xFF; 32]), VMState::HALT));
        let updates = ooo.try_into_updates().unwrap();
        assert_eq!(updates[0], (hashes[0], VMState::HALT));
        assert_eq!(updates[19], (hashes[19], VMState::FAULT));
        assert_eq!(updates[5], (hashes[5], VMState::NONE));
    }
}
