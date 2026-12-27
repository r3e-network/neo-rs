//! Dedicated, authenticated loopback MCP endpoint. No HTTP UI, general RPC
//! forwarding, wallet operations or arbitrary filesystem access.
mod maintenance;
mod protocol;
mod status;
mod validators;

use crate::{
    cli::NodeCli,
    config::NodeConfig,
    ops::{health::HealthState, upgrade},
};
use neo_rpc_server::{
    RpcServer,
    admin::{
        AdminMempool,
        api::{AgentAccess, AgentPool, AgentScope},
    },
    agent_exchange,
};
use neo_system::NeoSystem;
use parking_lot::RwLock as ParkingRwLock;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::{net::TcpListener, sync::RwLock};
use tokio_util::sync::CancellationToken;

const CONFIG: &str = "neo_get_runtime_config";
const VALIDATORS: &str = "neo_get_validator_set";
const UPGRADE: &str = "neo_get_upgrade_status";
const INTEGRATIONS: &str = "neo_get_integrations";

/// A process exposes only its own operations. Authentication, concurrency
/// limits, version negotiation and the response budget are common to all.
pub(crate) trait Tools: Send + Sync + 'static {
    fn access(&self) -> &AgentAccess;
    fn catalog(&self, scope: AgentScope) -> Result<Vec<Value>, &'static str>;

    fn available(&self, scope: AgentScope, name: &str) -> Option<bool> {
        self.catalog(scope)
            .ok()
            .map(|tools| tools.iter().any(|tool| tool["name"] == name))
    }

    fn call(
        &self,
        scope: AgentScope,
        name: &str,
        arguments: Value,
    ) -> impl std::future::Future<Output = Result<Value, Value>> + Send;
}

pub(crate) async fn serve(source: impl Tools, listener: TcpListener, stop: CancellationToken) {
    let Ok(address) = listener.local_addr() else {
        return;
    };
    let router = protocol::router(source, address);
    tracing::info!(target:"neo::agent", %address, "local Agent MCP listener ready");
    super::health::serve_local_http(listener, router, stop.cancelled_owned()).await;
}

pub(crate) struct Server {
    access: AgentAccess,
    system: Arc<NeoSystem>,
    health: Arc<RwLock<HealthState>>,
    thresholds: super::health::HealthThresholds,
    rpc: Option<Arc<ParkingRwLock<RpcServer>>>,
    pool: AgentPool,
    config: Value,
    integrations: super::integrations::Integrations,
}

impl Server {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        access: AgentAccess,
        pool: AdminMempool,
        health: Arc<RwLock<HealthState>>,
        rpc: Option<Arc<ParkingRwLock<RpcServer>>>,
        cli: &NodeCli,
        node: &NodeConfig,
        consensus_configured: bool,
        integrations: super::integrations::Integrations,
    ) -> Self {
        let gas = rpc.as_ref().map(|r| r.read().settings().max_gas_invoke);
        let system = Arc::clone(pool.system());
        // Explicit allow-list. Never pass arbitrary TOML, environment, log
        // messages, keys, paths, command line or user-supplied text to tools.
        let config = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "network_magic":system.settings().network,
            "role":node.role,
            "rpc":rpc.is_some(),
            "rpc_max_gas_invoke":gas.map(|g|g.to_string()),
            "web":cli.web,"explorer":cli.explorer,
            "autoupgrade":cli.autoupgrade,
            "autoupgrade_active":upgrade::automatic::worker_dir(cli.autoupgrade).is_some(),
            "supervised":std::env::var_os(super::supervisor::SUPERVISED_CHILD_ENV).is_some(),
            "consensus_configured":consensus_configured,
            "storage_backend":node.storage_backend(),
            "mempool_capacity":system.settings().memory_pool_max_transactions,
        });
        Self {
            access,
            system,
            health,
            thresholds: super::health::HealthThresholds::from_cli(cli),
            rpc,
            pool: AgentPool::new(pool).with_council_review(
                cli.agent && node.role == Some(crate::config::NodeRole::Council),
            ),
            config,
            integrations,
        }
    }

    fn validators_enabled(rpc: Option<&RpcServer>) -> bool {
        rpc.is_none_or(|rpc| {
            !rpc.settings()
                .disabled_methods
                .iter()
                .any(|m| m.eq_ignore_ascii_case("getnextblockvalidators"))
        })
    }
}

impl Tools for Server {
    fn access(&self) -> &AgentAccess {
        &self.access
    }

    fn catalog(&self, scope: AgentScope) -> Result<Vec<Value>, &'static str> {
        let rpc = self
            .rpc
            .as_ref()
            .map(|r| r.try_read().ok_or("RPC service busy"))
            .transpose()?;
        let mut tools = status::catalog();
        for (name, description) in [
            (
                CONFIG,
                "Read the running role, service switches and limits. autoupgrade is the request, autoupgrade_active indicates an enabled checker. Excludes credentials, addresses and raw configuration.",
            ),
            (
                INTEGRATIONS,
                "Read local service manager, listener scopes and ports at startup, current readiness and upgrade metadata. No port probing or service changes.",
            ),
            (
                UPGRADE,
                "Read the last automatic release check, scheduled upgrade height and rollback availability. Does not initiate downloads or installs.",
            ),
            (
                VALIDATORS,
                "Read the next signing height, ordered public validator seats, quorum and view-zero primary at a local committed tip. This does not grant local signing rights.",
            ),
            (
                maintenance::GET,
                "Evaluate the local HTTP readiness checks, including threshold, role, index and pause state. Does not probe an external load balancer.",
            ),
        ] {
            if name == VALIDATORS && !Self::validators_enabled(rpc.as_deref()) {
                continue;
            }
            tools.push(
                json!({"name":name,"description":description,"inputSchema":{"type":"object",
                "properties":{},"additionalProperties":false},"annotations":{"readOnlyHint":true,
                "destructiveHint":false,"idempotentHint":true,"openWorldHint":false}}),
            );
        }
        tools.extend(maintenance::catalog(scope, self.integrations.health_active));
        tools.extend(self.pool.enabled_tools(scope));
        tools.extend(agent_exchange::catalog(rpc.as_deref()));
        Ok(tools)
    }

    /// Keep health and local control usable while the RPC service is busy.
    /// Only exchange and validator queries depend on the active RPC policy.
    fn available(&self, scope: AgentScope, name: &str) -> Option<bool> {
        if matches!(name, CONFIG | UPGRADE | INTEGRATIONS | maintenance::GET)
            || maintenance::change_name(scope, self.integrations.health_active, name).is_some()
            || status::supports(name)
            || self.pool.resolve_enabled(scope, name).is_some()
        {
            return Some(true);
        }
        let rpc = match &self.rpc {
            Some(rpc) => Some(rpc.try_read()?),
            None => None,
        };
        Some(if name == VALIDATORS {
            Self::validators_enabled(rpc.as_deref())
        } else {
            agent_exchange::available(rpc.as_deref(), name)
        })
    }

    async fn call(&self, scope: AgentScope, name: &str, arguments: Value) -> Result<Value, Value> {
        let failure = |message: &'static str| json!({"message":message});
        if !self.access.allows(scope) {
            return Err(failure("automation no longer authorized"));
        }
        if let Some(action) = maintenance::change_name(scope, self.integrations.health_active, name)
        {
            return self
                .change_readiness(action, arguments)
                .await
                .map_err(failure);
        }
        if self.pool.resolve_enabled(scope, name).is_some() {
            return self
                .pool
                .call(&self.access, scope, name, arguments)
                .await
                .map_err(failure);
        }
        if matches!(
            name,
            CONFIG | UPGRADE | INTEGRATIONS | VALIDATORS | maintenance::GET
        ) || status::supports(name)
        {
            if !arguments.as_object().is_some_and(serde_json::Map::is_empty) {
                return Err(failure("this tool takes no arguments"));
            }
            match name {
                CONFIG => return Ok(self.config.clone()),
                maintenance::GET => return Ok(self.readiness().await),
                INTEGRATIONS => {
                    let health = self.readiness().await;
                    let integrations = self.integrations.clone();
                    return tokio::task::spawn_blocking(move || integrations.report(health))
                        .await
                        .map_err(|_| failure("integration metadata unavailable"));
                }
                UPGRADE => {
                    let integrations = self.integrations.clone();
                    return tokio::task::spawn_blocking(move || integrations.upgrade_status())
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .ok_or_else(|| failure("upgrade metadata unavailable"));
                }
                VALIDATORS => {}
                _ => {
                    return status::call(&self.system, &self.health, name)
                        .await
                        .map_err(|_| failure("node status unavailable"));
                }
            }
        }
        let system = Arc::clone(&self.system);
        let rpc = self.rpc.clone();
        let tool = name.to_owned();
        tokio::task::spawn_blocking(move || {
            let server = rpc
                .as_ref()
                .map(|r| r.try_read().ok_or_else(|| failure("RPC service busy")))
                .transpose()?;
            if tool == VALIDATORS {
                if !Self::validators_enabled(server.as_deref()) {
                    return Err(failure("validator query disabled by local policy"));
                }
                return validators::read(&system).map_err(|_| failure("validator set unavailable"));
            }
            agent_exchange::call(&system, server.as_deref(), &tool, &arguments)
                .map_err(|err| exchange_failure(err.code()))
        })
        .await
        .map_err(|_| failure("query unavailable"))?
    }
}

// Use fixed guidance. RPC error strings may contain untrusted chain data.
fn exchange_failure(code: i32) -> Value {
    let (reason, message) = match code {
        -32602 => ("invalid_arguments", "invalid tool arguments"),
        -32601 | -600 => (
            "unavailable",
            "operation unavailable under local node policy",
        ),
        agent_exchange::RESULT_TOO_LARGE => {
            ("result_too_large", "result exceeds 1 MiB, narrow the query")
        }
        -32000 | -32001 => ("busy", "node busy, back off before resampling"),
        -105 => ("log_unavailable", "execution log not available"),
        _ => ("query_failed", "node could not complete this query"),
    };
    json!({"rpc_code":code, "reason":reason, "message":message})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn council_agent_discovery_and_dispatch_require_both_role_and_agent() {
        use crate::config::NodeRole;
        const TOOL: &str = "neo_review_council_transaction";
        let mut settings = neo_protocol::ProtocolSettings::default();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let access = AgentAccess::new(Default::default(), &"r".repeat(32), None, None).unwrap();
        let mut cli = NodeCli::parse_service_args(&[]).unwrap();
        assert!(!cli.web);
        for (role, agent, visible) in [
            (None, true, false),
            (Some(NodeRole::Full), true, false),
            (Some(NodeRole::Council), false, false),
            (Some(NodeRole::Council), true, true),
        ] {
            cli.agent = agent;
            let node = NodeConfig::parse_deployment("", None, role).unwrap();
            let integrations =
                super::super::integrations::Integrations::new(&cli, &node, None, false, &[], None);
            let server = Server::new(
                access.clone(),
                AdminMempool::new(system.clone(), None),
                Arc::default(),
                None,
                &cli,
                &node,
                false,
                integrations,
            );
            let read = AgentScope::Read;
            let tools = server.catalog(read).unwrap();
            assert_eq!(tools.iter().any(|t| t["name"] == TOOL), visible);
            assert_eq!(server.available(read, TOOL), Some(visible));
            let args = json!({"source":"neo3scan","proposal":{"id":1}});
            let error = server.call(read, TOOL, args).await.unwrap_err();
            if visible {
                assert!(error["message"].as_str().unwrap().contains("payload"));
                let denied = server
                    .call(AgentScope::Control, TOOL, json!({}))
                    .await
                    .unwrap_err();
                assert_eq!(denied["message"], "automation no longer authorized");
            } else {
                assert_eq!(error["reason"], "unavailable");
            }
        }
        system.shutdown().await.unwrap();
    }

    #[test]
    fn exchange_errors_distinguish_capacity_and_output_limits() {
        for code in [-32000, -32001] {
            let err = exchange_failure(code);
            assert_eq!(err["rpc_code"], code);
            assert_eq!(err["reason"], "busy");
            assert!(err["message"].as_str().unwrap().contains("back off"));
        }
        let large = exchange_failure(agent_exchange::RESULT_TOO_LARGE);
        assert_eq!(large["rpc_code"], -32050);
        assert_eq!(large["reason"], "result_too_large");
        assert!(large["message"].as_str().unwrap().contains("narrow"));
    }
}
