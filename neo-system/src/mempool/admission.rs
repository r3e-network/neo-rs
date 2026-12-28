//! Admission gates that sit between a relayed transaction and the pool.
//!
//! A transaction is only worth pooling if the chain has not already settled it.
//! [`admit_transaction`] therefore runs the three ledger-facing gates before
//! handing the transaction to [`MemoryPool::try_add`], which owns the
//! pool-internal policy (structure, fees, pool conflicts, capacity):
//!
//! 1. **membership** — the pool already holds the hash;
//! 2. **persistence** — the chain already committed the hash;
//! 3. **conflicts** — a persisted transaction signed by one of the same signers
//!    is still inside the traceable window and claims the hash.
//!
//! Both chain gates are *fail-closed*: when the chain cannot be read, the
//! transaction is reported [`VerifyResult::Invalid`] rather than admitted on
//! unverified state.
//!
//! The chain state the gates read is reached through [`AdmissionChainPort`], so
//! this module names no store, actor or system type: the node host implements
//! the port over whatever snapshot it holds and gets a verdict back.
//!
//! [`admit_transaction`] additionally reports every verdict to the pool's
//! admission observer ([`MemoryPool::set_admission_verdict`]).
//! [`admit_transaction_unobserved`] is the same gate set for callers that
//! replay transactions the node already trusts (block-sourced fills), where a
//! refusal is housekeeping and not a signal about a peer.

use crate::mempool::memory_pool::MemoryPool;
use neo_primitives::{UInt160, UInt256, VerifyResult};
use neo_protocol::payloads::Transaction;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use std::fmt;

/// Result alias for an [`AdmissionChainPort`] query.
pub type ChainQueryResult<T> = Result<T, ChainQueryError>;

/// Which chain question failed, so an operator can tell a store fault from a
/// policy-read fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainQuery {
    /// "Is this transaction already committed?"
    TransactionExistence,
    /// "Does a committed transaction conflict with this one?"
    ConflictExistence,
}

impl fmt::Display for ChainQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ChainQuery::TransactionExistence => "transaction existence",
            ChainQuery::ConflictExistence => "conflict existence",
        })
    }
}

/// A chain query the node host could not answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainQueryError {
    query: ChainQuery,
    message: String,
}

impl ChainQueryError {
    /// Creates a query failure for `query` from the port's own message.
    #[must_use]
    pub fn new(query: ChainQuery, message: impl Into<String>) -> Self {
        Self {
            query,
            message: message.into(),
        }
    }

    /// Returns the chain question that failed.
    #[must_use]
    pub fn query(&self) -> ChainQuery {
        self.query
    }

    /// Returns the port-owned failure message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ChainQueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} query failed: {}", self.query, self.message)
    }
}

impl std::error::Error for ChainQueryError {}

/// The persisted chain state mempool admission reads.
///
/// Implemented by the party that holds the store snapshot (the node's system
/// context); [`admit_transaction`] never sees a concrete store. Every method is
/// a narrow question — the port decides nothing.
pub trait AdmissionChainPort {
    /// The snapshot state-dependent verification and insertion must read.
    ///
    /// It is the same snapshot the queries below answer from, so a transaction
    /// cannot be admitted against one view of the chain and verified against
    /// another.
    fn snapshot(&self) -> &PersistenceDataCache;

    /// Height of the persisted chain tip, used for diagnostics.
    fn chain_height(&self) -> u32;

    /// Returns whether `hash` is already committed to the persisted chain.
    fn contains_transaction(&self, hash: &UInt256) -> ChainQueryResult<bool>;

    /// Returns the traceable window used for persisted conflict lookups.
    fn max_traceable_blocks(&self) -> u32;

    /// Returns whether `hash` conflicts with a persisted transaction signed by
    /// one of `signers` inside `max_traceable_blocks`.
    fn contains_conflict_hash(
        &self,
        hash: &UInt256,
        signers: &[UInt160],
        max_traceable_blocks: u32,
    ) -> ChainQueryResult<bool>;

    /// Combined single-read transaction-existence and conflict-stub check over
    /// `self.snapshot()`. Backends whose `snapshot()` is authoritative can
    /// override this to perform one base lookup instead of three.
    fn check_transaction_presence_fast(
        &self,
        _hash: &UInt256,
        _signers: &[UInt160],
    ) -> Option<ChainQueryResult<neo_execution::TransactionPresence>> {
        None
    }
}

/// Admits `transaction` into `pool`, returning the verdict, and reports the
/// verdict to the pool's admission observer when one is installed.
///
/// The observer cannot change the verdict. It runs before the caller releases
/// the pool lock, so it must stay cheap and must not lock the pool itself;
/// [`admit_transaction_unobserved`] skips it entirely.
#[must_use]
pub fn admit_transaction(
    pool: &mut MemoryPool,
    transaction: &Transaction,
    chain: &dyn AdmissionChainPort,
    settings: &ProtocolSettings,
) -> VerifyResult {
    let (verdict, sender_verified) =
        admit_transaction_inner(pool, transaction, chain, settings, false, None, false);
    pool.observe_admission(transaction, verdict, sender_verified);
    verdict
}

/// Admits a transaction that already passed state-independent verification in
/// [`crate::mempool::TransactionRouter`], reporting the verdict to the admission observer.
#[must_use]
pub fn admit_preverified_transaction(
    pool: &mut MemoryPool,
    transaction: &Transaction,
    chain: &dyn AdmissionChainPort,
    settings: &ProtocolSettings,
) -> VerifyResult {
    admit_preverified_classified(pool, transaction, chain, settings, None)
}

/// Admits a preverified transaction carrying pre-classified standard witnesses
/// from [`crate::mempool::TransactionRouter`], avoiding duplicate witness parsing.
#[must_use]
pub fn admit_preverified_classified(
    pool: &mut MemoryPool,
    transaction: &Transaction,
    chain: &dyn AdmissionChainPort,
    settings: &ProtocolSettings,
    classified: Option<&[neo_execution::ledger::StandardWitnessVerification]>,
) -> VerifyResult {
    let (verdict, sender_verified) =
        admit_transaction_inner(pool, transaction, chain, settings, true, classified, false);
    pool.observe_admission(transaction, verdict, sender_verified);
    verdict
}

pub(crate) fn admit_transaction_checked(
    pool: &mut MemoryPool,
    transaction: &Transaction,
    chain: &dyn AdmissionChainPort,
    settings: &ProtocolSettings,
    preverified: bool,
    classified: Option<&[neo_execution::ledger::StandardWitnessVerification]>,
    firewall_checked: bool,
) -> VerifyResult {
    let (verdict, sender_verified) = admit_transaction_inner(
        pool,
        transaction,
        chain,
        settings,
        preverified,
        classified,
        firewall_checked,
    );
    pool.observe_admission(transaction, verdict, sender_verified);
    verdict
}

/// Admits `transaction` into `pool`, returning the verdict, without notifying
/// the pool's admission observer.
///
/// [`VerifyResult::Succeed`] means the transaction is in the verified set. Any
/// other verdict means it is not, and the verdict names the gate that refused it
/// or the pool check [`MemoryPool::try_add`] reported.
///
/// # Fail-closed chain reads
///
/// A transaction whose hash cannot be computed is [`VerifyResult::Invalid`], and
/// so is one whose chain gates cannot be answered: a chain the node cannot read
/// is not evidence that the chain accepted the transaction.
#[must_use]
pub fn admit_transaction_unobserved(
    pool: &mut MemoryPool,
    transaction: &Transaction,
    chain: &dyn AdmissionChainPort,
    settings: &ProtocolSettings,
) -> VerifyResult {
    admit_transaction_inner(pool, transaction, chain, settings, false, None, false).0
}

/// Unobserved counterpart of [`admit_preverified_transaction`].
#[must_use]
pub fn admit_preverified_transaction_unobserved(
    pool: &mut MemoryPool,
    transaction: &Transaction,
    chain: &dyn AdmissionChainPort,
    settings: &ProtocolSettings,
) -> VerifyResult {
    admit_transaction_inner(pool, transaction, chain, settings, true, None, false).0
}

fn admit_transaction_inner(
    pool: &mut MemoryPool,
    transaction: &Transaction,
    chain: &dyn AdmissionChainPort,
    settings: &ProtocolSettings,
    preverified: bool,
    classified: Option<&[neo_execution::ledger::StandardWitnessVerification]>,
    firewall_checked: bool,
) -> (VerifyResult, bool) {
    let sender_auth = classified.and_then(|items| items.first()).is_some_and(|k| {
        matches!(
            k,
            neo_execution::ledger::StandardWitnessVerification::Signature
                | neo_execution::ledger::StandardWitnessVerification::MultiSignature(_)
        )
    });
    let hash = match transaction.try_hash() {
        Ok(hash) => hash,
        Err(error) => {
            tracing::warn!(
                target: "neo::mempool",
                error = %error,
                "transaction hash computation failed before mempool admission"
            );
            return (VerifyResult::Invalid, false);
        }
    };

    if pool.contains_key(&hash) {
        return (VerifyResult::AlreadyInPool, sender_auth);
    }

    let tx_signers = transaction.signers();
    let mut stack_signers = [UInt160::zero(); 4];
    let heap_signers: Vec<UInt160>;
    let signers: &[UInt160] = if tx_signers.len() <= stack_signers.len() {
        for (dst, signer) in stack_signers.iter_mut().zip(tx_signers.iter()) {
            *dst = signer.account;
        }
        &stack_signers[..tx_signers.len()]
    } else {
        heap_signers = tx_signers.iter().map(|signer| signer.account).collect();
        &heap_signers
    };

    let prefetched_presence =
        if let Some(presence_res) = chain.check_transaction_presence_fast(&hash, signers) {
            match presence_res {
                Ok(neo_execution::TransactionPresence::Absent) => {
                    Some(neo_execution::TransactionPresence::Absent)
                }
                Ok(neo_execution::TransactionPresence::Exists) => {
                    tracing::debug!(
                        target: "neo::mempool",
                        %hash,
                        height = chain.chain_height(),
                        "refusing to pool a transaction the chain already committed"
                    );
                    return (VerifyResult::AlreadyExists, sender_auth);
                }
                Ok(neo_execution::TransactionPresence::Conflicts) => {
                    tracing::debug!(
                        target: "neo::mempool",
                        %hash,
                        height = chain.chain_height(),
                        "refusing to pool a transaction that conflicts with persisted state"
                    );
                    return (VerifyResult::HasConflicts, sender_auth);
                }
                Err(error) => {
                    tracing::warn!(
                        target: "neo::mempool",
                        %error,
                        %hash,
                        "chain presence query failed; refusing admission (fail-closed)"
                    );
                    return (VerifyResult::Invalid, false);
                }
            }
        } else {
            match chain.contains_transaction(&hash) {
                Ok(true) => {
                    tracing::debug!(
                        target: "neo::mempool",
                        %hash,
                        height = chain.chain_height(),
                        "refusing to pool a transaction the chain already committed"
                    );
                    return (VerifyResult::AlreadyExists, sender_auth);
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(
                        target: "neo::mempool",
                        %error,
                        %hash,
                        "chain transaction-existence query failed; refusing admission (fail-closed)"
                    );
                    return (VerifyResult::Invalid, false);
                }
            }

            if !signers.is_empty() {
                let max_traceable_blocks = chain.max_traceable_blocks();
                match chain.contains_conflict_hash(&hash, signers, max_traceable_blocks) {
                    Ok(true) => {
                        tracing::debug!(
                            target: "neo::mempool",
                            %hash,
                            height = chain.chain_height(),
                            max_traceable_blocks,
                            "refusing to pool a transaction that conflicts with persisted state"
                        );
                        return (VerifyResult::HasConflicts, sender_auth);
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(
                            target: "neo::mempool",
                            %error,
                            %hash,
                            "chain conflict query failed; refusing admission (fail-closed)"
                        );
                        return (VerifyResult::Invalid, false);
                    }
                }
            }
            None
        };

    pool.try_add_admitted(
        transaction.clone(),
        chain.snapshot(),
        settings,
        preverified,
        prefetched_presence,
        classified,
        firewall_checked,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "quarantine")]
    use crate::mempool::memory_pool::QuarantineConfig;
    use neo_execution::AccountState;
    use neo_execution::fungible_token::PREFIX_ACCOUNT;
    use neo_execution::gas_token::GasToken;
    use neo_execution::native_contract::NativeContract;
    use neo_primitives::WitnessScope;
    use neo_protocol::get_sign_data_vec;
    use neo_protocol::payloads::{Signer, Witness};
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::{BinarySerializer, ExecutionEngineLimits, OpCode};
    use neo_wallets::KeyPair;
    use num_bigint::BigInt;
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    /// Chain port stub whose answers the test dictates.
    struct FakeChain {
        snapshot: PersistenceDataCache,
        height: u32,
        max_traceable_blocks: u32,
        committed: HashSet<UInt256>,
        conflicting: HashSet<UInt256>,
        fail: Option<ChainQuery>,
        seen_conflict_signers: RefCell<Vec<UInt160>>,
    }

    impl FakeChain {
        fn new(snapshot: PersistenceDataCache) -> Self {
            Self {
                snapshot,
                height: 1,
                max_traceable_blocks: 2_100_000,
                committed: HashSet::new(),
                conflicting: HashSet::new(),
                fail: None,
                seen_conflict_signers: RefCell::new(Vec::new()),
            }
        }
    }

    impl AdmissionChainPort for FakeChain {
        fn snapshot(&self) -> &PersistenceDataCache {
            &self.snapshot
        }

        fn chain_height(&self) -> u32 {
            self.height
        }

        fn contains_transaction(&self, hash: &UInt256) -> ChainQueryResult<bool> {
            if self.fail == Some(ChainQuery::TransactionExistence) {
                return Err(ChainQueryError::new(
                    ChainQuery::TransactionExistence,
                    "injected existence failure",
                ));
            }
            Ok(self.committed.contains(hash))
        }

        fn max_traceable_blocks(&self) -> u32 {
            self.max_traceable_blocks
        }

        fn contains_conflict_hash(
            &self,
            hash: &UInt256,
            signers: &[UInt160],
            _max_traceable_blocks: u32,
        ) -> ChainQueryResult<bool> {
            if self.fail == Some(ChainQuery::ConflictExistence) {
                return Err(ChainQueryError::new(
                    ChainQuery::ConflictExistence,
                    "injected conflict failure",
                ));
            }
            *self.seen_conflict_signers.borrow_mut() = signers.to_vec();
            Ok(self.conflicting.contains(hash))
        }
    }

    fn funded_snapshot(account: UInt160, amount: i64) -> PersistenceDataCache {
        let snapshot = PersistenceDataCache::new(false);
        let key = StorageKey::create_with_uint160(GasToken::new().id(), PREFIX_ACCOUNT, &account);
        let state = AccountState::with_balance(BigInt::from(amount));
        let bytes = BinarySerializer::serialize_stack_value(
            &state.to_stack_value(),
            &ExecutionEngineLimits::default(),
        )
        .expect("serialize account state");
        snapshot.update(key, StorageItem::from_bytes(bytes));
        snapshot
    }

    struct Fixture {
        settings: ProtocolSettings,
        pool: MemoryPool,
        private_key: [u8; 32],
        account: UInt160,
        chain: FakeChain,
    }

    fn fixture() -> Fixture {
        let settings = ProtocolSettings::default();
        let pool = MemoryPool::new(&settings);
        let private_key = [7u8; 32];
        let keypair = KeyPair::from_private_key(&private_key).expect("keypair");
        let account = keypair.get_script_hash();
        let chain = FakeChain::new(funded_snapshot(account, 50_0000_0000));
        Fixture {
            settings,
            pool,
            private_key,
            account,
            chain,
        }
    }

    fn signed_transaction(settings: &ProtocolSettings, private_key: [u8; 32]) -> Transaction {
        signed_transaction_with_system_fee(settings, private_key, 30)
    }

    /// Same shape as [`signed_transaction`]; `system_fee` keeps hashes distinct.
    fn signed_transaction_with_system_fee(
        settings: &ProtocolSettings,
        private_key: [u8; 32],
        system_fee: i64,
    ) -> Transaction {
        let keypair = KeyPair::from_private_key(&private_key).expect("keypair");
        let mut tx = Transaction::new();
        tx.set_network_fee(1_0000_0000);
        tx.set_system_fee(system_fee);
        tx.set_valid_until_block(100);
        tx.set_script(vec![OpCode::PUSH1.byte()]);
        tx.set_signers(vec![Signer::new(
            keypair.get_script_hash(),
            WitnessScope::GLOBAL,
        )]);
        tx.set_attributes(Vec::new());

        let sign_data = get_sign_data_vec(&tx, settings.network).expect("sign data");
        let signature = keypair.sign(&sign_data).expect("sign");
        let mut invocation = Vec::with_capacity(signature.len() + 2);
        invocation.push(OpCode::PUSHDATA1.byte());
        invocation.push(signature.len() as u8);
        invocation.extend_from_slice(&signature);
        tx.set_witnesses(vec![Witness::new_with_scripts(
            invocation,
            keypair.get_verification_script(),
        )]);
        tx
    }

    #[test]
    fn admit_inserts_an_uncommitted_unconflicting_transaction() {
        let Fixture {
            settings,
            mut pool,
            private_key,
            account,
            chain,
        } = fixture();
        let tx = signed_transaction(&settings, private_key);

        assert_eq!(
            admit_transaction(&mut pool, &tx, &chain, &settings),
            VerifyResult::Succeed
        );
        assert!(pool.contains_key(&tx.hash()));
        // The conflict gate asked with the transaction's signers.
        assert_eq!(*chain.seen_conflict_signers.borrow(), vec![account]);
    }

    #[test]
    fn iara_system_fee_limit_matches_ledger_and_pool_at_next_block_height() {
        use neo_execution::application_engine::MAX_GAS;
        use neo_execution::ledger::{SnapshotValidationCache, verify_transaction_state_dependent};
        use neo_execution::{LedgerContract, PolicyContract};
        use neo_primitives::Hardfork;
        use neo_storage::persistence::{Store, StoreCache, providers::MemoryStore};

        let Fixture {
            mut settings,
            private_key,
            account,
            ..
        } = fixture();
        // Iara is controlled by Policy, even if a local config entry disagrees.
        settings.hardforks.insert(Hardfork::HfIara, 0);
        let store = MemoryStore::new();
        let mut seed = StoreCache::new_from_snapshot(store.snapshot());
        let (key, balance) = GasToken::encode_account_entry_i128(&account, i128::from(MAX_GAS) * 2);
        seed.add(key, balance);
        seed.add(
            StorageKey::from_prefix_and_suffix(
                PolicyContract::ID,
                PolicyContract::PREFIX_HARDFORK,
                Hardfork::HfIara.raw_name().as_bytes(),
            ),
            StorageItem::from_bytes(vec![10]),
        );
        seed.try_commit().unwrap();
        for current in [8, 9, 10, 100] {
            let mut writer = StoreCache::new_from_snapshot(store.snapshot());
            let (key, value) = LedgerContract::new()
                .encode_current_block_entry(&UInt256::zero(), current)
                .unwrap();
            writer.data_cache().update(key, value);
            writer.try_commit().unwrap();
            let view = StoreCache::new_from_snapshot(store.snapshot());
            let snapshot = view.data_cache();
            assert!(snapshot.immutable_backing_view().is_some());
            let mut cached = SnapshotValidationCache::try_new(snapshot, &settings).unwrap();
            for fee in [MAX_GAS - 1, MAX_GAS, MAX_GAS + 1] {
                let tx = signed_transaction_with_system_fee(&settings, private_key, fee);
                let expected = if fee > MAX_GAS && current + 1 >= 10 {
                    VerifyResult::Invalid
                } else if current >= tx.valid_until_block() {
                    VerifyResult::Expired
                } else {
                    VerifyResult::Succeed
                };
                let direct =
                    verify_transaction_state_dependent(&tx, &settings, snapshot, None, &[]);
                let batch = cached.verify_state_dependent_refs(&tx, &settings, snapshot, None, &[]);
                for floor in [10_000, 50_000] {
                    let mut pool = MemoryPool::new(&settings);
                    pool.set_ai_fee_floor_bps(floor);
                    let check = pool
                        .prepare_preflight(&tx)
                        .unwrap()
                        .verify(snapshot, &settings);
                    let admitted = pool.try_add(tx.clone(), snapshot, &settings);
                    assert_eq!(
                        [direct, batch, check, admitted],
                        [expected; 4],
                        "height {current}, fee {fee}, floor {floor}"
                    );
                }
            }
        }
    }

    #[test]
    fn preflight_freezes_pending_fees_and_does_not_run_admission_hooks() {
        let Fixture {
            settings,
            mut pool,
            private_key,
            account,
            ..
        } = fixture();
        let snapshot = funded_snapshot(account, 150_000_000);
        let first = signed_transaction(&settings, private_key);
        let next = signed_transaction_with_system_fee(&settings, private_key, 31);
        let before = pool.prepare_preflight(&next).unwrap();
        assert_eq!(
            pool.try_add(first, &snapshot, &settings),
            VerifyResult::Succeed
        );
        pool.new_transaction = Some(Box::new(|_, _| panic!("preflight must be read-only")));
        assert_eq!(before.verify(&snapshot, &settings), VerifyResult::Succeed);
        let after = pool.prepare_preflight(&next).unwrap();
        assert_eq!(
            after.verify(&snapshot, &settings),
            VerifyResult::InsufficientFunds
        );
        assert_eq!(pool.count(), 1);
        assert!(!pool.contains_key(&next.hash()));
    }

    #[test]
    fn preflight_agrees_with_sender_and_capacity_limits() {
        let Fixture {
            settings,
            mut pool,
            private_key,
            chain,
            ..
        } = fixture();
        let first = signed_transaction(&settings, private_key);
        let next = signed_transaction_with_system_fee(&settings, private_key, 31);
        pool.capacity = 0;
        let check = pool.prepare_preflight(&first).unwrap();
        assert_eq!(
            check.verify(chain.snapshot(), &settings),
            VerifyResult::OutOfMemory
        );
        assert_eq!(
            admit_transaction(&mut pool, &first, &chain, &settings),
            VerifyResult::OutOfMemory
        );
        pool.capacity = 2;
        pool.set_max_transactions_per_sender(Some(1));
        assert_eq!(
            admit_transaction(&mut pool, &first, &chain, &settings),
            VerifyResult::Succeed
        );
        assert_eq!(
            pool.prepare_preflight(&next).unwrap_err(),
            VerifyResult::PolicyFail
        );
        assert_eq!(
            admit_transaction(&mut pool, &next, &chain, &settings),
            VerifyResult::PolicyFail
        );
        assert_eq!(pool.count(), 1);
    }

    #[test]
    fn admit_rejects_a_transaction_the_pool_already_holds() {
        let Fixture {
            settings,
            mut pool,
            private_key,
            chain,
            ..
        } = fixture();
        let tx = signed_transaction(&settings, private_key);
        pool.try_add(tx.clone(), chain.snapshot(), &settings);

        assert_eq!(
            admit_transaction(&mut pool, &tx, &chain, &settings),
            VerifyResult::AlreadyInPool
        );
    }

    #[test]
    fn admit_rejects_a_transaction_the_chain_already_committed() {
        let Fixture {
            settings,
            mut pool,
            private_key,
            mut chain,
            ..
        } = fixture();
        let tx = signed_transaction(&settings, private_key);
        chain.committed.insert(tx.hash());

        assert_eq!(
            admit_transaction(&mut pool, &tx, &chain, &settings),
            VerifyResult::AlreadyExists
        );
        assert!(!pool.contains_key(&tx.hash()));
    }

    #[test]
    fn admit_rejects_a_transaction_conflicting_with_persisted_state() {
        let Fixture {
            settings,
            mut pool,
            private_key,
            mut chain,
            ..
        } = fixture();
        let tx = signed_transaction(&settings, private_key);
        chain.conflicting.insert(tx.hash());

        assert_eq!(
            admit_transaction(&mut pool, &tx, &chain, &settings),
            VerifyResult::HasConflicts
        );
        assert!(!pool.contains_key(&tx.hash()));
    }

    #[test]
    fn admit_fails_closed_when_the_existence_query_fails() {
        let Fixture {
            settings,
            mut pool,
            private_key,
            mut chain,
            ..
        } = fixture();
        let tx = signed_transaction(&settings, private_key);
        chain.fail = Some(ChainQuery::TransactionExistence);

        assert_eq!(
            admit_transaction(&mut pool, &tx, &chain, &settings),
            VerifyResult::Invalid
        );
        assert!(!pool.contains_key(&tx.hash()));
    }

    #[test]
    fn admit_fails_closed_when_the_conflict_query_fails() {
        let Fixture {
            settings,
            mut pool,
            private_key,
            mut chain,
            ..
        } = fixture();
        let tx = signed_transaction(&settings, private_key);
        chain.fail = Some(ChainQuery::ConflictExistence);

        assert_eq!(
            admit_transaction(&mut pool, &tx, &chain, &settings),
            VerifyResult::Invalid
        );
        assert!(!pool.contains_key(&tx.hash()));
    }

    #[test]
    fn admit_rejects_an_unhashable_transaction_before_any_chain_query() {
        let Fixture {
            settings,
            mut pool,
            private_key,
            chain,
            ..
        } = fixture();
        let mut tx = signed_transaction(&settings, private_key);
        tx.set_script(vec![OpCode::NOP.byte(); u16::MAX as usize + 1]);

        assert_eq!(
            admit_transaction(&mut pool, &tx, &chain, &settings),
            VerifyResult::Invalid
        );
        assert_eq!(*chain.seen_conflict_signers.borrow(), Vec::<UInt160>::new());
    }

    #[test]
    fn admit_reports_each_verdict_to_the_pool_observer() {
        let Fixture {
            settings,
            mut pool,
            private_key,
            mut chain,
            ..
        } = fixture();
        let tx = signed_transaction(&settings, private_key);
        chain.committed.insert(tx.hash());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        pool.set_admission_verdict(Some(Box::new(move |transaction, verdict, _auth| {
            recorder
                .lock()
                .expect("observer lock")
                .push((transaction.hash(), verdict));
        })));

        assert_eq!(
            admit_transaction_unobserved(&mut pool, &tx, &chain, &settings),
            VerifyResult::AlreadyExists
        );
        assert!(seen.lock().expect("observer lock").is_empty());

        assert_eq!(
            admit_transaction(&mut pool, &tx, &chain, &settings),
            VerifyResult::AlreadyExists
        );
        assert_eq!(
            *seen.lock().expect("observer lock"),
            vec![(tx.hash(), VerifyResult::AlreadyExists)]
        );

        pool.set_admission_verdict(None);
        let _ = admit_transaction(&mut pool, &tx, &chain, &settings);
        assert_eq!(seen.lock().expect("observer lock").len(), 1);
    }

    #[cfg(feature = "quarantine")]
    #[test]
    fn sender_quarantine_labels_only_that_senders_verified_transactions() {
        let now = 1_000;
        let Fixture {
            settings,
            mut pool,
            private_key,
            account,
            chain,
            ..
        } = fixture();
        pool.configure_quarantine(
            QuarantineConfig {
                automatic_enabled: true,
                ..QuarantineConfig::default()
            },
            now,
        )
        .expect("enable quarantine");
        let first = signed_transaction(&settings, private_key);
        let second = signed_transaction_with_system_fee(&settings, private_key, 31);
        for tx in [&first, &second] {
            assert_eq!(
                admit_transaction_unobserved(&mut pool, tx, &chain, &settings),
                VerifyResult::Succeed
            );
        }
        let outsider = KeyPair::from_private_key(&[9u8; 32])
            .expect("keypair")
            .get_script_hash();

        assert!(
            pool.quarantine_sender_transactions(
                &outsider,
                8,
                vec!["evidence-1".to_owned()],
                "sender admission burst",
                "rule-1",
                5_000,
                now,
            )
            .is_empty()
        );
        assert!(
            pool.quarantine_sender_transactions(
                &account,
                0,
                vec!["evidence-1".to_owned()],
                "sender admission burst",
                "rule-1",
                5_000,
                now,
            )
            .is_empty()
        );

        // The two tie on fee per byte and network fee, so the pool's hash
        // tie-break decides which of them the highest-priority-first pass takes.
        let labelled = pool.quarantine_sender_transactions(
            &account,
            8,
            vec!["evidence-1".to_owned()],
            "sender admission burst",
            "rule-1",
            5_000,
            now,
        );
        // The one-percent impact ceiling of a two-transaction pool allows one.
        assert_eq!(labelled.len(), 1);
        assert!(labelled[0] == first.hash() || labelled[0] == second.hash());
        assert!(pool.is_quarantined(&labelled[0], now));
        let other = if labelled[0] == first.hash() {
            &second
        } else {
            &first
        };
        assert!(!pool.is_quarantined(&other.hash(), now));
        assert_eq!(pool.verified_count(), 2);
    }

    #[test]
    fn test_nonstandard_witness_cannot_frame_sender() {
        let Fixture {
            settings,
            mut pool,
            chain,
            private_key,
            ..
        } = fixture();
        let mut tx = signed_transaction(&settings, private_key);
        tx.set_system_fee(10_000_000_000);
        tx.set_witnesses(vec![Witness::new()]);
        let observed = Arc::new(Mutex::new(Vec::new()));
        let rec = Arc::clone(&observed);
        pool.set_admission_verdict(Some(Box::new(move |_, verdict, sender_verified| {
            rec.lock()
                .expect("observer lock")
                .push((verdict, sender_verified));
        })));
        let non_std = [neo_execution::ledger::StandardWitnessVerification::NonStandard];
        let verdict =
            admit_preverified_classified(&mut pool, &tx, &chain, &settings, Some(&non_std));
        assert_ne!(verdict, VerifyResult::Succeed);
        let events = observed.lock().expect("observer lock");
        assert_eq!(events.len(), 1);
        assert!(
            !events[0].1,
            "non-standard witness must not mark sender verified"
        );
    }

    #[test]
    fn chain_query_error_display_names_the_failed_question() {
        let error = ChainQueryError::new(ChainQuery::ConflictExistence, "store offline");
        assert_eq!(
            error.to_string(),
            "conflict existence query failed: store offline"
        );
        assert_eq!(error.query(), ChainQuery::ConflictExistence);
        assert_eq!(error.message(), "store offline");
    }
}
