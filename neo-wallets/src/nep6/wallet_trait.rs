use super::account::Nep6Account;
use super::wallet::Nep6Wallet;
use crate::account::{Contract, StandardWalletAccount, WalletAccount};
use crate::key_pair::KeyPair;
use crate::wallet::{Version, Wallet, WalletError, WalletResult};
use neo_primitives::UInt160;
use std::sync::Arc;

impl Wallet for Nep6Wallet {
    fn name(&self) -> &str {
        self.name.as_deref().unwrap_or("")
    }

    fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    fn version(&self) -> &Version {
        &self.version
    }

    fn contains(&self, script_hash: &UInt160) -> bool {
        self.accounts.read().contains_key(script_hash)
    }

    fn create_account(&self, private_key: &[u8]) -> WalletResult<Arc<dyn WalletAccount>> {
        if !self.unlock_state.is_unlocked() {
            return Err(WalletError::WalletLocked);
        }
        let key_pair = KeyPair::from_private_key(private_key)?;
        self.insert_unlocked_account(key_pair, false, None, |kp, nep2| {
            self.account_from_key(kp, nep2)
        })
    }

    fn create_account_with_contract(
        &self,
        contract: Contract,
        key_pair: Option<KeyPair>,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        if !StandardWalletAccount::contract_has_valid_script_hash(&contract) {
            return Err(WalletError::Other(
                "contract script hash does not match verification script".to_string(),
            ));
        }
        match key_pair {
            Some(key) => {
                if !self.unlock_state.is_unlocked() {
                    return Err(WalletError::WalletLocked);
                }
                if !StandardWalletAccount::contract_accepts_key(&contract, &key) {
                    return Err(WalletError::Other(
                        "key does not match signature or multi-signature contract".to_string(),
                    ));
                }
                self.insert_unlocked_account(key, false, None, |kp, nep2| {
                    let inner = StandardWalletAccount::new_with_key(
                        kp,
                        Some(contract),
                        self.protocol_settings.clone(),
                        nep2,
                    );
                    inner.set_scrypt_parameters(self.scrypt);
                    Ok(Nep6Account::new(inner, None))
                })
            }
            None => {
                let inner = StandardWalletAccount::new_watch_only(
                    contract.script_hash(),
                    Some(contract),
                    self.protocol_settings.clone(),
                );
                inner.set_scrypt_parameters(self.scrypt);
                self.insert_account(Nep6Account::new(inner, None))
            }
        }
    }

    fn create_account_watch_only(
        &self,
        script_hash: UInt160,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        let inner = StandardWalletAccount::new_watch_only(
            script_hash,
            None,
            self.protocol_settings.clone(),
        );
        self.insert_account(Nep6Account::new(inner, None))
    }

    fn delete_account(&self, script_hash: &UInt160) -> WalletResult<bool> {
        let mut accounts = self.accounts.write();
        if let Some(removed) = accounts.remove(script_hash) {
            removed.inner.revoke();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn get_account(&self, script_hash: &UInt160) -> Option<Arc<dyn WalletAccount>> {
        let accounts = self.accounts.read();
        // The handle shares its key material and the wallet unlock flag with the
        // stored entry, so `Wallet::lock` revokes it even after it was handed
        // out.
        accounts
            .get(script_hash)
            .map(|a| Arc::new(a.clone()) as Arc<dyn WalletAccount>)
    }

    fn get_accounts(&self) -> Vec<Arc<dyn WalletAccount>> {
        self.accounts
            .read()
            .values()
            .cloned()
            .map(|acc| Arc::new(acc) as Arc<dyn WalletAccount>)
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
            .cloned()
            .map(|acc| Arc::new(acc) as Arc<dyn WalletAccount>)
            .collect();
        (kept, total)
    }

    fn get_default_account(&self) -> Option<Arc<dyn WalletAccount>> {
        let accounts = self.accounts.read();
        accounts
            .values()
            .find(|a| a.is_default())
            .or_else(|| accounts.values().next())
            .cloned()
            .map(|a| Arc::new(a) as Arc<dyn WalletAccount>)
    }

    fn set_default_account(&self, script_hash: &UInt160) -> WalletResult<()> {
        let mut accounts = self.accounts.write();
        if !accounts.contains_key(script_hash) {
            return Err(WalletError::AccountNotFound(*script_hash));
        }
        for (hash, account) in accounts.iter_mut() {
            account.inner.set_is_default(hash == script_hash);
        }
        Ok(())
    }

    fn import_wif(&self, wif: &str) -> WalletResult<Arc<dyn WalletAccount>> {
        if !self.unlock_state.is_unlocked() {
            return Err(WalletError::WalletLocked);
        }
        let key_pair = KeyPair::from_wif(wif)?;
        self.insert_unlocked_account(key_pair, false, None, |kp, nep2| {
            self.account_from_key(kp, nep2)
        })
    }

    fn import_nep2(&self, nep2_key: &str, password: &str) -> WalletResult<Arc<dyn WalletAccount>> {
        // Neo v3.11.6 (`NEP6Wallet.Import`, PR #4872): wallet must be unlocked with an active
        // password; always re-encrypt imported keys under the wallet's own password and scrypt.
        let nep2_key = nep2_key.trim();
        {
            let _accounts = self.accounts.read();
            if !self.unlock_state.is_unlocked() || self.stored_password().is_none() {
                return Err(WalletError::WalletLocked);
            }
        }
        let version = self.protocol_settings.address_version;
        let default_scrypt = crate::ScryptParameters::default();
        let (key_pair, decrypted_with_wallet_scrypt) = if self.scrypt == default_scrypt {
            (
                KeyPair::from_nep2_string_with_params(nep2_key, password, version, &self.scrypt)?,
                true,
            )
        } else {
            match KeyPair::from_nep2_string_with_params(
                nep2_key,
                password,
                version,
                &default_scrypt,
            ) {
                Ok(kp) => (kp, false),
                Err(_) => (
                    KeyPair::from_nep2_string_with_params(
                        nep2_key,
                        password,
                        version,
                        &self.scrypt,
                    )?,
                    true,
                ),
            }
        };
        self.insert_unlocked_account(
            key_pair,
            true,
            Some((nep2_key, password, decrypted_with_wallet_scrypt)),
            |kp, nep2| self.account_from_key(kp, nep2),
        )
    }

    fn export(&self, path: &str, password: &str) -> WalletResult<()> {
        // An empty password falls back to the one this wallet was opened or
        // unlocked with. Accounts that already carry an encrypted key keep it;
        // transient key material is encrypted here rather than written in the
        // clear. Without any password the write is refused.
        let _io = self.io_lock.lock();
        let json = self.to_json(password)?;
        Self::write_json_file(path, &json)
    }

    fn change_password(&self, old_password: &str, new_password: &str) -> WalletResult<bool> {
        let version = self.protocol_settings.address_version;
        let mut accounts = self.accounts.write();
        // Verify old_password inline while holding `accounts.write()` (never call
        // `self.verify_password`, which takes `accounts.read()` and would deadlock).
        if let Some(expected) = self.stored_password()
            && !neo_cryptography::ct_hash_slice_eq(expected.as_bytes(), old_password.as_bytes())
        {
            return Err(WalletError::InvalidPassword);
        }
        for account in accounts.values() {
            if account.inner.nep2_key().is_some() && !account.inner.verify_password(old_password)? {
                return Err(WalletError::InvalidPassword);
            }
        }

        let mut staged = Vec::with_capacity(accounts.len());
        for (&script_hash, account) in accounts.iter() {
            let new_nep2 = if let Some(existing_nep2) = account.inner.nep2_key() {
                if let Some(key) = account.inner.key_for_persistence() {
                    key.to_nep2_with_params(new_password, version, &self.scrypt)
                        .map_err(|e| WalletError::SigningFailed(e.to_string()))?
                } else {
                    let key = KeyPair::from_nep2_string_with_params(
                        &existing_nep2,
                        old_password,
                        version,
                        &account.inner.scrypt_parameters(),
                    )?;
                    key.to_nep2_with_params(new_password, version, &self.scrypt)
                        .map_err(|e| WalletError::SigningFailed(e.to_string()))?
                }
            } else if let Some(key) = account.inner.key_for_persistence() {
                key.to_nep2_with_params(new_password, version, &self.scrypt)
                    .map_err(|e| WalletError::SigningFailed(e.to_string()))?
            } else {
                continue;
            };
            staged.push((script_hash, new_nep2));
        }

        for (script_hash, new_nep2) in staged {
            if let Some(account) = accounts.get_mut(&script_hash) {
                account.inner.set_nep2_key(Some(new_nep2));
                account.inner.set_scrypt_parameters(self.scrypt);
                if account.lock || !self.unlock_state.is_unlocked() {
                    account.inner.lock();
                }
            }
        }
        // Only cache the new password in memory while the wallet is unlocked.
        if self.unlock_state.is_unlocked() {
            self.remember_password(new_password);
        }
        Ok(true)
    }

    fn sign(&self, data: &[u8], script_hash: &UInt160) -> WalletResult<Vec<u8>> {
        let accounts = self.accounts.read();
        if !self.unlock_state.is_unlocked() {
            return Err(WalletError::WalletLocked);
        }
        let account = accounts
            .get(script_hash)
            .ok_or(WalletError::AccountNotFound(*script_hash))?;
        let key = account.get_key().ok_or(WalletError::AccountLocked)?;
        key.sign(data)
    }

    fn unlock(&self, password: &str) -> WalletResult<bool> {
        let version = self.protocol_settings.address_version;
        let mut accounts = self.accounts.write();
        if let Some(expected) = self.stored_password()
            && !neo_cryptography::ct_hash_slice_eq(expected.as_bytes(), password.as_bytes())
        {
            return Ok(false);
        }
        // Decrypt and verify every encrypted account in a single pass so a bad
        // password aborts before any state mutates and valid unlocks avoid running
        // scrypt twice per account.
        let mut unlocked_keys: Vec<(UInt160, KeyPair)> = Vec::new();
        for (&hash, account) in accounts.iter() {
            if account.inner.nep2_key().is_some() {
                let Some(key_pair) = account.inner.decrypt_nep2(password)? else {
                    return Ok(false);
                };
                if !account.lock {
                    unlocked_keys.push((hash, key_pair));
                }
            }
        }
        for (hash, key_pair) in unlocked_keys {
            if let Some(account) = accounts.get_mut(&hash) {
                account.inner.install_unlocked_key(key_pair);
            }
        }
        for account in accounts.values_mut() {
            if account.inner.nep2_key().is_none()
                && let Some(key) = account.inner.key_for_persistence()
            {
                let nep2 = key.to_nep2_with_params(password, version, &self.scrypt)?;
                account.inner.set_nep2_key(Some(nep2));
                account.inner.set_scrypt_parameters(self.scrypt);
                if account.lock {
                    account.inner.lock();
                }
            }
        }
        // Store the password before publishing `unlock_state = true` (Release)
        // so any Acquire observer sees the active password immediately.
        self.remember_password(password);
        self.unlock_state.set_unlocked(true);
        Ok(true)
    }

    fn lock(&self) {
        // Hold `self.accounts.write()` before clearing `unlock_state` and
        // `password` so concurrent `insert_unlocked_account`, `change_password`,
        // and `unlock` observe a single atomic transition.
        let mut accounts = self.accounts.write();
        self.unlock_state.set_unlocked(false);
        self.password.write().0 = None;
        for account in accounts.values_mut() {
            account.inner.lock();
        }
    }

    fn verify_password(&self, password: &str) -> WalletResult<bool> {
        let accounts = self.accounts.read();
        if let Some(expected) = self.stored_password()
            && !neo_cryptography::ct_hash_slice_eq(expected.as_bytes(), password.as_bytes())
        {
            return Ok(false);
        }
        for account in accounts.values() {
            if account.inner.nep2_key().is_some() && !account.inner.verify_password(password)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn save(&self) -> WalletResult<()> {
        let Some(path) = self.path.clone() else {
            return Err(WalletError::Other("wallet has no path".to_string()));
        };
        let _io = self.io_lock.lock();
        let file = {
            let mut accounts = self.accounts.write();
            let password = self.stored_password();
            if let Some(ref pw) = password {
                let version = self.protocol_settings.address_version;
                for account in accounts.values_mut() {
                    if account.inner.nep2_key().is_none()
                        && let Some(key) = account.inner.key_for_persistence()
                    {
                        let nep2 = key.to_nep2_with_params(pw, version, &self.scrypt)?;
                        account.inner.set_nep2_key(Some(nep2));
                        account.inner.set_scrypt_parameters(self.scrypt);
                        if account.lock || !self.unlock_state.is_unlocked() {
                            account.inner.lock();
                        }
                    }
                }
            }
            self.to_file_locked(&accounts, password.as_deref().map(String::as_str))?
        };
        let json = crate::nep6::file_format::to_pretty_json(&file)?;
        Self::write_json_file(&path, &json)
    }
}
