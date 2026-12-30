//! TEE Wallet implementation

use crate::tee::enclave::TeeEnclave;
use crate::tee::error::{TeeError, TeeResult};
use crate::tee::wallet::SealedKey;
use neo_cryptography::{Crypto, Hex, Secp256r1Crypto};
use neo_primitives::time_provider::unix_secs;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::info;

struct WalletState {
    keys: HashMap<[u8; 20], SealedKey>,
    default_account: Option<[u8; 20]>,
}

/// TEE-protected wallet that stores keys in sealed format
pub struct TeeWallet {
    /// Reference to the TEE enclave
    enclave: Arc<TeeEnclave>,
    /// Wallet name
    name: String,
    /// Path to wallet file
    path: PathBuf,
    /// Serializes mutations and `wallet.json` persistence (order: `meta_lock -> locked -> state`).
    meta_lock: Mutex<()>,
    /// Sealed keys and default account kept together under one lock.
    state: RwLock<WalletState>,
    /// Whether wallet is locked
    locked: RwLock<bool>,
    /// Creation time recorded by `create`; later saves keep it
    created_at: u64,
}

impl std::fmt::Debug for TeeWallet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeeWallet")
            .field("name", &self.name)
            .field("path", &self.path)
            .field("keys", &self.state.read().keys.len())
            .field("locked", &*self.locked.read())
            .finish_non_exhaustive()
    }
}

/// Wallet metadata stored on disk
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WalletMetadata {
    name: String,
    version: String,
    default_account: Option<String>,
    created_at: u64,
    keys: Vec<String>, // Filenames of sealed keys
}

impl TeeWallet {
    /// Create a new TEE wallet
    pub fn create(enclave: Arc<TeeEnclave>, name: &str, path: &Path) -> TeeResult<Self> {
        if !enclave.is_ready() {
            return Err(TeeError::EnclaveNotInitialized);
        }

        // Create wallet directory with owner-only ACLs
        std::fs::create_dir_all(path)?;
        crate::tee::fs_acl::restrict_owner_only(path)?;

        let wallet = Self {
            enclave,
            name: name.to_string(),
            path: path.to_path_buf(),
            meta_lock: Mutex::new(()),
            state: RwLock::new(WalletState {
                keys: HashMap::new(),
                default_account: None,
            }),
            locked: RwLock::new(false),
            created_at: unix_secs(),
        };

        wallet
            .write_metadata(Vec::new(), None)
            .map_err(|(_, e)| e)?;
        info!("Created new TEE wallet: {name}");

        Ok(wallet)
    }

    /// Open an existing TEE wallet
    pub fn open(enclave: Arc<TeeEnclave>, path: &Path) -> TeeResult<Self> {
        if !enclave.is_ready() {
            return Err(TeeError::EnclaveNotInitialized);
        }

        const MAX_WALLET_METADATA_BYTES: u64 = 16 * 1024 * 1024;
        const MAX_WALLET_KEYS: usize = 10_000;

        let metadata_path = path.join("wallet.json");
        if !metadata_path.exists() {
            return Err(TeeError::Other("Wallet not found".to_string()));
        }
        let meta_len = std::fs::metadata(&metadata_path)?.len();
        if meta_len > MAX_WALLET_METADATA_BYTES {
            return Err(TeeError::Other(format!(
                "Wallet metadata size ({meta_len} bytes) exceeds maximum {MAX_WALLET_METADATA_BYTES}"
            )));
        }

        let metadata_json = std::fs::read_to_string(&metadata_path)?;
        let metadata: WalletMetadata = serde_json::from_str(&metadata_json)?;
        if metadata.keys.len() > MAX_WALLET_KEYS {
            return Err(TeeError::Other(format!(
                "Wallet key count ({}) exceeds maximum {MAX_WALLET_KEYS}",
                metadata.keys.len()
            )));
        }

        let mut keys = HashMap::new();

        // Load all sealed keys (strictly confined to single normal filenames in `path`).
        for key_filename in &metadata.keys {
            let mut comps = Path::new(key_filename).components();
            if !matches!(
                (comps.next(), comps.next()),
                (Some(std::path::Component::Normal(_)), None)
            ) || key_filename.contains(['/', '\\'])
            {
                return Err(TeeError::Other(format!(
                    "Invalid sealed key filename: {key_filename}"
                )));
            }
            let key_path = path.join(key_filename);
            if !key_path.exists() {
                return Err(TeeError::Other(format!(
                    "Missing sealed key file: {key_filename}"
                )));
            }
            let sealed_key = SealedKey::load_from_file(&key_path)
                .map_err(|e| TeeError::Other(format!("Failed to load key {key_filename}: {e}")))?;
            keys.insert(sealed_key.script_hash, sealed_key);
        }

        let default_account = metadata.default_account.and_then(|addr| {
            keys.values()
                .find(|k| k.address() == addr)
                .map(|k| k.script_hash)
        });

        info!("Opened TEE wallet: {} ({} keys)", metadata.name, keys.len());

        Ok(Self {
            enclave,
            name: metadata.name,
            path: path.to_path_buf(),
            meta_lock: Mutex::new(()),
            state: RwLock::new(WalletState {
                keys,
                default_account,
            }),
            locked: RwLock::new(false),
            created_at: metadata.created_at,
        })
    }

    /// Get wallet name
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Get wallet path
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Check if wallet is locked
    pub fn is_locked(&self) -> bool {
        *self.locked.read()
    }

    /// Lock the wallet
    pub fn lock(&self) {
        let _meta = self.meta_lock.lock();
        *self.locked.write() = true;
        info!("Wallet locked: {}", self.name);
    }

    /// Unlock the wallet (in TEE, this is implicit as keys are sealed)
    pub fn unlock(&self) -> TeeResult<()> {
        let _meta = self.meta_lock.lock();
        if !self.enclave.is_ready() {
            return Err(TeeError::EnclaveNotInitialized);
        }
        *self.locked.write() = false;
        info!("Wallet unlocked: {}", self.name);
        Ok(())
    }

    /// Create a new key pair and add to wallet
    pub fn create_key(&self, label: Option<String>) -> TeeResult<SealedKey> {
        let _meta = self.meta_lock.lock();
        if self.is_locked() {
            return Err(TeeError::Other("Wallet is locked".to_string()));
        }

        // Generate a new secp256r1 keypair (Neo N3 primary curve).
        let private_key = Secp256r1Crypto::generate_private_key();
        let public_key = self.derive_public_key(&private_key)?;
        let script_hash = self.compute_script_hash(&public_key)?;

        let sealed_key = SealedKey::seal(
            &self.enclave,
            &*private_key,
            &public_key,
            &script_hash,
            label,
        )?;

        // Save key to file
        let key_filename = format!("key_{}.json", Hex::encode(&script_hash[..8]));
        let key_path = self.path.join(&key_filename);
        sealed_key.save_to_file(&key_path)?;

        let (key_files, default_addr) = {
            let state = self.state.read();
            let mut key_files: Vec<String> = state
                .keys
                .keys()
                .filter(|hash| *hash != &script_hash)
                .map(|hash| format!("key_{}.json", Hex::encode(&hash[..8])))
                .collect();
            key_files.push(key_filename);
            let default_addr = state
                .default_account
                .and_then(|hash| state.keys.get(&hash))
                .map(SealedKey::address)
                .or_else(|| Some(sealed_key.address()));
            (key_files, default_addr)
        };
        let sync_err = match self.write_metadata(key_files, default_addr) {
            Ok(()) => None,
            Err((true, err)) => Some(err),
            Err((false, err)) => {
                let _ = std::fs::remove_file(&key_path);
                return Err(err);
            }
        };

        {
            let mut state = self.state.write();
            state.keys.insert(script_hash, sealed_key.clone());
            if state.default_account.is_none() {
                state.default_account = Some(script_hash);
            }
        }
        if let Some(err) = sync_err {
            return Err(err);
        }

        info!("Created new key in TEE wallet: {}", sealed_key.address());
        Ok(sealed_key)
    }

    /// Import an existing private key
    pub fn import_key(&self, private_key: &[u8], label: Option<String>) -> TeeResult<SealedKey> {
        let _meta = self.meta_lock.lock();
        if self.is_locked() {
            return Err(TeeError::Other("Wallet is locked".to_string()));
        }

        let key: &[u8; 32] = private_key
            .try_into()
            .map_err(|_| TeeError::InvalidKeyFormat)?;
        let public_key = self.derive_public_key(key)?;
        let script_hash = self.compute_script_hash(&public_key)?;

        // Check if key already exists
        if self.state.read().keys.contains_key(&script_hash) {
            return Err(TeeError::Other("Key already exists in wallet".to_string()));
        }

        let sealed_key =
            SealedKey::seal(&self.enclave, private_key, &public_key, &script_hash, label)?;

        // Save key to file
        let key_filename = format!("key_{}.json", Hex::encode(&script_hash[..8]));
        let key_path = self.path.join(&key_filename);
        sealed_key.save_to_file(&key_path)?;

        let (key_files, default_addr) = {
            let state = self.state.read();
            let mut key_files: Vec<String> = state
                .keys
                .keys()
                .map(|hash| format!("key_{}.json", Hex::encode(&hash[..8])))
                .collect();
            key_files.push(key_filename);
            let default_addr = state
                .default_account
                .and_then(|hash| state.keys.get(&hash))
                .map(SealedKey::address)
                .or_else(|| Some(sealed_key.address()));
            (key_files, default_addr)
        };
        let sync_err = match self.write_metadata(key_files, default_addr) {
            Ok(()) => None,
            Err((true, err)) => Some(err),
            Err((false, err)) => {
                let _ = std::fs::remove_file(&key_path);
                return Err(err);
            }
        };

        {
            let mut state = self.state.write();
            state.keys.insert(script_hash, sealed_key.clone());
            if state.default_account.is_none() {
                state.default_account = Some(script_hash);
            }
        }
        if let Some(err) = sync_err {
            return Err(err);
        }

        info!("Imported key to TEE wallet: {}", sealed_key.address());
        Ok(sealed_key)
    }

    /// Get all keys in wallet
    pub fn list_keys(&self) -> Vec<SealedKey> {
        self.state.read().keys.values().cloned().collect()
    }

    /// Get key by script hash
    pub fn get_key(&self, script_hash: &[u8; 20]) -> Option<SealedKey> {
        self.state.read().keys.get(script_hash).cloned()
    }

    /// Get the default account
    pub fn default_account(&self) -> Option<SealedKey> {
        let state = self.state.read();
        state
            .default_account
            .and_then(|hash| state.keys.get(&hash).cloned())
    }

    /// Set the default account
    pub fn set_default_account(&self, script_hash: &[u8; 20]) -> TeeResult<()> {
        let _meta = self.meta_lock.lock();
        let (key_files, default_addr) = {
            let state = self.state.read();
            let Some(target) = state.keys.get(script_hash) else {
                return Err(TeeError::KeyNotFound(Hex::encode(script_hash)));
            };
            let key_files = state
                .keys
                .keys()
                .map(|hash| format!("key_{}.json", Hex::encode(&hash[..8])))
                .collect();
            (key_files, Some(target.address()))
        };
        let sync_err = match self.write_metadata(key_files, default_addr) {
            Ok(()) => None,
            Err((true, err)) => Some(err),
            Err((false, err)) => return Err(err),
        };
        self.state.write().default_account = Some(*script_hash);
        if let Some(err) = sync_err {
            return Err(err);
        }
        Ok(())
    }

    /// Sign data with a key
    pub fn sign(&self, script_hash: &[u8; 20], data: &[u8]) -> TeeResult<Vec<u8>> {
        if self.is_locked() {
            return Err(TeeError::Other("Wallet is locked".to_string()));
        }

        let sealed_key = self
            .state
            .read()
            .keys
            .get(script_hash)
            .cloned()
            .ok_or_else(|| TeeError::KeyNotFound(Hex::encode(script_hash)))?;

        // Unseal the private key inside TEE
        let private_key = sealed_key.unseal(&self.enclave)?;

        let signature = self.sign_with_key(&private_key, data)?;

        Ok(signature)
    }

    /// Delete a key from wallet
    pub fn delete_key(&self, script_hash: &[u8; 20]) -> TeeResult<()> {
        let _meta = self.meta_lock.lock();
        if self.is_locked() {
            return Err(TeeError::Other("Wallet is locked".to_string()));
        }

        let (next_default, key_files, default_addr) = {
            let state = self.state.read();
            if !state.keys.contains_key(script_hash) {
                return Err(TeeError::KeyNotFound(Hex::encode(script_hash)));
            }
            let next_default = if state.default_account == Some(*script_hash) {
                state.keys.keys().find(|hash| *hash != script_hash).copied()
            } else {
                state.default_account
            };
            let key_files = state
                .keys
                .keys()
                .filter(|hash| *hash != script_hash)
                .map(|hash| format!("key_{}.json", Hex::encode(&hash[..8])))
                .collect();
            let default_addr = next_default
                .and_then(|hash| state.keys.get(&hash))
                .map(SealedKey::address);
            (next_default, key_files, default_addr)
        };

        let sync_err = match self.write_metadata(key_files, default_addr) {
            Ok(()) => None,
            Err((true, err)) => Some(err),
            Err((false, err)) => return Err(err),
        };
        {
            let mut state = self.state.write();
            state.keys.remove(script_hash);
            state.default_account = next_default;
        }

        // Delete key file after metadata and in-memory state drop the reference.
        let key_filename = format!("key_{}.json", Hex::encode(&script_hash[..8]));
        let key_path = self.path.join(&key_filename);
        match std::fs::remove_file(&key_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        if let Some(err) = sync_err {
            return Err(err);
        }

        info!("Deleted key from TEE wallet: {}", Hex::encode(script_hash));
        Ok(())
    }

    fn write_metadata(
        &self,
        keys: Vec<String>,
        default_account: Option<String>,
    ) -> Result<(), (bool, TeeError)> {
        let metadata = WalletMetadata {
            name: self.name.clone(),
            version: "1.0.0".to_string(),
            default_account,
            created_at: self.created_at,
            keys,
        };

        let metadata_path = self.path.join("wallet.json");
        let json =
            serde_json::to_string_pretty(&metadata).map_err(|err| (false, TeeError::from(err)))?;
        crate::tee::fs_acl::write_owner_only_staged(&metadata_path, json.as_bytes())
            .map_err(|(replaced, err)| (replaced, TeeError::from(err)))?;
        Ok(())
    }

    /// Derive compressed secp256r1 public key from a 32-byte private key.
    fn derive_public_key(&self, private_key: &[u8; 32]) -> TeeResult<Vec<u8>> {
        Secp256r1Crypto::derive_public_key(private_key)
            .map_err(|e| TeeError::Other(format!("Failed to derive public key: {e}")))
    }

    /// Compute Neo N3 script hash for a signature contract from compressed public key.
    fn compute_script_hash(&self, public_key: &[u8]) -> TeeResult<[u8; 20]> {
        let script = neo_protocol::contract_scripts::signature_redeem_script(public_key);
        Ok(Crypto::hash160(&script))
    }

    /// Sign data with a secp256r1 private key (returns 64-byte signature).
    fn sign_with_key(&self, private_key: &[u8], data: &[u8]) -> TeeResult<Vec<u8>> {
        let key: &[u8; 32] = private_key.try_into().map_err(|_| {
            TeeError::Other(format!(
                "Invalid private key length: expected 32, got {}",
                private_key.len()
            ))
        })?;

        Secp256r1Crypto::sign_prehash(&Crypto::sha256(data), key)
            .map(|sig| sig.to_vec())
            .map_err(|e| TeeError::Other(format!("Failed to sign: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tee::enclave::EnclaveConfig;
    use tempfile::tempdir;

    fn setup_enclave() -> (tempfile::TempDir, Arc<TeeEnclave>) {
        let temp = tempdir().unwrap();
        let config = EnclaveConfig {
            sealed_data_path: temp.path().join("enclave"),
            simulation: true,
            ..Default::default()
        };
        let enclave = Arc::new(TeeEnclave::new(config));
        enclave.initialize().unwrap();
        (temp, enclave)
    }

    #[test]
    fn test_create_wallet() {
        let (temp, enclave) = setup_enclave();
        let wallet_path = temp.path().join("wallet");

        let wallet = TeeWallet::create(enclave, "test-wallet", &wallet_path).unwrap();
        assert_eq!(wallet.name(), "test-wallet");
        assert!(wallet.list_keys().is_empty());
    }

    #[test]
    fn test_create_and_list_keys() {
        let (temp, enclave) = setup_enclave();
        let wallet_path = temp.path().join("wallet");

        let wallet = TeeWallet::create(enclave, "test-wallet", &wallet_path).unwrap();

        let key1 = wallet.create_key(Some("key1".to_string())).unwrap();
        let _key2 = wallet.create_key(Some("key2".to_string())).unwrap();

        let keys = wallet.list_keys();
        assert_eq!(keys.len(), 2);

        // First key should be default
        assert_eq!(
            wallet.default_account().unwrap().script_hash,
            key1.script_hash
        );
    }

    #[test]
    fn test_sign_with_key() {
        let (temp, enclave) = setup_enclave();
        let wallet_path = temp.path().join("wallet");

        let wallet = TeeWallet::create(enclave, "test-wallet", &wallet_path).unwrap();
        let key = wallet.create_key(None).unwrap();

        let data = b"test data to sign";
        let signature = wallet.sign(&key.script_hash, data).unwrap();

        assert!(!signature.is_empty());
    }

    #[test]
    fn test_created_at_survives_later_saves() {
        let (temp, enclave) = setup_enclave();
        let wallet_path = temp.path().join("wallet");
        let metadata_path = wallet_path.join("wallet.json");
        TeeWallet::create(Arc::clone(&enclave), "test-wallet", &wallet_path).unwrap();
        // A creation time no clock can produce during the test.
        let mut metadata: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap();
        metadata["created_at"] = serde_json::json!(1_000);
        std::fs::write(&metadata_path, metadata.to_string()).unwrap();

        let wallet = TeeWallet::open(enclave, &wallet_path).unwrap();
        wallet.create_key(None).unwrap();

        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap();
        assert_eq!(saved["created_at"], serde_json::json!(1_000));
    }

    #[test]
    fn test_tee_wallet_rejects_path_traversal() {
        let (temp, enclave) = setup_enclave();
        let wallet_path = temp.path().join("wallet");
        let metadata_path = wallet_path.join("wallet.json");
        TeeWallet::create(Arc::clone(&enclave), "test-wallet", &wallet_path).unwrap();
        let mut metadata: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap();
        for bad in ["../escape.json", "sub/key.json", "a\\b.json"] {
            metadata["keys"] = serde_json::json!([bad]);
            std::fs::write(&metadata_path, metadata.to_string()).unwrap();
            assert!(
                TeeWallet::open(Arc::clone(&enclave), &wallet_path).is_err(),
                "must reject {bad}"
            );
        }
    }

    #[test]
    fn tee_wallet_concurrent_mutations_stay_consistent() {
        let (temp, enclave) = setup_enclave();
        let wallet_path = temp.path().join("wallet");
        let wallet =
            Arc::new(TeeWallet::create(Arc::clone(&enclave), "conc", &wallet_path).unwrap());
        let seed_a = wallet.create_key(Some("a".to_string())).unwrap();
        let seed_b = wallet.create_key(Some("b".to_string())).unwrap();
        let fixed_pk = [0x55u8; 32];

        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();

        {
            let w = Arc::clone(&wallet);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                let _ = w.create_key(Some("c".to_string())).unwrap();
            }));
        }
        {
            let w = Arc::clone(&wallet);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                let _ = w.import_key(&fixed_pk, Some("imp".to_string())).unwrap();
            }));
        }
        {
            let w = Arc::clone(&wallet);
            let b = Arc::clone(&barrier);
            let sh = seed_b.script_hash;
            handles.push(std::thread::spawn(move || {
                b.wait();
                let _ = w.set_default_account(&sh);
            }));
        }
        {
            let w = Arc::clone(&wallet);
            let b = Arc::clone(&barrier);
            let sh = seed_a.script_hash;
            handles.push(std::thread::spawn(move || {
                b.wait();
                w.delete_key(&sh).unwrap();
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let live_keys: std::collections::HashSet<_> = wallet
            .list_keys()
            .into_iter()
            .map(|k| k.script_hash)
            .collect();
        let live_default = wallet.default_account().map(|k| k.script_hash);
        assert!(live_default.is_some());
        assert!(live_keys.contains(&live_default.unwrap()));
        assert!(!live_keys.contains(&seed_a.script_hash));
        assert_eq!(live_keys.len(), 3);

        let reopened = TeeWallet::open(enclave, &wallet_path).unwrap();
        let disk_keys: std::collections::HashSet<_> = reopened
            .list_keys()
            .into_iter()
            .map(|k| k.script_hash)
            .collect();
        assert_eq!(disk_keys, live_keys);
        assert_eq!(
            reopened.default_account().map(|k| k.script_hash),
            live_default
        );
    }

    #[test]
    fn tee_wallet_open_fails_on_missing_or_corrupt_key() {
        let (temp, enclave) = setup_enclave();
        let wallet_path = temp.path().join("wallet");
        let wallet = TeeWallet::create(Arc::clone(&enclave), "strict", &wallet_path).unwrap();
        let key = wallet.create_key(Some("k1".to_string())).unwrap();
        let key_file = wallet_path.join(format!("key_{}.json", Hex::encode(&key.script_hash[..8])));
        drop(wallet);

        std::fs::write(&key_file, b"{corrupt").unwrap();
        assert!(TeeWallet::open(Arc::clone(&enclave), &wallet_path).is_err());

        std::fs::remove_file(&key_file).unwrap();
        assert!(TeeWallet::open(enclave, &wallet_path).is_err());
    }

    #[test]
    fn tee_wallet_import_key_sets_default_on_empty_wallet() {
        let (temp, enclave) = setup_enclave();
        let wallet_path = temp.path().join("wallet");
        let wallet = TeeWallet::create(Arc::clone(&enclave), "imp", &wallet_path).unwrap();
        assert!(wallet.default_account().is_none());

        let first = wallet.import_key(&[0x33u8; 32], None).unwrap();
        assert_eq!(
            wallet.default_account().map(|k| k.script_hash),
            Some(first.script_hash)
        );
        let second = wallet.import_key(&[0x44u8; 32], None).unwrap();
        assert_ne!(second.script_hash, first.script_hash);
        assert_eq!(
            wallet.default_account().map(|k| k.script_hash),
            Some(first.script_hash)
        );

        let reopened = TeeWallet::open(enclave, &wallet_path).unwrap();
        assert_eq!(
            reopened.default_account().map(|k| k.script_hash),
            Some(first.script_hash)
        );
    }
}
