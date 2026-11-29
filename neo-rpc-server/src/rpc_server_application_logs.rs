//! `ApplicationLogs` RPC endpoints (`ApplicationLogs` plugin).

use crate::application_logs::ApplicationLogsService;
use crate::rpc_exception::RpcException;
use crate::rpc_helpers::{expect_hex_hash_param, internal_error, invalid_params};
use crate::rpc_server::{RpcHandler, RpcServer};
use neo_primitives::TriggerType;
use serde_json::Value;
use std::str::FromStr;

pub struct RpcServerApplicationLogs;

impl RpcServerApplicationLogs {
    pub fn register_handlers() -> Vec<RpcHandler> {
        super::rpc_handlers![
            "getapplicationlog" => Self::get_application_log,
        ]
    }

    fn get_application_log(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        let hash = expect_hex_hash_param(params, 0, "getapplicationlog")?;
        let trigger_filter = match params.get(1) {
            None | Some(Value::Null) => None,
            Some(Value::String(v)) if v.trim().is_empty() => None,
            Some(Value::String(v)) => Some(v.trim().to_string()),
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
            .ok_or_else(|| internal_error("ApplicationLogs service not available"))?;

        let mut raw = service
            .get_block_log(&hash)
            .or_else(|| service.get_transaction_log(&hash))
            .ok_or_else(|| invalid_params("Unknown transaction/blockhash"))?;

        if let Some(filter) = trigger_filter
            && TriggerType::from_str(&filter).is_ok()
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
