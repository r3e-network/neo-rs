//! `getblockstatereads` RPC endpoint for Fura state-read indexing (`STATE_READS_ENABLED`).

use crate::rpc_error::RpcError;
use crate::rpc_helpers::invalid_params;
use crate::rpc_server::{RpcHandler, RpcServer};
use neo_cryptography::Base64;
use serde_json::{Value, json};

/// RPC handler provider for block state-read capture (`getblockstatereads`).
#[derive(Debug)]
pub struct RpcServerStateReads;

impl RpcServerStateReads {
    /// Registers the state-reads RPC handlers.
    pub fn register_handlers() -> Vec<RpcHandler> {
        super::rpc_handlers![
            "getblockstatereads" => Self::get_block_state_reads,
        ]
    }

    fn parse_height(params: &[Value]) -> Result<u32, RpcError> {
        match params.first() {
            Some(Value::Number(n)) => n
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| invalid_params("block index must be a non-negative uint32")),
            Some(Value::String(s)) => s
                .trim()
                .parse::<u32>()
                .map_err(|_| invalid_params("block index must be a non-negative uint32")),
            _ => Err(invalid_params("missing block index parameter")),
        }
    }

    fn get_block_state_reads(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let height = Self::parse_height(params)?;
        let service = server.system().state_reads();
        if !service.is_enabled() {
            return Err(RpcError::internal_server_error()
                .with_data("state-reads collection is disabled".to_string()));
        }
        let Some(entry) = service.get_block(height) else {
            // Never fabricate an empty read-set for an unknown or evicted height:
            // Fura advances a GREATEST checkpoint and would permanently skip it.
            return Err(RpcError::internal_server_error()
                .with_data(format!("state-reads unavailable for block {height}")));
        };

        let reads: Vec<Value> = entry
            .reads
            .iter()
            .map(|(key, value)| {
                json!({
                    "key": Base64::encode(key),
                    "value": Base64::encode(value),
                })
            })
            .collect();
        Ok(json!({
            "block_index": height,
            "reads": reads,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_height_rejects_bad_inputs() {
        assert_eq!(
            RpcServerStateReads::parse_height(&[json!(123)]).unwrap(),
            123
        );
        assert_eq!(
            RpcServerStateReads::parse_height(&[json!("456")]).unwrap(),
            456
        );
        assert!(RpcServerStateReads::parse_height(&[]).is_err());
        assert!(RpcServerStateReads::parse_height(&[json!(-1)]).is_err());
        assert!(RpcServerStateReads::parse_height(&[json!(u64::from(u32::MAX) + 1)]).is_err());
        assert!(RpcServerStateReads::parse_height(&[json!(true)]).is_err());
    }
}
