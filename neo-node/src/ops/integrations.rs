//! Shared allow-list for the operator console and the local read-only MCP tool.
//! Listener information is captured at startup. Readiness and upgrade metadata
//! are sampled per request, without opening new connections.
use super::{health, listeners::HealthEndpoint, supervisor, upgrade};
use crate::{cli::NodeCli, config::NodeConfig};
use neo_rpc_server::RpcServer;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::RwLock;

#[derive(Clone)]
pub(crate) struct Integrations {
    services: Value,
    #[cfg(feature = "mcp")]
    pub(super) health_active: bool,
    runtime: Value,
    directory: PathBuf,
}

fn service(id: &str, address: Option<SocketAddr>, state: &str) -> Value {
    let scope = address.map(|a| {
        if a.ip().is_loopback() {
            "loopback"
        } else if a.ip().is_unspecified() {
            "all"
        } else {
            "external"
        }
    });
    let host = match address.map(|a| a.ip()) {
        Some(IpAddr::V4(Ipv4Addr::LOCALHOST)) => Some("127.0.0.1"),
        Some(IpAddr::V6(Ipv6Addr::LOCALHOST)) => Some("::1"),
        _ => None,
    };
    json!({"id":id,"state":state,"scope":scope,"loopback_host":host,
        "port":address.map(|a|a.port()).filter(|p|*p>0)})
}

fn endpoint(id: &str, address: Option<SocketAddr>, when_enabled: &str) -> Value {
    service(
        id,
        address,
        if address.is_some() {
            when_enabled
        } else {
            "disabled"
        },
    )
}

fn runtime(cli: &NodeCli) -> Value {
    let notify = cfg!(unix) && std::env::var_os("NOTIFY_SOCKET").is_some_and(|p| !p.is_empty());
    let watchdog = notify
        && crate::startup::parse_watchdog_interval(
            std::env::var("WATCHDOG_USEC").ok().as_deref(),
            std::env::var("WATCHDOG_PID").ok().as_deref(),
            std::process::id(),
        )
        .is_some();
    let manager = match std::env::var("NEO_RS_SERVICE_MANAGER").as_deref() {
        Ok("windows_service") if cfg!(windows) => "windows_service",
        Ok("launchd") if cfg!(target_os = "macos") => "launchd",
        Ok("systemd") if cfg!(target_os = "linux") => "systemd",
        _ if notify => "systemd",
        _ if crate::env::is_set("KUBERNETES_SERVICE_HOST") => "kubernetes",
        _ if cfg!(target_os = "linux") && std::path::Path::new("/.dockerenv").is_file() => "docker",
        _ => "unknown",
    };
    let managed = matches!(manager, "systemd" | "windows_service" | "launchd");
    let name = std::env::var("NEO_RS_SERVICE_NAME")
        .ok()
        .filter(|v| managed && super::service::validate_name(v).is_ok());
    let scope = std::env::var("NEO_RS_SERVICE_SCOPE")
        .ok()
        .filter(|s| managed && matches!(s.as_str(), "system" | "user"));
    json!({"os":std::env::consts::OS,"manager":manager,"service_name":name,"scope":scope,
        "systemd_notify":notify,"watchdog":watchdog,
        "supervised":crate::env::is_set(supervisor::SUPERVISED_CHILD_ENV),
        "autoupgrade":cli.autoupgrade,"autoupgrade_active":upgrade::automatic::worker_dir(cli.autoupgrade).is_some()})
}

impl Integrations {
    pub(crate) fn new(
        cli: &NodeCli,
        node: &NodeConfig,
        rpc: Option<&RpcServer>,
        webhook: bool,
        probes: &[HealthEndpoint],
        sidecar: Option<SocketAddr>,
    ) -> Self {
        let mut rpc_row = match rpc {
            Some(server) => {
                let cfg = server.settings();
                let mut item = service(
                    "rpc",
                    Some(SocketAddr::new(cfg.bind_address, cfg.port)),
                    "started",
                );
                item["tls"] = json!(!cfg.ssl_cert.is_empty());
                item
            }
            None => service(
                "rpc",
                None,
                if node.rpc.enabled {
                    "unavailable"
                } else {
                    "disabled"
                },
            ),
        };
        if rpc.is_none() {
            rpc_row["tls"] = Value::Null;
        }
        let mut rows = vec![
            endpoint("p2p", node.channels_config().tcp, "started"),
            rpc_row,
            endpoint("web", cli.web_listener().ok().flatten(), "started"),
            endpoint(
                "explorer",
                cli.explorer_listener()
                    .map(|p| (Ipv4Addr::LOCALHOST, p).into()),
                "started",
            ),
            endpoint("sidecar", sidecar, "started"),
            service(
                "webhook",
                None,
                match (webhook, rpc.is_some()) {
                    (true, true) => "started",
                    (true, false) => "unavailable",
                    _ => "disabled",
                },
            ),
        ];
        #[cfg(feature = "mcp")]
        rows.push(endpoint("agent", cli.agent_listener(), "started"));
        #[cfg(not(feature = "mcp"))]
        rows.push(service("agent", None, "unavailable"));
        if probes.is_empty() {
            rows.push(service("health", None, "disabled"));
        }
        for probe in probes {
            rows.push(service(
                probe.id,
                Some(probe.address),
                if probe.listener.is_some() {
                    "started"
                } else {
                    "unavailable"
                },
            ));
        }
        Self {
            #[cfg(feature = "mcp")]
            health_active: probes.iter().any(|p| p.listener.is_some()),
            services: Value::Array(rows),
            runtime: runtime(cli),
            directory: upgrade::resolve_upgrade_dir(cli.upgrade_dir.as_deref(), None),
        }
    }

    pub(super) fn upgrade_status(&self) -> anyhow::Result<Value> {
        let dir = &self.directory;
        let state = upgrade::read_upgrade_state(dir)?;
        let plan = upgrade::read_upgrade_plan(dir)?;
        Ok(json!({
            "version":env!("CARGO_PKG_VERSION"),
            "autoupgrade":upgrade::automatic::status(dir)?,
            "manual_plan":plan.is_some(),
            "apply_at_height":plan.as_ref().and_then(|p|p.apply_at_height),
            "last_upgraded_at_ms":state.last_upgraded_at_ms,
            "last_rollback_at_ms":state.last_rollback_at_ms,
            "rollback_available":state.active_sha256!=state.previous_sha256
                && state.previous_binary.as_ref().is_some_and(|p|p.is_file())
        }))
    }

    // Read-only status failures must not hide the other integration checks.
    pub(super) fn report(&self, readiness: Value) -> Value {
        json!({"runtime":self.runtime,"services":self.services,"readiness":readiness,
            "upgrade":self.upgrade_status().ok()})
    }

    pub(crate) fn web(
        self,
        state: Arc<RwLock<health::HealthState>>,
        cli: &NodeCli,
        rpc: bool,
    ) -> neo_rpc_server::admin::JsonSource {
        let runtime = tokio::runtime::Handle::current();
        let thresholds = health::HealthThresholds::from_cli(cli);
        Arc::new(move || {
            let (_, readiness) = runtime.block_on(health::readiness(&state, thresholds, rpc));
            self.report(readiness)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_endpoints_expose_only_safe_loopback_addresses() {
        for (address, scope, host) in [
            ("[::1]:100", "loopback", Some("::1")),
            ("127.0.0.1:101", "loopback", Some("127.0.0.1")),
            ("127.0.0.2:102", "loopback", None),
            ("0.0.0.0:201", "all", None),
            ("192.0.2.15:202", "external", None),
        ] {
            let row = endpoint("web", Some(address.parse().unwrap()), "started");
            assert_eq!(row["scope"], scope);
            assert_eq!(row["loopback_host"], json!(host));
            assert!(!row.to_string().contains("192.0.2.15"));
        }
        let row = endpoint("agent", None, "started");
        assert_eq!(row["state"], "disabled");
        assert!(row["port"].is_null());
    }

    #[tokio::test]
    async fn system_report_does_not_activate_services_or_copy_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let cli = NodeCli {
            admin_port: Some(49340),
            explorer_port: Some(49341),
            admin_token: Some("test-web-only-secret".into()),
            config: Some(dir.path().join("private-profile.toml")),
            upgrade_dir: Some(dir.path().join("empty")),
            ..Default::default()
        };
        let integrations = Integrations::new(&cli, &NodeConfig::default(), None, false, &[], None);
        let call = integrations.web(Default::default(), &cli, false);
        let report = tokio::task::spawn_blocking(move || call()).await.unwrap();
        assert_eq!(report["readiness"]["sample_status"], "unavailable");
        assert!(!report.to_string().contains("test-web-only-secret"));
        assert!(!report.to_string().contains("private-profile.toml"));
        for id in ["web", "agent", "explorer"] {
            let state = &report["services"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == id)
                .unwrap()["state"];
            assert_eq!(
                state,
                if id == "agent" && !cfg!(feature = "mcp") {
                    "unavailable"
                } else {
                    "disabled"
                }
            );
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
