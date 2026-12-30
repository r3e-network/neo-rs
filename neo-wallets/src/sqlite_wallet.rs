//! Official Neo C# `v3.11.3` `SQLiteWallet` (`.db3`) compatible wallet backend.
//!
//! Matches `neo-node-v3.11.3/plugins/SQLiteWallet` schema and cryptography
//! byte-for-byte:
//!
//! - SQLite tables: `Account`, `Address`, `Contract` (+ `IX_Contract_PublicKeyHash`), `Key`.
//! - Key derivation: `password_key = SHA256(SHA256(utf8(password)))`,
//!   `PasswordHash = SHA256(password_key || Salt)`.
//! - Master key: 32 random bytes encrypted with `AES-256-CBC` (`PaddingMode.None`)
//!   under `password_key` and 16-byte `IV`.
//! - Account secrets: standard NEP-2 Base58Check strings encrypted with the
//!   32-byte binary `MasterKey` (not the raw password string).
//! - Contract blobs: `varbytes(parameter_list_u8) || varbytes(script)`.
//!
//! Unlike the C# loader (which runs scrypt for every account at open time),
//! [`SqliteWallet::open`] loads only indexed metadata and decrypts individual
//! account keys lazily on demand — opening exchange-scale `.db3` wallets with
//! tens or hundreds of thousands of addresses stays instantaneous.

use crate::account::{Contract, UnlockState, WalletAccount, Witness};
use crate::helper::Helper;
use crate::helper::witness_from_signature;
use crate::key_pair::KeyPair;
use crate::nep2::{self, ScryptParameters};
use crate::wallet::{Version, Wallet, WalletError, WalletFactory, WalletResult};
use aes::Aes256;
use aes::cipher::block_padding::NoPadding;
use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use async_trait::async_trait;
use neo_cryptography::{Crypto, ct_hash_slice_eq};
use neo_primitives::codec::{BinaryWriter, MemoryReader};
use neo_primitives::random::fill_bytes;
use neo_primitives::{ContractParameterType, UInt160};
use neo_protocol::ProtocolSettings;
use neo_protocol::contract_scripts as ContractHelper;
use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use zeroize::Zeroizing;

type Aes256CbcEnc = cbc::Encryptor<Aes256>;
type Aes256CbcDec = cbc::Decryptor<Aes256>;

const IV_LEN: usize = 16;
const SALT_LEN: usize = 20;
const MASTER_KEY_LEN: usize = 32;
const MAX_SQLITE_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SQLITE_ACCOUNTS: usize = 1_000_000;
const KEY_NAME_IV: &str = "IV";
const KEY_NAME_SALT: &str = "Salt";
const KEY_NAME_PASSWORD_HASH: &str = "PasswordHash";
const KEY_NAME_MASTER_KEY: &str = "MasterKey";
const KEY_NAME_VERSION: &str = "Version";
const KEY_NAME_SCRYPT_N: &str = "ScryptN";
const KEY_NAME_SCRYPT_R: &str = "ScryptR";
const KEY_NAME_SCRYPT_P: &str = "ScryptP";
const KEY_NAME_WALLET_NAME: &str = "WalletName";

/// Exact DDL matching C# `WalletDataContext.OnModelCreating`.
const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS "Account" (
    "PublicKeyHash" Binary NOT NULL CONSTRAINT "PK_Account" PRIMARY KEY,
    "Nep2key" VarChar NOT NULL
);
CREATE TABLE IF NOT EXISTS "Address" (
    "ScriptHash" Binary NOT NULL CONSTRAINT "PK_Address" PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS "Key" (
    "Name" VarChar NOT NULL CONSTRAINT "PK_Key" PRIMARY KEY,
    "Value" VarBinary NOT NULL
);
CREATE TABLE IF NOT EXISTS "Contract" (
    "ScriptHash" Binary NOT NULL CONSTRAINT "PK_Contract" PRIMARY KEY,
    "PublicKeyHash" Binary NOT NULL,
    "RawData" VarBinary NOT NULL,
    CONSTRAINT "FK_Contract_Account_PublicKeyHash" FOREIGN KEY ("PublicKeyHash") REFERENCES "Account" ("PublicKeyHash") ON DELETE CASCADE,
    CONSTRAINT "FK_Contract_Address_ScriptHash" FOREIGN KEY ("ScriptHash") REFERENCES "Address" ("ScriptHash") ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS "IX_Contract_PublicKeyHash" ON "Contract" ("PublicKeyHash");
"#;

/// Computes C# `SQLiteWallet.ToAesKey(password)`: `SHA256(SHA256(utf8(password)))`.
fn to_aes_key(password: &str) -> Zeroizing<[u8; 32]> {
    let first = Zeroizing::new(Crypto::sha256(password.as_bytes()));
    Zeroizing::new(Crypto::sha256(first.as_slice()))
}

/// Computes C# `passwordKey.Concat(salt).ToArray().Sha256()`.
fn compute_password_hash(password_key: &[u8; 32], salt: &[u8]) -> [u8; 32] {
    let mut buf = Zeroizing::new(Vec::with_capacity(password_key.len() + salt.len()));
    buf.extend_from_slice(password_key);
    buf.extend_from_slice(salt);
    Crypto::sha256(&buf)
}

/// C# `SQLiteWallet.Encrypt`: AES-256-CBC with `PaddingMode.None`.
fn encrypt_master_key(
    plaintext: &[u8],
    key: &[u8; 32],
    iv: &[u8; IV_LEN],
) -> WalletResult<Vec<u8>> {
    if !plaintext.len().is_multiple_of(16) {
        return Err(WalletError::Aes(format!(
            "plaintext length {} must be a multiple of 16",
            plaintext.len()
        )));
    }
    let mut out = plaintext.to_vec();
    let enc =
        Aes256CbcEnc::new_from_slices(key, iv).map_err(|err| WalletError::Aes(err.to_string()))?;
    enc.encrypt_padded_mut::<NoPadding>(&mut out, plaintext.len())
        .map_err(|err| WalletError::Aes(err.to_string()))?;
    Ok(out)
}

/// C# `SQLiteWallet.Decrypt`: AES-256-CBC with `PaddingMode.None`.
fn decrypt_master_key(
    ciphertext: &[u8],
    key: &[u8; 32],
    iv: &[u8; IV_LEN],
) -> WalletResult<Zeroizing<[u8; MASTER_KEY_LEN]>> {
    if ciphertext.len() != MASTER_KEY_LEN {
        return Err(WalletError::InvalidWalletFormat);
    }
    let mut buf = Zeroizing::new(ciphertext.to_vec());
    let dec =
        Aes256CbcDec::new_from_slices(key, iv).map_err(|err| WalletError::Aes(err.to_string()))?;
    let plain = dec
        .decrypt_padded_mut::<NoPadding>(&mut buf)
        .map_err(|err| WalletError::Aes(err.to_string()))?;
    let mut out = Zeroizing::new([0u8; MASTER_KEY_LEN]);
    out.copy_from_slice(plain);
    Ok(out)
}

/// Computes C# `KeyPair.PublicKeyHash = PublicKey.EncodePoint(true).ToScriptHash()`.
fn public_key_hash(key: &KeyPair) -> UInt160 {
    UInt160::from_script(&key.compressed_public_key())
}

fn param_type_from_u8(byte: u8) -> WalletResult<ContractParameterType> {
    match byte {
        0x00 => Ok(ContractParameterType::Any),
        0x10 => Ok(ContractParameterType::Boolean),
        0x11 => Ok(ContractParameterType::Integer),
        0x12 => Ok(ContractParameterType::ByteArray),
        0x13 => Ok(ContractParameterType::String),
        0x14 => Ok(ContractParameterType::Hash160),
        0x15 => Ok(ContractParameterType::Hash256),
        0x16 => Ok(ContractParameterType::PublicKey),
        0x17 => Ok(ContractParameterType::Signature),
        0x20 => Ok(ContractParameterType::Array),
        0x22 => Ok(ContractParameterType::Map),
        0x30 => Ok(ContractParameterType::InteropInterface),
        0xff => Ok(ContractParameterType::Void),
        other => Err(WalletError::Other(format!(
            "invalid ContractParameterType byte: 0x{other:02x}"
        ))),
    }
}

/// Encodes C# `VerificationContract`: `varbytes(parameter_list) || varbytes(script)`.
fn encode_verification_contract(contract: &Contract) -> WalletResult<Vec<u8>> {
    let params: Vec<u8> = contract.parameter_list.iter().map(|p| *p as u8).collect();
    let mut writer = BinaryWriter::new();
    writer
        .write_var_bytes(&params)
        .map_err(|err| WalletError::Other(err.to_string()))?;
    writer
        .write_var_bytes(&contract.script)
        .map_err(|err| WalletError::Other(err.to_string()))?;
    Ok(writer.into_bytes())
}

/// Decodes C# `VerificationContract`: `varbytes(parameter_list) || varbytes(script)`.
fn decode_verification_contract(raw: &[u8]) -> WalletResult<Contract> {
    let mut reader = MemoryReader::new(raw);
    let param_bytes = reader
        .read_var_bytes(u8::MAX as usize)
        .map_err(|_| WalletError::InvalidWalletFormat)?;
    let mut parameter_list = Vec::with_capacity(param_bytes.len());
    for byte in param_bytes {
        parameter_list.push(param_type_from_u8(byte)?);
    }
    let script = reader
        .read_var_bytes(1024 * 1024)
        .map_err(|_| WalletError::InvalidWalletFormat)?;
    Ok(Contract::create(parameter_list, script))
}

fn load_key_value(conn: &Connection, name: &str) -> WalletResult<Option<Vec<u8>>> {
    conn.query_row(
        r#"SELECT "Value" FROM "Key" WHERE "Name" = ?1"#,
        params![name],
        |row| row.get::<_, Vec<u8>>(0),
    )
    .optional()
    .map_err(sqlite_err)
}

fn save_key_value(conn: &Connection, name: &str, value: &[u8]) -> WalletResult<()> {
    conn.execute(
        r#"INSERT INTO "Key" ("Name", "Value") VALUES (?1, ?2)
           ON CONFLICT("Name") DO UPDATE SET "Value" = excluded."Value""#,
        params![name, value],
    )
    .map_err(sqlite_err)?;
    Ok(())
}

fn read_i32_le_key(conn: &Connection, name: &str) -> WalletResult<i32> {
    let bytes = load_key_value(conn, name)?.ok_or(WalletError::InvalidWalletFormat)?;
    let arr: [u8; 4] = bytes
        .try_into()
        .map_err(|_| WalletError::InvalidWalletFormat)?;
    Ok(i32::from_le_bytes(arr))
}

fn sqlite_err(err: rusqlite::Error) -> WalletError {
    WalletError::Other(format!("SQLite wallet error: {err}"))
}

fn parse_version(conn: &Connection) -> Version {
    let Ok(Some(bytes)) = load_key_value(conn, KEY_NAME_VERSION) else {
        return Version::new(0, 0, 0);
    };
    if bytes.len() < 16 {
        return Version::new(0, 0, 0);
    }
    let major = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let minor = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let build = i32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    Version::new(
        u8::try_from(major.max(0)).unwrap_or(u8::MAX),
        u8::try_from(minor.max(0)).unwrap_or(u8::MAX),
        u8::try_from(build.max(0)).unwrap_or(u8::MAX),
    )
}

fn encode_version_bytes(version: Version) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&i32::from(version.major).to_le_bytes());
    out[4..8].copy_from_slice(&i32::from(version.minor).to_le_bytes());
    out[8..12].copy_from_slice(&i32::from(version.build).to_le_bytes());
    out[12..16].copy_from_slice(&0i32.to_le_bytes());
    out
}

struct Credentials {
    password_hash: [u8; 32],
    encrypted_master_key: Vec<u8>,
}

enum CreateMode {
    Overwrite,
    Exclusive,
    Precreated,
}

fn create_exclusive_file(path: &Path) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map(|_| ())
}

/// Account entry backed by a C# `SQLiteWallet` `.db3` database with lazy NEP-2 decryption.
pub struct SqliteWalletAccount {
    script_hash: UInt160,
    address: String,
    label: Option<String>,
    is_default: bool,
    contract: Option<Contract>,
    public_key_hash: Option<UInt160>,
    nep2_key: Option<String>,
    master_key: Arc<RwLock<Option<Zeroizing<[u8; MASTER_KEY_LEN]>>>>,
    credentials: Arc<RwLock<Credentials>>,
    iv: [u8; IV_LEN],
    scrypt: ScryptParameters,
    protocol_settings: Arc<ProtocolSettings>,
    cached_key: Arc<RwLock<Option<KeyPair>>>,
    unlock_state: Arc<UnlockState>,
    account_locked: Arc<AtomicBool>,
    lock_epoch: Arc<AtomicU64>,
    unlocked_epoch: Arc<AtomicU64>,
    revoked: Arc<AtomicBool>,
    salt: [u8; SALT_LEN],
}

impl std::fmt::Debug for SqliteWalletAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteWalletAccount")
            .field("script_hash", &self.script_hash)
            .field("address", &self.address)
            .field("has_key", &self.has_key())
            .finish_non_exhaustive()
    }
}

impl SqliteWalletAccount {
    #[allow(clippy::too_many_arguments)]
    fn new(
        script_hash: UInt160,
        contract: Option<Contract>,
        public_key_hash: Option<UInt160>,
        nep2_key: Option<String>,
        initial_key: Option<KeyPair>,
        master_key: Arc<RwLock<Option<Zeroizing<[u8; MASTER_KEY_LEN]>>>>,
        credentials: Arc<RwLock<Credentials>>,
        iv: [u8; IV_LEN],
        scrypt: ScryptParameters,
        protocol_settings: Arc<ProtocolSettings>,
        unlock_state: Arc<UnlockState>,
        lock_epoch: Arc<AtomicU64>,
        salt: [u8; SALT_LEN],
    ) -> Self {
        let address = Helper::to_address(&script_hash, protocol_settings.address_version);
        let current_epoch = lock_epoch.load(Ordering::Acquire);
        Self {
            script_hash,
            address,
            label: None,
            is_default: false,
            contract,
            public_key_hash,
            nep2_key,
            master_key,
            credentials,
            iv,
            scrypt,
            protocol_settings,
            cached_key: Arc::new(RwLock::new(initial_key)),
            unlock_state,
            account_locked: Arc::new(AtomicBool::new(false)),
            lock_epoch,
            unlocked_epoch: Arc::new(AtomicU64::new(current_epoch)),
            revoked: Arc::new(AtomicBool::new(false)),
            salt,
        }
    }

    fn clone_handle(&self) -> Self {
        Self {
            script_hash: self.script_hash,
            address: self.address.clone(),
            label: self.label.clone(),
            is_default: self.is_default,
            contract: self.contract.clone(),
            public_key_hash: self.public_key_hash,
            nep2_key: self.nep2_key.clone(),
            master_key: Arc::clone(&self.master_key),
            credentials: Arc::clone(&self.credentials),
            iv: self.iv,
            scrypt: self.scrypt,
            protocol_settings: Arc::clone(&self.protocol_settings),
            cached_key: Arc::clone(&self.cached_key),
            unlock_state: Arc::clone(&self.unlock_state),
            account_locked: Arc::clone(&self.account_locked),
            lock_epoch: Arc::clone(&self.lock_epoch),
            unlocked_epoch: Arc::clone(&self.unlocked_epoch),
            revoked: Arc::clone(&self.revoked),
            salt: self.salt,
        }
    }

    fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
        self.clear_cached_key();
        self.account_locked.store(true, Ordering::Release);
    }

    fn ensure_unlocked(&self) -> WalletResult<()> {
        if self.is_locked() {
            Err(WalletError::AccountLocked)
        } else {
            Ok(())
        }
    }

    fn key_matches_account(&self, key_pair: &KeyPair) -> bool {
        let pkh = public_key_hash(key_pair);
        if let Some(expected_pkh) = self.public_key_hash
            && pkh != expected_pkh
        {
            return false;
        }
        if key_pair.get_script_hash() == self.script_hash {
            return true;
        }
        let Some(contract) = self.contract.as_ref() else {
            return false;
        };
        if ContractHelper::is_signature_contract(&contract.script) {
            return contract.script == key_pair.get_verification_script();
        }
        if let Some((_, pubkeys)) = ContractHelper::parse_multi_sig_contract(&contract.script) {
            let compressed = key_pair.compressed_public_key();
            return pubkeys
                .iter()
                .any(|pk| pk.as_slice() == compressed.as_slice());
        }
        self.public_key_hash == Some(pkh)
    }

    fn resolve_key(&self) -> WalletResult<KeyPair> {
        self.ensure_unlocked()?;
        if let Some(key) = self.cached_key.read().as_ref() {
            return Ok(key.clone());
        }
        let epoch = self.lock_epoch.load(Ordering::Acquire);
        let nep2 = self.nep2_key.as_deref().ok_or(WalletError::AccountLocked)?;
        let master_guard = self.master_key.read();
        let master = master_guard.as_ref().ok_or(WalletError::AccountLocked)?;
        let raw = Zeroizing::new(nep2::decrypt_from_string_with_key_bytes(
            nep2,
            master.as_slice(),
            self.protocol_settings.address_version,
            &self.scrypt,
        )?);
        let key = KeyPair::from_private_key(raw.as_slice())?;
        if !self.key_matches_account(&key) {
            return Err(WalletError::InvalidPrivateKey(
                "decrypted key does not match account script hash or contract".to_string(),
            ));
        }
        let mut cached = self.cached_key.write();
        if self.revoked.load(Ordering::Acquire)
            || self.account_locked.load(Ordering::Acquire)
            || self.lock_epoch.load(Ordering::Acquire) != epoch
        {
            return Err(WalletError::AccountLocked);
        }
        *cached = Some(key.clone());
        Ok(key)
    }

    fn clear_cached_key(&self) {
        *self.cached_key.write() = None;
    }
}

#[async_trait]
impl WalletAccount for SqliteWalletAccount {
    fn script_hash(&self) -> UInt160 {
        self.script_hash
    }

    fn address(&self) -> String {
        self.address.clone()
    }

    fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    fn set_label(&mut self, label: Option<String>) {
        self.label = label;
    }

    fn is_default(&self) -> bool {
        self.is_default
    }

    fn set_is_default(&mut self, is_default: bool) {
        self.is_default = is_default;
    }

    fn is_locked(&self) -> bool {
        if self.revoked.load(Ordering::Acquire) || self.account_locked.load(Ordering::Acquire) {
            return true;
        }
        if self.unlock_state.is_unlocked() {
            return false;
        }
        self.unlocked_epoch.load(Ordering::Acquire) < self.lock_epoch.load(Ordering::Acquire)
            || self.cached_key.read().is_none()
    }

    fn has_key(&self) -> bool {
        !self.revoked.load(Ordering::Acquire)
            && (self.nep2_key.is_some() || self.cached_key.read().is_some())
    }

    fn get_key(&self) -> Option<KeyPair> {
        self.resolve_key().ok()
    }

    fn contract(&self) -> Option<&Contract> {
        self.contract.as_ref()
    }

    fn set_contract(&mut self, contract: Option<Contract>) {
        self.contract = contract;
    }

    fn protocol_settings(&self) -> &Arc<ProtocolSettings> {
        &self.protocol_settings
    }

    fn unlock(&mut self, password: &str) -> WalletResult<bool> {
        if self.revoked.load(Ordering::Acquire) {
            return Ok(false);
        }
        let Some(nep2) = self.nep2_key.as_deref() else {
            return self.verify_password(password).map(|_| false);
        };
        let epoch = self.lock_epoch.load(Ordering::Acquire);
        let password_key = to_aes_key(password);
        let computed = compute_password_hash(&password_key, &self.salt);
        let master = {
            let creds = self.credentials.read();
            if !ct_hash_slice_eq(creds.password_hash.as_slice(), &computed) {
                return Ok(false);
            }
            decrypt_master_key(&creds.encrypted_master_key, &password_key, &self.iv)?
        };
        let raw = Zeroizing::new(nep2::decrypt_from_string_with_key_bytes(
            nep2,
            master.as_slice(),
            self.protocol_settings.address_version,
            &self.scrypt,
        )?);
        let key = KeyPair::from_private_key(raw.as_slice())?;
        if !self.key_matches_account(&key) {
            return Err(WalletError::InvalidPrivateKey(
                "decrypted key does not match account script hash or contract".to_string(),
            ));
        }
        let mut cached = self.cached_key.write();
        if self.revoked.load(Ordering::Acquire) || self.lock_epoch.load(Ordering::Acquire) != epoch
        {
            return Ok(false);
        }
        *cached = Some(key);
        self.unlocked_epoch.store(epoch, Ordering::Release);
        self.account_locked.store(false, Ordering::Release);
        Ok(true)
    }

    fn lock(&mut self) {
        let mut cached = self.cached_key.write();
        self.account_locked.store(true, Ordering::Release);
        *cached = None;
    }

    fn verify_password(&self, password: &str) -> WalletResult<bool> {
        let key = to_aes_key(password);
        let computed = compute_password_hash(&key, &self.salt);
        let creds = self.credentials.read();
        Ok(ct_hash_slice_eq(creds.password_hash.as_slice(), &computed))
    }

    fn export_wif(&self) -> WalletResult<String> {
        Ok(self.resolve_key()?.to_wif())
    }

    fn export_nep2(&self, password: &str) -> WalletResult<String> {
        let key = self.resolve_key()?;
        key.to_nep2_with_params(
            password,
            self.protocol_settings.address_version,
            &self.scrypt,
        )
    }

    fn create_witness(&self, sign_data: &[u8]) -> WalletResult<Witness> {
        let key = self.resolve_key()?;
        if let Some(contract) = &self.contract {
            if ContractHelper::is_multi_sig_contract(&contract.script) {
                return Err(WalletError::SigningFailed(
                    "multi-signature contract requires collecting m signatures via MultiSigWitnessBuilder"
                        .to_string(),
                ));
            }
            if !ContractHelper::is_signature_contract(&contract.script) {
                return Err(WalletError::SigningFailed(
                    "contract verification script is not a supported single-signature script"
                        .to_string(),
                ));
            }
            if contract.script != key.get_verification_script() {
                return Err(WalletError::SigningFailed(
                    "account key does not match the contract verification script".to_string(),
                ));
            }
        }
        let signature = key.sign(sign_data)?;
        witness_from_signature(&signature, &key.get_verification_script())
    }
}

/// Official Neo C# `v3.11.3` `SQLiteWallet` (`.db3`) wallet implementation.
pub struct SqliteWallet {
    name: String,
    path: String,
    version: Version,
    protocol_settings: Arc<ProtocolSettings>,
    iv: [u8; IV_LEN],
    salt: [u8; SALT_LEN],
    credentials: Arc<RwLock<Credentials>>,
    master_key: Arc<RwLock<Option<Zeroizing<[u8; MASTER_KEY_LEN]>>>>,
    scrypt: ScryptParameters,
    conn: Mutex<Connection>,
    io_lock: Mutex<()>,
    accounts: RwLock<HashMap<UInt160, SqliteWalletAccount>>,
    default_account: RwLock<Option<UInt160>>,
    unlock_state: Arc<UnlockState>,
    lock_epoch: Arc<AtomicU64>,
}

impl std::fmt::Debug for SqliteWallet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteWallet")
            .field("name", &self.name)
            .field("path", &self.path)
            .field("version", &self.version)
            .field("accounts", &self.accounts.read().len())
            .finish_non_exhaustive()
    }
}

impl SqliteWallet {
    /// Creates a new `.db3` wallet file at `path` matching C# `SQLiteWallet.Create`.
    pub fn create(
        path: &str,
        password: &str,
        settings: Arc<ProtocolSettings>,
        scrypt: ScryptParameters,
    ) -> WalletResult<Self> {
        Self::create_inner(path, password, settings, scrypt, CreateMode::Overwrite)
    }

    fn create_inner(
        path: &str,
        password: &str,
        settings: Arc<ProtocolSettings>,
        scrypt: ScryptParameters,
        mode: CreateMode,
    ) -> WalletResult<Self> {
        scrypt.validate()?;
        let target = Path::new(path);
        let created_here = match mode {
            CreateMode::Overwrite => {
                match std::fs::remove_file(target) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
                create_exclusive_file(target)?;
                true
            }
            CreateMode::Exclusive => {
                create_exclusive_file(target)?;
                true
            }
            CreateMode::Precreated => false,
        };
        let init = (|| -> WalletResult<Self> {
            let conn = Connection::open(path).map_err(sqlite_err)?;
            conn.execute_batch("PRAGMA foreign_keys = ON;")
                .map_err(sqlite_err)?;
            conn.execute_batch(SCHEMA_SQL).map_err(sqlite_err)?;

            let mut iv = [0u8; IV_LEN];
            let mut salt = [0u8; SALT_LEN];
            let mut raw_master = Zeroizing::new([0u8; MASTER_KEY_LEN]);
            fill_bytes(&mut iv);
            fill_bytes(&mut salt);
            fill_bytes(raw_master.as_mut());

            let password_key = to_aes_key(password);
            let password_hash = compute_password_hash(&password_key, &salt);
            let encrypted_master = encrypt_master_key(raw_master.as_slice(), &password_key, &iv)?;
            let version = Version::new(3, 11, 3);
            let version_bytes = encode_version_bytes(version);

            save_key_value(&conn, KEY_NAME_IV, &iv)?;
            save_key_value(&conn, KEY_NAME_SALT, &salt)?;
            save_key_value(&conn, KEY_NAME_PASSWORD_HASH, &password_hash)?;
            save_key_value(&conn, KEY_NAME_MASTER_KEY, &encrypted_master)?;
            save_key_value(&conn, KEY_NAME_VERSION, &version_bytes)?;
            save_key_value(&conn, KEY_NAME_SCRYPT_N, &(scrypt.n as i32).to_le_bytes())?;
            save_key_value(&conn, KEY_NAME_SCRYPT_R, &(scrypt.r as i32).to_le_bytes())?;
            save_key_value(&conn, KEY_NAME_SCRYPT_P, &(scrypt.p as i32).to_le_bytes())?;

            let name = target
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("wallet")
                .to_string();
            let unlock_state = Arc::new(UnlockState::new(true));
            let lock_epoch = Arc::new(AtomicU64::new(0));

            Ok(Self {
                name,
                path: path.to_string(),
                version,
                protocol_settings: settings,
                iv,
                salt,
                credentials: Arc::new(RwLock::new(Credentials {
                    password_hash,
                    encrypted_master_key: encrypted_master,
                })),
                master_key: Arc::new(RwLock::new(Some(raw_master))),
                scrypt,
                conn: Mutex::new(conn),
                io_lock: Mutex::new(()),
                accounts: RwLock::new(HashMap::new()),
                default_account: RwLock::new(None),
                unlock_state,
                lock_epoch,
            })
        })();
        if init.is_err() && created_here {
            let _ = std::fs::remove_file(target);
        }
        init
    }

    /// Opens an existing C# `.db3` wallet file at `path` with lazy NEP-2 decryption.
    pub fn open(path: &str, password: &str, settings: Arc<ProtocolSettings>) -> WalletResult<Self> {
        if !Path::new(path).exists() {
            return Err(WalletError::WalletFileNotFound(path.to_string()));
        }
        let file_len = std::fs::metadata(path)?.len();
        if file_len > MAX_SQLITE_FILE_BYTES {
            return Err(WalletError::Other(format!(
                "SQLite wallet size ({file_len} bytes) exceeds maximum {MAX_SQLITE_FILE_BYTES} bytes"
            )));
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(sqlite_err)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(sqlite_err)?;

        let salt_vec =
            load_key_value(&conn, KEY_NAME_SALT)?.ok_or(WalletError::InvalidWalletFormat)?;
        let salt: [u8; SALT_LEN] = salt_vec
            .try_into()
            .map_err(|_| WalletError::InvalidWalletFormat)?;
        let password_hash: [u8; 32] = load_key_value(&conn, KEY_NAME_PASSWORD_HASH)?
            .ok_or(WalletError::InvalidWalletFormat)?
            .try_into()
            .map_err(|_| WalletError::InvalidWalletFormat)?;
        let password_key = to_aes_key(password);
        let computed = compute_password_hash(&password_key, &salt);
        if !ct_hash_slice_eq(&password_hash, &computed) {
            return Err(WalletError::InvalidPassword);
        }
        let iv_vec = load_key_value(&conn, KEY_NAME_IV)?.ok_or(WalletError::InvalidWalletFormat)?;
        let iv: [u8; IV_LEN] = iv_vec
            .try_into()
            .map_err(|_| WalletError::InvalidWalletFormat)?;
        let enc_master =
            load_key_value(&conn, KEY_NAME_MASTER_KEY)?.ok_or(WalletError::InvalidWalletFormat)?;
        let master_key = Arc::new(RwLock::new(Some(decrypt_master_key(
            &enc_master,
            &password_key,
            &iv,
        )?)));
        let credentials = Arc::new(RwLock::new(Credentials {
            password_hash,
            encrypted_master_key: enc_master,
        }));

        let scrypt = ScryptParameters {
            n: u32::try_from(read_i32_le_key(&conn, KEY_NAME_SCRYPT_N)?)
                .map_err(|_| WalletError::InvalidWalletFormat)?,
            r: u32::try_from(read_i32_le_key(&conn, KEY_NAME_SCRYPT_R)?)
                .map_err(|_| WalletError::InvalidWalletFormat)?,
            p: u32::try_from(read_i32_le_key(&conn, KEY_NAME_SCRYPT_P)?)
                .map_err(|_| WalletError::InvalidWalletFormat)?,
        };
        scrypt.validate()?;
        let version = parse_version(&conn);
        let name = match load_key_value(&conn, KEY_NAME_WALLET_NAME)? {
            Some(bytes) if !bytes.is_empty() => {
                String::from_utf8(bytes).map_err(|_| WalletError::InvalidWalletFormat)?
            }
            _ => Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("wallet")
                .to_string(),
        };

        let unlock_state = Arc::new(UnlockState::new(true));
        let lock_epoch = Arc::new(AtomicU64::new(0));
        let mut accounts = HashMap::new();

        {
            let mut stmt = conn
                .prepare(r#"SELECT "ScriptHash" FROM "Address""#)
                .map_err(sqlite_err)?;
            let rows = stmt
                .query_map([], |row| row.get::<_, Vec<u8>>(0))
                .map_err(sqlite_err)?;
            for row in rows {
                if accounts.len() >= MAX_SQLITE_ACCOUNTS {
                    return Err(WalletError::Other(format!(
                        "SQLite wallet account count exceeds maximum {MAX_SQLITE_ACCOUNTS}"
                    )));
                }
                let raw_hash = row.map_err(sqlite_err)?;
                let script_hash =
                    UInt160::from_bytes(&raw_hash).map_err(|_| WalletError::InvalidWalletFormat)?;
                accounts.insert(
                    script_hash,
                    SqliteWalletAccount::new(
                        script_hash,
                        None,
                        None,
                        None,
                        None,
                        Arc::clone(&master_key),
                        Arc::clone(&credentials),
                        iv,
                        scrypt,
                        Arc::clone(&settings),
                        Arc::clone(&unlock_state),
                        Arc::clone(&lock_epoch),
                        salt,
                    ),
                );
            }
        }

        {
            let mut stmt = conn
                .prepare(
                    r#"SELECT c."ScriptHash", c."RawData", c."PublicKeyHash", a."Nep2key"
                       FROM "Contract" c
                       LEFT JOIN "Account" a ON c."PublicKeyHash" = a."PublicKeyHash""#,
                )
                .map_err(sqlite_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, Option<Vec<u8>>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .map_err(sqlite_err)?;
            for row in rows {
                let (raw_hash, raw_contract, raw_pkh, nep2_key) = row.map_err(sqlite_err)?;
                let script_hash =
                    UInt160::from_bytes(&raw_hash).map_err(|_| WalletError::InvalidWalletFormat)?;
                let contract = decode_verification_contract(&raw_contract)?;
                if contract.script_hash() != script_hash {
                    return Err(WalletError::InvalidWalletFormat);
                }
                let pkh = match raw_pkh {
                    Some(bytes) => Some(
                        UInt160::from_bytes(&bytes)
                            .map_err(|_| WalletError::InvalidWalletFormat)?,
                    ),
                    None => None,
                };
                let is_new = !accounts.contains_key(&script_hash);
                if is_new && accounts.len() >= MAX_SQLITE_ACCOUNTS {
                    return Err(WalletError::Other(format!(
                        "SQLite wallet account count exceeds maximum {MAX_SQLITE_ACCOUNTS}"
                    )));
                }
                let entry = accounts.entry(script_hash).or_insert_with(|| {
                    SqliteWalletAccount::new(
                        script_hash,
                        None,
                        None,
                        None,
                        None,
                        Arc::clone(&master_key),
                        Arc::clone(&credentials),
                        iv,
                        scrypt,
                        Arc::clone(&settings),
                        Arc::clone(&unlock_state),
                        Arc::clone(&lock_epoch),
                        salt,
                    )
                });
                entry.contract = Some(contract);
                entry.public_key_hash = pkh;
                entry.nep2_key = nep2_key;
            }
        }

        Ok(Self {
            name,
            path: path.to_string(),
            version,
            protocol_settings: settings,
            iv,
            salt,
            credentials,
            master_key,
            scrypt,
            conn: Mutex::new(conn),
            io_lock: Mutex::new(()),
            accounts: RwLock::new(accounts),
            default_account: RwLock::new(None),
            unlock_state,
            lock_epoch,
        })
    }

    /// Sets and persists the `WalletName` entry in the `Key` table.
    pub fn set_name(&mut self, name: impl Into<String>) -> WalletResult<()> {
        let name = name.into();
        let conn = self.conn.lock();
        save_key_value(&conn, KEY_NAME_WALLET_NAME, name.as_bytes())?;
        self.name = name;
        Ok(())
    }

    fn verify_password_locked(&self, conn: &Connection, password: &str) -> WalletResult<bool> {
        let Some(stored_hash) = load_key_value(conn, KEY_NAME_PASSWORD_HASH)? else {
            return Ok(false);
        };
        let key = to_aes_key(password);
        let computed = compute_password_hash(&key, &self.salt);
        Ok(ct_hash_slice_eq(&stored_hash, &computed))
    }

    fn persist_account(
        &self,
        script_hash: UInt160,
        contract: Option<&Contract>,
        key_pair: Option<&KeyPair>,
        existing_nep2: Option<String>,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        if contract.is_some() && key_pair.is_none() {
            return Err(WalletError::Other(
                "Account.Contract requires Account.Key in C# SQLiteWallet schema".to_string(),
            ));
        }

        // Single lock order: conn -> accounts -> master_key / encrypted_master_key / password_hash.
        let mut conn = self.conn.lock();
        if contract.is_none()
            && key_pair.is_none()
            && self
                .accounts
                .read()
                .get(&script_hash)
                .is_some_and(|existing| existing.contract().is_some())
        {
            return Err(WalletError::Other(
                "Account.Contract requires Account.Key in C# SQLiteWallet schema".to_string(),
            ));
        }
        let nep2_key = if let Some(existing) = existing_nep2 {
            Some(existing)
        } else if let Some(key) = key_pair {
            let master_guard = self.master_key.read();
            let master = master_guard.as_ref().ok_or(WalletError::AccountLocked)?;
            Some(nep2::encrypt_to_string_with_key_bytes(
                key.private_key(),
                master.as_slice(),
                self.protocol_settings.address_version,
                &self.scrypt,
            )?)
        } else {
            None
        };

        {
            let tx = conn.transaction().map_err(sqlite_err)?;

            if let (Some(key), Some(nep2)) = (key_pair, nep2_key.as_deref()) {
                let pkh = public_key_hash(key);
                tx.execute(
                    r#"INSERT INTO "Account" ("PublicKeyHash", "Nep2key") VALUES (?1, ?2)
                       ON CONFLICT("PublicKeyHash") DO UPDATE SET "Nep2key" = excluded."Nep2key""#,
                    params![pkh.as_bytes().as_slice(), nep2],
                )
                .map_err(sqlite_err)?;
            }

            tx.execute(
                r#"INSERT OR IGNORE INTO "Address" ("ScriptHash") VALUES (?1)"#,
                params![script_hash.as_bytes().as_slice()],
            )
            .map_err(sqlite_err)?;

            if let (Some(contract), Some(key)) = (contract, key_pair) {
                let pkh = public_key_hash(key);
                let raw_data = encode_verification_contract(contract)?;
                let old_pkh: Option<Vec<u8>> = tx
                    .query_row(
                        r#"SELECT "PublicKeyHash" FROM "Contract" WHERE "ScriptHash" = ?1"#,
                        params![script_hash.as_bytes().as_slice()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(sqlite_err)?;
                tx.execute(
                    r#"INSERT INTO "Contract" ("ScriptHash", "PublicKeyHash", "RawData")
                       VALUES (?1, ?2, ?3)
                       ON CONFLICT("ScriptHash") DO UPDATE SET
                           "PublicKeyHash" = excluded."PublicKeyHash",
                           "RawData" = excluded."RawData""#,
                    params![
                        script_hash.as_bytes().as_slice(),
                        pkh.as_bytes().as_slice(),
                        raw_data
                    ],
                )
                .map_err(sqlite_err)?;
                if let Some(prev) = old_pkh
                    && prev.as_slice() != pkh.as_bytes().as_slice()
                {
                    tx.execute(
                        r#"DELETE FROM "Account" WHERE "PublicKeyHash" = ?1
                           AND NOT EXISTS (SELECT 1 FROM "Contract" WHERE "PublicKeyHash" = ?1)"#,
                        params![prev.as_slice()],
                    )
                    .map_err(sqlite_err)?;
                }
            }

            tx.commit().map_err(sqlite_err)?;
        }

        let mut accounts = self.accounts.write();
        let initial_key = self
            .unlock_state
            .is_unlocked()
            .then(|| key_pair.cloned())
            .flatten();
        let mut account = SqliteWalletAccount::new(
            script_hash,
            contract.cloned(),
            key_pair.map(public_key_hash),
            nep2_key,
            initial_key,
            Arc::clone(&self.master_key),
            Arc::clone(&self.credentials),
            self.iv,
            self.scrypt,
            Arc::clone(&self.protocol_settings),
            Arc::clone(&self.unlock_state),
            Arc::clone(&self.lock_epoch),
            self.salt,
        );
        account.is_default = *self.default_account.read() == Some(script_hash);
        let returned: Arc<dyn WalletAccount> = Arc::new(account.clone_handle());
        if let Some(old) = accounts.insert(script_hash, account) {
            old.revoke();
        }
        Ok(returned)
    }
}

impl Wallet for SqliteWallet {
    fn name(&self) -> &str {
        &self.name
    }

    fn path(&self) -> Option<&str> {
        Some(&self.path)
    }

    fn version(&self) -> &Version {
        &self.version
    }

    fn contains(&self, script_hash: &UInt160) -> bool {
        self.accounts.read().contains_key(script_hash)
    }

    fn create_account(&self, private_key: &[u8]) -> WalletResult<Arc<dyn WalletAccount>> {
        let key = KeyPair::from_private_key(private_key)?;
        let contract = Contract::create(
            vec![ContractParameterType::Signature],
            key.get_verification_script(),
        );
        let script_hash = contract.script_hash();
        self.persist_account(script_hash, Some(&contract), Some(&key), None)
    }

    fn create_account_with_contract(
        &self,
        contract: Contract,
        key_pair: Option<KeyPair>,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        if !crate::account::StandardWalletAccount::contract_has_valid_script_hash(&contract) {
            return Err(WalletError::Other(
                "contract script hash does not match verification script".to_string(),
            ));
        }
        if let Some(ref key) = key_pair
            && !crate::account::StandardWalletAccount::contract_accepts_key(&contract, key)
        {
            return Err(WalletError::Other(
                "key does not match signature or multi-signature contract".to_string(),
            ));
        }
        let script_hash = contract.script_hash();
        self.persist_account(script_hash, Some(&contract), key_pair.as_ref(), None)
    }

    fn create_account_watch_only(
        &self,
        script_hash: UInt160,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        self.persist_account(script_hash, None, None, None)
    }

    fn delete_account(&self, script_hash: &UInt160) -> WalletResult<bool> {
        // Hold `self.conn` before touching `self.accounts` to match `persist_account`
        // lock ordering and avoid dropping the in-memory account if SQLite rolls back.
        let mut conn = self.conn.lock();
        if !self.accounts.read().contains_key(script_hash) {
            return Ok(false);
        }
        let tx = conn.transaction().map_err(sqlite_err)?;
        let pkh: Option<Vec<u8>> = tx
            .query_row(
                r#"SELECT "PublicKeyHash" FROM "Contract" WHERE "ScriptHash" = ?1"#,
                params![script_hash.as_bytes().as_slice()],
                |row| row.get(0),
            )
            .optional()
            .map_err(sqlite_err)?;
        tx.execute(
            r#"DELETE FROM "Contract" WHERE "ScriptHash" = ?1"#,
            params![script_hash.as_bytes().as_slice()],
        )
        .map_err(sqlite_err)?;
        if let Some(pkh_bytes) = pkh {
            let remaining: i64 = tx
                .query_row(
                    r#"SELECT COUNT(1) FROM "Contract" WHERE "PublicKeyHash" = ?1"#,
                    params![pkh_bytes.as_slice()],
                    |row| row.get(0),
                )
                .map_err(sqlite_err)?;
            if remaining == 0 {
                tx.execute(
                    r#"DELETE FROM "Account" WHERE "PublicKeyHash" = ?1"#,
                    params![pkh_bytes.as_slice()],
                )
                .map_err(sqlite_err)?;
            }
        }
        tx.execute(
            r#"DELETE FROM "Address" WHERE "ScriptHash" = ?1"#,
            params![script_hash.as_bytes().as_slice()],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)?;
        let mut accounts = self.accounts.write();
        let removed = accounts.remove(script_hash);
        if let Some(ref old) = removed {
            old.revoke();
        }
        let mut default = self.default_account.write();
        if default.as_ref() == Some(script_hash) {
            *default = None;
        }
        Ok(removed.is_some())
    }

    fn get_account(&self, script_hash: &UInt160) -> Option<Arc<dyn WalletAccount>> {
        let accounts = self.accounts.read();
        accounts
            .get(script_hash)
            .map(|acc| Arc::new(acc.clone_handle()) as Arc<dyn WalletAccount>)
    }

    fn get_accounts(&self) -> Vec<Arc<dyn WalletAccount>> {
        let accounts = self.accounts.read();
        accounts
            .values()
            .map(|acc| Arc::new(acc.clone_handle()) as Arc<dyn WalletAccount>)
            .collect()
    }

    fn account_count(&self) -> usize {
        self.accounts.read().len()
    }

    fn get_accounts_bounded(&self, limit: usize) -> (Vec<Arc<dyn WalletAccount>>, usize) {
        let accounts = self.accounts.read();
        let total = accounts.len();
        let kept = accounts
            .values()
            .take(limit)
            .map(|acc| Arc::new(acc.clone_handle()) as Arc<dyn WalletAccount>)
            .collect();
        (kept, total)
    }

    fn get_default_account(&self) -> Option<Arc<dyn WalletAccount>> {
        let accounts = self.accounts.read();
        let default = *self.default_account.read();
        default
            .and_then(|hash| accounts.get(&hash))
            .or_else(|| accounts.values().next())
            .map(|acc| Arc::new(acc.clone_handle()) as Arc<dyn WalletAccount>)
    }

    fn set_default_account(&self, script_hash: &UInt160) -> WalletResult<()> {
        let mut accounts = self.accounts.write();
        if !accounts.contains_key(script_hash) {
            return Err(WalletError::AccountNotFound(*script_hash));
        }
        for (hash, acc) in accounts.iter_mut() {
            acc.is_default = hash == script_hash;
        }
        *self.default_account.write() = Some(*script_hash);
        Ok(())
    }

    fn import_wif(&self, wif: &str) -> WalletResult<Arc<dyn WalletAccount>> {
        let key = KeyPair::from_wif(wif)?;
        self.create_account(key.private_key())
    }

    fn import_nep2(&self, nep2_key: &str, password: &str) -> WalletResult<Arc<dyn WalletAccount>> {
        if self.master_key.read().is_none() {
            return Err(WalletError::AccountLocked);
        }
        // Neo v3.11.6 (PR #4872): try standard default Scrypt parameters first
        // when the wallet uses custom parameters, falling back to `self.scrypt`.
        let version = self.protocol_settings.address_version;
        let default_scrypt = ScryptParameters::default();
        let key = if self.scrypt == default_scrypt {
            KeyPair::from_nep2_string_with_params(nep2_key, password, version, &self.scrypt)?
        } else {
            KeyPair::from_nep2_string_with_params(nep2_key, password, version, &default_scrypt)
                .or_else(|_| {
                    KeyPair::from_nep2_string_with_params(nep2_key, password, version, &self.scrypt)
                })?
        };
        self.create_account(key.private_key())
    }

    fn export(&self, path: &str, password: &str) -> WalletResult<()> {
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let dest_path = Path::new(path);
        let self_path = Path::new(&self.path);
        let same_path = dest_path == self_path
            || match (
                std::fs::canonicalize(dest_path),
                std::fs::canonicalize(self_path),
            ) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
        if same_path {
            return Err(WalletError::Other(
                "cannot export SQLite wallet over itself".to_string(),
            ));
        }

        let _io = self.io_lock.lock();
        // Snapshot and decrypt every keyed account before touching destination.
        let snapshot: Vec<SqliteWalletAccount> = self
            .accounts
            .read()
            .values()
            .map(SqliteWalletAccount::clone_handle)
            .collect();
        let mut entries: Vec<(UInt160, Option<(Contract, KeyPair)>)> =
            Vec::with_capacity(snapshot.len());
        for acc in snapshot {
            if let Some(contract) = acc.contract.as_ref() {
                let key = acc.resolve_key()?;
                entries.push((acc.script_hash, Some((contract.clone(), key))));
            } else {
                entries.push((acc.script_hash, None));
            }
        }

        let parent = dest_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
        let file_name = dest_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("wallet.db3");
        let temp_path = loop {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(
                ".{file_name}.export.tmp.{}.{seq}",
                std::process::id()
            ));
            match create_exclusive_file(&candidate) {
                Ok(()) => break candidate,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        };
        let temp_str = temp_path
            .to_str()
            .ok_or_else(|| WalletError::Other("non-UTF-8 export temp path".to_string()))?;

        let write_result = (|| -> WalletResult<()> {
            let mut target = Self::create_inner(
                temp_str,
                password,
                Arc::clone(&self.protocol_settings),
                self.scrypt,
                CreateMode::Precreated,
            )?;
            target.set_name(&self.name)?;
            for (script_hash, contract_and_key) in entries {
                if let Some((contract, key)) = contract_and_key {
                    target.create_account_with_contract(contract, Some(key))?;
                } else {
                    target.create_account_watch_only(script_hash)?;
                }
            }
            drop(target);
            neo_primitives::durable_fs::replace_file_durable(&temp_path, dest_path)?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        write_result
    }

    fn change_password(&self, old_password: &str, new_password: &str) -> WalletResult<bool> {
        let mut conn = self.conn.lock();
        if !self.verify_password_locked(&conn, old_password)? {
            return Ok(false);
        }
        let old_key = to_aes_key(old_password);
        let new_key = to_aes_key(new_password);
        let new_hash = compute_password_hash(&new_key, &self.salt);
        let new_master = {
            let creds = self.credentials.read();
            let master_guard = self.master_key.read();
            match master_guard.as_ref() {
                Some(master) => encrypt_master_key(master.as_slice(), &new_key, &self.iv)?,
                None => {
                    let decrypted =
                        decrypt_master_key(&creds.encrypted_master_key, &old_key, &self.iv)?;
                    encrypt_master_key(decrypted.as_slice(), &new_key, &self.iv)?
                }
            }
        };
        let tx = conn.transaction().map_err(sqlite_err)?;
        tx.execute(
            r#"UPDATE "Key" SET "Value" = ?1 WHERE "Name" = ?2"#,
            params![new_hash.as_slice(), KEY_NAME_PASSWORD_HASH],
        )
        .map_err(sqlite_err)?;
        tx.execute(
            r#"UPDATE "Key" SET "Value" = ?1 WHERE "Name" = ?2"#,
            params![new_master.as_slice(), KEY_NAME_MASTER_KEY],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)?;
        *self.credentials.write() = Credentials {
            password_hash: new_hash,
            encrypted_master_key: new_master,
        };
        Ok(true)
    }

    fn sign(&self, data: &[u8], script_hash: &UInt160) -> WalletResult<Vec<u8>> {
        let account = self
            .get_account(script_hash)
            .ok_or(WalletError::AccountNotFound(*script_hash))?;
        let key = account.get_key().ok_or(WalletError::AccountLocked)?;
        key.sign(data)
    }

    fn unlock(&self, password: &str) -> WalletResult<bool> {
        let conn = self.conn.lock();
        if !self.verify_password_locked(&conn, password)? {
            return Ok(false);
        }
        let password_key = to_aes_key(password);
        let decrypted = {
            let creds = self.credentials.read();
            decrypt_master_key(&creds.encrypted_master_key, &password_key, &self.iv)?
        };
        let accounts = self.accounts.read();
        let epoch = self.lock_epoch.load(Ordering::Acquire);
        *self.master_key.write() = Some(decrypted);
        self.unlock_state.set_unlocked(true);
        for acc in accounts.values() {
            acc.unlocked_epoch.store(epoch, Ordering::Release);
            acc.account_locked.store(false, Ordering::Release);
        }
        Ok(true)
    }

    fn lock(&self) {
        let _conn = self.conn.lock();
        let accounts = self.accounts.read();
        self.lock_epoch.fetch_add(1, Ordering::AcqRel);
        self.unlock_state.set_unlocked(false);
        *self.master_key.write() = None;
        for acc in accounts.values() {
            acc.clear_cached_key();
        }
    }

    fn verify_password(&self, password: &str) -> WalletResult<bool> {
        let conn = self.conn.lock();
        self.verify_password_locked(&conn, password)
    }

    fn save(&self) -> WalletResult<()> {
        // Every mutation commits directly into SQLite.
        Ok(())
    }
}

/// [`WalletFactory`] handling `.db3` SQLite wallets (case-insensitive extension).
#[derive(Debug, Default)]
pub struct SqliteWalletFactory;

impl SqliteWalletFactory {
    /// Creates a new `.db3` wallet factory.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl WalletFactory for SqliteWalletFactory {
    fn handle(&self, path: &str) -> bool {
        Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("db3"))
    }

    fn create_wallet(
        &self,
        name: &str,
        path: &str,
        password: &str,
        settings: &Arc<ProtocolSettings>,
    ) -> Result<Box<dyn Wallet>, String> {
        let mut wallet = SqliteWallet::create_inner(
            path,
            password,
            Arc::clone(settings),
            ScryptParameters::default_nep6(),
            CreateMode::Exclusive,
        )
        .map_err(|err| match err {
            WalletError::Io(ref io) if io.kind() == std::io::ErrorKind::AlreadyExists => {
                "The wallet file already exists.".to_string()
            }
            other => other.to_string(),
        })?;
        if !name.is_empty()
            && let Err(err) = wallet.set_name(name)
        {
            drop(wallet);
            let _ = std::fs::remove_file(path);
            return Err(err.to_string());
        }
        Ok(Box::new(wallet))
    }

    fn open_wallet(
        &self,
        path: &str,
        password: &str,
        settings: &Arc<ProtocolSettings>,
    ) -> Result<Box<dyn Wallet>, String> {
        SqliteWallet::open(path, password, Arc::clone(settings))
            .map(|w| Box::new(w) as Box<dyn Wallet>)
            .map_err(|err| err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Secp256r1Crypto;

    fn fast_scrypt() -> ScryptParameters {
        ScryptParameters { n: 2, r: 1, p: 1 }
    }

    #[test]
    fn sqlite_wallet_roundtrips_csharp_v3113_schema_and_lazy_decrypt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("exchange.db3");
        let db_str = db_path.to_str().expect("utf8 path");
        let settings = Arc::new(ProtocolSettings::testnet());

        let mut wallet = SqliteWallet::create(
            db_str,
            "CorrectHorse!",
            Arc::clone(&settings),
            fast_scrypt(),
        )
        .expect("create wallet");
        wallet.set_name("ExchangeHot").expect("set name");

        let priv_key = [0x42u8; 32];
        let acc = wallet.create_account(&priv_key).expect("create account");
        let sh = acc.script_hash();
        let pubkey = acc.get_key().expect("key").compressed_public_key();
        let watch_hash = UInt160::from_bytes(&[0x99; 20]).expect("watch hash");
        wallet
            .create_account_watch_only(watch_hash)
            .expect("watch only");

        let msg = b"neo-sqlite-wallet-sign-check";
        let sig: [u8; 64] = wallet
            .sign(msg, &sh)
            .expect("sign")
            .try_into()
            .expect("64B");
        assert!(Secp256r1Crypto::verify(msg, &sig, &pubkey).expect("verify"));
        assert!(wallet.contains(&sh));
        assert!(wallet.contains(&watch_hash));
        drop(wallet);

        // Verify raw SQLite schema & C# v3.11.3 Key table layout directly.
        {
            let conn = Connection::open(db_str).expect("raw open");
            assert_eq!(
                load_key_value(&conn, KEY_NAME_IV).unwrap().unwrap().len(),
                16
            );
            assert_eq!(
                load_key_value(&conn, KEY_NAME_SALT).unwrap().unwrap().len(),
                20
            );
            assert_eq!(
                load_key_value(&conn, KEY_NAME_MASTER_KEY)
                    .unwrap()
                    .unwrap()
                    .len(),
                32
            );
            assert_eq!(
                load_key_value(&conn, KEY_NAME_PASSWORD_HASH)
                    .unwrap()
                    .unwrap()
                    .len(),
                32
            );
            assert_eq!(
                load_key_value(&conn, KEY_NAME_VERSION)
                    .unwrap()
                    .unwrap()
                    .len(),
                16
            );
            assert_eq!(read_i32_le_key(&conn, KEY_NAME_SCRYPT_N).unwrap(), 2);
            assert_eq!(read_i32_le_key(&conn, KEY_NAME_SCRYPT_R).unwrap(), 1);
            assert_eq!(read_i32_le_key(&conn, KEY_NAME_SCRYPT_P).unwrap(), 1);

            let (pkh, nep2): (Vec<u8>, String) = conn
                .query_row(
                    r#"SELECT "PublicKeyHash", "Nep2key" FROM "Account""#,
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .expect("account row");
            assert_eq!(pkh, UInt160::from_script(&pubkey).as_bytes().to_vec());
            assert!(nep2.starts_with("6P"));
            assert_eq!(nep2.len(), 58);

            let raw_contract: Vec<u8> = conn
                .query_row(r#"SELECT "RawData" FROM "Contract""#, [], |r| r.get(0))
                .expect("contract row");
            let decoded = decode_verification_contract(&raw_contract).expect("decode contract");
            assert_eq!(
                decoded.parameter_list,
                vec![ContractParameterType::Signature]
            );
            assert_eq!(decoded.script_hash(), sh);
        }

        // Wrong password fails closed.
        assert!(matches!(
            SqliteWallet::open(db_str, "wrong", Arc::clone(&settings)),
            Err(WalletError::InvalidPassword)
        ));

        // Reopen succeeds and lazily decrypts only on demand.
        let reopened =
            SqliteWallet::open(db_str, "CorrectHorse!", Arc::clone(&settings)).expect("reopen");
        assert_eq!(reopened.name(), "ExchangeHot");
        assert_eq!(reopened.get_accounts().len(), 2);
        let sig2: [u8; 64] = reopened
            .sign(msg, &sh)
            .expect("reopen sign")
            .try_into()
            .expect("64B");
        assert!(Secp256r1Crypto::verify(msg, &sig2, &pubkey).expect("verify2"));

        // Lock clears cached keys and fails closed.
        reopened.lock();
        assert!(reopened.sign(msg, &sh).is_err());
        assert!(reopened.unlock("CorrectHorse!").expect("unlock"));
        assert!(reopened.sign(msg, &sh).is_ok());

        // Password change survives reopen.
        assert!(!reopened.change_password("bad", "NewPass!").unwrap());
        assert!(
            reopened
                .change_password("CorrectHorse!", "NewPass!")
                .unwrap()
        );
        drop(reopened);

        assert!(matches!(
            SqliteWallet::open(db_str, "CorrectHorse!", Arc::clone(&settings)),
            Err(WalletError::InvalidPassword)
        ));
        let changed = SqliteWallet::open(db_str, "NewPass!", settings).expect("reopen new pass");
        let sig3: [u8; 64] = changed
            .sign(msg, &sh)
            .expect("sign after pw change")
            .try_into()
            .expect("64B");
        assert!(Secp256r1Crypto::verify(msg, &sig3, &pubkey).expect("verify3"));

        // Delete removes account cleanly.
        assert!(changed.delete_account(&sh).expect("delete"));
        assert!(!changed.contains(&sh));

        let factory = SqliteWalletFactory::new();
        assert!(factory.handle("wallet.db3"));
        assert!(factory.handle("EXCHANGE.DB3"));
        assert!(!factory.handle("wallet.json"));
    }

    #[test]
    fn sqlite_wallet_roundtrips_import_wif_nep2_export_and_shared_key_refcount() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_path = dir.path().join("src.db3");
        let dst_path = dir.path().join("dst.db3");
        let src_str = src_path.to_str().expect("utf8");
        let dst_str = dst_path.to_str().expect("utf8");
        let settings = Arc::new(ProtocolSettings::testnet());

        let mut src =
            SqliteWallet::create(src_str, "SrcPass!", Arc::clone(&settings), fast_scrypt())
                .expect("create src");
        src.set_name("SourceDb3").expect("set name");

        let kp1 = KeyPair::from_private_key(&[0x11u8; 32]).expect("kp1");
        let kp2 = KeyPair::from_private_key(&[0x22u8; 32]).expect("kp2");
        let wif = kp1.to_wif();
        let nep2 = kp2
            .to_nep2_with_params("KeyPass!", settings.address_version, &fast_scrypt())
            .expect("nep2");

        let acc1 = src.import_wif(&wif).expect("import wif");
        let acc2 = src.import_nep2(&nep2, "KeyPass!").expect("import nep2");
        let watch_hash = UInt160::from_bytes(&[0x77; 20]).expect("watch");
        src.create_account_watch_only(watch_hash).expect("watch");

        // Second contract sharing kp1's PublicKeyHash (1-of-1 multisig).
        let multi = Contract::create_multi_sig_contract(1, &[kp1.get_public_key_point().unwrap()]);
        let multi_hash = multi.script_hash();
        src.create_account_with_contract(multi, Some(kp1.clone()))
            .expect("multisig contract sharing kp1");

        src.set_default_account(&acc1.script_hash())
            .expect("set default");
        assert_eq!(
            src.get_default_account().unwrap().script_hash(),
            acc1.script_hash()
        );

        // Deleting one of two contracts sharing kp1 must keep Account row intact.
        assert!(src.delete_account(&multi_hash).expect("delete multisig"));
        assert!(src.sign(b"still-works", &acc1.script_hash()).is_ok());

        // Export into a brand-new .db3 under a different password and verify all entries.
        src.export(dst_str, "DstPass!").expect("export");
        drop(src);

        let dst = SqliteWallet::open(dst_str, "DstPass!", settings).expect("open exported");
        assert_eq!(dst.name(), "SourceDb3");
        assert_eq!(dst.account_count(), 3);
        let (bounded, total) = dst.get_accounts_bounded(2);
        assert_eq!(total, 3);
        assert_eq!(bounded.len(), 2);
        let (bounded_zero, total_zero) = dst.get_accounts_bounded(0);
        assert_eq!(total_zero, 3);
        assert!(bounded_zero.is_empty());
        assert!(dst.contains(&acc1.script_hash()));
        assert!(dst.contains(&acc2.script_hash()));
        assert!(dst.contains(&watch_hash));
        assert!(dst.sign(b"exported-wif", &acc1.script_hash()).is_ok());
        assert!(dst.sign(b"exported-nep2", &acc2.script_hash()).is_ok());
        let watch_acc = dst.get_account(&watch_hash).unwrap();
        assert!(!watch_acc.has_key());
        assert!(watch_acc.contract().is_none());
    }

    #[test]
    fn test_lock_zeroizes_master_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("lock.db3");
        let db_str = db_path.to_str().expect("utf8");
        let settings = Arc::new(ProtocolSettings::testnet());

        let wallet =
            SqliteWallet::create(db_str, "Pass1!", Arc::clone(&settings), fast_scrypt()).unwrap();
        let acc = wallet.create_account(&[0x33u8; 32]).unwrap();
        let sh = acc.script_hash();

        wallet.lock();
        assert!(wallet.master_key.read().is_none());
        assert!(wallet.sign(b"msg", &sh).is_err());
        assert!(wallet.create_account(&[0x34u8; 32]).is_err());
        assert!(wallet.change_password("Pass1!", "Pass2!").unwrap());
        assert!(!wallet.unlock("Pass1!").unwrap());
        assert!(wallet.unlock("Pass2!").unwrap());
        assert!(wallet.master_key.read().is_some());
        assert!(wallet.sign(b"msg", &sh).is_ok());
    }

    #[test]
    fn test_account_lock_isolated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("iso.db3");
        let db_str = db_path.to_str().expect("utf8");
        let settings = Arc::new(ProtocolSettings::testnet());

        let wallet =
            SqliteWallet::create(db_str, "Pass1!", Arc::clone(&settings), fast_scrypt()).unwrap();
        let a = wallet.create_account(&[0x41u8; 32]).unwrap();
        let b = wallet.create_account(&[0x42u8; 32]).unwrap();
        let sh_a = a.script_hash();
        let sh_b = b.script_hash();

        wallet.accounts.write().get_mut(&sh_a).unwrap().lock();
        assert!(wallet.get_account(&sh_a).unwrap().is_locked());
        assert!(!wallet.get_account(&sh_b).unwrap().is_locked());
        assert!(wallet.unlock_state.is_unlocked());
        assert!(wallet.sign(b"ok", &sh_b).is_ok());
        assert!(wallet.sign(b"no", &sh_a).is_err());

        assert!(
            wallet
                .accounts
                .write()
                .get_mut(&sh_a)
                .unwrap()
                .unlock("Pass1!")
                .unwrap()
        );
        assert!(wallet.sign(b"ok", &sh_a).is_ok());
        wallet.lock();
        assert!(
            wallet
                .accounts
                .write()
                .get_mut(&sh_a)
                .unwrap()
                .unlock("Pass1!")
                .unwrap()
        );
        assert!(!wallet.unlock_state.is_unlocked());
        assert!(!wallet.get_account(&sh_a).unwrap().is_locked());
        assert!(wallet.get_account(&sh_b).unwrap().is_locked());
    }

    #[test]
    fn test_export_rejects_self_path_and_preserves_dest_when_locked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_path = dir.path().join("src.db3");
        let dst_path = dir.path().join("dst.db3");
        let src_str = src_path.to_str().expect("utf8");
        let dst_str = dst_path.to_str().expect("utf8");
        let settings = Arc::new(ProtocolSettings::testnet());

        let wallet =
            SqliteWallet::create(src_str, "Pass1!", Arc::clone(&settings), fast_scrypt()).unwrap();
        let acc = wallet.create_account(&[0x51u8; 32]).unwrap();
        let sh = acc.script_hash();

        assert!(wallet.export(src_str, "Pass2!").is_err());

        std::fs::write(&dst_path, b"sentinel").expect("write sentinel");
        wallet.lock();
        assert!(wallet.export(dst_str, "Pass2!").is_err());
        assert_eq!(std::fs::read(&dst_path).unwrap(), b"sentinel");

        assert!(wallet.unlock("Pass1!").unwrap());
        wallet.export(dst_str, "Pass2!").expect("atomic export");
        let reopened = SqliteWallet::open(dst_str, "Pass2!", settings).expect("reopen export");
        assert!(reopened.contains(&sh));
        assert!(reopened.sign(b"ok", &sh).is_ok());
    }

    #[test]
    fn test_unlock_change_password_lock_serialized() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("serial.db3");
        let db_str = db_path.to_str().expect("utf8");
        let settings = Arc::new(ProtocolSettings::testnet());

        let wallet =
            SqliteWallet::create(db_str, "Init1!", Arc::clone(&settings), fast_scrypt()).unwrap();
        let acc = wallet.create_account(&[0x52u8; 32]).unwrap();
        let sh = acc.script_hash();

        assert!(wallet.change_password("Init1!", "Next2!").unwrap());
        wallet.lock();
        assert!(!wallet.unlock("Init1!").unwrap());
        assert!(wallet.unlock("Next2!").unwrap());
        assert!(wallet.sign(b"check", &sh).is_ok());
        assert!(wallet.change_password("Next2!", "Final3!").unwrap());
        wallet.lock();
        assert!(wallet.unlock("Final3!").unwrap());
        assert!(wallet.sign(b"check2", &sh).is_ok());
    }

    #[test]
    fn test_watch_only_collision_preserves_keyed_account_and_mismatch_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("collision.db3");
        let db_str = db_path.to_str().expect("utf8");
        let settings = Arc::new(ProtocolSettings::testnet());

        let wallet =
            SqliteWallet::create(db_str, "Pass1!", Arc::clone(&settings), fast_scrypt()).unwrap();
        let acc = wallet.create_account(&[0x61u8; 32]).unwrap();
        let sh = acc.script_hash();
        assert!(wallet.create_account_watch_only(sh).is_err());
        let live = wallet.get_account(&sh).expect("still present");
        assert!(live.has_key());
        assert!(live.contract().is_some());

        // Tamper Nep2key with another key and verify resolve_key / unlock reject it.
        let other = KeyPair::from_private_key(&[0x62u8; 32]).unwrap();
        let master = wallet.master_key.read().clone().unwrap();
        let wrong_nep2 = nep2::encrypt_to_string_with_key_bytes(
            other.private_key(),
            master.as_slice(),
            settings.address_version,
            &fast_scrypt(),
        )
        .unwrap();
        drop(master);
        wallet
            .conn
            .lock()
            .execute(
                r#"UPDATE "Account" SET "Nep2key" = ?1"#,
                params![wrong_nep2],
            )
            .unwrap();
        drop(wallet);
        let reopened = SqliteWallet::open(db_str, "Pass1!", settings).unwrap();
        let mut tampered = reopened.accounts.read().get(&sh).unwrap().clone_handle();
        assert!(reopened.sign(b"msg", &sh).is_err());
        assert!(tampered.unlock("Pass1!").is_err());
    }

    #[test]
    fn test_custom_contract_unlock_reopen_and_tamper() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("custom.db3");
        let db_str = db_path.to_str().expect("utf8");
        let settings = Arc::new(ProtocolSettings::testnet());

        let wallet =
            SqliteWallet::create(db_str, "Pass1!", Arc::clone(&settings), fast_scrypt()).unwrap();
        let kp = KeyPair::from_private_key(&[0x71u8; 32]).unwrap();
        let contract = Contract::create(vec![ContractParameterType::Signature], vec![0x11, 0x40]);
        let sh = contract.script_hash();
        wallet
            .create_account_with_contract(contract, Some(kp))
            .unwrap();
        assert!(wallet.sign(b"m1", &sh).is_ok());

        wallet.lock();
        assert!(wallet.unlock("Pass1!").unwrap());
        assert!(wallet.sign(b"m2", &sh).is_ok());
        drop(wallet);

        let reopened = SqliteWallet::open(db_str, "Pass1!", Arc::clone(&settings)).unwrap();
        let mut handle = reopened.accounts.read().get(&sh).unwrap().clone_handle();
        assert!(handle.unlock("Pass1!").unwrap());
        assert!(reopened.sign(b"m3", &sh).is_ok());

        let other = KeyPair::from_private_key(&[0x72u8; 32]).unwrap();
        let master = reopened.master_key.read().clone().unwrap();
        let wrong_nep2 = nep2::encrypt_to_string_with_key_bytes(
            other.private_key(),
            master.as_slice(),
            settings.address_version,
            &fast_scrypt(),
        )
        .unwrap();
        drop(master);
        reopened
            .conn
            .lock()
            .execute(
                r#"UPDATE "Account" SET "Nep2key" = ?1"#,
                params![wrong_nep2],
            )
            .unwrap();
        drop(reopened);

        let tampered_wallet = SqliteWallet::open(db_str, "Pass1!", settings).unwrap();
        let mut tampered = tampered_wallet
            .accounts
            .read()
            .get(&sh)
            .unwrap()
            .clone_handle();
        assert!(tampered_wallet.sign(b"m4", &sh).is_err());
        assert!(tampered.unlock("Pass1!").is_err());
    }

    #[test]
    fn delete_replace_and_lock_epoch_revoke_handles() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("revoke.db3");
        let db_str = db_path.to_str().expect("utf8");
        let settings = Arc::new(ProtocolSettings::testnet());

        let wallet =
            SqliteWallet::create(db_str, "Pass1!", Arc::clone(&settings), fast_scrypt()).unwrap();
        let priv_key = [0x42u8; 32];
        let old_handle = wallet.create_account(&priv_key).unwrap();
        let sh = old_handle.script_hash();
        assert!(!old_handle.is_locked());

        // Overwriting via create_account revokes the previous handle.
        let second_handle = wallet.create_account(&priv_key).unwrap();
        assert!(old_handle.is_locked());
        assert!(old_handle.export_wif().is_err());
        assert!(old_handle.create_witness(b"msg").is_err());
        assert!(!second_handle.is_locked());

        // delete_account revokes the active handle immediately.
        assert!(wallet.delete_account(&sh).unwrap());
        assert!(second_handle.is_locked());
        assert!(second_handle.export_wif().is_err());

        // Lock epoch invalidates an individually unlocked handle when wallet locks.
        let _third_handle = wallet.create_account(&priv_key).unwrap();
        wallet.lock();
        let mut cloned = wallet.accounts.read().get(&sh).unwrap().clone_handle();
        assert!(cloned.unlock("Pass1!").unwrap());
        assert!(!cloned.is_locked());
        wallet.lock();
        assert!(cloned.is_locked());
        assert!(cloned.export_wif().is_err());

        // Advancing lock_epoch invalidates an unlocked handle whose unlocked_epoch lags behind.
        let mut raced = wallet.accounts.read().get(&sh).unwrap().clone_handle();
        assert!(raced.unlock("Pass1!").unwrap());
        assert!(!raced.is_locked());
        wallet.lock_epoch.fetch_add(1, Ordering::AcqRel);
        assert!(raced.is_locked());
    }

    #[test]
    fn default_flag_syncs_and_factory_refuses_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("default.db3");
        let db_str = db_path.to_str().expect("utf8");
        let settings = Arc::new(ProtocolSettings::testnet());

        let wallet =
            SqliteWallet::create(db_str, "Pass1!", Arc::clone(&settings), fast_scrypt()).unwrap();
        let k1 = [0x11u8; 32];
        let k2 = [0x22u8; 32];
        let a1 = wallet.create_account(&k1).unwrap();
        let a2 = wallet.create_account(&k2).unwrap();
        let h1 = a1.script_hash();
        let h2 = a2.script_hash();

        wallet.set_default_account(&h1).unwrap();
        assert!(wallet.get_account(&h1).unwrap().is_default());
        assert!(!wallet.get_account(&h2).unwrap().is_default());

        wallet.set_default_account(&h2).unwrap();
        assert!(!wallet.get_account(&h1).unwrap().is_default());
        assert!(wallet.get_account(&h2).unwrap().is_default());

        let repersisted = wallet.create_account(&k2).unwrap();
        assert!(repersisted.is_default());
        assert!(wallet.get_account(&h2).unwrap().is_default());

        let before = std::fs::read(&db_path).unwrap();
        let factory = SqliteWalletFactory;
        let err = factory
            .create_wallet("dup", db_str, "Other1!", &settings)
            .err()
            .expect("existing db3 must be refused");
        assert!(err.contains("already exists"));
        assert_eq!(std::fs::read(&db_path).unwrap(), before);
    }

    #[test]
    fn sqlite_rejects_mismatched_and_stub_contracts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bind.db3");
        let db_str = db_path.to_str().unwrap();
        let settings = Arc::new(ProtocolSettings::testnet());
        let wallet =
            SqliteWallet::create(db_str, "Pass1!", Arc::clone(&settings), fast_scrypt()).unwrap();

        let k1 = KeyPair::generate().unwrap();
        let k2 = KeyPair::generate().unwrap();
        let k3 = KeyPair::generate().unwrap();

        let sig_k2 = Contract::create_signature_contract(k2.get_public_key_point().unwrap());
        assert!(
            wallet
                .create_account_with_contract(sig_k2, Some(k1.clone()))
                .is_err()
        );

        let ms_other = Contract::create_multi_sig_contract(
            1,
            &[
                k2.get_public_key_point().unwrap(),
                k3.get_public_key_point().unwrap(),
            ],
        );
        assert!(
            wallet
                .create_account_with_contract(ms_other, Some(k1.clone()))
                .is_err()
        );

        let stub = Contract::create_with_hash(
            UInt160::from([0x22; 20]),
            vec![ContractParameterType::Signature],
        );
        assert!(
            wallet
                .create_account_with_contract(stub.clone(), Some(k1.clone()))
                .is_err()
        );
        assert!(wallet.create_account_with_contract(stub, None).is_err());

        let ms_match = Contract::create_multi_sig_contract(
            1,
            &[
                k1.get_public_key_point().unwrap(),
                k2.get_public_key_point().unwrap(),
            ],
        );
        assert!(
            wallet
                .create_account_with_contract(ms_match, Some(k1.clone()))
                .is_ok()
        );
        let custom = Contract::create(vec![], vec![0x51, 0x40]);
        assert!(
            wallet
                .create_account_with_contract(custom, Some(k1))
                .is_ok()
        );

        drop(wallet);
        let reopened = SqliteWallet::open(db_str, "Pass1!", settings).unwrap();
        assert_eq!(reopened.account_count(), 2);
    }

    #[test]
    fn sqlite_concurrent_export_preserves_latest() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src.db3");
        let dst_path = dir.path().join("dst.db3");
        let settings = Arc::new(ProtocolSettings::testnet());
        let wallet = Arc::new(
            SqliteWallet::create(
                src_path.to_str().unwrap(),
                "Pass1!",
                Arc::clone(&settings),
                fast_scrypt(),
            )
            .unwrap(),
        );
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut expected = Vec::new();
        let mut handles = Vec::new();
        for _ in 0..4 {
            let k = KeyPair::generate().unwrap();
            expected.push(k.get_script_hash());
            let pk = k.private_key().to_vec();
            let w = Arc::clone(&wallet);
            let b = Arc::clone(&barrier);
            let dst = dst_path.to_str().unwrap().to_string();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let _ = w.create_account(&pk).unwrap();
                w.export(&dst, "Pass2!").unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        wallet.export(dst_path.to_str().unwrap(), "Pass2!").unwrap();
        let reopened = SqliteWallet::open(dst_path.to_str().unwrap(), "Pass2!", settings).unwrap();
        assert_eq!(reopened.account_count(), expected.len());
        for hash in expected {
            assert!(reopened.contains(&hash));
        }
    }

    #[test]
    fn sqlite_unlock_races_change_password() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("creds.db3");
        let db_str = db_path.to_str().unwrap();
        let settings = Arc::new(ProtocolSettings::testnet());
        let wallet = Arc::new(
            SqliteWallet::create(db_str, "PassA!", Arc::clone(&settings), fast_scrypt()).unwrap(),
        );
        let key = KeyPair::generate().unwrap();
        let sh = key.get_script_hash();
        let _ = wallet.create_account(key.private_key()).unwrap();
        wallet.lock();

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let w1 = Arc::clone(&wallet);
        let b1 = Arc::clone(&barrier);
        let changer = std::thread::spawn(move || {
            b1.wait();
            w1.change_password("PassA!", "PassB!").unwrap()
        });
        let w2 = Arc::clone(&wallet);
        let b2 = Arc::clone(&barrier);
        let unlocker = std::thread::spawn(move || {
            b2.wait();
            let acc = w2.get_account(&sh).unwrap();
            let mut acc_clone = SqliteWalletAccount {
                script_hash: acc.script_hash(),
                address: acc.address(),
                label: None,
                is_default: false,
                contract: acc.contract().cloned(),
                public_key_hash: Some(public_key_hash(&key)),
                nep2_key: w2.accounts.read().get(&sh).unwrap().nep2_key.clone(),
                master_key: Arc::clone(&w2.master_key),
                credentials: Arc::clone(&w2.credentials),
                iv: w2.iv,
                scrypt: w2.scrypt,
                protocol_settings: Arc::clone(&w2.protocol_settings),
                cached_key: Arc::new(RwLock::new(None)),
                unlock_state: Arc::clone(&w2.unlock_state),
                account_locked: Arc::new(AtomicBool::new(true)),
                lock_epoch: Arc::clone(&w2.lock_epoch),
                unlocked_epoch: Arc::new(AtomicU64::new(0)),
                revoked: Arc::new(AtomicBool::new(false)),
                salt: w2.salt,
            };
            acc_clone.unlock("PassA!")
        });

        assert!(changer.join().unwrap());
        // Unlock under the old password must either succeed cleanly with the matching
        // snapshot or return Ok(false) — never an AES decryption error from torn credentials.
        assert!(unlocker.join().unwrap().is_ok());
        assert!(wallet.verify_password("PassB!").unwrap());
        assert!(!wallet.verify_password("PassA!").unwrap());
    }

    #[test]
    fn sqlite_persist_rebind_cleans_orphan_account() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("rebind.db3");
        let db_str = db_path.to_str().unwrap();
        let settings = Arc::new(ProtocolSettings::testnet());
        let wallet =
            SqliteWallet::create(db_str, "Pass1!", Arc::clone(&settings), fast_scrypt()).unwrap();

        let k1 = KeyPair::generate().unwrap();
        let k2 = KeyPair::generate().unwrap();
        let ms = Contract::create_multi_sig_contract(
            1,
            &[
                k1.get_public_key_point().unwrap(),
                k2.get_public_key_point().unwrap(),
            ],
        );
        let pkh1 = public_key_hash(&k1);
        let pkh2 = public_key_hash(&k2);

        wallet
            .create_account_with_contract(ms.clone(), Some(k1))
            .unwrap();
        wallet.create_account_with_contract(ms, Some(k2)).unwrap();

        let conn = wallet.conn.lock();
        let count_old: i64 = conn
            .query_row(
                r#"SELECT COUNT(1) FROM "Account" WHERE "PublicKeyHash" = ?1"#,
                params![pkh1.as_bytes().as_slice()],
                |row| row.get(0),
            )
            .unwrap();
        let count_new: i64 = conn
            .query_row(
                r#"SELECT COUNT(1) FROM "Account" WHERE "PublicKeyHash" = ?1"#,
                params![pkh2.as_bytes().as_slice()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count_old, 0);
        assert_eq!(count_new, 1);
    }

    #[test]
    fn sqlite_import_nep2_locked_fast_fail() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("locked_nep2.db3");
        let settings = Arc::new(ProtocolSettings::testnet());
        let wallet =
            SqliteWallet::create(db_path.to_str().unwrap(), "Pass1!", settings, fast_scrypt())
                .unwrap();
        wallet.lock();
        // Returns AccountLocked before validating/decrypting the NEP-2 payload.
        let res = wallet.import_nep2("not-a-valid-nep2", "Pass1!");
        assert!(matches!(res, Err(WalletError::AccountLocked)));
    }

    #[test]
    fn sqlite_factory_rejects_concurrent_create() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("race.db3");
        let path_str = db_path.to_str().unwrap().to_string();
        let settings = Arc::new(ProtocolSettings::testnet());
        let n = 6;
        let barrier = Arc::new(std::sync::Barrier::new(n));
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let p = path_str.clone();
                let s = Arc::clone(&settings);
                let b = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    b.wait();
                    SqliteWalletFactory.create_wallet(&format!("w{i}"), &p, "Pass1!", &s)
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let winners: Vec<_> = results.iter().filter(|r| r.is_ok()).collect();
        assert_eq!(winners.len(), 1);
        for err in results.into_iter().filter_map(Result::err) {
            assert!(err.contains("already exists"), "got {err}");
        }
        assert!(SqliteWallet::open(&path_str, "Pass1!", settings).is_ok());
    }

    #[test]
    fn sqlite_revoked_handle_reports_no_key() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("revoked.db3");
        let settings = Arc::new(ProtocolSettings::testnet());
        let wallet =
            SqliteWallet::create(db_path.to_str().unwrap(), "Pass1!", settings, fast_scrypt())
                .unwrap();
        let key = KeyPair::generate().unwrap();
        let sh = key.get_script_hash();
        let acc = wallet.create_account(key.private_key()).unwrap();
        assert!(acc.has_key());
        assert!(wallet.delete_account(&sh).unwrap());
        assert!(!acc.has_key());
        assert!(acc.is_locked());
    }

    #[test]
    fn sqlite_account_lock_clears_cached_key_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("lock_race.db3");
        let settings = Arc::new(ProtocolSettings::testnet());
        let wallet =
            SqliteWallet::create(db_path.to_str().unwrap(), "Pass1!", settings, fast_scrypt())
                .unwrap();
        let key = KeyPair::generate().unwrap();
        let sh = key.get_script_hash();
        let _ = wallet.create_account(key.private_key()).unwrap();
        wallet.lock();
        let base = wallet.accounts.read().get(&sh).unwrap().clone_handle();
        let mut locker = base.clone_handle();
        let mut unlocker = base.clone_handle();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let b1 = Arc::clone(&barrier);
        let t1 = std::thread::spawn(move || {
            b1.wait();
            let _ = unlocker.unlock("Pass1!");
        });
        let b2 = Arc::clone(&barrier);
        let t2 = std::thread::spawn(move || {
            b2.wait();
            for _ in 0..50 {
                locker.lock();
                let cached = locker.cached_key.read();
                if locker.account_locked.load(Ordering::Acquire) {
                    assert!(cached.is_none());
                }
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();
    }

    #[test]
    fn sqlite_create_overwrite_handles_missing_and_existing() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("overwrite.db3");
        std::fs::write(&db_path, b"stale").unwrap();
        let settings = Arc::new(ProtocolSettings::testnet());
        let _ = SqliteWallet::create(
            db_path.to_str().unwrap(),
            "Pass1!",
            Arc::clone(&settings),
            fast_scrypt(),
        )
        .unwrap();
        assert!(SqliteWallet::open(db_path.to_str().unwrap(), "Pass1!", settings).is_ok());

        #[cfg(unix)]
        {
            let link_path = dir.path().join("dangling.db3");
            std::os::unix::fs::symlink(dir.path().join("missing-target.db3"), &link_path).unwrap();
            let settings2 = Arc::new(ProtocolSettings::testnet());
            let _ = SqliteWallet::create(
                link_path.to_str().unwrap(),
                "Pass2!",
                Arc::clone(&settings2),
                fast_scrypt(),
            )
            .unwrap();
            assert!(SqliteWallet::open(link_path.to_str().unwrap(), "Pass2!", settings2).is_ok());
        }
    }
}
