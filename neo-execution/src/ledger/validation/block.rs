use super::header::{verify_header, verify_header_with_cache};
use super::header_cache::HeaderCache;
use super::rules::{
    BlockValidationError, validate_block_size, validate_block_version, validate_transaction_count,
    validate_wire_transaction_count_raw,
};
use super::transaction::{
    SnapshotValidationCache, verify_transaction_state_independent_classified,
};
use super::transaction_context::TransactionVerificationContext;
use super::transaction_witness::StandardWitnessVerification;
use crate::{LedgerContract, TransactionPresence};
use neo_cryptography::MerkleTree;
use neo_primitives::{UInt256, VerifyResult};
use neo_protocol::payloads::{Block, Transaction};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::{PersistenceDataCache, StoreCache};
use rayon::prelude::*;
use std::collections::HashSet;

const PARALLEL_TX_HASH_THRESHOLD: usize = 512;
const PARALLEL_TX_VERIFY_THRESHOLD: usize = 8;

/// Checks that a block body is the one its header commits to, using the rules
/// C# `Block.Deserialize` enforces on the wire: supported version, at most
/// `ushort.MaxValue` transactions, no duplicate transaction hashes, and a
/// transaction merkle root equal to the header's (zero for an empty block).
///
/// Nothing here needs ledger state or executes a witness, so it is safe to run
/// on every ingress path, including trusted import where header verification
/// is skipped. Header signatures and witness execution live in
/// [`verify_header`] / [`verify_header_with_cache`]. The single-witness rule is
/// only observable on the execution representation; see
/// [`verify_execution_block_integrity`].
///
/// There is intentionally no byte-size bound: C# has none at acceptance. The
/// effective bounds are the transaction count above and whatever carried the
/// block (32 MiB for a P2P payload).
fn verify_body_parts(
    version: u32,
    expected_root: UInt256,
    transactions: &[Transaction],
) -> Result<(), BlockValidationError> {
    validate_block_version(version)?;
    validate_wire_transaction_count_raw(transactions.len())?;

    if transactions.is_empty() {
        let computed = UInt256::zero();
        if expected_root != computed {
            return Err(BlockValidationError::InvalidMerkleRoot {
                expected: expected_root,
                computed,
            });
        }
        return Ok(());
    }

    // Compute transaction hashes once (in parallel when large) instead of
    // re-hashing separately for the duplicate check and Merkle root verification.
    let tx_hashes = if transactions.len() >= PARALLEL_TX_HASH_THRESHOLD {
        transactions
            .par_iter()
            .map(Transaction::try_hash)
            .collect::<Result<Vec<_>, _>>()
    } else {
        transactions
            .iter()
            .map(Transaction::try_hash)
            .collect::<Result<Vec<_>, _>>()
    }
    .map_err(|_| BlockValidationError::DuplicateTransactions)?;

    if tx_hashes.len() <= 8 {
        for i in 1..tx_hashes.len() {
            if tx_hashes[..i].contains(&tx_hashes[i]) {
                return Err(BlockValidationError::DuplicateTransactions);
            }
        }
    } else {
        let mut seen: HashSet<UInt256> = HashSet::with_capacity(tx_hashes.len());
        for hash in &tx_hashes {
            if !seen.insert(*hash) {
                return Err(BlockValidationError::DuplicateTransactions);
            }
        }
    }

    let computed = MerkleTree::compute_root(&tx_hashes).unwrap_or_else(UInt256::zero);
    if computed != expected_root {
        return Err(BlockValidationError::InvalidMerkleRoot {
            expected: expected_root,
            computed,
        });
    }
    Ok(())
}

/// Verifies the structural and merkle integrity of a payload `Block`.
pub fn verify_block_integrity(block: &Block) -> Result<(), BlockValidationError> {
    verify_body_parts(
        block.header.version(),
        *block.header.merkle_root(),
        &block.transactions,
    )
}

/// Checks the integrity of a unified [`Block`] and returns a clone for
/// compatibility with callers that previously projected from an execution block.
///
/// The single header witness invariant is enforced structurally by [`Header`].
pub fn verify_execution_block_integrity(block: &Block) -> Result<Block, BlockValidationError> {
    verify_block_integrity(block)?;
    Ok(block.clone())
}

/// Consensus proposal policy: at most `MAX_TRANSACTIONS_PER_BLOCK` (512)
/// transactions and at most `MAX_BLOCK_SIZE` (2 MiB) serialized.
///
/// These mirror C# `ProtocolSettings.MaxTransactionsPerBlock` and the dBFT
/// plugin's `MaxBlockSize`, which bound what a consensus node will *propose* or
/// agree to sign. They are deliberately not part of block acceptance: a block
/// that carries a valid consensus witness is accepted by every C# node whatever
/// its size, so rejecting it here would stall this node on the chain everyone
/// else follows. Apply this only when building or validating a proposal; use
/// [`verify_block_integrity`] for acceptance.
pub fn verify_block_proposal_policy(block: &Block) -> Result<(), BlockValidationError> {
    validate_transaction_count(block)?;
    validate_block_size(block)
}

/// Block acceptance: body integrity and full header verification against ledger
/// state, matching Neo C# v3.11.6 `Block.Verify`. Transaction admission runs
/// separately via [`verify_block_transactions`] for consensus proposals. See
/// [`verify_block_proposal_policy`] for the separate proposal limits.
pub fn verify_block(block: &Block, settings: &ProtocolSettings, store_cache: &StoreCache) -> bool {
    verify_block_integrity(block).is_ok() && verify_header(&block.header, settings, store_cache)
}

/// [`verify_block`] with the parent resolved through the header cache.
pub fn verify_block_with_cache(
    block: &Block,
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
    header_cache: &HeaderCache,
) -> bool {
    verify_block_integrity(block).is_ok()
        && verify_header_with_cache(&block.header, settings, store_cache, header_cache)
}

/// Verifies all transactions in a block against `snapshot`, running pure
/// state-independent script and ECDSA witness checks in parallel and then
/// applying ordered state-dependent checks through a shared
/// [`SnapshotValidationCache`] and [`TransactionVerificationContext`].
///
/// Returns `Ok(())` when every transaction passes, or `Err((index, result))`
/// for the first failing transaction in block order.
pub fn verify_block_transactions(
    transactions: &[Transaction],
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
) -> Result<(), (usize, VerifyResult)> {
    if transactions.is_empty() {
        return Ok(());
    }

    let mut cache = SnapshotValidationCache::try_new(snapshot, settings)
        .map_err(|_| (0, neo_primitives::VerifyResult::Invalid))?;
    let (ledger_current_index, max_traceable_blocks) = cache.presence_params();
    let parallel = transactions.len() >= PARALLEL_TX_VERIFY_THRESHOLD;
    let independent: Vec<(
        Result<Vec<StandardWitnessVerification>, VerifyResult>,
        Option<TransactionPresence>,
        Option<VerifyResult>,
    )> = if parallel {
        transactions
            .par_iter()
            .map(|tx| {
                let independent = verify_transaction_state_independent_classified(tx, settings);
                // Presence is a pure snapshot lookup; compute it alongside the
                // heavy witness check and consume it at its original position in the
                // ordered state-dependent pass. Skip when the independent check
                // already failed because the result will not be consulted. A hash
                // failure leaves it unprefetched so the ordered pass reports Invalid.
                // Ledger decode errors fail closed as Invalid (never as Absent).
                let (presence, presence_err) = if independent.is_ok() {
                    match tx.try_hash() {
                        Ok(tx_hash) => {
                            match LedgerContract::new().check_transaction_presence_for_signers(
                                snapshot,
                                &tx_hash,
                                tx.signers().iter().map(|signer| &signer.account),
                                ledger_current_index,
                                max_traceable_blocks,
                            ) {
                                Ok(presence) => (Some(presence), None),
                                Err(_) => (None, Some(VerifyResult::Invalid)),
                            }
                        }
                        Err(_) => (None, None),
                    }
                } else {
                    (None, None)
                };
                (independent, presence, presence_err)
            })
            .collect()
    } else {
        transactions
            .iter()
            .map(|tx| {
                (
                    verify_transaction_state_independent_classified(tx, settings),
                    None,
                    None,
                )
            })
            .collect()
    };
    let mut vctx = TransactionVerificationContext::new();
    for (index, (tx, (ind, presence, presence_err))) in
        transactions.iter().zip(independent).enumerate()
    {
        let classified = ind.map_err(|result| (index, result))?;
        if let Some(err) = presence_err {
            return Err((index, err));
        }
        let prefetched_presence = if parallel { presence } else { None };
        let vr = cache.verify_state_dependent_with_classified(
            tx,
            settings,
            snapshot,
            Some(&vctx),
            &classified,
            prefetched_presence,
        );
        if vr != VerifyResult::Succeed {
            return Err((index, vr));
        }
        vctx.add_transaction(tx);
    }
    Ok(())
}

/// Calculates the total network fee paid by all transactions in `block`.
pub fn calculate_block_network_fee(block: &Block, _snapshot: &PersistenceDataCache) -> i64 {
    block
        .transactions
        .iter()
        .fold(0i64, |acc, tx| acc.saturating_add(tx.network_fee()))
}

#[cfg(test)]
mod tests {
    use super::super::rules::{BlockLike, MIN_TIMESTAMP_MS};
    use super::*;
    use neo_primitives::constants::{
        BLOCK_MAX_TX_WIRE_LIMIT, MAX_BLOCK_SIZE, MAX_TRANSACTIONS_PER_BLOCK,
    };
    use neo_protocol::payloads::{Header, Transaction};
    use neo_protocol::witness::Witness;
    use neo_storage::persistence::providers::memory_store::MemoryStore;
    use neo_storage::persistence::store::Store;
    use neo_vm::OpCode;
    use std::sync::Arc;

    /// Builds a header cache whose verified tip is the parent of the returned
    /// header. The parent's next-consensus script is a deterministic
    /// `PUSHT; RET` witness, so header 1 can be verified without real keys.
    fn header_with_cached_parent(merkle_root: UInt256) -> (HeaderCache, Header) {
        let deterministic_witness =
            Witness::new_with_scripts(Vec::new(), vec![OpCode::PUSHT.byte(), OpCode::RET.byte()]);
        let consensus = deterministic_witness.script_hash();

        let mut previous = Header::new();
        previous.set_version(0);
        previous.set_index(0);
        previous.set_timestamp(MIN_TIMESTAMP_MS + 1_000);
        previous.set_primary_index(0);
        previous.witness = deterministic_witness.clone();
        previous.set_next_consensus(consensus);
        let previous_hash = previous.hash();

        let mut header = Header::new();
        header.set_version(0);
        header.set_prev_hash(previous_hash);
        header.set_index(1);
        header.set_timestamp(MIN_TIMESTAMP_MS + 2_000);
        header.set_primary_index(0);
        header.witness = deterministic_witness;
        header.set_merkle_root(merkle_root);

        let header_cache = HeaderCache::new();
        header_cache.add(previous);
        (header_cache, header)
    }

    fn default_settings() -> ProtocolSettings {
        let mut settings = ProtocolSettings::default_settings();
        settings.validators_count = 7;
        settings
    }

    fn verify_with(header_cache: &HeaderCache, block: &Block) -> bool {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let store_cache = StoreCache::new_from_store(store, false);
        verify_block_with_cache(block, &default_settings(), &store_cache, header_cache)
    }

    /// Merkle root of a transaction list; the zero hash for an empty list, as
    /// in C# where an empty block carries `UInt256.Zero`.
    fn merkle_root_of(transactions: &[Transaction]) -> UInt256 {
        let hashes: Vec<UInt256> = transactions.iter().map(Transaction::hash).collect();
        MerkleTree::compute_root(&hashes).unwrap_or_else(UInt256::zero)
    }

    #[test]
    fn merkle_root_of_empty_transaction_list_is_zero() {
        assert_eq!(merkle_root_of(&[]), UInt256::zero());
        assert_ne!(merkle_root_of(&[Transaction::new()]), UInt256::zero());

        // An empty block built through the helper is body-consistent.
        let (header_cache, block) = verifiable_block(Vec::new());
        assert_eq!(verify_block_integrity(&block), Ok(()));
        assert!(verify_with(&header_cache, &block));
    }

    #[test]
    fn verify_block_integrity_accepts_empty_block_with_zero_merkle_root() {
        let (_, header) = header_with_cached_parent(UInt256::default());
        let block = Block {
            header,
            transactions: Vec::new(),
        };

        assert_eq!(verify_block_integrity(&block), Ok(()));
    }

    #[test]
    fn verify_block_integrity_rejects_non_zero_merkle_root_for_empty_block() {
        let root = UInt256::from([0xab; 32]);
        let (_, header) = header_with_cached_parent(root);
        let block = Block {
            header,
            transactions: Vec::new(),
        };

        assert_eq!(
            verify_block_integrity(&block),
            Err(BlockValidationError::InvalidMerkleRoot {
                expected: root,
                computed: UInt256::zero(),
            })
        );
    }

    #[test]
    fn verify_block_integrity_rejects_transactions_not_matching_merkle_root() {
        let root = UInt256::from([0xab; 32]);
        let transactions = vec![Transaction::new()];
        let computed = merkle_root_of(&transactions);
        let (_, header) = header_with_cached_parent(root);
        let block = Block {
            header,
            transactions,
        };

        assert_eq!(
            verify_block_integrity(&block),
            Err(BlockValidationError::InvalidMerkleRoot {
                expected: root,
                computed,
            })
        );
    }

    #[test]
    fn verify_block_integrity_rejects_duplicate_transactions() {
        let tx = Transaction::new();
        let transactions = vec![tx.clone(), tx];
        // The root matches the duplicated list, so only the duplicate rule
        // can reject this block.
        let (_, header) = header_with_cached_parent(merkle_root_of(&transactions));
        let block = Block {
            header,
            transactions,
        };
        assert!(block.verify_merkle_root());

        assert_eq!(
            verify_block_integrity(&block),
            Err(BlockValidationError::DuplicateTransactions)
        );
    }

    #[test]
    fn verify_block_integrity_rejects_unsupported_version() {
        let (_, mut header_v1) = header_with_cached_parent(UInt256::default());
        header_v1.set_version(1);
        let block_v1 = Block {
            header: header_v1,
            transactions: Vec::new(),
        };
        assert_eq!(verify_block_integrity(&block_v1), Ok(()));

        let (_, mut header) = header_with_cached_parent(UInt256::default());
        header.set_version(2);
        let block = Block {
            header,
            transactions: Vec::new(),
        };

        assert_eq!(
            verify_block_integrity(&block),
            Err(BlockValidationError::UnsupportedVersion { version: 2 })
        );
    }

    #[test]
    fn verify_execution_block_integrity_accepts_unified_single_witness_header() {
        let (_, header) = header_with_cached_parent(UInt256::default());
        let block = Block {
            header,
            transactions: Vec::new(),
        };
        assert!(verify_execution_block_integrity(&block).is_ok());
        assert!(verify_block_integrity(&block).is_ok());
    }

    #[test]
    fn verify_execution_block_integrity_checks_body_against_header() {
        let (_, header) = header_with_cached_parent(UInt256::default());
        let block = Block {
            header,
            transactions: vec![Transaction::new()],
        };

        assert!(matches!(
            verify_execution_block_integrity(&block),
            Err(BlockValidationError::InvalidMerkleRoot { .. })
        ));
    }

    #[test]
    fn verify_block_integrity_accepts_transactions_matching_merkle_root() {
        let transactions = vec![Transaction::new()];
        let (_, header) = header_with_cached_parent(merkle_root_of(&transactions));
        let block = Block {
            header,
            transactions,
        };

        assert_eq!(verify_block_integrity(&block), Ok(()));
    }

    fn distinct_transactions(count: usize, script_len: usize) -> Vec<Transaction> {
        (0..count)
            .map(|nonce| {
                let mut tx = Transaction::new();
                tx.set_nonce(u32::try_from(nonce).expect("nonce fits u32"));
                tx.set_script(vec![OpCode::NOP.byte(); script_len]);
                tx
            })
            .collect()
    }

    /// Builds a body-consistent block whose header verifies against the
    /// returned cache, so it exercises the full acceptance path.
    fn verifiable_block(transactions: Vec<Transaction>) -> (HeaderCache, Block) {
        let (header_cache, header) = header_with_cached_parent(merkle_root_of(&transactions));
        (
            header_cache,
            Block {
                header,
                transactions,
            },
        )
    }

    #[test]
    fn block_over_policy_transaction_count_is_accepted_but_fails_proposal_policy() {
        let count = MAX_TRANSACTIONS_PER_BLOCK + 1;
        let (header_cache, block) = verifiable_block(distinct_transactions(count, 1));

        assert_eq!(verify_block_integrity(&block), Ok(()));
        // C# v3.11.6 `Block.Verify` checks header + body integrity only and
        // ignores proposal count policy and mempool-style tx checks.
        assert!(verify_with(&header_cache, &block));
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let store_cache = StoreCache::new_from_store(store, false);
        assert!(
            verify_block_transactions(
                &block.transactions,
                &default_settings(),
                store_cache.data_cache(),
            )
            .is_err()
        );
        assert_eq!(
            verify_block_proposal_policy(&block),
            Err(BlockValidationError::TooManyTransactions {
                count,
                max_count: MAX_TRANSACTIONS_PER_BLOCK,
            })
        );
    }

    #[test]
    fn block_over_policy_size_is_accepted_but_fails_proposal_policy() {
        // 36 x ~60 KB scripts: over 2 MiB, well under the 512-transaction
        // policy count, so only the size limit can reject it.
        let (header_cache, block) = verifiable_block(distinct_transactions(36, 60_000));
        let size = BlockLike::size(&block);
        assert!(size > MAX_BLOCK_SIZE, "block size {size} must exceed 2 MiB");

        assert_eq!(verify_block_integrity(&block), Ok(()));
        // C# v3.11.6 `Block.Verify` checks header + body integrity only and
        // ignores proposal size policy and mempool-style tx checks.
        assert!(verify_with(&header_cache, &block));
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let store_cache = StoreCache::new_from_store(store, false);
        assert!(
            verify_block_transactions(
                &block.transactions,
                &default_settings(),
                store_cache.data_cache(),
            )
            .is_err()
        );
        assert_eq!(
            verify_block_proposal_policy(&block),
            Err(BlockValidationError::BlockTooLarge {
                size,
                max_size: MAX_BLOCK_SIZE,
            })
        );
    }

    #[test]
    fn block_within_policy_passes_proposal_policy() {
        let (_, block) = verifiable_block(distinct_transactions(MAX_TRANSACTIONS_PER_BLOCK, 1));
        assert_eq!(verify_block_proposal_policy(&block), Ok(()));
    }

    #[test]
    fn block_over_wire_transaction_count_is_rejected() {
        // 65,536 clones of one transaction: cheap to build, and the count rule
        // runs before the duplicate and merkle rules, so it is the one that
        // must fire. The exact 65,535 boundary is covered on
        // `validate_wire_transaction_count_raw`.
        let count = BLOCK_MAX_TX_WIRE_LIMIT + 1;
        let (_, header) = header_with_cached_parent(UInt256::default());
        let block = Block {
            header,
            transactions: vec![Transaction::new(); count],
        };

        assert_eq!(
            verify_block_integrity(&block),
            Err(BlockValidationError::TooManyTransactions {
                count,
                max_count: BLOCK_MAX_TX_WIRE_LIMIT,
            })
        );
    }

    #[test]
    fn verify_block_with_cache_accepts_empty_block_with_zero_merkle_root() {
        let (header_cache, header) = header_with_cached_parent(UInt256::default());
        let block = Block {
            header,
            transactions: Vec::new(),
        };

        assert!(verify_with(&header_cache, &block));
    }

    #[test]
    fn verify_block_with_cache_rejects_transactions_not_matching_merkle_root() {
        let (header_cache, header) = header_with_cached_parent(UInt256::from([0xab; 32]));
        // Header witness is genuine, but the transaction list is not the one the
        // merkle root commits to: a peer must not be able to swap it in.
        let block = Block {
            header,
            transactions: vec![Transaction::new()],
        };

        assert!(!verify_with(&header_cache, &block));
    }

    #[test]
    fn verify_block_with_cache_rejects_duplicate_transactions() {
        let tx = Transaction::new();
        let transactions = vec![tx.clone(), tx];
        let root = merkle_root_of(&transactions);
        let (header_cache, header) = header_with_cached_parent(root);
        let block = Block {
            header,
            transactions,
        };

        assert!(!verify_with(&header_cache, &block));
    }

    #[test]
    fn verify_block_with_cache_accepts_valid_header_and_merkle_root() {
        let transactions = vec![Transaction::new()];
        let root = merkle_root_of(&transactions);
        let (header_cache, header) = header_with_cached_parent(root);
        let block = Block {
            header,
            transactions,
        };

        assert_eq!(verify_block_integrity(&block), Ok(()));
        assert!(verify_with(&header_cache, &block));
    }

    #[test]
    fn verify_block_transactions_rejects_unsigned_transaction() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let store_cache = StoreCache::new_from_store(store, false);
        let result = verify_block_transactions(
            &[Transaction::new()],
            &default_settings(),
            store_cache.data_cache(),
        );
        assert!(
            result.is_err(),
            "unsigned Transaction::new() must fail block transaction verification"
        );
    }

    #[test]
    fn verify_block_transactions_accepts_empty_transaction_list() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let store_cache = StoreCache::new_from_store(store, false);
        assert_eq!(
            verify_block_transactions(&[], &default_settings(), store_cache.data_cache()),
            Ok(())
        );
    }

    #[test]
    fn verify_block_integrity_parallel_batch_validates_duplicates_and_merkle_root() {
        let transactions: Vec<Transaction> = (0..24u32)
            .map(|nonce| {
                let mut tx = Transaction::new();
                tx.set_nonce(nonce);
                tx
            })
            .collect();
        let root = merkle_root_of(&transactions);
        let (_, header) = header_with_cached_parent(root);
        let valid_block = Block {
            header: header.clone(),
            transactions: transactions.clone(),
        };
        assert_eq!(verify_block_integrity(&valid_block), Ok(()));

        let mut dup_transactions = transactions.clone();
        dup_transactions[20] = dup_transactions[5].clone();
        let (_, dup_header) = header_with_cached_parent(merkle_root_of(&dup_transactions));
        let dup_block = Block {
            header: dup_header,
            transactions: dup_transactions,
        };
        assert_eq!(
            verify_block_integrity(&dup_block),
            Err(BlockValidationError::DuplicateTransactions)
        );

        let wrong_root = UInt256::from([0xcd; 32]);
        let (_, bad_header) = header_with_cached_parent(wrong_root);
        let bad_block = Block {
            header: bad_header,
            transactions,
        };
        assert_eq!(
            verify_block_integrity(&bad_block),
            Err(BlockValidationError::InvalidMerkleRoot {
                expected: wrong_root,
                computed: root,
            })
        );
    }
}
