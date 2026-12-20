//! Minimal JSON-to-`Block` decoder extracted for `state-root-diff`.

mod attributes;
mod parsing;
mod tx_json;
mod witness;

use neo_execution::ledger::Block;
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use neo_wallets::helper::Helper as WalletHelper;
use serde_json::{Map, Value};

pub(crate) fn block_from_json(
    json: &Map<String, Value>,
    protocol_settings: &ProtocolSettings,
) -> Result<Block, String> {
    tx_json::block_from_json(json, protocol_settings)
}

fn get_script_hash(account: &str, protocol_settings: &ProtocolSettings) -> Result<UInt160, String> {
    if account.is_empty() {
        return Err("Account cannot be empty".to_string());
    }
    let account = account.strip_prefix("0x").unwrap_or(account);
    match account.len() {
        34 => WalletHelper::to_script_hash(account, protocol_settings.address_version)
            .map_err(|e| e.to_string()),
        40 => UInt160::parse(account).map_err(|e| e.to_string()),
        other => Err(format!("Unsupported account length {other}: {account}")),
    }
}
