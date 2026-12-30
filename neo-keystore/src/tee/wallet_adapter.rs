//! TEE-backed wallet implementation for RPC and local signing.

use crate::tee::{SealedKey, TeeError, TeeWallet as EnclaveWallet, TeeWalletProvider};
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use neo_protocol::contract_scripts::Contract;
use neo_protocol::payloads::transaction::Transaction;
use neo_wallets::external_key::{AccountIndex, ExternalKeyAccount, SigningBackend};
use neo_wallets::{KeyPair, Version, Wallet, WalletAccount, WalletError, WalletResult};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Adapter exposing a [`TeeWallet`](EnclaveWallet) through [`neo_wallets::Wallet`].
#[derive(Debug)]
pub struct TeeWalletAdapter {
    name: String,
    wallet_path: PathBuf,
    wallet: Arc<EnclaveWallet>,
    protocol_settings: Arc<ProtocolSettings>,
    version: Version,
    accounts: AccountIndex<TeeBackend>,
    /// Serializes compound `self.wallet` + `self.accounts` mutations
    /// (order: `op_lock -> EnclaveWallet::meta_lock -> AccountIndex::inner`).
    op_lock: Mutex<()>,
}

impl TeeWalletAdapter {
    /// Opens or initializes an enclave wallet bound to `wallet_provider` and wraps it as a node wallet.
    pub fn from_wallet_provider(
        wallet_provider: &TeeWalletProvider,
        settings: Arc<ProtocolSettings>,
        wallet_path: &Path,
    ) -> WalletResult<Self> {
        let wallet = Arc::new(open_or_create_wallet(wallet_provider, wallet_path)?);

        if wallet.list_keys().is_empty() {
            wallet
                .create_key(Some("default".to_string()))
                .map_err(map_tee_error)?;
        }

        let mut keys = wallet.list_keys();
        if keys.is_empty() {
            return Err(WalletError::Other(
                "TEE wallet did not expose any keys after initialization".to_string(),
            ));
        }

        let default_hash_bytes = if let Some(key) = wallet.default_account() {
            key.script_hash
        } else {
            let first = keys[0].script_hash;
            wallet.set_default_account(&first).map_err(map_tee_error)?;
            first
        };

        let default_hash = script_hash_to_uint160(&default_hash_bytes)?;
        let mut accounts = HashMap::with_capacity(keys.len());
        for key in keys.drain(..) {
            let account = Arc::new(key_account(&wallet, &settings, key)?);
            accounts.insert(account.script_hash(), account);
        }

        let wallet_name = wallet_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("tee-wallet")
            .to_string();

        Ok(Self {
            name: wallet_name,
            wallet_path: wallet_path.to_path_buf(),
            wallet,
            protocol_settings: settings,
            version: Version::new(1, 0, 0),
            accounts: AccountIndex::new(accounts, default_hash),
            op_lock: Mutex::new(()),
        })
    }

    /// Signs every signer of the transaction for which this wallet holds an
    /// account, attaching the corresponding witnesses.
    ///
    /// Not part of the `Wallet` trait (the trait is key-management focused);
    /// exposed as an inherent convenience method for node-side callers that
    /// previously used the async wallet interface.
    pub fn sign_transaction(&self, transaction: &mut Transaction) -> WalletResult<()> {
        self.accounts.sign_transaction(transaction)
    }
}

impl Wallet for TeeWalletAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn path(&self) -> Option<&str> {
        self.wallet_path.to_str()
    }

    fn version(&self) -> &Version {
        &self.version
    }

    fn change_password(&self, _old_password: &str, _new_password: &str) -> WalletResult<bool> {
        Err(WalletError::Other(
            "TEE wallets do not use password-based key encryption".to_string(),
        ))
    }

    fn contains(&self, script_hash: &UInt160) -> bool {
        self.accounts.contains(script_hash)
    }

    fn create_account(&self, private_key: &[u8]) -> WalletResult<Arc<dyn WalletAccount>> {
        let _op = self.op_lock.lock();
        let sealed = match self.wallet.import_key(private_key, None) {
            Ok(sealed) => sealed,
            Err(err) => {
                // If `wallet.json` was replaced before a post-rename fsync error,
                // keep `self.accounts` synchronized with `self.wallet`.
                if let Ok(kp) = KeyPair::from_private_key(private_key) {
                    let sh = kp.get_script_hash();
                    let sh_bytes = uint160_to_script_hash_bytes(&sh);
                    if !self.accounts.contains(&sh)
                        && let Some(existing) = self.wallet.get_key(&sh_bytes)
                        && let Ok(account) =
                            key_account(&self.wallet, &self.protocol_settings, existing)
                    {
                        let account = Arc::new(account);
                        let is_default = self
                            .wallet
                            .default_account()
                            .is_some_and(|d| d.script_hash == sh_bytes);
                        self.accounts
                            .insert(account.script_hash(), account, is_default);
                    }
                }
                return Err(map_tee_error(err));
            }
        };
        let script_hash_bytes = sealed.script_hash;
        let is_default = self
            .wallet
            .default_account()
            .is_some_and(|d| d.script_hash == script_hash_bytes);
        let account = match key_account(&self.wallet, &self.protocol_settings, sealed) {
            Ok(account) => Arc::new(account),
            Err(err) => {
                let _ = self.wallet.delete_key(&script_hash_bytes);
                return Err(err);
            }
        };
        self.accounts
            .insert(account.script_hash(), Arc::clone(&account), is_default);
        Ok(account)
    }

    fn create_account_with_contract(
        &self,
        contract: Contract,
        key_pair: Option<KeyPair>,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        let Some(key_pair) = key_pair else {
            return Err(WalletError::Other(
                "TEE wallets do not support watch-only contract accounts".to_string(),
            ));
        };

        if key_pair.get_script_hash() != contract.script_hash()
            || contract.script != key_pair.get_verification_script()
        {
            return Err(WalletError::Other(
                "Provided contract does not match imported private key".to_string(),
            ));
        }

        self.create_account(key_pair.private_key())
    }

    fn create_account_watch_only(
        &self,
        _script_hash: UInt160,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other(
            "TEE wallets do not support watch-only accounts".to_string(),
        ))
    }

    fn delete_account(&self, script_hash: &UInt160) -> WalletResult<bool> {
        let _op = self.op_lock.lock();
        if !self.accounts.contains(script_hash) {
            return Err(WalletError::AccountNotFound(*script_hash));
        }

        let script_hash_bytes = uint160_to_script_hash_bytes(script_hash);
        let delete_err = self.wallet.delete_key(&script_hash_bytes).err();
        if delete_err.is_none() || self.wallet.get_key(&script_hash_bytes).is_none() {
            self.accounts.remove(script_hash);
            let next_default = self
                .wallet
                .default_account()
                .map(|key| script_hash_to_uint160(&key.script_hash))
                .transpose()?;
            self.accounts.mark_default(next_default);
        }
        if let Some(err) = delete_err {
            return Err(map_tee_error(err));
        }

        Ok(true)
    }

    fn export(&self, _path: &str, _password: &str) -> WalletResult<()> {
        Err(WalletError::Other(
            "TEE wallets cannot export private keys".to_string(),
        ))
    }

    fn get_account(&self, script_hash: &UInt160) -> Option<Arc<dyn WalletAccount>> {
        self.accounts.get_account(script_hash)
    }

    fn get_accounts(&self) -> Vec<Arc<dyn WalletAccount>> {
        self.accounts.get_accounts()
    }

    fn import_wif(&self, wif: &str) -> WalletResult<Arc<dyn WalletAccount>> {
        let key_pair = KeyPair::from_wif(wif).map_err(|e| WalletError::Other(e.to_string()))?;
        self.create_account(key_pair.private_key())
    }

    fn import_nep2(&self, nep2_key: &str, password: &str) -> WalletResult<Arc<dyn WalletAccount>> {
        let key_pair =
            KeyPair::from_nep2_string(nep2_key, password, self.protocol_settings.address_version)
                .map_err(|e| WalletError::Other(e.to_string()))?;
        self.create_account(key_pair.private_key())
    }

    fn sign(&self, data: &[u8], script_hash: &UInt160) -> WalletResult<Vec<u8>> {
        self.accounts.sign(data, script_hash)
    }

    fn unlock(&self, _password: &str) -> WalletResult<bool> {
        self.wallet.unlock().map_err(map_tee_error)?;
        Ok(true)
    }

    fn lock(&self) {
        self.wallet.lock();
    }

    fn verify_password(&self, _password: &str) -> WalletResult<bool> {
        Ok(true)
    }

    fn save(&self) -> WalletResult<()> {
        Ok(())
    }

    fn get_default_account(&self) -> Option<Arc<dyn WalletAccount>> {
        self.accounts.get_default_account()
    }

    fn set_default_account(&self, script_hash: &UInt160) -> WalletResult<()> {
        let _op = self.op_lock.lock();
        if !self.accounts.contains(script_hash) {
            return Err(WalletError::AccountNotFound(*script_hash));
        }

        let hash_bytes = uint160_to_script_hash_bytes(script_hash);
        let set_err = self.wallet.set_default_account(&hash_bytes).err();
        if set_err.is_none()
            || self
                .wallet
                .default_account()
                .is_some_and(|d| d.script_hash == hash_bytes)
        {
            self.accounts.set_default(script_hash)?;
        }
        if let Some(err) = set_err {
            return Err(map_tee_error(err));
        }
        Ok(())
    }
}

/// The enclave key behind an [`ExternalKeyAccount`].
struct TeeBackend {
    script_hash_bytes: [u8; 20],
    wallet: Arc<EnclaveWallet>,
}

impl SigningBackend for TeeBackend {
    fn kind(&self) -> &'static str {
        "TEE"
    }

    fn sign_data(&self, data: &[u8]) -> WalletResult<Vec<u8>> {
        let signature = self
            .wallet
            .sign(&self.script_hash_bytes, data)
            .map_err(map_tee_error)?;

        if signature.len() != 64 {
            return Err(WalletError::SigningFailed(
                "Invalid TEE signature length".to_string(),
            ));
        }

        Ok(signature)
    }

    fn is_locked(&self) -> bool {
        self.wallet.is_locked()
    }

    fn lock(&self) {
        self.wallet.lock();
    }

    fn unlock(&self, _password: &str) -> WalletResult<bool> {
        self.wallet.unlock().map_err(map_tee_error)?;
        Ok(true)
    }

    fn verify_password(&self, _password: &str) -> WalletResult<bool> {
        Ok(true)
    }
}

/// Wraps an enclave key as a single-signature wallet account.
fn key_account(
    wallet: &Arc<EnclaveWallet>,
    settings: &Arc<ProtocolSettings>,
    sealed_key: SealedKey,
) -> WalletResult<ExternalKeyAccount<TeeBackend>> {
    let backend = TeeBackend {
        script_hash_bytes: sealed_key.script_hash,
        wallet: Arc::clone(wallet),
    };
    ExternalKeyAccount::new(
        backend,
        Arc::clone(settings),
        sealed_key.label,
        &sealed_key.public_key,
        sealed_key.script_hash,
    )
}

fn open_or_create_wallet(
    wallet_provider: &TeeWalletProvider,
    wallet_path: &Path,
) -> WalletResult<EnclaveWallet> {
    if wallet_path.exists() {
        if wallet_path.is_file() {
            return Err(WalletError::Other(format!(
                "TEE wallet path must be a directory, got file: {}",
                wallet_path.display()
            )));
        }
        if TeeWalletProvider::is_tee_wallet(wallet_path) {
            return wallet_provider
                .open_wallet(wallet_path)
                .map_err(map_tee_error);
        }

        let is_empty_dir = wallet_path
            .read_dir()
            .is_ok_and(|mut entries| entries.next().is_none());
        if !is_empty_dir {
            return Err(WalletError::Other(format!(
                "directory is not a TEE wallet: {}",
                wallet_path.display()
            )));
        }
    }

    let name = wallet_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("tee-wallet");
    wallet_provider
        .create_wallet(name, wallet_path)
        .map_err(map_tee_error)
}

fn script_hash_to_uint160(script_hash: &[u8; 20]) -> WalletResult<UInt160> {
    UInt160::from_bytes(script_hash).map_err(|err| WalletError::Other(err.to_string()))
}

fn uint160_to_script_hash_bytes(script_hash: &UInt160) -> [u8; 20] {
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(script_hash.as_bytes().as_ref());
    bytes
}

fn map_tee_error(err: TeeError) -> WalletError {
    match err {
        TeeError::Other(message) if message.contains("Wallet is locked") => {
            WalletError::AccountLocked
        }
        other => WalletError::Other(other.to_string()),
    }
}

#[cfg(all(test, not(feature = "tee-sgx")))]
mod tests {
    use super::*;
    use neo_cryptography::{Crypto, Secp256r1Crypto};
    use neo_primitives::WitnessScope;
    use neo_protocol::contract_scripts as ContractHelper;
    use neo_protocol::get_sign_data_vec;
    use neo_protocol::payloads::Signer;
    use tempfile::tempdir;

    #[test]
    fn tee_wallet_signs_and_builds_witness() {
        let temp = tempdir().expect("temp dir");
        let enclave = Arc::new(crate::tee::TeeEnclave::new(crate::tee::EnclaveConfig {
            backend: crate::tee::TeeBackend::Software,
            simulation: false,
            debug_mode: false,
            sealed_data_path: temp.path().join("tee-runtime"),
            ..Default::default()
        }));
        enclave.initialize().expect("init enclave");
        let wallet_provider = TeeWalletProvider::new(enclave).expect("wallet provider");

        let settings = Arc::new(ProtocolSettings::default());
        let wallet_path = temp.path().join("wallet");
        let wallet = TeeWalletAdapter::from_wallet_provider(
            &wallet_provider,
            Arc::clone(&settings),
            &wallet_path,
        )
        .expect("tee wallet adapter");

        let default_account = wallet.get_default_account().expect("default account");
        let script_hash = default_account.script_hash();

        let payload = b"neo-tee-wallet";
        let signature = wallet.sign(payload, &script_hash).expect("sign data");
        assert_eq!(signature.len(), 64);
        let trait_witness = default_account
            .create_witness(payload)
            .expect("WalletAccount::create_witness signs the supplied preimage");
        assert_eq!(trait_witness.invocation_script().len(), 66);
        assert_eq!(
            &trait_witness.invocation_script()[2..],
            signature.as_slice(),
            "the same deterministic key must sign the exact preimage"
        );

        let tee_wallet = wallet_provider
            .open_wallet(&wallet_path)
            .expect("open tee wallet");
        let key = tee_wallet.default_account().expect("default tee key");
        let signature_bytes: [u8; 64] = signature.as_slice().try_into().expect("sig bytes");
        assert!(
            Secp256r1Crypto::verify_prehash(
                &Crypto::sha256(payload),
                &signature_bytes,
                &key.public_key
            )
            .expect("verify")
        );

        let mut tx = Transaction::new();
        tx.set_script(vec![0x11]); // OpCode::PUSH1
        tx.set_valid_until_block(1);
        tx.add_signer(Signer::new(script_hash, WitnessScope::CALLED_BY_ENTRY));
        wallet.sign_transaction(&mut tx).expect("sign tx");

        assert_eq!(tx.witnesses().len(), 1);
        let witness = &tx.witnesses()[0];
        let expected_verification = ContractHelper::signature_redeem_script(&key.public_key);
        assert_eq!(witness.verification_script(), expected_verification);

        assert_eq!(witness.invocation_script()[0], 0x0C); // OpCode::PUSHDATA1
        let sig_len = witness.invocation_script()[1] as usize;
        assert_eq!(sig_len, 64);
        let sig_slice = &witness.invocation_script()[2..2 + sig_len];
        let sig_bytes: [u8; 64] = sig_slice.try_into().expect("sig slice");
        let sign_data = get_sign_data_vec(&tx, settings.network).expect("sign data");
        assert!(
            Secp256r1Crypto::verify_prehash(
                &Crypto::sha256(&sign_data),
                &sig_bytes,
                &key.public_key
            )
            .expect("verify tx signature")
        );
    }

    #[test]
    fn create_account_with_contract_rejects_mismatch_before_modifying_wallet() {
        let temp = tempdir().expect("temp dir");
        let enclave = Arc::new(crate::tee::TeeEnclave::new(crate::tee::EnclaveConfig {
            backend: crate::tee::TeeBackend::Software,
            simulation: false,
            debug_mode: false,
            sealed_data_path: temp.path().join("tee-runtime"),
            ..Default::default()
        }));
        enclave.initialize().expect("init enclave");
        let wallet_provider = TeeWalletProvider::new(enclave).expect("wallet provider");
        let settings = Arc::new(ProtocolSettings::default());
        let wallet_path = temp.path().join("wallet");
        let wallet =
            TeeWalletAdapter::from_wallet_provider(&wallet_provider, settings, &wallet_path)
                .expect("tee wallet adapter");

        let before = wallet.get_accounts().len();
        let key_pair = KeyPair::generate().expect("key pair");
        let mismatch = Contract::create_with_hash(UInt160::from([0xAA; 20]), Vec::new());

        assert!(
            wallet
                .create_account_with_contract(mismatch, Some(key_pair.clone()))
                .is_err()
        );
        let stub = Contract::create_with_hash(key_pair.get_script_hash(), Vec::new());
        assert!(
            wallet
                .create_account_with_contract(stub, Some(key_pair))
                .is_err()
        );
        assert_eq!(wallet.get_accounts().len(), before);
    }

    #[test]
    fn tee_wallet_adapter_concurrent_ops_stay_consistent() {
        let temp = tempdir().expect("temp dir");
        let enclave = Arc::new(crate::tee::TeeEnclave::new(crate::tee::EnclaveConfig {
            backend: crate::tee::TeeBackend::Software,
            simulation: false,
            debug_mode: false,
            sealed_data_path: temp.path().join("tee-runtime"),
            ..Default::default()
        }));
        enclave.initialize().expect("init enclave");
        let wallet_provider = TeeWalletProvider::new(enclave).expect("wallet provider");
        let settings = Arc::new(ProtocolSettings::default());
        let wallet_path = temp.path().join("wallet");
        let adapter = Arc::new(
            TeeWalletAdapter::from_wallet_provider(
                &wallet_provider,
                Arc::clone(&settings),
                &wallet_path,
            )
            .expect("tee wallet adapter"),
        );

        let seed_a = adapter.get_default_account().unwrap().script_hash();
        let k_b = KeyPair::generate().unwrap();
        let seed_b = adapter
            .create_account(k_b.private_key())
            .unwrap()
            .script_hash();
        let k_c = KeyPair::generate().unwrap();
        let k_d = KeyPair::generate().unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        {
            let a = Arc::clone(&adapter);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                a.delete_account(&seed_a).unwrap();
            }));
        }
        {
            let a = Arc::clone(&adapter);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                let _ = a.set_default_account(&seed_b);
            }));
        }
        {
            let a = Arc::clone(&adapter);
            let b = Arc::clone(&barrier);
            let pk = k_c.private_key().to_vec();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let _ = a.create_account(&pk).unwrap();
            }));
        }
        {
            let a = Arc::clone(&adapter);
            let b = Arc::clone(&barrier);
            let pk = k_d.private_key().to_vec();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let _ = a.create_account(&pk).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let mem_hashes: std::collections::HashSet<_> = adapter
            .get_accounts()
            .into_iter()
            .map(|a| a.script_hash())
            .collect();
        let wallet_hashes: std::collections::HashSet<_> = adapter
            .wallet
            .list_keys()
            .into_iter()
            .map(|k| script_hash_to_uint160(&k.script_hash).unwrap())
            .collect();
        assert_eq!(mem_hashes, wallet_hashes);
        assert_eq!(mem_hashes.len(), 3);

        let mem_default = adapter.get_default_account().map(|a| a.script_hash());
        let wallet_default = adapter
            .wallet
            .default_account()
            .map(|k| script_hash_to_uint160(&k.script_hash).unwrap());
        assert_eq!(mem_default, wallet_default);
        let flagged: Vec<_> = adapter
            .get_accounts()
            .into_iter()
            .filter(|a| a.is_default())
            .map(|a| a.script_hash())
            .collect();
        assert_eq!(flagged, mem_default.into_iter().collect::<Vec<_>>());

        let reloaded =
            TeeWalletAdapter::from_wallet_provider(&wallet_provider, settings, &wallet_path)
                .unwrap();
        let disk_hashes: std::collections::HashSet<_> = reloaded
            .get_accounts()
            .into_iter()
            .map(|a| a.script_hash())
            .collect();
        assert_eq!(disk_hashes, mem_hashes);
        assert_eq!(
            reloaded.get_default_account().map(|a| a.script_hash()),
            mem_default
        );
    }

    #[test]
    fn tee_wallet_adapter_syncs_after_post_commit_unlink_error() {
        let temp = tempdir().expect("temp dir");
        let enclave = Arc::new(crate::tee::TeeEnclave::new(crate::tee::EnclaveConfig {
            backend: crate::tee::TeeBackend::Software,
            simulation: false,
            debug_mode: false,
            sealed_data_path: temp.path().join("tee-runtime"),
            ..Default::default()
        }));
        enclave.initialize().expect("init enclave");
        let wallet_provider = TeeWalletProvider::new(enclave).expect("wallet provider");
        let settings = Arc::new(ProtocolSettings::default());
        let wallet_path = temp.path().join("wallet");
        let adapter = TeeWalletAdapter::from_wallet_provider(
            &wallet_provider,
            Arc::clone(&settings),
            &wallet_path,
        )
        .expect("tee wallet adapter");

        let first = adapter.get_default_account().unwrap().script_hash();
        let k2 = KeyPair::generate().unwrap();
        let second = adapter
            .create_account(k2.private_key())
            .unwrap()
            .script_hash();
        // Replace key file with a directory so `std::fs::remove_file` fails post-commit.
        let key_file = wallet_path.join(format!(
            "key_{}.json",
            neo_cryptography::Hex::encode(&uint160_to_script_hash_bytes(&first)[..8])
        ));
        std::fs::remove_file(&key_file).unwrap();
        std::fs::create_dir(&key_file).unwrap();

        assert!(adapter.delete_account(&first).is_err());
        assert!(!adapter.contains(&first));
        assert_eq!(
            adapter.get_default_account().map(|a| a.script_hash()),
            Some(second)
        );
    }
}
