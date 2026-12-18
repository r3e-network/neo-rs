//! `ApplicationLogs` RPC endpoints (`ApplicationLogs` plugin).

use crate::application_logs::ApplicationLogsService;
use crate::rpc_error::RpcError;
use crate::rpc_exception::RpcException;
use crate::rpc_helpers::{expect_hex_hash_param, internal_error, invalid_params};
use crate::rpc_server::{RpcHandler, RpcServer};
use neo_primitives::TriggerType;
use serde_json::Value;
use std::str::FromStr;

/// RPC handler provider for `ApplicationLogs` queries (`getapplicationlog`).
#[derive(Debug)]
pub struct RpcServerApplicationLogs;

impl RpcServerApplicationLogs {
    /// Registers the `ApplicationLogs` RPC handlers.
    pub fn register_handlers() -> Vec<RpcHandler> {
        super::rpc_handlers![
            "getapplicationlog" => Self::get_application_log,
        ]
    }

    fn get_application_log(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        let hash = expect_hex_hash_param(params, 0, "getapplicationlog")?;
        let trigger_filter = match params.get(1) {
            None | Some(Value::Null) => None,
            Some(Value::String(v)) if v.is_empty() => None,
            Some(Value::String(v)) => {
                TriggerType::from_str(v)
                    .map_err(|_| invalid_params(format!("Invalid trigger type: {v}")))?;
                Some(v.clone())
            }
            _ => {
                return Err(invalid_params(
                    "getapplicationlog expects string parameter 2",
                ));
            }
        };

        let service = server
            .system()
            .get_service::<ApplicationLogsService>()
            .map_err(|e| internal_error(e.to_string()))?
            .ok_or_else(|| {
                RpcException::from(
                    RpcError::method_not_found().with_data("ApplicationLogs service not available"),
                )
            })?;

        let mut raw = service
            .get_block_log(&hash)
            .or_else(|| service.get_transaction_log(&hash))
            .ok_or_else(|| invalid_params("Unknown transaction/blockhash"))?;

        if let Some(filter) = trigger_filter
            && let Value::Object(obj) = &mut raw
            && let Some(Value::Array(executions)) = obj.get_mut("executions")
        {
            executions.retain(|e| {
                e.get("trigger")
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.eq_ignore_ascii_case(&filter))
            });
        }
        Ok(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{find_handler, test_system};
    use neo_primitives::UInt256;

    #[tokio::test(flavor = "multi_thread")]
    async fn get_application_log_rejects_invalid_trigger_type() {
        let server = RpcServer::new(test_system(), Default::default());
        let handlers = RpcServerApplicationLogs::register_handlers();
        let handler = find_handler(&handlers, "getapplicationlog");

        let params = [
            Value::String(UInt256::zero().to_string()),
            Value::String("NotATrigger".to_string()),
        ];
        let err = (handler.callback())(&server, &params).expect_err("invalid triggerType");
        assert_eq!(err.code(), -32602);

        // C# `LogReader.cs:121-125`: whitespace-only or padded strings are rejected.
        for bad in [" ", " Application "] {
            let params = [
                Value::String(UInt256::zero().to_string()),
                Value::String(bad.to_string()),
            ];
            let err = (handler.callback())(&server, &params).expect_err("padded triggerType");
            assert_eq!(err.code(), -32602);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_application_log_without_service_returns_method_not_found() {
        let server = RpcServer::new(test_system(), Default::default());
        let handlers = RpcServerApplicationLogs::register_handlers();
        let handler = find_handler(&handlers, "getapplicationlog");

        let params = [Value::String(UInt256::zero().to_string())];
        let err = (handler.callback())(&server, &params).expect_err("service unavailable");
        assert_eq!(err.code(), -32601);
    }
}
