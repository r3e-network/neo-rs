//! Read the local supervisor's cached sample. No native config or handles
//! to the storage process are available to the MCP dispatcher.

use crate::ops::agent::Tools;
use neo_rpc_server::admin::api::{AgentAccess, AgentScope, fresh_status};
use parking_lot::RwLock;
use serde_json::{Value, json};
use std::sync::Arc;

const STATUS: &str = "neo_get_neofs_status";

pub(super) struct StorageAgent {
    pub(super) access: AgentAccess,
    pub(super) status: Arc<RwLock<Value>>,
}

impl Tools for StorageAgent {
    fn access(&self) -> &AgentAccess {
        &self.access
    }

    fn catalog(&self, scope: AgentScope) -> Result<Vec<Value>, &'static str> {
        if scope != AgentScope::Read {
            return Ok(vec![]);
        }
        Ok(vec![json!({
            "name": STATUS,
            "description": "Read local NeoFS health, storage counters and netmap membership. Check stale and ready. A null netmap_online means unknown.",
            "inputSchema": {"type":"object","properties":{},"additionalProperties":false},
            "annotations": {"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}
        })])
    }

    async fn call(&self, scope: AgentScope, name: &str, arguments: Value) -> Result<Value, Value> {
        if scope != AgentScope::Read || name != STATUS || !self.access.allows(scope) {
            return Err(json!({"message":"NeoFS status unavailable"}));
        }
        if !arguments.as_object().is_some_and(serde_json::Map::is_empty) {
            return Err(json!({"message":"this tool takes no arguments"}));
        }
        // Future console-only fields do not automatically become Agent data.
        let mut sample = self.status.read().clone();
        if let Some(fields) = sample.as_object_mut() {
            fields.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "network_name"
                        | "version"
                        | "updated_at_unix"
                        | "stale"
                        | "ready"
                        | "process_running"
                        | "metrics_available"
                        | "service_ready"
                        | "netmap_status"
                        | "netmap_online"
                        | "netmap_epoch"
                        | "netmap_version"
                        | "network_epoch"
                        | "epoch"
                        | "health_code"
                        | "shards"
                        | "read_only_shards"
                        | "capacity_bytes"
                        | "payload_bytes"
                        | "physical_objects"
                        | "root_objects"
                        | "put_requests"
                        | "put_successes"
                        | "get_requests"
                        | "get_successes"
                        | "policer_consistent"
                        | "placement_optimal"
                        | "policer_cycles"
                )
            });
        }
        Ok(fresh_status(sample))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn storage_agent_exposes_only_freshness_checked_read_only_status() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let source = StorageAgent {
            access: AgentAccess::new(Default::default(), &"a".repeat(32), None, None).unwrap(),
            status: Arc::new(RwLock::new(json!({
                "updated_at_unix":now, "ready":true, "netmap_epoch":3, "network_epoch":4,
                "netmap_online":true, "payload_bytes":42, "wallet":"private", "endpoint":"local"
            }))),
        };
        let scope = AgentScope::Read;
        let tools = source.catalog(scope).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], STATUS);
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert!(source.catalog(AgentScope::Control).unwrap().is_empty());
        assert!(
            source
                .call(scope, "neo_get_node_status", json!({}))
                .await
                .is_err()
        );
        assert!(
            source
                .call(scope, STATUS, json!({"extra":1}))
                .await
                .is_err()
        );
        let sample = source.call(scope, STATUS, json!({})).await.unwrap();
        assert_eq!(sample["ready"], true);
        assert_eq!(sample["netmap_epoch"], 3);
        assert_eq!(sample["network_epoch"], 4);
        assert_eq!(sample["payload_bytes"], 42);
        assert!(sample.get("wallet").is_none() && sample.get("endpoint").is_none());
        source.status.write()["updated_at_unix"] = json!(0);
        let stale = source.call(scope, STATUS, json!({})).await.unwrap();
        assert_eq!(stale["stale"], true);
        assert_eq!(stale["ready"], false);
        assert_eq!(stale["fresh_for_secs"], 0);
    }
}
