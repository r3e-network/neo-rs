use super::*;
use crate::rpc_helpers::{required_read_address, required_read_param};
impl RpcServerWallet {
    pub(super) fn close_wallet(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        server.set_wallet(None);
        Ok(Value::Bool(true))
    }

    pub(super) fn dump_priv_key(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let script_hash = required_read_address(
            params,
            0,
            "address",
            server.system().settings().address_version,
        )?;
        let wallet = Self::require_wallet(server)?;
        let account = wallet
            .get_account(&script_hash)
            .ok_or_else(|| RpcError::unknown_account().with_data(script_hash.to_string()))?;
        if !account.has_key() {
            return Err(RpcError::unknown_account().with_data(script_hash.to_string()));
        }
        let wif = account
            .export_wif()
            .map_err(|err| internal_error(err.to_string()))?;
        Ok(Value::String(wif))
    }

    pub(super) fn get_new_address(
        server: &RpcServer,
        _params: &[Value],
    ) -> Result<Value, RpcError> {
        let wallet = Self::require_wallet(server)?;
        let key_pair = KeyPair::generate().map_err(|err| internal_error(err.to_string()))?;
        let wallet_clone = Arc::clone(&wallet);
        let key_bytes = Zeroizing::new(*key_pair.private_key());
        let account =
            Self::await_wallet_future(
                async move { wallet_clone.create_account(key_bytes.as_ref()) },
            )?;
        Self::save_wallet(&wallet)?;
        Ok(Value::String(account.address()))
    }

    pub(super) fn import_priv_key(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let privkey_ref = required_read_param(params, 0, "privkey")?
            .as_str()
            .ok_or_else(|| invalid_params("importprivkey expects string parameter 1"))?;
        if privkey_ref.len() > 64 {
            return Err(invalid_params("invalid WIF: invalid WIF format"));
        }
        let privkey = privkey_ref.to_string();
        let wallet = Self::require_wallet(server)?;
        KeyPair::from_wif(&privkey).map_err(|err| invalid_params(format!("invalid WIF: {err}")))?;
        let wallet_clone = Arc::clone(&wallet);
        let privkey_value = privkey;
        let account =
            Self::await_wallet_future(async move { wallet_clone.import_wif(&privkey_value) })?;
        Self::save_wallet(&wallet)?;
        Ok(Self::account_to_json(&account))
    }

    pub(super) fn open_wallet(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let path = expect_string_param(params, 0, "openwallet")?;
        let password = expect_string_param(params, 1, "openwallet")?;
        // A08: jail wallet paths; use a single not-found error to avoid path/oracle leaks.
        let resolved = Self::resolve_jailed_wallet_path(server, &path)?;
        let system = server.system();
        let settings = Arc::new(system.settings().clone());
        let wallet = Nep6Wallet::open(
            resolved.to_str().ok_or_else(RpcError::wallet_not_found)?,
            &password,
            settings,
        );
        let wallet = match wallet {
            Ok(wallet) => wallet,
            Err(WalletError::InvalidPassword) => {
                return Err(RpcError::wallet_not_supported().with_data("Invalid password."));
            }
            Err(WalletError::WalletFileNotFound(_)) => {
                return Err(RpcError::wallet_not_found());
            }
            Err(WalletError::Io(ref err)) if err.kind() == ErrorKind::NotFound => {
                return Err(RpcError::wallet_not_found());
            }
            Err(err) => {
                // R-10: never echo backend wallet errors (they embed paths and
                // account material); log them under a correlation identifier.
                return Err(Self::wallet_internal_failure(err));
            }
        };
        let wallet_arc: Arc<dyn CoreWallet> = Arc::new(wallet);
        server.set_wallet(Some(wallet_arc));
        Ok(Value::Bool(true))
    }

    /// Resolves `openwallet` paths under `WalletDirectory`.
    ///
    /// An empty `wallet_directory` refuses the call outside unit tests
    /// (`cfg(test)` still jails under process CWD). Jail root canonicalize
    /// failures are fail-closed (same not-found surface).
    fn resolve_jailed_wallet_path(server: &RpcServer, path: &str) -> Result<PathBuf, RpcError> {
        let not_found = || RpcError::wallet_not_found();
        let requested = Path::new(path);
        if requested
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(not_found());
        }

        let configured = server.settings().wallet_directory.trim();
        let jail_root = if configured.is_empty() {
            #[cfg(test)]
            {
                std::env::current_dir().map_err(|_| not_found())?
            }
            #[cfg(not(test))]
            {
                return Err(not_found());
            }
        } else {
            PathBuf::from(configured)
        };
        // Fail closed: never jail against a non-canonical / non-existent root.
        let jail = jail_root.canonicalize().map_err(|_| not_found())?;

        let candidate = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            jail.join(requested)
        };

        let canonical = candidate.canonicalize().map_err(|_| not_found())?;
        if !canonical.starts_with(&jail) {
            return Err(not_found());
        }
        Ok(canonical)
    }

    fn save_wallet(wallet: &Arc<dyn CoreWallet>) -> Result<(), RpcError> {
        let wallet_clone = Arc::clone(wallet);
        Self::await_wallet_future(async move { wallet_clone.save() })
    }
}
