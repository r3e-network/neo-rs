//! Base wallet abstraction, error type, version, and manager.
//!
//! Ported from `neo-core`'s `wallets::wallet` and `wallets::version`. The trait
//! is made async and focused on key/account management: balance queries,
//! transfer construction and transaction signing require the ledger and
//! smart-contract engine (forbidden dependencies here) and are therefore left as
//! task 89 alignment hooks rather than ported.

use crate::account::WalletAccount;
use crate::key_pair::KeyPair;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::contract_scripts::Contract;
use std::fmt;
use std::sync::Arc;

/// Result type for wallet operations.
pub type WalletResult<T> = std::result::Result<T, WalletError>;

/// Wallet-specific errors.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum WalletError {
    /// The supplied password is incorrect.
    #[error("Invalid password")]
    InvalidPassword,

    /// The wallet holds key material it cannot encrypt before persisting.
    ///
    /// NEP-6 stores private keys only in encrypted form, so writing a wallet
    /// that has no password available would silently discard them.
    #[error("Wallet password required to encrypt private keys before saving")]
    MissingPassword,

    /// The requested account does not exist in the wallet.
    #[error("Account not found: {0}")]
    AccountNotFound(UInt160),

    /// No wallet file exists at the given path.
    #[error("Wallet file not found: {0}")]
    WalletFileNotFound(String),

    /// The wallet file is not a valid NEP-6 document.
    #[error("Invalid wallet format")]
    InvalidWalletFormat,

    /// The wallet is locked and must be unlocked first.
    #[error("Wallet is locked")]
    WalletLocked,

    /// The account is locked and its key is unavailable.
    #[error("Account is locked")]
    AccountLocked,

    /// The wallet lacks sufficient balance for the operation.
    #[error("Insufficient funds")]
    InsufficientFunds,

    /// Building the transaction failed.
    #[error("Transaction creation failed: {0}")]
    TransactionCreationFailed(String),

    /// Signing the data failed.
    #[error("Signing failed: {0}")]
    SigningFailed(String),

    /// A cryptographic primitive (ECC / hashing / point) operation failed.
    #[error("Crypto error: {0}")]
    Crypto(String),

    /// A NEP-2 encrypted key is malformed.
    #[error("Invalid NEP-2 key: {0}")]
    InvalidNep2Key(String),

    /// A WIF string is malformed.
    #[error("Invalid WIF: {0}")]
    InvalidWif(String),

    /// A private key is malformed.
    #[error("Invalid private key: {0}")]
    InvalidPrivateKey(String),

    /// scrypt key derivation failed.
    #[error("Scrypt error: {0}")]
    Scrypt(String),

    /// AES encryption/decryption failed.
    #[error("AES error: {0}")]
    Aes(String),

    /// An I/O error occurred during a wallet operation.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// Any other wallet error.
    #[error("Other error: {0}")]
    Other(String),
}

/// A semantic version triple used by wallet file formats (C# `Version`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    /// Major component.
    pub major: u8,
    /// Minor component.
    pub minor: u8,
    /// Build/patch component.
    pub build: u8,
}

impl Version {
    /// Creates a version from its three components.
    #[must_use]
    pub const fn new(major: u8, minor: u8, build: u8) -> Self {
        Self {
            major,
            minor,
            build,
        }
    }

    /// The NEP-6 wallet format version (`1.0.0`).
    #[must_use]
    pub const fn nep6() -> Self {
        Self::new(1, 0, 0)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.build)
    }
}

impl Default for Version {
    fn default() -> Self {
        Self::nep6()
    }
}

/// The base trait for all wallet implementations (C# `Wallet` abstract class).
///
/// Synchronous and key-management focused. Ledger-backed operations (balances,
/// unclaimed GAS, transfer/transaction building and signing) are intentionally
/// omitted; see the task 89 alignment hooks in the crate handoff report.
pub trait Wallet: Send + Sync {
    /// The name of the wallet.
    fn name(&self) -> &str;

    /// The path of the wallet file.
    fn path(&self) -> Option<&str>;

    /// The version of the wallet.
    fn version(&self) -> &Version;

    /// Checks whether the wallet contains the specified account.
    fn contains(&self, script_hash: &UInt160) -> bool;

    /// Creates a new account with the specified private key.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError`] when the key is invalid or the account exists.
    fn create_account(&self, private_key: &[u8]) -> WalletResult<Arc<dyn WalletAccount>>;

    /// Creates a new account with the specified contract and optional key pair.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError`] when the account cannot be created.
    fn create_account_with_contract(
        &self,
        contract: Contract,
        key_pair: Option<KeyPair>,
    ) -> WalletResult<Arc<dyn WalletAccount>>;

    /// Creates a new watch-only account for the specified script hash.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError`] when the account cannot be created.
    fn create_account_watch_only(
        &self,
        script_hash: UInt160,
    ) -> WalletResult<Arc<dyn WalletAccount>>;

    /// Deletes the specified account from the wallet.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError`] when the account cannot be removed.
    fn delete_account(&self, script_hash: &UInt160) -> WalletResult<bool>;

    /// Gets the account with the specified script hash.
    fn get_account(&self, script_hash: &UInt160) -> Option<Arc<dyn WalletAccount>>;

    /// Gets all accounts in the wallet.
    fn get_accounts(&self) -> Vec<Arc<dyn WalletAccount>>;

    /// Returns the total number of accounts in the wallet without cloning account handles.
    fn account_count(&self) -> usize {
        self.get_accounts().len()
    }

    /// Returns at most `limit` accounts together with the total account count.
    ///
    /// Wallet implementations holding large indexed account sets override this to
    /// avoid allocating and cloning handles past `limit`.
    fn get_accounts_bounded(&self, limit: usize) -> (Vec<Arc<dyn WalletAccount>>, usize) {
        let accounts = self.get_accounts();
        let total = accounts.len();
        (accounts.into_iter().take(limit).collect(), total)
    }

    /// Gets the default account.
    fn get_default_account(&self) -> Option<Arc<dyn WalletAccount>>;

    /// Sets the default account.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::AccountNotFound`] when the account is missing.
    fn set_default_account(&self, script_hash: &UInt160) -> WalletResult<()>;

    /// Imports an account from a WIF (Wallet Import Format) private key.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::InvalidWif`] for malformed input.
    fn import_wif(&self, wif: &str) -> WalletResult<Arc<dyn WalletAccount>>;

    /// Imports an account from a NEP-2 encrypted private key.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::InvalidNep2Key`] or [`WalletError::InvalidPassword`].
    fn import_nep2(&self, nep2_key: &str, password: &str) -> WalletResult<Arc<dyn WalletAccount>>;

    /// Exports the wallet to the specified path.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::Io`] when the file cannot be written.
    fn export(&self, path: &str, password: &str) -> WalletResult<()>;

    /// Changes the password protecting every encrypted key in the wallet.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::InvalidPassword`] when the old password is wrong.
    fn change_password(&self, old_password: &str, new_password: &str) -> WalletResult<bool>;

    /// Signs the supplied preimage with the specified account's key.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::AccountLocked`] or [`WalletError::SigningFailed`].
    fn sign(&self, data: &[u8], script_hash: &UInt160) -> WalletResult<Vec<u8>>;

    /// Unlocks every account with the supplied password.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::InvalidPassword`] when the password is wrong.
    fn unlock(&self, password: &str) -> WalletResult<bool>;

    /// Locks the wallet.
    fn lock(&self);

    /// Checks whether the specified password is correct.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError`] when verification encounters a fatal error.
    fn verify_password(&self, password: &str) -> WalletResult<bool>;

    /// Saves the wallet to disk.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::Io`] when the file cannot be written.
    fn save(&self) -> WalletResult<()>;
}

/// Factory that can create/open a concrete wallet format for a path.
pub trait WalletFactory: Send + Sync {
    /// Returns whether this factory handles the given path.
    fn handle(&self, path: &str) -> bool;

    /// Creates a new wallet at the path.
    ///
    /// # Errors
    ///
    /// Returns a string error when creation fails.
    fn create_wallet(
        &self,
        name: &str,
        path: &str,
        password: &str,
        settings: &Arc<ProtocolSettings>,
    ) -> Result<Box<dyn Wallet>, String>;

    /// Opens an existing wallet at the path.
    ///
    /// # Errors
    ///
    /// Returns a string error when opening fails.
    fn open_wallet(
        &self,
        path: &str,
        password: &str,
        settings: &Arc<ProtocolSettings>,
    ) -> Result<Box<dyn Wallet>, String>;
}

/// Static wallet factory methods (C# `Wallet` static methods).
pub struct WalletManager {
    factories: Vec<Box<dyn WalletFactory>>,
}

impl std::fmt::Debug for WalletManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalletManager")
            .field("factories", &self.factories.len())
            .finish()
    }
}

impl WalletManager {
    /// Creates a new wallet manager with no registered factories.
    #[must_use]
    pub fn new() -> Self {
        Self {
            factories: Vec::new(),
        }
    }

    /// Registers a wallet factory.
    pub fn register_factory(&mut self, factory: Box<dyn WalletFactory>) {
        self.factories.push(factory);
    }

    /// Creates a new wallet using the factory that handles the path.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::Other`] when no suitable factory is registered.
    pub fn create_wallet(
        &self,
        name: &str,
        path: &str,
        password: &str,
        settings: &Arc<ProtocolSettings>,
    ) -> WalletResult<Box<dyn Wallet>> {
        let factory = self.factory_for(path)?;
        factory
            .create_wallet(name, path, password, settings)
            .map_err(WalletError::Other)
    }

    /// Opens an existing wallet using the factory that handles the path.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::Other`] when no suitable factory is registered.
    pub fn open_wallet(
        &self,
        path: &str,
        password: &str,
        settings: &Arc<ProtocolSettings>,
    ) -> WalletResult<Box<dyn Wallet>> {
        let factory = self.factory_for(path)?;
        factory
            .open_wallet(path, password, settings)
            .map_err(WalletError::Other)
    }

    /// Migrates a wallet from one format/path to another, copying all accounts.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError`] when either wallet cannot be opened/created or an
    /// account cannot be copied.
    pub fn migrate_wallet(
        &self,
        old_path: &str,
        new_path: &str,
        password: &str,
        settings: &Arc<ProtocolSettings>,
    ) -> WalletResult<Box<dyn Wallet>> {
        let old_factory = self
            .get_factory(old_path)
            .ok_or_else(|| WalletError::Other("No suitable factory for old wallet".to_string()))?;
        let new_factory = self
            .get_factory(new_path)
            .ok_or_else(|| WalletError::Other("No suitable factory for new wallet".to_string()))?;

        let old_wallet = old_factory
            .open_wallet(old_path, password, settings)
            .map_err(WalletError::Other)?;
        let new_wallet = new_factory
            .create_wallet(old_wallet.name(), new_path, password, settings)
            .map_err(WalletError::Other)?;

        let result = (|| -> WalletResult<()> {
            for account in old_wallet.get_accounts() {
                if let Some(key_pair) = account.get_key() {
                    if let Some(contract) = account.contract() {
                        new_wallet
                            .create_account_with_contract(contract.clone(), Some(key_pair))?;
                    } else {
                        new_wallet.create_account(key_pair.private_key())?;
                    }
                } else if account.has_key() {
                    return Err(WalletError::AccountLocked);
                } else if let Some(contract) = account.contract() {
                    new_wallet.create_account_with_contract(contract.clone(), None)?;
                } else {
                    new_wallet.create_account_watch_only(account.script_hash())?;
                }
            }

            new_wallet.save()
        })();
        if let Err(err) = result {
            drop(new_wallet);
            let _ = std::fs::remove_file(new_path);
            return Err(err);
        }
        Ok(new_wallet)
    }

    /// Gets the appropriate factory for the specified path.
    fn get_factory(&self, path: &str) -> Option<&dyn WalletFactory> {
        self.factories
            .iter()
            .find(|factory| factory.handle(path))
            .map(|factory| &**factory)
    }

    /// Resolves the factory handling `path`, reporting a missing one with the
    /// shared "no suitable factory" error of the `WalletManager` entry points.
    fn factory_for(&self, path: &str) -> WalletResult<&dyn WalletFactory> {
        self.get_factory(path)
            .ok_or_else(|| WalletError::Other("No suitable factory found".to_string()))
    }
}

impl Default for WalletManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Marker re-export so downstream integrators can reference the asset id type
/// without pulling `neo-primitives` directly (kept for API parity with neo-core).
pub type AssetId = UInt256;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_display_and_defaults() {
        assert_eq!(Version::new(1, 0, 0).to_string(), "1.0.0");
        assert_eq!(Version::default(), Version::nep6());
    }

    #[test]
    fn wallet_manager_without_factory_reports_other() {
        let manager = WalletManager::new();
        let settings = Arc::new(ProtocolSettings::default_settings());
        // `open_wallet` returns `Result<Box<dyn Wallet>, _>`; the `Ok` type is
        // not `Debug`, so match on the result instead of using `unwrap_err`.
        let result = manager.open_wallet("missing.json", "pw", &settings);
        assert!(matches!(result, Err(WalletError::Other(_))));
    }

    #[test]
    fn migrate_wallet_fails_closed_on_locked_key_and_keeps_watch_contract() {
        struct LockedFactory(Arc<dyn Wallet>);
        impl WalletFactory for LockedFactory {
            fn handle(&self, path: &str) -> bool {
                path.ends_with(".old")
            }
            fn create_wallet(
                &self,
                _name: &str,
                _path: &str,
                _password: &str,
                _settings: &Arc<ProtocolSettings>,
            ) -> Result<Box<dyn Wallet>, String> {
                Err("unused".into())
            }
            fn open_wallet(
                &self,
                _path: &str,
                _password: &str,
                _settings: &Arc<ProtocolSettings>,
            ) -> Result<Box<dyn Wallet>, String> {
                struct Wrapper(Arc<dyn Wallet>);
                impl Wallet for Wrapper {
                    fn name(&self) -> &str {
                        self.0.name()
                    }
                    fn path(&self) -> Option<&str> {
                        self.0.path()
                    }
                    fn version(&self) -> &Version {
                        self.0.version()
                    }
                    fn contains(&self, script_hash: &UInt160) -> bool {
                        self.0.contains(script_hash)
                    }
                    fn create_account(
                        &self,
                        private_key: &[u8],
                    ) -> WalletResult<Arc<dyn WalletAccount>> {
                        self.0.create_account(private_key)
                    }
                    fn create_account_with_contract(
                        &self,
                        contract: Contract,
                        key: Option<KeyPair>,
                    ) -> WalletResult<Arc<dyn WalletAccount>> {
                        self.0.create_account_with_contract(contract, key)
                    }
                    fn create_account_watch_only(
                        &self,
                        script_hash: UInt160,
                    ) -> WalletResult<Arc<dyn WalletAccount>> {
                        self.0.create_account_watch_only(script_hash)
                    }
                    fn delete_account(&self, script_hash: &UInt160) -> WalletResult<bool> {
                        self.0.delete_account(script_hash)
                    }
                    fn get_account(&self, script_hash: &UInt160) -> Option<Arc<dyn WalletAccount>> {
                        self.0.get_account(script_hash)
                    }
                    fn get_accounts(&self) -> Vec<Arc<dyn WalletAccount>> {
                        self.0.get_accounts()
                    }
                    fn get_default_account(&self) -> Option<Arc<dyn WalletAccount>> {
                        self.0.get_default_account()
                    }
                    fn set_default_account(&self, script_hash: &UInt160) -> WalletResult<()> {
                        self.0.set_default_account(script_hash)
                    }
                    fn import_wif(&self, wif: &str) -> WalletResult<Arc<dyn WalletAccount>> {
                        self.0.import_wif(wif)
                    }
                    fn import_nep2(
                        &self,
                        nep2_key: &str,
                        password: &str,
                    ) -> WalletResult<Arc<dyn WalletAccount>> {
                        self.0.import_nep2(nep2_key, password)
                    }
                    fn export(&self, path: &str, password: &str) -> WalletResult<()> {
                        self.0.export(path, password)
                    }
                    fn change_password(&self, old: &str, new: &str) -> WalletResult<bool> {
                        self.0.change_password(old, new)
                    }
                    fn sign(&self, data: &[u8], script_hash: &UInt160) -> WalletResult<Vec<u8>> {
                        self.0.sign(data, script_hash)
                    }
                    fn unlock(&self, password: &str) -> WalletResult<bool> {
                        self.0.unlock(password)
                    }
                    fn lock(&self) {
                        self.0.lock();
                    }
                    fn verify_password(&self, password: &str) -> WalletResult<bool> {
                        self.0.verify_password(password)
                    }
                    fn save(&self) -> WalletResult<()> {
                        self.0.save()
                    }
                }
                Ok(Box::new(Wrapper(self.0.clone())))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let settings = Arc::new(ProtocolSettings::default_settings());
        let old_path = dir.path().join("old.json");
        let old: Arc<dyn Wallet> = Arc::from(
            crate::nep6::Nep6WalletFactory
                .create_wallet("old", old_path.to_str().unwrap(), "pw", &settings)
                .unwrap(),
        );
        let key = KeyPair::generate().unwrap();
        old.create_account(key.private_key()).unwrap();
        old.lock();

        let mut manager = WalletManager::new();
        manager.register_factory(Box::new(LockedFactory(old)));
        manager.register_factory(Box::new(crate::nep6::Nep6WalletFactory));
        let out = dir.path().join("migrated.json");
        let err = manager
            .migrate_wallet("src.old", out.to_str().unwrap(), "pw", &settings)
            .err()
            .expect("locked keyed account must fail closed");
        assert!(matches!(err, WalletError::AccountLocked), "got {err:?}");
        assert!(!out.exists(), "failed migration must remove target file");

        assert!(
            manager
                .factories
                .iter()
                .find(|f| f.handle("src.old"))
                .unwrap()
                .open_wallet("src.old", "pw", &settings)
                .unwrap()
                .unlock("pw")
                .unwrap()
        );
        let retried = manager
            .migrate_wallet("src.old", out.to_str().unwrap(), "pw", &settings)
            .expect("retry after unlock must succeed");
        assert_eq!(retried.get_accounts().len(), 1);
        assert!(out.exists());

        // Keyless contract account preserves contract metadata when migrated.
        let src_watch = dir.path().join("watch.json");
        let dst_watch = dir.path().join("watch_out.json");
        let src_wallet = crate::nep6::Nep6WalletFactory
            .create_wallet("watch", src_watch.to_str().unwrap(), "pw", &settings)
            .unwrap();
        let pt = KeyPair::generate().unwrap().get_public_key_point().unwrap();
        let contract = Contract::create_multi_sig_contract(1, &[pt]);
        let expected_hash = contract.script_hash();
        src_wallet
            .create_account_with_contract(contract.clone(), None)
            .unwrap();
        src_wallet.save().unwrap();

        let migrated = manager
            .migrate_wallet(
                src_watch.to_str().unwrap(),
                dst_watch.to_str().unwrap(),
                "pw",
                &settings,
            )
            .unwrap();
        let acct = migrated.get_account(&expected_hash).expect("watch account");
        assert!(!acct.has_key());
        assert_eq!(acct.contract().unwrap().script, contract.script);
    }
}
