use neo_primitives::UInt256;
use neo_protocol::payloads::{Transaction, TransactionAttributeType};
use std::cmp::Ordering;
use std::sync::Arc;
use std::time::SystemTime;

/// Lock-free, copyable sort key mirroring C# `PoolItem.CompareTo` ordering:
/// `(high_priority asc, fee_per_byte asc, network_fee asc, hash desc)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PriorityKey {
    pub high_priority: bool,
    pub fee_per_byte: i64,
    pub network_fee: i64,
    pub hash: UInt256,
}

impl PriorityKey {
    pub(crate) fn from_tx(tx: &Transaction) -> Self {
        Self::try_from_tx(tx).unwrap_or(Self {
            high_priority: tx
                .get_attribute(TransactionAttributeType::HighPriority)
                .is_some(),
            fee_per_byte: tx.fee_per_byte(),
            network_fee: tx.network_fee(),
            hash: UInt256::zero(),
        })
    }

    pub(crate) fn try_from_tx(tx: &Transaction) -> Option<Self> {
        Some(Self {
            high_priority: tx
                .get_attribute(TransactionAttributeType::HighPriority)
                .is_some(),
            fee_per_byte: tx.fee_per_byte(),
            network_fee: tx.network_fee(),
            hash: tx.try_hash().ok()?,
        })
    }
}

impl Ord for PriorityKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.high_priority
            .cmp(&other.high_priority)
            .then_with(|| self.fee_per_byte.cmp(&other.fee_per_byte))
            .then_with(|| self.network_fee.cmp(&other.network_fee))
            .then_with(|| other.hash.cmp(&self.hash))
    }
}

impl PartialOrd for PriorityKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A transaction held in the memory pool, wrapping it with bookkeeping
/// metadata. Mirrors the C# `Neo.Ledger.PoolItem`.
#[derive(Debug, Clone)]
pub struct PoolItem {
    /// The pooled transaction.
    pub transaction: Arc<Transaction>,
    /// Time at which the transaction was added to the pool.
    pub timestamp: SystemTime,
    /// Time of the last broadcast, used to decide when to rebroadcast.
    pub last_broadcast_timestamp: SystemTime,
    /// Cached priority key (immutable once a transaction enters the pool).
    pub(crate) priority: PriorityKey,
    /// Whether this transaction's state-independent witnesses already passed verification.
    pub(crate) state_independent_verified: bool,
}

impl PoolItem {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(tx: Transaction) -> Self {
        Self::new_with_verified(tx, false)
    }

    pub(crate) fn new_with_hash(
        tx: Transaction,
        hash: UInt256,
        state_independent_verified: bool,
    ) -> Self {
        let now = SystemTime::now();
        let priority = PriorityKey {
            high_priority: tx
                .get_attribute(TransactionAttributeType::HighPriority)
                .is_some(),
            fee_per_byte: tx.fee_per_byte(),
            network_fee: tx.network_fee(),
            hash,
        };
        Self {
            transaction: Arc::new(tx),
            timestamp: now,
            last_broadcast_timestamp: now,
            priority,
            state_independent_verified,
        }
    }

    pub(crate) fn new_verified(tx: Transaction) -> Self {
        Self::new_with_verified(tx, true)
    }

    fn new_with_verified(tx: Transaction, state_independent_verified: bool) -> Self {
        let now = SystemTime::now();
        let priority = PriorityKey::from_tx(&tx);
        Self {
            transaction: Arc::new(tx),
            timestamp: now,
            last_broadcast_timestamp: now,
            priority,
            state_independent_verified,
        }
    }

    /// Orders this item's transaction against another by high-priority flag,
    /// fee per byte, network fee, and finally descending hash.
    pub fn compare_to_transaction(&self, other_tx: &Transaction) -> Ordering {
        self.priority.cmp(&PriorityKey::from_tx(other_tx))
    }

    /// Orders this item against another pool item using the fee priority rules.
    pub fn compare_to(&self, other: &PoolItem) -> Ordering {
        self.priority.cmp(&other.priority)
    }
}

impl PartialEq for PoolItem {
    fn eq(&self, other: &Self) -> bool {
        self.priority.hash == other.priority.hash
    }
}

impl Eq for PoolItem {}

impl PartialOrd for PoolItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PoolItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.compare_to(other)
    }
}

#[cfg(test)]
mod tests {
    use super::PoolItem;
    use neo_protocol::payloads::{Transaction, TransactionAttribute, Witness};
    use neo_vm::OpCode;
    use std::cmp::Ordering;

    fn make_transaction(nonce: u32, network_fee: i64, high_priority: bool) -> Transaction {
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_network_fee(network_fee);
        tx.set_script(vec![OpCode::RET.byte()]);
        tx.set_witnesses(vec![Witness::empty()]);
        if high_priority {
            tx.set_attributes(vec![TransactionAttribute::high_priority()]);
        }
        tx
    }

    #[test]
    fn pool_item_compare_orders_by_fee() {
        let tx1 = make_transaction(1, 1, false);
        let tx2 = make_transaction(2, 2, false);

        let item1 = PoolItem::new(tx1);
        let item2 = PoolItem::new(tx2);

        assert_eq!(item1.compare_to(&item2), Ordering::Less);
        assert_eq!(item2.compare_to(&item1), Ordering::Greater);
    }

    #[test]
    fn pool_item_compare_respects_high_priority() {
        let low = PoolItem::new(make_transaction(3, 1, false));
        let high = PoolItem::new(make_transaction(4, 1, true));

        assert_eq!(low.compare_to(&high), Ordering::Less);
        assert_eq!(high.compare_to(&low), Ordering::Greater);
    }

    #[test]
    fn pool_item_compare_orders_by_hash_descending() {
        let tx1 = make_transaction(5, 1, false);
        let tx2 = make_transaction(6, 1, false);

        let item1 = PoolItem::new(tx1.clone());
        let item2 = PoolItem::new(tx2.clone());

        let expected = match tx1.hash().cmp(&tx2.hash()) {
            Ordering::Greater => Ordering::Less,
            Ordering::Less => Ordering::Greater,
            Ordering::Equal => Ordering::Equal,
        };

        assert_eq!(item1.compare_to(&item2), expected);
    }
}
