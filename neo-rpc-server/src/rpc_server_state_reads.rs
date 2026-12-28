//! `getblockstatereads` RPC endpoint for Fura state-read indexing (`STATE_READS_ENABLED`).

use crate::rpc_error::RpcError;
use crate::rpc_helpers::{internal_error, invalid_params};
use crate::rpc_server::{RpcHandler, RpcServer};
use neo_cryptography::Base64;
use serde_json::{Map, Value};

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
        let system = server.system();
        let service = system.state_reads();
        if !service.is_enabled() {
            return Err(RpcError::internal_server_error()
                .with_data("state-reads collection is disabled".to_string()));
        }
        // StateReads has its own store and may have been restored from a later
        // backup. Its completed ranges alone cannot establish ledger progress.
        let tip = neo_execution::LedgerContract::new()
            .current_index(&system.try_read_snapshot().map_err(internal_error)?)
            .map_err(internal_error)?;
        let Some(entry) = (height <= tip)
            .then(|| service.try_get_block(height))
            .flatten()
        else {
            // Never fabricate an empty read-set for an unknown or evicted height:
            // Fura advances a GREATEST checkpoint and would permanently skip it.
            return Err(RpcError::internal_server_error()
                .with_data(format!("state-reads unavailable for block {height}")));
        };

        let reads: Vec<Value> = entry
            .reads
            .iter()
            .map(|(key, value)| {
                Value::Object(Map::from_iter([
                    ("key".into(), Value::String(Base64::encode(key))),
                    ("value".into(), Value::String(Base64::encode(value))),
                ]))
            })
            .collect();
        Ok(Value::Object(Map::from_iter([
            ("block_index".into(), Value::from(height)),
            ("reads".into(), Value::Array(reads)),
        ])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn commit_tip(server: &RpcServer, height: u32) {
        let system = server.system();
        let mut store = system.context().store_snapshot_cache();
        neo_execution::LedgerContract::new()
            .set_current_block_state(store.data_cache(), &neo_primitives::UInt256::zero(), height)
            .unwrap();
        store.try_commit().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn state_reads_wait_for_the_committed_ledger_even_when_the_index_is_ahead() {
        use neo_storage::persistence::providers::MemoryStore;

        let node = crate::test_support::test_system();
        let service = node.state_reads();
        let server = RpcServer::new(node, Default::default());
        let read = |height| RpcServerStateReads::get_block_state_reads(&server, &[json!(height)]);
        service.set_enabled(true);
        service.set_persistent_store(std::sync::Arc::new(MemoryStore::new()));
        // A later backup includes both a non-empty S row and an R-only block.
        service
            .commit_range_batch(0, 2, vec![(1, vec![(vec![1], vec![2])])])
            .unwrap();
        assert_eq!(read(0).unwrap()["reads"], json!([]));
        assert_eq!(read(1).unwrap_err().code(), -32603);
        assert_eq!(read(2).unwrap_err().code(), -32603);
        commit_tip(&server, 1);
        assert_eq!(
            read(1).unwrap()["reads"],
            json!([{"key":"AQ==","value":"Ag=="}])
        );
        assert_eq!(read(2).unwrap_err().code(), -32603);
        commit_tip(&server, 2);
        assert_eq!(read(2).unwrap()["reads"], json!([]));

        service.commit_empty_blocks([u32::MAX]);
        assert!(read(u32::MAX).is_err());
        commit_tip(&server, u32::MAX);
        assert_eq!(read(u32::MAX).unwrap()["reads"], json!([]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn state_read_responses_preserve_order_and_unavailable_heights() {
        let node = crate::test_support::test_system();
        let service = node.state_reads();
        let server = RpcServer::new(node, Default::default());
        let read = |height| RpcServerStateReads::get_block_state_reads(&server, &[json!(height)]);
        commit_tip(&server, 2);
        service.set_enabled(true);
        service
            .commit_range_batch(
                0,
                1,
                vec![(1, vec![(vec![0, 255], vec![]), (vec![1], vec![2, 3])])],
            )
            .unwrap();
        assert_eq!(read(0).unwrap(), json!({"block_index": 0, "reads": []}));
        assert_eq!(
            read(1).unwrap(),
            json!({"block_index": 1, "reads": [
                {"key": "AP8=", "value": ""},
                {"key": "AQ==", "value": "AgM="}
            ]})
        );
        assert_eq!(read(2).unwrap_err().code(), -32603);
        service.set_enabled(false);
        assert_eq!(read(1).unwrap_err().code(), -32603);
    }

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
