use super::account::Nep6Account;
use super::file_format::{
    Nep6WalletFile, account_to_file, build_account, format_nep6_version, parse_version,
    to_pretty_json,
};
use crate::account::{Contract, StandardWalletAccount, UnlockState, WalletAccount};
use crate::key_pair::KeyPair;
use crate::nep2::ScryptParameters;
use crate::wallet::{Version, Wallet, WalletError, WalletResult};
use neo_primitives::{UInt160, durable_fs};
use neo_protocol::ProtocolSettings;
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use zeroize::Zeroizing;

/// Upper bound on NEP-6 JSON file size read from disk (16 MiB).
const MAX_NEP6_FILE_BYTES: usize = 16 * 1024 * 1024;
/// Upper bound on accounts in a single NEP-6 wallet document to bound CPU/Scrypt KDF work.
const MAX_NEP6_ACCOUNTS: usize = 10_000;

/// Password retained by a wallet so key-backed accounts that only hold
/// transient key material can be NEP-2 encrypted before they are persisted.
///
/// The hand-written [`fmt::Debug`] implementation keeps the secret out of logs
/// and error reports.
#[derive(Clone, Default)]
pub(super) struct WalletPassword(pub(super) Option<Zeroizing<String>>);

impl fmt::Debug for WalletPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "WalletPassword(<redacted>)"
        } else {
            "WalletPassword(<unset>)"
        })
    }
}

/// NEP-6 wallet representation matching C# `NEP6Wallet`.
#[derive(Debug)]
pub struct Nep6Wallet {
    pub(super) name: Option<String>,
    pub(super) path: Option<String>,
    pub(super) version: Version,
    pub(super) scrypt: ScryptParameters,
    pub(super) accounts: RwLock<HashMap<UInt160, Nep6Account>>,
    pub(super) extra: Option<Value>,
    pub(super) protocol_settings: Arc<ProtocolSettings>,
    /// Wallet-wide unlock flag shared with every account and every handle.
    pub(super) unlock_state: Arc<UnlockState>,
    /// Password used to encrypt persisted key material (never logged).
    pub(super) password: RwLock<WalletPassword>,
    /// Serializes snapshot + atomic file replace across concurrent `save()`/`export()`.
    pub(super) io_lock: Mutex<()>,
}

impl Nep6Wallet {
    /// Creates a new, empty NEP-6 wallet with the given name and file path.
    ///
    /// A wallet created here starts unlocked and without a password. Callers
    /// that persist key-backed accounts must supply one first (through
    /// [`Wallet::unlock`], the factory, or the password argument of
    /// [`Wallet::export`]); otherwise writing the file fails with
    /// [`WalletError::MissingPassword`] instead of dropping the keys.
    #[must_use]
    pub fn create(
        name: Option<String>,
        path: Option<String>,
        settings: Arc<ProtocolSettings>,
    ) -> Self {
        Self {
            name,
            path,
            version: Version::nep6(),
            scrypt: ScryptParameters::default_nep6(),
            accounts: RwLock::new(HashMap::new()),
            extra: None,
            protocol_settings: settings,
            // A fresh in-memory wallet owns its raw keys and may sign with
            // them; locking it clears this flag again.
            unlock_state: Arc::new(UnlockState::new(true)),
            password: RwLock::new(WalletPassword::default()),
            io_lock: Mutex::new(()),
        }
    }

    /// Opens an existing NEP-6 wallet file, verifying the password against any
    /// encrypted accounts.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::WalletFileNotFound`], [`WalletError::InvalidWalletFormat`],
    /// or [`WalletError::InvalidPassword`].
    pub fn open(path: &str, password: &str, settings: Arc<ProtocolSettings>) -> WalletResult<Self> {
        Self::from_file(path, password, settings)
    }

    /// Parses a NEP-6 JSON document (C# `NEP6Wallet.FromJson`).
    ///
    /// The wallet has no file path and starts locked with no password: keys
    /// stay NEP-2 payloads until [`Wallet::unlock`] is called with the password.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::InvalidWalletFormat`] when the text is not a
    /// well-formed NEP-6 document, and an error carrying the offending value
    /// when an address, script hex string or contract parameter type is invalid.
    pub fn from_json(json: &str, settings: Arc<ProtocolSettings>) -> WalletResult<Self> {
        if json.len() > MAX_NEP6_FILE_BYTES {
            return Err(WalletError::Other(format!(
                "NEP-6 wallet JSON size ({} bytes) exceeds maximum {MAX_NEP6_FILE_BYTES} bytes",
                json.len()
            )));
        }
        let file: Nep6WalletFile = serde_json::from_str(json)
            .map_err(|e| WalletError::Other(format!("Invalid NEP-6 wallet JSON: {e}")))?;
        if file.accounts.len() > MAX_NEP6_ACCOUNTS {
            return Err(WalletError::Other(format!(
                "NEP-6 wallet account count ({}) exceeds maximum {MAX_NEP6_ACCOUNTS}",
                file.accounts.len()
            )));
        }
        let version = parse_version(&file.version)?;
        let unlock_state = Arc::new(UnlockState::new(false));
        let mut accounts = HashMap::new();
        for account_file in &file.accounts {
            let mut account = build_account(account_file, &settings)?;
            let script_hash = account.inner.script_hash();
            if accounts.contains_key(&script_hash) {
                return Err(WalletError::Other(format!(
                    "duplicate NEP-6 account '{}'",
                    account_file.address
                )));
            }
            // The key was encrypted with the file's scrypt parameters.
            account.inner.set_scrypt_parameters(file.scrypt);
            // Handles created from this wallet share its unlock flag, so the
            // accounts stored here (and every handle later produced from them)
            // can all be revoked by a single `lock` call.
            account.inner.set_unlock_state(Arc::clone(&unlock_state));
            accounts.insert(script_hash, account);
        }
        Ok(Self {
            name: file.name,
            path: None,
            version,
            scrypt: file.scrypt,
            accounts: RwLock::new(accounts),
            extra: file.extra,
            protocol_settings: settings,
            unlock_state,
            password: RwLock::new(WalletPassword(None)),
            io_lock: Mutex::new(()),
        })
    }

    /// Serializes the wallet as a NEP-6 JSON document (C# `NEP6Wallet.ToJson`).
    ///
    /// An empty `password` falls back to the one the wallet was opened or
    /// unlocked with. Accounts that already carry a NEP-2 key keep it; decrypted
    /// key material is encrypted here rather than written in the clear.
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::MissingPassword`] when an account holds key
    /// material and no password is available, [`WalletError::WalletLocked`] when
    /// the key cannot be recovered, and a scrypt error when encryption fails.
    pub fn to_json(&self, password: &str) -> WalletResult<String> {
        to_pretty_json(&self.to_file_resolved(password)?)
    }

    /// Opens an existing NEP-6 wallet from a file (primary implementation).
    ///
    /// # Errors
    ///
    /// Returns [`WalletError::WalletFileNotFound`], [`WalletError::InvalidWalletFormat`],
    /// [`WalletError::InvalidPassword`], or the error of [`Wallet::unlock`].
    pub fn from_file(
        path: &str,
        password: &str,
        settings: Arc<ProtocolSettings>,
    ) -> WalletResult<Self> {
        let wallet = Self::open_locked(path, settings)?;
        // Opening with a password authenticates and unlocks this session. The
        // decrypted key stays in the account (rather than being validated and
        // discarded): dumpprivkey, importprivkey and transaction signing all
        // operate on the opened session, while `lock` still clears the key
        // material explicitly.
        if !wallet.unlock(password)? {
            return Err(WalletError::InvalidPassword);
        }
        Ok(wallet)
    }

    /// Read public account metadata and encrypted keys without unlocking.
    /// The file and account limits match [`Self::open`].
    ///
    /// # Errors
    ///
    /// Returns a wallet error if the file cannot be read or decoded.
    pub fn open_locked(path: &str, settings: Arc<ProtocolSettings>) -> WalletResult<Self> {
        if !std::path::Path::new(path).exists() {
            return Err(WalletError::WalletFileNotFound(path.to_string()));
        }
        let file = fs::File::open(path)?;
        if let Ok(meta) = file.metadata()
            && meta.len() > MAX_NEP6_FILE_BYTES as u64
        {
            return Err(WalletError::Other(format!(
                "NEP-6 wallet file exceeds maximum {MAX_NEP6_FILE_BYTES} bytes"
            )));
        }
        let mut contents = Zeroizing::new(String::new());
        file.take((MAX_NEP6_FILE_BYTES + 1) as u64)
            .read_to_string(&mut contents)?;
        if contents.len() > MAX_NEP6_FILE_BYTES {
            return Err(WalletError::Other(format!(
                "NEP-6 wallet file exceeds maximum {MAX_NEP6_FILE_BYTES} bytes"
            )));
        }
        let mut wallet = Self::from_json(&contents, settings)?;
        wallet.path = Some(path.to_string());
        Ok(wallet)
    }

    /// Returns the account's NEP-6 `lock` flag, independent of the current
    /// wallet session. An absent account returns `None`.
    #[must_use]
    pub fn is_account_locked_in_file(&self, script_hash: &UInt160) -> Option<bool> {
        self.accounts.read().get(script_hash).map(Nep6Account::lock)
    }

    /// Serializes the wallet to its NEP-6 document.
    ///
    /// `password` is required for accounts that only hold transient key
    /// material (created from a raw private key or a WIF). NEP-6 persists keys
    /// exclusively as the `key` (NEP-2) field, so writing such an account
    /// without one silently turns it into a watch-only account on the next
    /// load.
    pub(super) fn to_file_resolved(&self, password: &str) -> WalletResult<Nep6WalletFile> {
        let accounts = self.accounts.read();
        let resolved = self.resolved_password(password);
        self.to_file_locked(&accounts, resolved.as_deref().map(String::as_str))
    }

    pub(super) fn to_file_locked(
        &self,
        accounts: &HashMap<UInt160, Nep6Account>,
        password: Option<&str>,
    ) -> WalletResult<Nep6WalletFile> {
        if let Some(pw) = password {
            let has_encrypted = accounts
                .values()
                .any(|account| account.inner.nep2_key().is_some());
            if has_encrypted {
                if let Some(expected) = self.stored_password() {
                    if !neo_cryptography::ct_hash_slice_eq(expected.as_bytes(), pw.as_bytes()) {
                        return Err(WalletError::InvalidPassword);
                    }
                } else {
                    for account in accounts.values() {
                        if account.inner.nep2_key().is_some()
                            && !account.inner.verify_password(pw)?
                        {
                            return Err(WalletError::InvalidPassword);
                        }
                    }
                }
            }
        }
        let mut account_files = accounts
            .values()
            .map(|account| {
                account_to_file(
                    account,
                    self.protocol_settings.address_version,
                    self.scrypt,
                    password,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        account_files.sort_by(|a, b| a.address.cmp(&b.address));
        Ok(Nep6WalletFile {
            name: self.name.clone(),
            version: format_nep6_version(self.version),
            scrypt: self.scrypt,
            accounts: account_files,
            extra: self.extra.clone(),
        })
    }

    pub(super) fn write_new_json_file(path: &str, json: &str) -> WalletResult<()> {
        let target_path = Path::new(path);
        let parent = target_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !parent.exists() {
            fs::create_dir_all(parent)?;
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut handle = options.open(target_path)?;
        let write_res = (move || -> std::io::Result<()> {
            std::io::Write::write_all(&mut handle, json.as_bytes())?;
            handle.sync_all()
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(target_path);
            return Err(err.into());
        }
        if let Err(err) = durable_fs::sync_parent_directory(target_path) {
            let _ = fs::remove_file(target_path);
            return Err(err.into());
        }
        Ok(())
    }

    pub(super) fn write_json_file(path: &str, json: &str) -> WalletResult<()> {
        static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

        let target_path = Path::new(path);
        let parent = target_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !parent.exists() {
            fs::create_dir_all(parent)?;
        }
        let file_name = target_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("wallet.json");
        let temp_path = loop {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&candidate) {
                Ok(mut handle) => {
                    let write_res = (move || -> std::io::Result<()> {
                        std::io::Write::write_all(&mut handle, json.as_bytes())?;
                        handle.sync_all()
                    })();
                    if let Err(err) = write_res {
                        let _ = fs::remove_file(&candidate);
                        return Err(err.into());
                    }
                    break candidate;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        };

        if let Err(err) = durable_fs::replace_file_durable(&temp_path, target_path) {
            let _ = fs::remove_file(&temp_path);
            return Err(err.into());
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(target_path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    /// Returns the password this wallet encrypts persisted keys with, if any.
    pub(super) fn stored_password(&self) -> Option<Zeroizing<String>> {
        self.password.read().0.clone()
    }

    /// Returns the stored password, or `password` when it is not empty.
    pub(super) fn resolved_password(&self, password: &str) -> Option<Zeroizing<String>> {
        if password.is_empty() {
            self.stored_password()
        } else {
            Some(Zeroizing::new(password.to_string()))
        }
    }

    /// Remembers the password used to protect persisted key material.
    pub(super) fn remember_password(&self, password: &str) {
        self.password.write().0 = Some(Zeroizing::new(password.to_string()));
    }

    pub(super) fn passwords_equal(
        a: Option<&Zeroizing<String>>,
        b: Option<&Zeroizing<String>>,
    ) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(left), Some(right)) => {
                neo_cryptography::ct_hash_slice_eq(left.as_bytes(), right.as_bytes())
            }
            _ => false,
        }
    }

    pub(super) fn compute_nep2(
        &self,
        key_pair: &KeyPair,
        wallet_password: Option<&str>,
        precomputed: Option<(&str, &str, bool)>,
    ) -> WalletResult<Option<String>> {
        let Some(pw) = wallet_password else {
            return Ok(None);
        };
        if let Some((nep2_key, input_pw, true)) = precomputed
            && neo_cryptography::ct_hash_slice_eq(pw.as_bytes(), input_pw.as_bytes())
        {
            return Ok(Some(nep2_key.trim().to_string()));
        }
        self.encrypt_for_storage(key_pair, pw).map(Some)
    }

    pub(super) fn insert_unlocked_account<F>(
        &self,
        key_pair: KeyPair,
        require_password: bool,
        precomputed: Option<(&str, &str, bool)>,
        build: F,
    ) -> WalletResult<Arc<dyn WalletAccount>>
    where
        F: FnOnce(KeyPair, Option<String>) -> WalletResult<Nep6Account>,
    {
        let snapshot_pw = {
            let _accounts = self.accounts.read();
            if !self.unlock_state.is_unlocked() {
                return Err(WalletError::WalletLocked);
            }
            let pw = self.stored_password();
            if require_password && pw.is_none() {
                return Err(WalletError::WalletLocked);
            }
            pw
        };
        let mut nep2 = self.compute_nep2(
            &key_pair,
            snapshot_pw.as_deref().map(String::as_str),
            precomputed,
        )?;
        let mut accounts = self.accounts.write();
        if !self.unlock_state.is_unlocked() {
            return Err(WalletError::WalletLocked);
        }
        let current_pw = self.stored_password();
        if require_password && current_pw.is_none() {
            return Err(WalletError::WalletLocked);
        }
        if !Self::passwords_equal(snapshot_pw.as_ref(), current_pw.as_ref()) {
            nep2 = self.compute_nep2(
                &key_pair,
                current_pw.as_deref().map(String::as_str),
                precomputed,
            )?;
        }
        let account = build(key_pair, nep2)?;
        Ok(self.insert_account_locked(&mut accounts, account))
    }

    pub(super) fn insert_account(
        &self,
        account: Nep6Account,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        let mut accounts = self.accounts.write();
        Ok(self.insert_account_locked(&mut accounts, account))
    }

    pub(super) fn insert_account_locked(
        &self,
        accounts: &mut HashMap<UInt160, Nep6Account>,
        mut account: Nep6Account,
    ) -> Arc<dyn WalletAccount> {
        let hash = account.inner.script_hash();
        // The stored entry and the handle returned below share key material and
        // the wallet-wide unlock flag; locking the wallet revokes both.
        account
            .inner
            .set_unlock_state(Arc::clone(&self.unlock_state));
        if let Some(existing) = accounts.get(&hash) {
            account
                .inner
                .set_label(existing.inner.label().map(str::to_string));
            account.inner.set_is_default(existing.inner.is_default());
            account.lock = existing.lock;
            account.extra = existing.extra.clone();
            if account.inner.contract().is_none() {
                account
                    .inner
                    .set_contract(existing.inner.contract().cloned());
                account.parameter_names = existing.parameter_names.clone();
                account.deployed = existing.deployed;
            } else if existing.inner.contract().is_some() {
                if let (Some(existing_names), Some(contract)) =
                    (existing.parameter_names.as_ref(), account.inner.contract())
                    && existing_names.len() == contract.parameter_list.len()
                {
                    account.parameter_names = Some(existing_names.clone());
                }
                account.deployed = account.deployed || existing.deployed;
            }
        }
        if account.lock {
            account.inner.lock();
        }
        if let Some(old) = accounts.insert(hash, account.clone()) {
            old.inner.revoke();
        }
        Arc::new(account)
    }

    pub(super) fn encrypt_for_storage(
        &self,
        key_pair: &KeyPair,
        password: &str,
    ) -> WalletResult<String> {
        key_pair.to_nep2_with_params(
            password,
            self.protocol_settings.address_version,
            &self.scrypt,
        )
    }

    pub(super) fn account_from_key(
        &self,
        key_pair: KeyPair,
        nep2_key: Option<String>,
    ) -> WalletResult<Nep6Account> {
        // A key-backed NEP-6 account needs its canonical single-signature
        // contract for fee calculation, witness construction and persistence.
        // Leaving it as `None` makes the account usable for WIF export but
        // unusable for transfers after it is reopened.
        let contract = Contract::create_signature_contract(key_pair.get_public_key_point()?);
        let inner = StandardWalletAccount::new_with_key(
            key_pair,
            Some(contract),
            self.protocol_settings.clone(),
            nep2_key,
        );
        inner.set_scrypt_parameters(self.scrypt);
        let mut account = Nep6Account::new(inner, None);
        account.parameter_names = Some(vec!["signature".to_string()]);
        account.deployed = false;
        Ok(account)
    }
}
