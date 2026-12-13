//! State proofs over the canonical state-service trie.
//!
//! Mirrors the proof methods of `Neo.Plugins.StateService.StatePlugin`
//! (`GetProof`, `VerifyProof`, `GetState`). A proof is served for one storage
//! key of one contract at one state root; the contract id is resolved
//! historically from the same trie, so a root that predates a redeployment is
//! answered with the id that was valid at that height.
//!
//! neo-rs never prunes trie nodes, so every persisted root stays provable and
//! the C# `FullState` restriction (old roots refused with `UnsupportedState`)
//! does not apply.
//!
//! The wire format lives in [`neo_cryptography::mpt_trie::StateProof`] so clients can
//! verify proofs without depending on this crate.

use std::fmt;
use std::sync::Arc;

use neo_cryptography::mpt_trie::{MptStoreSnapshot, StateProof, Trie, node_key};
use neo_native_contracts::NativeContract;
use neo_native_contracts::contract_management::ContractManagement;
use neo_primitives::{UInt160, UInt256};
use neo_storage::persistence::StoreCache;
use neo_storage::types::StorageKey;

use crate::commit_handlers::TrieNodeReader;

/// Storage prefix of a contract state entry under the ContractManagement
/// contract (C# `KeyBuilder(NativeContract.ContractManagement.Id, 8)`).
const CONTRACT_STATE_PREFIX: u8 = 8;

/// Failure of a state proof lookup or verification.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StateProofError {
    /// No trie is stored under the requested root hash.
    UnknownStateRoot,
    /// The root predates the contract or the script hash is unknown.
    UnknownContract,
    /// The contract has no value stored under the requested key.
    UnknownStorageItem,
    /// The requested storage key is longer than the trie allows.
    InvalidKey,
    /// The proof bytes are not a valid StateService proof.
    MalformedProof,
    /// The proof does not hash-link to the root or does not contain the key.
    InvalidProof,
    /// The trie could not be read.
    Storage(String),
}

impl StateProofError {
    fn storage(error: impl fmt::Display) -> Self {
        Self::Storage(error.to_string())
    }
}

impl fmt::Display for StateProofError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownStateRoot => write!(f, "unknown state root"),
            Self::UnknownContract => write!(f, "unknown contract"),
            Self::UnknownStorageItem => write!(f, "unknown storage item"),
            Self::InvalidKey => write!(f, "invalid storage key"),
            Self::MalformedProof => write!(f, "malformed state proof"),
            Self::InvalidProof => write!(f, "invalid state proof"),
            Self::Storage(message) => write!(f, "state trie read failed: {message}"),
        }
    }
}

impl std::error::Error for StateProofError {}

/// Builds a state proof for one storage key, encoded in the StateService wire
/// format (the payload `getproof` returns base64-encoded).
///
/// # Errors
///
/// Returns [`StateProofError::UnknownStateRoot`] when no trie is stored under
/// `root_hash`, [`StateProofError::UnknownContract`] when the root does not
/// know `script_hash`, [`StateProofError::UnknownStorageItem`] when the key is
/// absent and [`StateProofError::InvalidKey`] for an oversized key.
pub fn get_proof(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
) -> Result<Vec<u8>, StateProofError> {
    let mut trie = open_trie(store_cache, root_hash)?;
    let storage_key = resolve_storage_key_in_trie(&mut trie, script_hash, key)?;
    let nodes = trie
        .try_get_proof(&storage_key.to_array())
        .map_err(StateProofError::storage)?
        .ok_or(StateProofError::UnknownStorageItem)?;
    let nodes: Vec<Vec<u8>> = nodes.into_iter().collect();
    let proof = StateProof::new(storage_key.to_array(), nodes).map_err(StateProofError::storage)?;
    Ok(proof.encode())
}

/// Maximum number of key/value pairs returned by a single [`find_states`] query.
pub const MAX_FIND_STATES_RESULTS: usize = 100;

/// Paginated prefix-scan result returned by [`find_states`] (mirrors C# `FoundStates`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundStates {
    /// Matching storage `(key, value)` pairs with the 4-byte contract id prefix stripped.
    pub results: Vec<(Vec<u8>, Vec<u8>)>,
    /// Encoded [`StateProof`] for the first result when `results` is non-empty.
    pub first_proof: Option<Vec<u8>>,
    /// Encoded [`StateProof`] for the last result when `results.len() > 1`.
    pub last_proof: Option<Vec<u8>>,
    /// Whether additional entries existed beyond the requested page limit.
    pub truncated: bool,
}

/// Scans contract storage entries at `root_hash` matching `prefix`, optionally
/// resuming strictly after `from`, returning up to `count` entries (capped at
/// [`MAX_FIND_STATES_RESULTS`]) alongside first/last MPT state proofs.
///
/// # Errors
///
/// Returns [`StateProofError::InvalidKey`] when `prefix` or `from` exceeds the
/// trie key limit or when non-empty `from` does not start with `prefix`,
/// [`StateProofError::UnknownStateRoot`] when `root_hash` is absent, and
/// [`StateProofError::UnknownContract`] when `script_hash` was not deployed at
/// that root.
pub fn find_states(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    prefix: &[u8],
    from: &[u8],
    count: usize,
) -> Result<FoundStates, StateProofError> {
    if prefix.len().saturating_add(4) > neo_cryptography::mpt_trie::MAX_PROOF_KEY_BYTES
        || from.len().saturating_add(4) > neo_cryptography::mpt_trie::MAX_PROOF_KEY_BYTES
        || (!from.is_empty() && !from.starts_with(prefix))
    {
        return Err(StateProofError::InvalidKey);
    }

    let mut trie = open_trie(store_cache, root_hash)?;
    let prefix_key = resolve_storage_key_in_trie(&mut trie, script_hash, prefix)?.to_array();
    let contract_id_bytes: [u8; 4] = prefix_key[..4]
        .try_into()
        .map_err(|_| StateProofError::InvalidKey)?;
    let contract_id = i32::from_le_bytes(contract_id_bytes);
    let from_key = if from.is_empty() {
        None
    } else {
        Some(StorageKey::new(contract_id, from.to_vec()).to_array())
    };

    let limit = count.min(MAX_FIND_STATES_RESULTS);
    let mut entries = trie
        .find_limited(
            &prefix_key,
            from_key.as_deref(),
            Some(limit.saturating_add(1)),
        )
        .map_err(StateProofError::storage)?;
    let truncated = entries.len() > limit;
    entries.truncate(limit);

    let first_proof = if let Some(first) = entries.first() {
        let nodes = trie
            .try_get_proof(&first.key)
            .map_err(StateProofError::storage)?
            .ok_or(StateProofError::UnknownStorageItem)?;
        let proof = StateProof::new(first.key.clone(), nodes.into_iter().collect())
            .map_err(StateProofError::storage)?;
        Some(proof.encode())
    } else {
        None
    };

    let last_proof = if entries.len() > 1
        && let Some(last) = entries.last()
    {
        let nodes = trie
            .try_get_proof(&last.key)
            .map_err(StateProofError::storage)?
            .ok_or(StateProofError::UnknownStorageItem)?;
        let proof = StateProof::new(last.key.clone(), nodes.into_iter().collect())
            .map_err(StateProofError::storage)?;
        Some(proof.encode())
    } else {
        None
    };

    let results = entries
        .into_iter()
        .map(|entry| {
            let suffix = if entry.key.len() >= 4 {
                entry.key[4..].to_vec()
            } else {
                entry.key
            };
            (suffix, entry.value)
        })
        .collect();

    Ok(FoundStates {
        results,
        first_proof,
        last_proof,
        truncated,
    })
}

/// Reads one storage value straight from the trie at `root_hash` (the payload
/// `getstate` returns base64-encoded).
///
/// # Errors
///
/// Returns the same errors as [`get_proof`].
pub fn get_state(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
) -> Result<Vec<u8>, StateProofError> {
    let mut trie = open_trie(store_cache, root_hash)?;
    let storage_key = resolve_storage_key_in_trie(&mut trie, script_hash, key)?;
    trie.get(&storage_key.to_array())
        .map_err(StateProofError::storage)?
        .ok_or(StateProofError::UnknownStorageItem)
}

/// Verifies a StateService wire-format proof against `root_hash` and returns
/// the proven value (the payload `verifyproof` returns base64-encoded).
///
/// Verification is self-contained: it needs no store, only the proof nodes.
///
/// # Errors
///
/// Returns [`StateProofError::MalformedProof`] when the bytes do not decode
/// and [`StateProofError::InvalidProof`] when they do not prove a value under
/// `root_hash`.
pub fn verify_proof(root_hash: UInt256, proof: &[u8]) -> Result<Vec<u8>, StateProofError> {
    let decoded = StateProof::decode(proof).map_err(|_| StateProofError::MalformedProof)?;
    decoded
        .verify(root_hash)
        .map_err(|_| StateProofError::InvalidProof)
}

/// Opens the trie stored under `root_hash`, refusing a root this node has no
/// nodes for instead of failing later with an unresolved hash.
fn open_trie(
    store_cache: &StoreCache,
    root_hash: UInt256,
) -> Result<Trie<TrieNodeReader<'_>>, StateProofError> {
    let reader = TrieNodeReader::new(store_cache);
    if reader
        .try_get(&node_key(&root_hash))
        .map_err(StateProofError::storage)?
        .is_none()
    {
        return Err(StateProofError::UnknownStateRoot);
    }
    Ok(Trie::new(Arc::new(reader), Some(root_hash), true))
}

/// Resolves the contract id of `script_hash` inside an already-opened `trie`
/// and builds the trie key of the requested storage item.
fn resolve_storage_key_in_trie(
    trie: &mut Trie<TrieNodeReader<'_>>,
    script_hash: &UInt160,
    key: &[u8],
) -> Result<StorageKey, StateProofError> {
    // The 4-byte little-endian contract id precedes the key inside the trie,
    // so `contract_id (4) + key.len()` must fit within `MAX_PROOF_KEY_BYTES`.
    if key.len().saturating_add(4) > neo_cryptography::mpt_trie::MAX_PROOF_KEY_BYTES {
        return Err(StateProofError::InvalidKey);
    }
    let contract_key = StorageKey::create_with_uint160(
        ContractManagement::new().id(),
        CONTRACT_STATE_PREFIX,
        script_hash,
    );
    let contract_state = trie
        .get(&contract_key.to_array())
        .map_err(StateProofError::storage)?
        .ok_or(StateProofError::UnknownContract)?;
    let contract = ContractManagement::deserialize_contract_state(&contract_state)
        .map_err(StateProofError::storage)?;
    Ok(StorageKey::new(contract.id, key.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::mpt_trie::{MAX_PROOF_KEY_BYTES, MptError, Node};
    use neo_primitives::UInt160;
    use neo_smart_contract::{ContractState, NefFile, manifest::ContractManifest};
    use neo_storage::persistence::providers::memory_store::MemoryStore;
    use neo_storage::persistence::store::Store;
    use neo_vm::{BinarySerializer, ExecutionEngineLimits, OpCode};

    use crate::commit_handlers::TrieNodeStore;

    /// Id recorded for the deployed test contract.
    const TOKEN_ID: i32 = 7;
    /// Arbitrary storage prefix of the balance entry below.
    const BALANCE_PREFIX: u8 = 20;
    /// Balance value as a NEP-17 contract stores it (minimal signed integer).
    const BALANCE: &[u8] = &[0xd2, 0x04];

    fn token_hash() -> UInt160 {
        UInt160::from_bytes(&[0x42; 20]).expect("script hash")
    }

    fn balance_key() -> Vec<u8> {
        let owner = UInt160::zero();
        let mut key = vec![BALANCE_PREFIX];
        key.extend_from_slice(&owner.as_bytes());
        key
    }

    /// A deployed contract state plus one stored balance, laid out exactly as
    /// ContractManagement and a NEP-17 contract store them.
    fn entries() -> Vec<(Vec<u8>, Vec<u8>)> {
        let state = ContractState::new(
            TOKEN_ID,
            token_hash(),
            NefFile::new("neo-rs-test".to_string(), vec![OpCode::RET.byte()]),
            ContractManifest::new("proof-token".to_string()),
        );
        let contract = BinarySerializer::serialize_stack_value(
            &state.to_stack_value(),
            &ExecutionEngineLimits::default(),
        )
        .expect("serialize contract state");
        vec![
            // The trie key of a storage item is its contract id followed by the key.
            (
                StorageKey::new(
                    ContractManagement::new().id(),
                    ContractManagement::contract_storage_key(&token_hash()),
                )
                .to_array(),
                contract,
            ),
            (
                StorageKey::new(TOKEN_ID, balance_key()).to_array(),
                BALANCE.to_vec(),
            ),
        ]
    }

    /// Persists a trie holding `entries` into a memory store and returns a
    /// cache over that store together with the committed root.
    fn committed_cache(entries: Vec<(Vec<u8>, Vec<u8>)>) -> (StoreCache, UInt256) {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let cache = Arc::new(StoreCache::new(Arc::clone(&store)));
        let root = {
            let mut trie = Trie::new(
                Arc::new(TrieNodeStore {
                    store_cache: Arc::clone(&cache),
                }),
                None,
                true,
            );
            for (key, value) in entries {
                trie.put(&key, &value).expect("put");
            }
            trie.commit().expect("commit");
            trie.root_hash().expect("root")
        };
        let mut cache =
            Arc::try_unwrap(cache).unwrap_or_else(|_| panic!("trie kept its store arc"));
        cache.try_commit().expect("persist");
        (StoreCache::new(store), root)
    }

    fn proof_for(cache: &StoreCache, root: UInt256) -> Vec<u8> {
        get_proof(cache, root, &token_hash(), &balance_key()).expect("proof")
    }

    #[test]
    fn round_trip_through_persisted_store() {
        let (cache, root) = committed_cache(entries());

        let proof = proof_for(&cache, root);
        assert_eq!(verify_proof(root, &proof).expect("verify"), BALANCE);
        assert_eq!(
            get_state(&cache, root, &token_hash(), &balance_key()).expect("state"),
            BALANCE
        );

        let decoded = StateProof::decode(&proof).expect("decode");
        let mut expected_key = TOKEN_ID.to_le_bytes().to_vec();
        expected_key.extend_from_slice(&balance_key());
        assert_eq!(decoded.key, expected_key);
        assert!(decoded.nodes.len() >= 2, "path has a branch and a leaf");
    }

    #[test]
    fn proof_is_bound_to_its_root() {
        let (cache, root) = committed_cache(entries());
        let proof = proof_for(&cache, root);

        // The encoded proof is self-contained: a copy verifies without the store.
        assert_eq!(verify_proof(root, &proof.clone()).expect("verify"), BALANCE);
        assert_eq!(
            verify_proof(UInt256::from([0x11; 32]), &proof),
            Err(StateProofError::InvalidProof)
        );
    }

    #[test]
    fn unknown_root_contract_and_item_are_distinguished() {
        let (cache, root) = committed_cache(entries());
        let unknown_contract = UInt160::from_bytes(&[0x99; 20]).expect("hash");

        assert_eq!(
            get_proof(
                &cache,
                UInt256::from([0x11; 32]),
                &token_hash(),
                &balance_key()
            ),
            Err(StateProofError::UnknownStateRoot)
        );
        assert_eq!(
            get_state(&cache, UInt256::zero(), &token_hash(), &balance_key()),
            Err(StateProofError::UnknownStateRoot)
        );
        assert_eq!(
            get_proof(&cache, root, &unknown_contract, &balance_key()),
            Err(StateProofError::UnknownContract)
        );
        assert_eq!(
            get_state(&cache, root, &unknown_contract, &balance_key()),
            Err(StateProofError::UnknownContract)
        );
        assert_eq!(
            get_proof(&cache, root, &token_hash(), &[0x77; 20]),
            Err(StateProofError::UnknownStorageItem)
        );
        assert_eq!(
            get_state(&cache, root, &token_hash(), &[0x77; 20]),
            Err(StateProofError::UnknownStorageItem)
        );
    }

    #[test]
    fn oversize_key_is_rejected_before_touching_the_trie() {
        let (cache, root) = committed_cache(entries());
        let key = vec![0u8; MAX_PROOF_KEY_BYTES];
        assert_eq!(
            get_proof(&cache, root, &token_hash(), &key),
            Err(StateProofError::InvalidKey)
        );
        assert_eq!(
            get_state(&cache, root, &token_hash(), &key),
            Err(StateProofError::InvalidKey)
        );
    }

    #[test]
    fn malformed_and_tampered_proofs_are_rejected() {
        let (cache, root) = committed_cache(entries());
        let proof = proof_for(&cache, root);

        assert_eq!(
            verify_proof(root, &[]),
            Err(StateProofError::MalformedProof)
        );
        assert_eq!(
            verify_proof(root, &proof[..proof.len() - 1]),
            Err(StateProofError::MalformedProof)
        );
        let mut trailing = proof.clone();
        trailing.push(0);
        assert_eq!(
            verify_proof(root, &trailing),
            Err(StateProofError::MalformedProof)
        );

        let decoded = StateProof::decode(&proof).expect("decode");
        let mut nodes = decoded.nodes.clone();
        let leaf = nodes.last_mut().expect("leaf node");
        *leaf = Node::new_leaf(b"stolen".to_vec())
            .to_array_without_reference()
            .expect("leaf");
        let mut other_key = decoded.key.clone();
        other_key[4] ^= 0x01;
        let wrong_key = StateProof::new(other_key, decoded.nodes.clone())
            .expect("proof")
            .encode();
        let tampered = StateProof::new(decoded.key, nodes).expect("proof").encode();
        assert_eq!(
            verify_proof(root, &tampered),
            Err(StateProofError::InvalidProof)
        );
        assert_eq!(
            verify_proof(root, &wrong_key),
            Err(StateProofError::InvalidProof)
        );
    }

    #[test]
    fn errors_render_their_cause() {
        assert_eq!(
            StateProofError::UnknownContract.to_string(),
            "unknown contract"
        );
        assert_eq!(
            StateProofError::storage(MptError::key("k")).to_string(),
            "state trie read failed: key error: k"
        );
    }

    #[test]
    fn find_states_paginates_and_produces_verifiable_first_and_last_proofs() {
        let mut seed = entries();
        for suffix in [b"\x20a".as_slice(), b"\x20b", b"\x20c", b"\x21z"] {
            seed.push((
                StorageKey::new(TOKEN_ID, suffix.to_vec()).to_array(),
                vec![suffix[1]],
            ));
        }
        let (cache, root) = committed_cache(seed);

        let page1 = find_states(&cache, root, &token_hash(), &[0x20], &[], 2).expect("page1");
        assert!(page1.truncated);
        assert_eq!(page1.results.len(), 2);
        assert_eq!(page1.results[0], (b"\x20a".to_vec(), vec![b'a']));
        assert_eq!(page1.results[1], (b"\x20b".to_vec(), vec![b'b']));
        let first_proof = page1.first_proof.expect("first_proof");
        let last_proof = page1.last_proof.expect("last_proof");
        assert_eq!(
            verify_proof(root, &first_proof).expect("verify first"),
            vec![b'a']
        );
        assert_eq!(
            verify_proof(root, &last_proof).expect("verify last"),
            vec![b'b']
        );

        let page2 = find_states(&cache, root, &token_hash(), &[0x20], &page1.results[1].0, 2)
            .expect("page2");
        assert!(!page2.truncated);
        assert_eq!(page2.results, vec![(b"\x20c".to_vec(), vec![b'c'])]);
        assert!(page2.first_proof.is_some());
        assert!(page2.last_proof.is_none());

        assert_eq!(
            find_states(&cache, root, &token_hash(), &[0x20], &[0x21], 10),
            Err(StateProofError::InvalidKey)
        );
    }
}
