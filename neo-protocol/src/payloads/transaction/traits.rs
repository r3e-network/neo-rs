// Protocol trait implementations for Transaction.
use super::Transaction;
use crate::payloads::codec_hash;
use crate::witness::{Witness, WitnessData};
use neo_primitives::PrimitiveResult;
use neo_primitives::{Inventory, InventoryType, SerializablePayload, UInt256};
use std::any::Any;
use std::hash::{Hash as StdHash, Hasher};

impl SerializablePayload for Transaction {
    fn hash_data(&self) -> Vec<u8> {
        Transaction::hash_data(self)
    }
    fn witness_count(&self) -> usize {
        self.inner.witnesses.len()
    }
    fn invocation_script(&self, index: usize) -> &[u8] {
        self.inner
            .witnesses
            .get(index)
            .map(|w| w.invocation_script())
            .unwrap_or_default()
    }
    fn verification_script(&self, index: usize) -> &[u8] {
        self.inner
            .witnesses
            .get(index)
            .map(|w| w.verification_script())
            .unwrap_or_default()
    }
}
impl Inventory for Transaction {
    fn inventory_type(&self) -> InventoryType {
        InventoryType::Transaction
    }
}
impl neo_primitives::Verifiable for Transaction {
    // Only the existing structural check, not VM/cryptographic validation.
    fn verify(&self) -> bool {
        let inner = &self.inner;
        if inner.signers.is_empty() {
            return false;
        }
        if inner.witnesses.len() != inner.signers.len() {
            return false;
        }
        if inner.script.is_empty() {
            return false;
        }
        if inner.system_fee < 0 {
            return false;
        }
        if inner.network_fee < 0 {
            return false;
        }
        if inner.valid_until_block == 0 {
            return false;
        }
        true
    }
    fn hash(&self) -> PrimitiveResult<UInt256> {
        // The old CoreError conversion added the codec error prefix before PrimitiveError.
        codec_hash(Transaction::try_hash(self))
    }
    fn hash_data(&self) -> Vec<u8> {
        Transaction::hash_data(self)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}
impl WitnessData for Transaction {
    fn witnesses(&self) -> Vec<&Witness> {
        self.inner.witnesses.iter().collect()
    }
    fn witnesses_mut(&mut self) -> Vec<&mut Witness> {
        // Invalidate cached wire/computed sizes before yielding mutable witness refs.
        self._size.store(0, std::sync::atomic::Ordering::Relaxed);
        let inner = self.inner_mut();
        inner
            ._wire_size
            .store(0, std::sync::atomic::Ordering::Relaxed);
        inner.witnesses.iter_mut().collect()
    }
}
impl Default for Transaction {
    fn default() -> Self {
        Self::new()
    }
}
impl std::hash::Hash for Transaction {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let hash_bytes = self.hash().to_bytes();
        StdHash::hash(&hash_bytes, state);
    }
}
