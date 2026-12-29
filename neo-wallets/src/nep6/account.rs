use crate::account::{Contract, StandardWalletAccount, WalletAccount};
use crate::key_pair::KeyPair;
use crate::wallet::{WalletError, WalletResult};
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use serde_json::Value;
use std::sync::Arc;

/// NEP-6 account implementation (C# `NEP6Account`).
#[derive(Debug, Clone)]
pub struct Nep6Account {
    pub(super) inner: StandardWalletAccount,
    pub(super) extra: Option<Value>,
    /// The `lock` flag of the wallet file: an account marked this way keeps its
    /// key locked even when the wallet is unlocked (NEP-6 `lock`).
    pub(super) lock: bool,
    /// Original NEP-6 `contract.parameters[].name` entries preserved on round-trip.
    pub(super) parameter_names: Option<Vec<String>>,
    /// Original NEP-6 `contract.deployed` flag preserved on round-trip.
    pub(super) deployed: bool,
}

impl Nep6Account {
    /// Wraps a standard account with NEP-6 extra metadata (not locked).
    #[must_use]
    pub fn new(inner: StandardWalletAccount, extra: Option<Value>) -> Self {
        Self {
            inner,
            extra,
            lock: false,
            parameter_names: None,
            deployed: false,
        }
    }

    /// Returns the NEP-6 `extra` field.
    #[must_use]
    pub fn extra(&self) -> Option<&Value> {
        self.extra.as_ref()
    }

    /// Returns the `lock` flag of the account in its wallet file.
    #[must_use]
    pub fn lock(&self) -> bool {
        self.lock
    }

    /// Returns a reference to the underlying standard account.
    #[must_use]
    pub fn inner(&self) -> &StandardWalletAccount {
        &self.inner
    }
}

impl WalletAccount for Nep6Account {
    fn script_hash(&self) -> UInt160 {
        self.inner.script_hash()
    }
    fn address(&self) -> String {
        self.inner.address()
    }
    fn label(&self) -> Option<&str> {
        self.inner.label()
    }
    fn set_label(&mut self, label: Option<String>) {
        self.inner.set_label(label);
    }
    fn is_default(&self) -> bool {
        self.inner.is_default()
    }
    fn set_is_default(&mut self, is_default: bool) {
        self.inner.set_is_default(is_default);
    }
    fn is_locked(&self) -> bool {
        self.lock || self.inner.is_locked()
    }
    fn has_key(&self) -> bool {
        self.inner.has_key()
    }
    fn get_key(&self) -> Option<KeyPair> {
        // A locked file account never hands out its key.
        if self.lock {
            return None;
        }
        self.inner.get_key()
    }
    fn contract(&self) -> Option<&Contract> {
        self.inner.contract()
    }
    fn set_contract(&mut self, contract: Option<Contract>) {
        self.inner.set_contract(contract);
    }
    fn protocol_settings(&self) -> &Arc<ProtocolSettings> {
        self.inner.protocol_settings()
    }
    fn unlock(&mut self, password: &str) -> WalletResult<bool> {
        if self.lock {
            return Ok(false);
        }
        self.inner.unlock(password)
    }
    fn lock(&mut self) {
        self.inner.lock();
    }
    fn verify_password(&self, password: &str) -> WalletResult<bool> {
        self.inner.verify_password(password)
    }
    fn export_wif(&self) -> WalletResult<String> {
        if self.lock {
            return Err(WalletError::AccountLocked);
        }
        self.inner.export_wif()
    }
    fn export_nep2(&self, password: &str) -> WalletResult<String> {
        if self.lock {
            return Err(WalletError::AccountLocked);
        }
        self.inner.export_nep2(password)
    }
    fn create_witness(&self, sign_data: &[u8]) -> WalletResult<crate::account::Witness> {
        if self.lock {
            return Err(WalletError::AccountLocked);
        }
        self.inner.create_witness(sign_data)
    }
}
