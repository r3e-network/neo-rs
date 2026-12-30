//! Building blocks for wallets whose signing keys live outside this process.
//!
//! Hardware (HSM) and enclave (TEE) wallets differ only in *how* a key signs.
//! Everything else — the single-signature account, the account index with its
//! default-account pointer and transaction signing for the signers a wallet
//! owns — lives here, so each adapter only contributes a [`SigningBackend`].

use crate::account::{Contract, WalletAccount, Witness};
use crate::helper::Helper;
use crate::helper::witness_from_signature;
use crate::wallet::{WalletError, WalletResult};
use neo_cryptography::{ECCurve, ECPoint};
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::transaction::Transaction;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The key-holding side of an [`ExternalKeyAccount`]: an HSM, an enclave, ...
pub trait SigningBackend: Send + Sync + 'static {
    /// Short name of the key holder, used in error messages (`"HSM"`, `"TEE"`).
    fn kind(&self) -> &'static str;

    /// Signs `data` with the account key.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::AccountLocked`] while the key is locked, or
    /// [`WalletError::SigningFailed`] when the key holder rejects the request.
    fn sign_data(&self, data: &[u8]) -> WalletResult<Vec<u8>>;

    /// Whether the key is currently locked.
    fn is_locked(&self) -> bool;

    /// Locks the key.
    fn lock(&self);

    /// Unlocks the key with `password`.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::InvalidPassword`] when the key holder rejects it.
    fn unlock(&self, password: &str) -> WalletResult<bool>;

    /// Checks `password` without leaving the key unlocked.
    ///
    /// # Errors
    ///
    /// Returns an error when the check itself fails; a rejected password is
    /// reported as `Ok(false)`.
    fn verify_password(&self, password: &str) -> WalletResult<bool>;
}

/// A single-signature [`WalletAccount`] whose key never enters this process.
pub struct ExternalKeyAccount<B: SigningBackend> {
    script_hash: UInt160,
    label: Option<String>,
    is_default: AtomicBool,
    contract: Contract,
    protocol_settings: Arc<ProtocolSettings>,
    backend: B,
}

impl<B: SigningBackend> std::fmt::Debug for ExternalKeyAccount<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalKeyAccount")
            .field("script_hash", &self.script_hash)
            .field("label", &self.label)
            .field("is_default", &self.is_default.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl<B: SigningBackend> ExternalKeyAccount<B> {
    /// Creates the account for `public_key`.
    ///
    /// # Errors
    ///
    /// Returns an error when the public key is not a valid secp256r1 point or
    /// `script_hash` is not the hash of its signature contract.
    pub fn new(
        backend: B,
        protocol_settings: Arc<ProtocolSettings>,
        label: Option<String>,
        public_key: &[u8],
        script_hash: [u8; 20],
    ) -> WalletResult<Self> {
        let script_hash = UInt160::from_bytes(&script_hash)
            .map_err(|error| WalletError::Other(error.to_string()))?;
        let contract = signature_contract(public_key)?;
        if contract.script_hash() != script_hash {
            return Err(WalletError::Other(format!(
                "Script hash mismatch for {} key {script_hash}",
                backend.kind()
            )));
        }

        Ok(Self {
            script_hash,
            label,
            is_default: AtomicBool::new(false),
            contract,
            protocol_settings,
            backend,
        })
    }

    /// Signs `data` with the key held by the backend.
    pub fn sign_data(&self, data: &[u8]) -> WalletResult<Vec<u8>> {
        self.backend.sign_data(data)
    }

    /// Reflects the owning wallet's default-account pointer in this account.
    fn set_default(&self, is_default: bool) {
        self.is_default.store(is_default, Ordering::SeqCst);
    }
}

impl<B: SigningBackend> WalletAccount for ExternalKeyAccount<B> {
    fn script_hash(&self) -> UInt160 {
        self.script_hash
    }

    fn address(&self) -> String {
        Helper::to_address(&self.script_hash, self.protocol_settings.address_version)
    }

    fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    fn set_label(&mut self, label: Option<String>) {
        self.label = label;
    }

    fn is_default(&self) -> bool {
        self.is_default.load(Ordering::SeqCst)
    }

    fn set_is_default(&mut self, is_default: bool) {
        self.is_default.store(is_default, Ordering::SeqCst);
    }

    fn is_locked(&self) -> bool {
        self.backend.is_locked()
    }

    fn has_key(&self) -> bool {
        true
    }

    fn get_key(&self) -> Option<crate::key_pair::KeyPair> {
        None
    }

    fn contract(&self) -> Option<&Contract> {
        Some(&self.contract)
    }

    /// The account is bound to its backend key, so only a contract for the
    /// same script hash replaces the stored one.
    fn set_contract(&mut self, contract: Option<Contract>) {
        if let Some(contract) = contract
            && contract.script_hash() == self.script_hash
        {
            self.contract = contract;
        }
    }

    fn protocol_settings(&self) -> &Arc<ProtocolSettings> {
        &self.protocol_settings
    }

    fn unlock(&mut self, password: &str) -> WalletResult<bool> {
        self.backend.unlock(password)
    }

    fn lock(&mut self) {
        self.backend.lock();
    }

    fn verify_password(&self, password: &str) -> WalletResult<bool> {
        self.backend.verify_password(password)
    }

    fn export_wif(&self) -> WalletResult<String> {
        Err(WalletError::Other(format!(
            "{} accounts cannot export WIF",
            self.backend.kind()
        )))
    }

    fn export_nep2(&self, _password: &str) -> WalletResult<String> {
        Err(WalletError::Other(format!(
            "{} accounts cannot export NEP-2",
            self.backend.kind()
        )))
    }

    fn create_witness(&self, sign_data: &[u8]) -> WalletResult<Witness> {
        witness_from_signature(&self.sign_data(sign_data)?, &self.contract.script)
    }
}

struct AccountIndexInner<B: SigningBackend> {
    accounts: HashMap<UInt160, Arc<ExternalKeyAccount<B>>>,
    default: Option<UInt160>,
}

/// The accounts of an external-key wallet, indexed by script hash, with one
/// of them marked as the wallet default.
pub struct AccountIndex<B: SigningBackend> {
    inner: RwLock<AccountIndexInner<B>>,
}

impl<B: SigningBackend> std::fmt::Debug for AccountIndex<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.inner.read();
        f.debug_struct("AccountIndex")
            .field("accounts", &inner.accounts.len())
            .field("default", &inner.default)
            .finish()
    }
}

impl<B: SigningBackend> AccountIndex<B> {
    /// Indexes `accounts` and marks `default` as the default account.
    pub fn new(accounts: HashMap<UInt160, Arc<ExternalKeyAccount<B>>>, default: UInt160) -> Self {
        let mut inner = AccountIndexInner {
            accounts,
            default: None,
        };
        Self::mark_default_locked(&mut inner, Some(default));
        Self {
            inner: RwLock::new(inner),
        }
    }

    fn mark_default_locked(inner: &mut AccountIndexInner<B>, default: Option<UInt160>) {
        let default = default.filter(|hash| inner.accounts.contains_key(hash));
        inner.default = default;
        for (script_hash, account) in &inner.accounts {
            account.set_default(Some(*script_hash) == default);
        }
    }

    /// Whether an account with this script hash is indexed.
    pub fn contains(&self, script_hash: &UInt160) -> bool {
        self.inner.read().accounts.contains_key(script_hash)
    }

    /// The account with this script hash, with its concrete backend.
    pub fn account(&self, script_hash: &UInt160) -> Option<Arc<ExternalKeyAccount<B>>> {
        self.inner.read().accounts.get(script_hash).cloned()
    }

    /// Script hash of the default account, if any.
    pub fn default_hash(&self) -> Option<UInt160> {
        self.inner.read().default
    }

    /// The account with this script hash.
    pub fn get_account(&self, script_hash: &UInt160) -> Option<Arc<dyn WalletAccount>> {
        self.account(script_hash)
            .map(|account| account as Arc<dyn WalletAccount>)
    }

    /// Every indexed account.
    pub fn get_accounts(&self) -> Vec<Arc<dyn WalletAccount>> {
        self.inner
            .read()
            .accounts
            .values()
            .cloned()
            .map(|account| account as Arc<dyn WalletAccount>)
            .collect()
    }

    /// The default account, if any.
    pub fn get_default_account(&self) -> Option<Arc<dyn WalletAccount>> {
        let inner = self.inner.read();
        let default = inner.default?;
        inner
            .accounts
            .get(&default)
            .cloned()
            .map(|account| account as Arc<dyn WalletAccount>)
    }

    /// Adds `account`, making it the default when `make_default` is set.
    pub fn insert(
        &self,
        script_hash: UInt160,
        account: Arc<ExternalKeyAccount<B>>,
        make_default: bool,
    ) {
        let mut inner = self.inner.write();
        if make_default {
            let old = inner.accounts.insert(script_hash, Arc::clone(&account));
            if let Some(old) = old
                && !Arc::ptr_eq(&old, &account)
            {
                old.set_default(false);
            }
            Self::mark_default_locked(&mut inner, Some(script_hash));
        } else {
            account.set_default(inner.default == Some(script_hash));
            let old = inner.accounts.insert(script_hash, Arc::clone(&account));
            if let Some(old) = old
                && !Arc::ptr_eq(&old, &account)
            {
                old.set_default(false);
            }
        }
    }

    /// Removes the account and reports whether it was the default, in which
    /// case the wallet is left without one until [`Self::mark_default`].
    pub fn remove(&self, script_hash: &UInt160) -> bool {
        let mut inner = self.inner.write();
        let Some(removed) = inner.accounts.remove(script_hash) else {
            return false;
        };
        removed.set_default(false);
        let was_default = inner.default == Some(*script_hash);
        if was_default {
            Self::mark_default_locked(&mut inner, None);
        }
        was_default
    }

    /// Script hash of an arbitrary indexed account.
    pub fn first_account_hash(&self) -> Option<UInt160> {
        self.inner.read().accounts.keys().next().copied()
    }

    /// Marks the indexed account `script_hash` as the default.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::AccountNotFound`] when no such account is indexed.
    pub fn set_default(&self, script_hash: &UInt160) -> WalletResult<()> {
        let mut inner = self.inner.write();
        if !inner.accounts.contains_key(script_hash) {
            return Err(WalletError::AccountNotFound(*script_hash));
        }
        Self::mark_default_locked(&mut inner, Some(*script_hash));
        Ok(())
    }

    /// Moves the default-account pointer; `None` leaves the wallet defaultless.
    pub fn mark_default(&self, default: Option<UInt160>) {
        let mut inner = self.inner.write();
        Self::mark_default_locked(&mut inner, default);
    }

    /// Signs `data` with the account `script_hash`.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::AccountNotFound`] for a foreign script hash.
    pub fn sign(&self, data: &[u8], script_hash: &UInt160) -> WalletResult<Vec<u8>> {
        self.account(script_hash)
            .ok_or(WalletError::AccountNotFound(*script_hash))?
            .sign_data(data)
    }

    /// Signs every transaction signer owned by this wallet, placing each
    /// witness at the index matching its signer so multi-signer witness
    /// alignment is preserved.
    pub fn sign_transaction(&self, transaction: &mut Transaction) -> WalletResult<()> {
        let signer_hashes: Vec<UInt160> = transaction
            .signers()
            .iter()
            .map(|signer| signer.account)
            .collect();

        let mut updated = transaction.witnesses().to_vec();
        if updated.len() < signer_hashes.len() {
            updated.resize_with(signer_hashes.len(), neo_protocol::witness::Witness::new);
        }

        let mut any_signed = false;
        for (idx, script_hash) in signer_hashes.iter().enumerate() {
            if let Some(account) = self.account(script_hash) {
                let sign_data = get_sign_data_vec(transaction, account.protocol_settings().network)
                    .map_err(|error| WalletError::SigningFailed(error.to_string()))?;
                updated[idx] = account.create_witness(&sign_data)?;
                any_signed = true;
            }
        }
        if any_signed {
            transaction.set_witnesses(updated);
        }

        Ok(())
    }
}

/// Creates the single-signature contract of `public_key`.
fn signature_contract(public_key: &[u8]) -> WalletResult<Contract> {
    let point = ECPoint::new(ECCurve::Secp256r1, public_key.to_vec())
        .map_err(|error| WalletError::SigningFailed(error.to_string()))?;
    Ok(Contract::create_signature_contract(point))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key_pair::KeyPair;

    struct DummyBackend;

    impl SigningBackend for DummyBackend {
        fn kind(&self) -> &'static str {
            "DUMMY"
        }

        fn sign_data(&self, _data: &[u8]) -> WalletResult<Vec<u8>> {
            Err(WalletError::AccountLocked)
        }

        fn is_locked(&self) -> bool {
            false
        }

        fn lock(&self) {}

        fn unlock(&self, _password: &str) -> WalletResult<bool> {
            Ok(true)
        }

        fn verify_password(&self, _password: &str) -> WalletResult<bool> {
            Ok(true)
        }
    }

    #[test]
    fn account_index_concurrent_default_and_remove_consistent() {
        let cfg = Arc::new(ProtocolSettings::default());
        let k1 = KeyPair::generate().unwrap();
        let k2 = KeyPair::generate().unwrap();
        let a1 = Arc::new(
            ExternalKeyAccount::new(
                DummyBackend,
                Arc::clone(&cfg),
                None,
                &k1.compressed_public_key(),
                k1.get_script_hash().to_bytes().try_into().unwrap(),
            )
            .unwrap(),
        );
        let a2 = Arc::new(
            ExternalKeyAccount::new(
                DummyBackend,
                cfg,
                None,
                &k2.compressed_public_key(),
                k2.get_script_hash().to_bytes().try_into().unwrap(),
            )
            .unwrap(),
        );
        let h1 = a1.script_hash();
        let h2 = a2.script_hash();
        let mut map = HashMap::new();
        map.insert(h1, Arc::clone(&a1));
        map.insert(h2, Arc::clone(&a2));
        let index = Arc::new(AccountIndex::new(map, h1));

        for _ in 0..100 {
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let i1 = Arc::clone(&index);
            let b1 = Arc::clone(&barrier);
            let t1 = std::thread::spawn(move || {
                b1.wait();
                let _ = i1.set_default(&h2);
            });
            let i2 = Arc::clone(&index);
            let b2 = Arc::clone(&barrier);
            let acc1 = Arc::clone(&a1);
            let t2 = std::thread::spawn(move || {
                b2.wait();
                let _ = i2.remove(&h1);
                i2.insert(h1, acc1, false);
            });
            let i3 = Arc::clone(&index);
            let b3 = Arc::clone(&barrier);
            let t3 = std::thread::spawn(move || {
                b3.wait();
                let _ = i3.set_default(&h1);
            });
            t1.join().unwrap();
            t2.join().unwrap();
            t3.join().unwrap();

            let def = index.default_hash();
            let flagged: Vec<UInt160> = index
                .get_accounts()
                .into_iter()
                .filter(|a| a.is_default())
                .map(|a| a.script_hash())
                .collect();
            match def {
                Some(h) => {
                    assert!(index.contains(&h));
                    assert_eq!(flagged, vec![h]);
                }
                None => assert!(flagged.is_empty()),
            }
        }
    }

    #[test]
    fn account_index_insert_clears_displaced_default() {
        let cfg = Arc::new(ProtocolSettings::default());
        let k1 = KeyPair::generate().unwrap();
        let h1 = k1.get_script_hash();
        let pk = k1.compressed_public_key();
        let pkh: [u8; 20] = h1.to_bytes().try_into().unwrap();
        let a1 = Arc::new(
            ExternalKeyAccount::new(DummyBackend, Arc::clone(&cfg), None, &pk, pkh).unwrap(),
        );
        let a2 = Arc::new(
            ExternalKeyAccount::new(DummyBackend, Arc::clone(&cfg), None, &pk, pkh).unwrap(),
        );
        let a3 = Arc::new(ExternalKeyAccount::new(DummyBackend, cfg, None, &pk, pkh).unwrap());

        let mut map = HashMap::new();
        map.insert(h1, Arc::clone(&a1));
        let index = AccountIndex::new(map, h1);
        assert!(a1.is_default());

        index.insert(h1, Arc::clone(&a2), false);
        assert!(!a1.is_default());
        assert!(a2.is_default());

        index.insert(h1, Arc::clone(&a3), true);
        assert!(!a2.is_default());
        assert!(a3.is_default());

        // Re-inserting the same Arc leaves it marked default.
        index.insert(h1, Arc::clone(&a3), false);
        assert!(a3.is_default());
    }

    #[test]
    fn account_index_ignores_absent_default_hash() {
        let cfg = Arc::new(ProtocolSettings::default());
        let k1 = KeyPair::generate().unwrap();
        let k2 = KeyPair::generate().unwrap();
        let h1 = k1.get_script_hash();
        let h2 = k2.get_script_hash();
        let pk1 = k1.compressed_public_key();
        let pkh1: [u8; 20] = h1.to_bytes().try_into().unwrap();
        let a1 = Arc::new(ExternalKeyAccount::new(DummyBackend, cfg, None, &pk1, pkh1).unwrap());

        let mut map = HashMap::new();
        map.insert(h1, Arc::clone(&a1));
        let index = AccountIndex::new(map, h2);
        assert_eq!(index.default_hash(), None);
        assert!(!a1.is_default());

        index.set_default(&h1).unwrap();
        assert_eq!(index.default_hash(), Some(h1));
        index.mark_default(Some(h2));
        assert_eq!(index.default_hash(), None);
        assert!(!a1.is_default());
    }
}
