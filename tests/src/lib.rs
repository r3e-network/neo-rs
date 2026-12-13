//! Shared support types for workspace integration tests.

/// Lightweight mempool types for workspace integration tests.
pub mod mempool {
    /// Lightweight fee-policy stand-in used by integration tests.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct FeePolicy;

    /// Test mempool configuration facade.
    #[derive(Debug, Clone)]
    pub struct MempoolConfig {
        /// Maximum number of transactions admitted into the test pool.
        pub max_transactions: usize,
        /// Maximum queued transactions permitted per sender.
        pub max_per_sender: usize,
        /// Fee policy instance used by the test configuration.
        pub fee_policy: FeePolicy,
        /// Whether transaction replacement is enabled in test configuration.
        pub enable_replacement: bool,
        /// Minimum fee percentage increase required for replacement.
        pub replacement_fee_increase: u32,
    }

    impl Default for MempoolConfig {
        fn default() -> Self {
            Self {
                max_transactions: 50_000,
                max_per_sender: 512,
                fee_policy: FeePolicy,
                enable_replacement: true,
                replacement_fee_increase: 10,
            }
        }
    }

    /// Minimal empty-pool facade for legacy integration tests.
    #[derive(Debug, Clone, Default)]
    pub struct Mempool {
        _config: MempoolConfig,
    }

    impl Mempool {
        /// Creates an empty mempool with default configuration.
        pub fn new() -> Self {
            Self::with_config(MempoolConfig::default())
        }

        /// Creates an empty mempool configured with `config`.
        pub fn with_config(config: MempoolConfig) -> Self {
            Self { _config: config }
        }

        /// Returns the number of entries in the test mempool (always `0`).
        pub fn len(&self) -> usize {
            0
        }

        /// Returns whether the test mempool contains no entries (always `true`).
        pub fn is_empty(&self) -> bool {
            true
        }

        /// Returns up to `_count` top items from the test mempool (always empty).
        pub fn get_top(&self, _count: usize) -> Vec<()> {
            Vec::new()
        }
    }
}

/// Minimal in-memory state and trie helpers for workspace integration tests.
pub mod state {
    use neo_cryptography::Crypto;
    use neo_primitives::{UInt160, UInt256};
    use std::collections::BTreeMap;

    /// Storage key pair identifying a contract and suffix byte slice.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct StorageKey {
        /// Owning contract script hash.
        pub contract: UInt160,
        /// Suffix key bytes within the contract storage namespace.
        pub key: Vec<u8>,
    }

    impl StorageKey {
        /// Constructs a [`StorageKey`] from a contract hash and suffix bytes.
        pub fn new(contract: UInt160, key: Vec<u8>) -> Self {
            Self { contract, key }
        }
    }

    /// Serialized value stored under a [`StorageKey`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct StorageItem {
        /// Raw serialized value bytes.
        pub value: Vec<u8>,
    }

    impl StorageItem {
        /// Wraps raw serialized bytes into a [`StorageItem`].
        pub fn new(value: Vec<u8>) -> Self {
            Self { value }
        }

        /// Returns a byte-slice view of the stored value.
        pub fn as_bytes(&self) -> &[u8] {
            &self.value
        }
    }

    /// Simplified NEO/GAS balance record used by integration tests.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AccountState {
        account: UInt160,
        neo_balance: u64,
        gas_balance: u64,
    }

    impl AccountState {
        /// Creates an account state record with initial NEO and GAS balances.
        pub fn with_balances(account: UInt160, neo_balance: u64, gas_balance: u64) -> Self {
            Self {
                account,
                neo_balance,
                gas_balance,
            }
        }

        /// Returns the account's NEO balance.
        pub fn neo_balance(&self) -> u64 {
            self.neo_balance
        }

        /// Returns the account's GAS balance.
        pub fn gas_balance(&self) -> u64 {
            self.gas_balance
        }
    }

    /// Pending storage and account mutations collected for a block commit.
    #[derive(Debug, Clone, Default)]
    pub struct StateChanges {
        /// Contract storage additions, updates, or deletions (`None`).
        pub storage: BTreeMap<StorageKey, Option<StorageItem>>,
        /// Account balance additions, updates, or deletions (`None`).
        pub accounts: BTreeMap<UInt160, Option<AccountState>>,
    }

    impl StateChanges {
        /// Creates an empty batch of pending state changes.
        pub fn new() -> Self {
            Self::default()
        }
    }

    /// Minimal world-state backend trait for integration tests.
    pub trait WorldState {
        /// Returns the current block height of this world state.
        fn height(&self) -> u32;
        /// Applies the supplied state changeset atomically.
        fn commit(&mut self, changes: StateChanges) -> Result<(), String>;
        /// Reads a storage item by key, if present.
        fn get_storage(&self, key: &StorageKey) -> Result<Option<StorageItem>, String>;
        /// Reads an account record by script hash, if present.
        fn get_account(&self, account: &UInt160) -> Result<Option<AccountState>, String>;
    }

    /// In-memory [`WorldState`] implementation backed by `BTreeMap`s.
    #[derive(Debug, Clone, Default)]
    pub struct MemoryWorldState {
        storage: BTreeMap<StorageKey, StorageItem>,
        accounts: BTreeMap<UInt160, AccountState>,
    }

    impl MemoryWorldState {
        /// Creates an empty in-memory world state.
        pub fn new() -> Self {
            Self::default()
        }
    }

    impl WorldState for MemoryWorldState {
        fn height(&self) -> u32 {
            0
        }

        fn commit(&mut self, changes: StateChanges) -> Result<(), String> {
            for (key, value) in changes.storage {
                match value {
                    Some(item) => {
                        self.storage.insert(key, item);
                    }
                    None => {
                        self.storage.remove(&key);
                    }
                }
            }

            for (account, value) in changes.accounts {
                match value {
                    Some(state) => {
                        self.accounts.insert(account, state);
                    }
                    None => {
                        self.accounts.remove(&account);
                    }
                }
            }

            Ok(())
        }

        fn get_storage(&self, key: &StorageKey) -> Result<Option<StorageItem>, String> {
            Ok(self.storage.get(key).cloned())
        }

        fn get_account(&self, account: &UInt160) -> Result<Option<AccountState>, String> {
            Ok(self.accounts.get(account).cloned())
        }
    }

    /// Lightweight deterministic state-root digest manager for integration tests.
    #[derive(Debug, Clone)]
    pub struct StateTrieManager {
        full_state: bool,
        root_hash: Option<UInt256>,
        current_index: u32,
    }

    impl StateTrieManager {
        /// Creates a new manager configured for full-state or pruned mode.
        pub fn new(full_state: bool) -> Self {
            Self {
                full_state,
                root_hash: None,
                current_index: 0,
            }
        }

        /// Returns the latest computed root hash, if any block has been applied.
        pub fn root_hash(&self) -> Option<UInt256> {
            self.root_hash
        }

        /// Returns the most recently applied block index.
        pub fn current_index(&self) -> u32 {
            self.current_index
        }

        /// Hashes `changes` at `block_index` and advances the tracked root state.
        pub fn apply_changes(
            &mut self,
            block_index: u32,
            changes: &StateChanges,
        ) -> Result<UInt256, String> {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&block_index.to_le_bytes());
            bytes.push(u8::from(self.full_state));

            for (key, value) in &changes.storage {
                bytes.extend_from_slice(&key.contract.to_array());
                bytes.extend_from_slice(&(key.key.len() as u32).to_le_bytes());
                bytes.extend_from_slice(&key.key);
                match value {
                    Some(item) => {
                        bytes.push(1);
                        bytes.extend_from_slice(&(item.value.len() as u32).to_le_bytes());
                        bytes.extend_from_slice(&item.value);
                    }
                    None => bytes.push(0),
                }
            }

            for (account, value) in &changes.accounts {
                bytes.extend_from_slice(&account.to_array());
                match value {
                    Some(state) => {
                        bytes.push(1);
                        bytes.extend_from_slice(&state.account.to_array());
                        bytes.extend_from_slice(&state.neo_balance.to_le_bytes());
                        bytes.extend_from_slice(&state.gas_balance.to_le_bytes());
                    }
                    None => bytes.push(0),
                }
            }

            let root = UInt256::from(Crypto::hash256(&bytes));
            self.root_hash = Some(root);
            self.current_index = block_index;
            Ok(root)
        }

        /// Resets the tracked root hash and height cursor directly.
        pub fn reset_to_root(&mut self, root: UInt256, current_index: u32) {
            self.root_hash = Some(root);
            self.current_index = current_index;
        }
    }
}
