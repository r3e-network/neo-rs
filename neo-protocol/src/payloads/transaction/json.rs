// Transaction JSON serialization.
use super::Transaction;
use crate::protocol_settings::ProtocolSettings;
use neo_cryptography::Base64;
use neo_primitives::codec::Serializable;

impl Transaction {
    /// Converts to RPC-compatible JSON using explicit address settings.
    pub fn to_json(&self, settings: &ProtocolSettings) -> serde_json::Value {
        let mut json = serde_json::Map::new();
        json.insert(
            "hash".to_string(),
            serde_json::json!(self.hash().to_string()),
        );
        let inner = &self.inner;
        json.insert("size".to_string(), serde_json::json!(self.size()));
        json.insert("version".to_string(), serde_json::json!(inner.version));
        json.insert("nonce".to_string(), serde_json::json!(inner.nonce));
        let sender_value = self
            .sender()
            .map(|account| account.to_address_with_version(settings.address_version));
        json.insert(
            "sender".to_string(),
            sender_value.map_or(serde_json::Value::Null, serde_json::Value::String),
        );
        json.insert(
            "sysfee".to_string(),
            serde_json::json!(inner.system_fee.to_string()),
        );
        json.insert(
            "netfee".to_string(),
            serde_json::json!(inner.network_fee.to_string()),
        );
        json.insert(
            "validuntilblock".to_string(),
            serde_json::json!(inner.valid_until_block),
        );
        let signers_json: Vec<_> = inner
            .signers
            .iter()
            .map(super::super::signer::Signer::to_json)
            .collect();
        json.insert(
            "signers".to_string(),
            serde_json::Value::Array(signers_json),
        );
        let attributes_json: Vec<_> = inner
            .attributes
            .iter()
            .map(super::super::transaction_attribute::TransactionAttribute::to_json)
            .collect();
        json.insert(
            "attributes".to_string(),
            serde_json::Value::Array(attributes_json),
        );
        json.insert(
            "script".to_string(),
            serde_json::json!(Base64::encode(&inner.script)),
        );
        let witnesses_json: Vec<_> = inner
            .witnesses
            .iter()
            .map(crate::witness::Witness::to_json)
            .collect();
        json.insert(
            "witnesses".to_string(),
            serde_json::Value::Array(witnesses_json),
        );
        serde_json::Value::Object(json)
    }
}
