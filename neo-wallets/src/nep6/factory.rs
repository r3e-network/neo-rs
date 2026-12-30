use super::wallet::Nep6Wallet;
use crate::wallet::{Wallet, WalletError, WalletFactory};
use neo_protocol::ProtocolSettings;
use std::sync::Arc;

/// Factory that opens/creates NEP-6 (`.json`) wallets.
#[derive(Debug, Default, Clone, Copy)]
pub struct Nep6WalletFactory;

impl WalletFactory for Nep6WalletFactory {
    fn handle(&self, path: &str) -> bool {
        path.to_ascii_lowercase().ends_with(".json")
    }

    fn create_wallet(
        &self,
        name: &str,
        path: &str,
        password: &str,
        settings: &Arc<ProtocolSettings>,
    ) -> Result<Box<dyn Wallet>, String> {
        let target = std::path::Path::new(path);
        if target.exists() || std::fs::symlink_metadata(target).is_ok() {
            return Err("The wallet file already exists.".to_string());
        }
        let wallet = Nep6Wallet::create(
            Some(name.to_string()),
            Some(path.to_string()),
            settings.clone(),
        );
        // Retain the password so accounts added to this wallet can be NEP-2
        // encrypted before they are written to disk.
        wallet.remember_password(password);
        let json = wallet.to_json("").map_err(|e| e.to_string())?;
        Nep6Wallet::write_new_json_file(path, &json).map_err(|err| match err {
            WalletError::Io(ref io) if io.kind() == std::io::ErrorKind::AlreadyExists => {
                "The wallet file already exists.".to_string()
            }
            other => other.to_string(),
        })?;
        Ok(Box::new(wallet))
    }

    fn open_wallet(
        &self,
        path: &str,
        password: &str,
        settings: &Arc<ProtocolSettings>,
    ) -> Result<Box<dyn Wallet>, String> {
        Nep6Wallet::open(path, password, settings.clone())
            .map(|w| Box::new(w) as Box<dyn Wallet>)
            .map_err(|e| e.to_string())
    }
}
