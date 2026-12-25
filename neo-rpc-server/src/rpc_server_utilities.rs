use serde_json::{Value, json};

use neo_wallets::Helper as WalletHelper;

use super::rpc_error::RpcError;
use super::rpc_helpers::{internal_error, required_read_param};
use super::rpc_server::{RpcHandler, RpcServer};
use crate::application_logs::ApplicationLogsService;
use crate::tokens_tracker::TokensTrackerService;

/// RPC handler provider for utility methods (`listplugins`, `validateaddress`).
#[derive(Debug)]
pub struct RpcServerUtilities;

impl RpcServerUtilities {
    /// Registers the utility RPC handlers.
    pub fn register_handlers() -> Vec<RpcHandler> {
        super::rpc_handlers![
            "listplugins" => Self::list_plugins_handler,
            "validateaddress" => Self::validate_address_handler,
        ]
        .into_iter()
        .map(RpcHandler::with_inline_safe)
        .collect()
    }

    fn list_plugins_handler(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        Ok(server.list_plugins())
    }

    fn validate_address_handler(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let value = required_read_param(params, 0, "address")?;
        let owned;
        let address = match value {
            Value::String(s) => s.as_str(),
            other => {
                owned = neo_primitives::codec::json::to_csharp_json_string(other, false)
                    .map_err(internal_error)?;
                owned.as_str()
            }
        };
        Ok(server.validate_address(address))
    }
}

impl RpcServer {
    /// List plugins - returns built-in services for API compatibility.
    #[must_use]
    pub fn list_plugins(&self) -> Value {
        let compat = list_plugins_compat();
        let version = plugin_version(compat);
        let persistence_interfaces = ["IPersistencePlugin"];
        let storage_interfaces = ["IStoragePlugin"];
        let plugin_entry = |name: &str, interfaces: &[&str]| {
            let interface_values = interfaces
                .iter()
                .map(|value| Value::String((*value).to_string()))
                .collect::<Vec<_>>();
            json!({
                "name": name,
                "version": version,
                "interfaces": interface_values,
            })
        };
        let mut plugins = Vec::new();

        plugins.push(plugin_entry("RpcServer", &[]));

        if self
            .system()
            .get_service::<ApplicationLogsService>()
            .ok()
            .flatten()
            .is_some()
        {
            plugins.push(plugin_entry("ApplicationLogs", &persistence_interfaces));
        }

        if self.system().state_store().ok().flatten().is_some() {
            plugins.push(plugin_entry("StateService", &persistence_interfaces));
        }

        if self
            .system()
            .get_service::<TokensTrackerService>()
            .ok()
            .flatten()
            .is_some()
        {
            let name = match compat {
                ListPluginsCompat::Fixture => "RpcNep17Tracker",
                ListPluginsCompat::Runtime => "TokensTracker",
            };
            plugins.push(plugin_entry(name, &persistence_interfaces));
        }

        let store_provider = self.system().store_provider();
        let store_name = match compat {
            ListPluginsCompat::Fixture => "LevelDBStore".to_string(),
            ListPluginsCompat::Runtime => store_provider.name().to_string(),
        };
        if !store_name.eq_ignore_ascii_case("memory") {
            plugins.push(plugin_entry(&store_name, &storage_interfaces));
        }

        plugins.sort_by(|a, b| {
            let a_name = a.get("name").and_then(Value::as_str).unwrap_or("");
            let b_name = b.get("name").and_then(Value::as_str).unwrap_or("");
            a_name.cmp(b_name)
        });

        Value::Array(plugins)
    }

    /// Validates whether `address` is a well-formed Neo address for the configured network version.
    #[must_use]
    pub fn validate_address(&self, address: &str) -> Value {
        let address_version = self.system().settings().address_version;
        // Every valid 25-byte Base58Check Neo address (1 version + 20 hash + 4 checksum)
        // is strictly 25..=35 ASCII characters (`ceil(25 * log_58(256)) = 35`). Guard
        // before `bs58::decode` so oversized inputs cannot burn O(N^2) CPU on the
        // inline-safe async worker thread.
        let is_valid = (25..=35).contains(&address.len())
            && address.is_ascii()
            && WalletHelper::to_script_hash(address, address_version).is_ok();

        json!({
            "address": address,
            "isvalid": is_valid,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListPluginsCompat {
    Runtime,
    Fixture,
}

static LIST_PLUGINS_FIXTURE_COMPAT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static PLUGIN_VERSION_OVERRIDE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Configures `listplugins` compatibility mode and optional version override
/// supplied by the host binary (defaults to runtime mode and crate version).
pub fn configure_list_plugins(fixture_compat: bool, version_override: Option<String>) {
    LIST_PLUGINS_FIXTURE_COMPAT.store(fixture_compat, std::sync::atomic::Ordering::Relaxed);
    let _ = PLUGIN_VERSION_OVERRIDE.set(version_override.and_then(|v| {
        let t = v.trim();
        (!t.is_empty()).then(|| t.to_owned())
    }));
}

fn list_plugins_compat() -> ListPluginsCompat {
    if LIST_PLUGINS_FIXTURE_COMPAT.load(std::sync::atomic::Ordering::Relaxed) {
        ListPluginsCompat::Fixture
    } else {
        ListPluginsCompat::Runtime
    }
}

fn plugin_version(compat: ListPluginsCompat) -> String {
    if let Some(Some(value)) = PLUGIN_VERSION_OVERRIDE.get() {
        return normalize_version(value);
    }
    if compat == ListPluginsCompat::Fixture {
        return "3.0.0.0".to_string();
    }
    normalize_version(env!("CARGO_PKG_VERSION"))
}

fn normalize_version(version: &str) -> String {
    let mut parts = version.split('.').collect::<Vec<_>>();
    if parts.len() == 3
        && parts
            .iter()
            .all(|part| part.chars().all(|ch| ch.is_ascii_digit()))
    {
        parts.push("0");
        return parts.join(".");
    }
    version.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc_error::RpcError;
    use crate::rpc_server_settings::RpcServerConfig;
    use crate::test_support::{find_handler, test_system};
    use neo_primitives::UInt160;

    #[tokio::test(flavor = "multi_thread")]
    async fn list_plugins_returns_empty() {
        let system = test_system();
        let server = RpcServer::new(system, RpcServerConfig::default());
        let handlers = RpcServerUtilities::register_handlers();
        let handler = find_handler(&handlers, "listplugins");

        let result = (handler.callback())(&server, &[]).expect("listplugins");
        let plugins = result.as_array().expect("listplugins array");
        assert_eq!(plugins.len(), 1);
        let entry = plugins[0].as_object().expect("plugin entry");
        assert_eq!(entry.get("name").and_then(Value::as_str), Some("RpcServer"));
        assert!(entry.get("interfaces").is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn validate_address_variants() {
        let system = test_system();
        let server = RpcServer::new(system, RpcServerConfig::default());
        let handlers = RpcServerUtilities::register_handlers();
        let handler = find_handler(&handlers, "validateaddress");

        let valid_address = UInt160::zero().to_address();
        let params = [Value::String(valid_address.clone())];
        let result = (handler.callback())(&server, &params).expect("validateaddress");
        let obj = result.as_object().expect("validateaddress object");
        assert_eq!(
            obj.get("address").and_then(Value::as_str),
            Some(valid_address.as_str())
        );
        assert_eq!(obj.get("isvalid").and_then(Value::as_bool), Some(true));

        let mut invalid_checksum = valid_address.clone();
        let last = invalid_checksum.pop().expect("address has last char");
        invalid_checksum.push(if last == 'A' { 'B' } else { 'A' });

        for invalid in [
            String::new(),
            UInt160::zero().to_string(),
            invalid_checksum,
            valid_address[..valid_address.len().saturating_sub(1)].to_string(),
            format!("{valid_address}X"),
        ] {
            let params = [Value::String(invalid.clone())];
            let result = (handler.callback())(&server, &params).expect("validateaddress");
            let obj = result.as_object().expect("validateaddress object");
            assert_eq!(
                obj.get("address").and_then(Value::as_str),
                Some(invalid.as_str())
            );
            assert_eq!(obj.get("isvalid").and_then(Value::as_bool), Some(false));
        }

        let spaced = format!(" {valid_address} ");
        let params = [Value::String(spaced.clone())];
        let result = (handler.callback())(&server, &params).expect("validateaddress");
        let obj = result.as_object().expect("validateaddress object");
        assert_eq!(
            obj.get("address").and_then(Value::as_str),
            Some(spaced.as_str())
        );
        assert_eq!(obj.get("isvalid").and_then(Value::as_bool), Some(false));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn validate_address_requires_param_and_matches_csharp_binding() {
        let system = test_system();
        let server = RpcServer::new(system, RpcServerConfig::default());
        let handlers = RpcServerUtilities::register_handlers();
        let handler = find_handler(&handlers, "validateaddress");

        for missing in [&[][..], &[Value::Null]] {
            let err = (handler.callback())(&server, missing).expect_err("missing param");
            assert_eq!(err.code(), RpcError::invalid_params().code());
            assert_eq!(err.data(), Some("Required parameter 'address' is missing"));
        }

        for (input, expected) in [
            (json!(123), "123"),
            (json!(true), "true"),
            (json!({}), "{}"),
            (json!([]), "[]"),
        ] {
            let res = (handler.callback())(&server, &[input]).expect("coerced scalar");
            assert_eq!(res["address"], expected);
            assert_eq!(res["isvalid"], false);
        }

        // Oversized input must short-circuit in O(1) without quadratic Base58 decode.
        let huge = "N".repeat(20_000);
        let res = (handler.callback())(&server, &[json!(huge), json!("extra")]).expect("huge");
        assert_eq!(res["isvalid"], false);
        assert_eq!(res["address"].as_str().map(str::len), Some(20_000));
    }
}
