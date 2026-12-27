//! Supervise the native storage process only while its operator has explicitly
//! requested --web or --agent. Both read the same two fixed local probes.

use super::metrics;
use crate::{admin::AdminSetup, cli::NodeCli, config::NodeConfig};
use anyhow::{Context, Result, bail, ensure};
use neo_neofs::grpc::{LocalMembership, MembershipSnapshot, local_membership};
use neo_rpc_server::admin::api::AdminListener;
#[cfg(feature = "mcp")]
use neo_rpc_server::admin::api::AgentAccess;
use parking_lot::RwLock;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

pub(super) struct Monitor {
    web: Option<AdminSetup>,
    #[cfg(feature = "mcp")]
    agent: Option<(SocketAddr, AgentAccess)>,
    probes: Probes,
}

#[derive(Default)]
struct Probes {
    metrics: Option<SocketAddr>,
    grpc: Option<SocketAddr>,
    shards: usize,
}

fn loopback(address: &str) -> Option<SocketAddr> {
    let mut addr = address.parse::<SocketAddr>().ok()?;
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        });
    }
    (addr.port() > 0 && addr.ip().is_loopback()).then_some(addr)
}

fn grpc_servers(native: &toml::Table) -> impl Iterator<Item = &toml::Value> {
    native
        .get("grpc")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
}

fn enabled_http<'a>(native: &'a toml::Table, service: &str) -> Option<&'a toml::Value> {
    native
        .get(service)
        .filter(|s| s.get("enabled").and_then(toml::Value::as_bool) == Some(true))
}

// The native Go TCP listener accepts :port and can bind both families on
// wildcard addresses. The console's IPv4 wildcard only covers IPv4.
fn overlaps(admin: SocketAddr, address: &str) -> bool {
    let Some((host, port)) = address.rsplit_once(':') else {
        return false;
    };
    if port.parse::<u16>().ok() != Some(admin.port()) {
        return false;
    }
    let ip = if host.is_empty() {
        return true;
    } else if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else if let Ok(socket) = address.parse::<SocketAddr>() {
        socket.ip().to_canonical()
    } else {
        // Leave DNS and invalid endpoints to the native runtime.
        return false;
    };
    let bind = admin.ip().to_canonical();
    ip == bind || ip.is_unspecified() || (bind.is_unspecified() && (bind.is_ipv6() || ip.is_ipv4()))
}

pub(super) fn checked_web_listener(cli: &NodeCli) -> Result<Option<SocketAddr>> {
    let web = cli.web_listener()?;
    #[cfg(feature = "mcp")]
    if let (Some(address), Some(agent)) = (web, cli.agent_listener()) {
        ensure!(
            !overlaps(address, &agent.to_string()),
            "NeoFS --agent-port overlaps --admin-port. Use separate ports"
        );
    }
    Ok(web)
}

fn check_native_listeners(native: &toml::Table, bind: SocketAddr, option: &str) -> Result<()> {
    // Check the original binds, including TLS and non-probed listeners.
    let check = |service: &str, address: &str| -> Result<()> {
        ensure!(
            !overlaps(bind, address),
            "NeoFS {service} overlaps {option} on port {}. Use a separate port",
            bind.port()
        );
        Ok(())
    };
    for endpoint in grpc_servers(native).filter_map(|s| s.get("endpoint")?.as_str()) {
        check("grpc.endpoint", endpoint)?;
    }
    if let Some(endpoint) = native
        .get("control")
        .and_then(|s| s.get("grpc")?.get("endpoint")?.as_str())
    {
        check("control.grpc.endpoint", endpoint)?;
    }
    // Native v0.59 defaults when an HTTP service is enabled without an address.
    for (name, default) in [
        ("prometheus", "localhost:9090"),
        ("pprof", "localhost:6060"),
    ] {
        if let Some(service) = enabled_http(native, name) {
            let address = service
                .get("address")
                .and_then(toml::Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(default);
            check(name, address)?;
        }
    }
    Ok(())
}

impl Probes {
    fn from_native(native: &toml::Table) -> Self {
        let metrics = enabled_http(native, "prometheus")
            .and_then(|p| p.get("address")?.as_str())
            .and_then(loopback);
        let grpc = grpc_servers(native)
            .filter(|s| {
                s.get("tls").is_none_or(|tls| {
                    tls.get("enabled").and_then(toml::Value::as_bool) == Some(false)
                })
            })
            .find_map(|s| loopback(s.get("endpoint")?.as_str()?));
        let shards = native
            .get("storage")
            .and_then(|s| s.get("shards")?.as_array())
            .map_or(0, Vec::len);
        Self {
            metrics,
            grpc,
            shards,
        }
    }

    fn status(&self, sample: Option<Value>, snapshot: Option<MembershipSnapshot>) -> Value {
        let sampled = sample.is_some();
        let mut data = sample.unwrap_or_else(|| json!({}));
        let epoch = data["epoch"].as_u64();
        // A map can cover multiple epochs. NetworkInfo must agree with the
        // metrics epoch and membership has already checked the map version.
        let valid = snapshot.as_ref().filter(|view| {
            view.current_epoch < (1 << 53)
                && view.map_version < (1 << 53)
                && view.map_epoch <= view.current_epoch
                && epoch.is_none_or(|e| e == view.current_epoch)
        });
        let (state, online) = match valid.map(|view| view.state) {
            Some(LocalMembership::Online) => ("online", Some(true)),
            Some(LocalMembership::NotListed) => ("not_listed", Some(false)),
            Some(LocalMembership::Offline) => ("offline", Some(false)),
            Some(LocalMembership::Maintenance) => ("maintenance", Some(false)),
            None => ("unknown", None),
        };
        let healthy = epoch.is_some()
            && data["health_code"] == 2
            && self.shards > 0
            && data["shards"] == self.shards
            && data["read_only_shards"] == 0;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        data["network_name"] = json!("NeoFS");
        data["version"] = json!(env!("CARGO_PKG_VERSION"));
        data["updated_at_unix"] = json!(now);
        data["stale"] = json!(false);
        data["process_running"] = json!(true);
        data["metrics_available"] = json!(sampled);
        data["service_ready"] = json!(healthy);
        data["netmap_status"] = json!(state);
        data["netmap_online"] = json!(online);
        data["netmap_epoch"] = json!(valid.map(|view| view.map_epoch));
        data["netmap_version"] = json!(valid.map(|view| view.map_version));
        data["network_epoch"] = json!(valid.map(|view| view.current_epoch));
        data["ready"] = json!(healthy && online == Some(true));
        data
    }

    async fn observe(&self, status: Arc<RwLock<Value>>) {
        loop {
            let (sample, snapshot) =
                tokio::join!(async { metrics::sample(self.metrics?).await.ok() }, async {
                    local_membership(self.grpc?).await.ok()
                });
            *status.write() = self.status(sample, snapshot);
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
}

pub(super) fn prepare(
    cli: &NodeCli,
    config: &NodeConfig,
    path: &Path,
    native: &toml::Table,
) -> Result<Option<Monitor>> {
    let web_address = checked_web_listener(cli)?;
    let enabled = web_address.is_some();
    #[cfg(feature = "mcp")]
    let enabled = enabled || cli.agent;
    if !enabled {
        return Ok(None);
    }
    let parent = path
        .parent()
        .context("no storage configuration directory")?;
    let mut paths = vec![path.to_owned()];
    for section in ["wallet", "persistent_state"] {
        if let Some(file) = native
            .get("node")
            .and_then(|n| n.get(section)?.get("path")?.as_str())
        {
            paths.push(parent.join(file));
        }
    }
    crate::admin::check_neofs_paths(cli, config, &paths)?;
    let web = crate::admin::prepare_admin(cli, config, None)?;
    if let Some(address) = web_address {
        check_native_listeners(native, address, "--web (--admin-port)")?;
    }
    #[cfg(feature = "mcp")]
    let agent = if let Some(address) = cli.agent_listener() {
        check_native_listeners(native, address, "--agent (--agent-port)")?;
        let access = crate::admin::prepare_agent_access(cli, config, None, web.as_ref())?
            .context("missing NeoFS Agent credentials")?;
        Some((address, access))
    } else {
        None
    };
    Ok(Some(Monitor {
        web,
        #[cfg(feature = "mcp")]
        agent,
        probes: Probes::from_native(native),
    }))
}

impl Monitor {
    pub(super) async fn supervise(self, command: std::process::Command) -> Result<()> {
        // Reserve both sockets before starting the child or any serving task.
        #[cfg(feature = "mcp")]
        let agent = match self.agent {
            Some((address, access)) => Some((
                tokio::net::TcpListener::bind(address)
                    .await
                    .context("could not start NeoFS --agent")?,
                access,
            )),
            None => None,
        };
        let web = match self.web {
            Some(web) => {
                let address = SocketAddr::new(web.server.bind, web.server.port);
                let listener = AdminListener::bind(web.server, web.access)
                    .await
                    .context("could not start NeoFS --web")?;
                Some((address, listener))
            }
            None => None,
        };
        let mut child = Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .context("starting neofs-node")?;
        let status = Arc::new(RwLock::new(self.probes.status(None, None)));
        let stop = CancellationToken::new();
        let mut serving = tokio::task::JoinSet::new();
        #[cfg(feature = "mcp")]
        if let Some((listener, mut access)) = agent {
            if let Some((_, admin)) = &web {
                access.share_policy(admin);
            }
            let source = super::agent::StorageAgent {
                access,
                status: Arc::clone(&status),
            };
            serving.spawn(crate::ops::agent::serve(source, listener, stop.clone()));
        }
        if let Some((address, listener)) = web {
            let read = Arc::clone(&status);
            serving.spawn(listener.serve_neofs(
                Arc::new(move || read.read().clone()),
                stop.clone().cancelled_owned(),
            ));
            println!("NeoFS management listening on {address}");
        }
        let outcome = tokio::select! {
            result = child.wait() => result.context("waiting for neofs-node").map(Some),
            result = crate::startup::stop_requested(false) => result.context("waiting for NeoFS shutdown").map(|_| None),
            () = self.probes.observe(status) => unreachable!(),
            _ = serving.join_next() => Err(anyhow::anyhow!("NeoFS monitoring stopped unexpectedly")),
        };
        stop.cancel();
        let status = match outcome {
            Ok(Some(status)) => Ok(status),
            stopped => stopped.and(drain(&mut child).await),
        };
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while serving.join_next().await.is_some() {}
        })
        .await;
        let status = status?;
        ensure!(status.success(), "neofs-node exited with {status}");
        Ok(())
    }
}

async fn drain(child: &mut Child) -> Result<std::process::ExitStatus> {
    // On Windows the storage process receives the same console event.
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        use nix::{
            errno::Errno,
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        if let Err(e) = kill(Pid::from_raw(i32::try_from(pid)?), Signal::SIGTERM)
            && e != Errno::ESRCH
        {
            return Err(e).context("stopping neofs-node");
        }
    }
    match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
        Ok(result) => Ok(result?),
        Err(_) => {
            child.kill().await?;
            bail!("neofs-node did not drain within 60 seconds")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "mcp")]
    #[test]
    fn storage_agent_preflight_checks_ports_tokens_and_native_paths_without_binding() {
        use clap::Parser;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("storage.toml");
        let policy = tmp.path().join("policy.json");
        let token = tempfile::NamedTempFile::new_in(tmp.path()).unwrap();
        let config = NodeConfig::default();
        let mut cli = NodeCli::try_parse_from([
            "neo-node",
            "--role",
            "neofs",
            "--check-config",
            "--agent",
            "--agent-port",
            "49342",
            "--agent-token-file",
            token.path().to_str().unwrap(),
        ])
        .unwrap();
        cli.admin_policy_file = Some(policy.clone());
        let native = toml::Table::new();
        assert!(
            prepare(&cli, &config, &path, &native).is_err(),
            "empty token"
        );
        std::fs::write(token.path(), "a".repeat(32)).unwrap();
        let monitor = prepare(&cli, &config, &path, &native).unwrap().unwrap();
        assert!(monitor.web.is_none() && monitor.agent.is_some());
        let conflicts: toml::Table =
            toml::from_str("[[grpc]]\nendpoint = ':49342'\n[grpc.tls]\nenabled = true").unwrap();
        let err = prepare(&cli, &config, &path, &conflicts).err().unwrap();
        assert!(err.to_string().contains("--agent-port"), "{err}");
        let wallet: toml::Table = toml::from_str(&format!(
            "[node.wallet]\npath = '{}'",
            token.path().file_name().unwrap().to_str().unwrap()
        ))
        .unwrap();
        assert!(prepare(&cli, &config, &path, &wallet).is_err());
        cli.web = true;
        cli.admin_port = Some(49342);
        let err = prepare(&cli, &config, &path, &native).err().unwrap();
        assert!(err.to_string().contains("--agent-port"), "{err}");
        cli.admin_port = Some(49340);
        let monitor = prepare(&cli, &config, &path, &native).unwrap().unwrap();
        assert!(monitor.web.is_some() && monitor.agent.is_some());
        assert!(!policy.exists());
    }

    #[test]
    fn web_preflight_reserves_all_native_listeners_independently_of_probes() {
        use clap::Parser;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("storage.toml");
        let config = NodeConfig::default();
        let mut cli = NodeCli::try_parse_from([
            "neo-node",
            "--role",
            "neofs",
            "--web",
            "--admin-bind",
            "127.0.0.1",
            "--admin-port",
            "49340",
        ])
        .unwrap();
        cli.admin_policy_file = Some(tmp.path().join("admin.json"));
        let native = |extra| {
            toml::from_str::<toml::Table>(&format!(
                "[[grpc]]\nendpoint = '127.0.0.1:8080'\n{extra}"
            ))
            .unwrap()
        };
        for extra in [
            "[[grpc]]\nendpoint = '127.0.0.1:49340'",
            "[[grpc]]\nendpoint = '0.0.0.0:49340'\n[grpc.tls]\nenabled = true",
            "[[grpc]]\nendpoint = '[::ffff:127.0.0.1]:49340'",
            "[control.grpc]\nendpoint = ':49340'",
            "[prometheus]\nenabled = true\naddress = '0.0.0.0:49340'",
            "[pprof]\nenabled = true\naddress = '127.0.0.1:49340'",
        ] {
            let err = prepare(&cli, &config, &path, &native(extra))
                .err()
                .expect("native listener must not overlap --web");
            assert!(err.to_string().contains("--admin-port"), "{err}");
        }
        let separate = native(
            "[[grpc]]\nendpoint = '127.0.0.2:49340'\n[grpc.tls]\nenabled = true\n\
             [prometheus]\nenabled = false\naddress = '127.0.0.1:49340'",
        );
        let monitor = prepare(&cli, &config, &path, &separate).unwrap().unwrap();
        assert_eq!(monitor.probes.grpc, Some("127.0.0.1:8080".parse().unwrap()));
        assert!(monitor.probes.metrics.is_none());
        cli.web = false;
        let overlap = native("[[grpc]]\nendpoint = ':49340'");
        assert!(prepare(&cli, &config, &path, &overlap).unwrap().is_none());
    }

    #[test]
    fn native_wildcards_and_http_defaults_use_bind_addresses() {
        let any = "0.0.0.0:9090".parse().unwrap();
        assert!(overlaps(any, "192.0.2.1:9090"));
        assert!(!overlaps(any, "[::1]:9090"));
        assert!(!overlaps(any, ":9091"));
        let local = "127.0.0.2:9090".parse().unwrap();
        assert!(overlaps(local, "[::]:9090"));
        assert!(overlaps(local, "0.0.0.0:9090"));
        assert!(!overlaps(local, "localhost:9090"));
        let cfg = toml::from_str("[prometheus]\nenabled = true\n[pprof]\nenabled = true").unwrap();
        for port in [9090, 6060] {
            let admin = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port);
            assert!(check_native_listeners(&cfg, admin, "--web").is_err());
        }
        assert!(check_native_listeners(&cfg, local, "--web").is_ok());
        assert!(Probes::from_native(&cfg).metrics.is_none());
    }

    #[test]
    fn readiness_needs_a_complete_local_sample_and_current_membership() {
        let probe = Probes {
            shards: 2,
            ..Default::default()
        };
        let sample = json!({"health_code":2,"epoch":4,"shards":2,"read_only_shards":0});
        let member = |current_epoch, state| {
            Some(MembershipSnapshot {
                current_epoch,
                map_epoch: 2,
                map_version: 1,
                state,
            })
        };
        for (snapshot, expected) in [
            (None, "unknown"),
            (member(3, LocalMembership::Online), "unknown"),
            (member(5, LocalMembership::Online), "unknown"),
            (member(4, LocalMembership::Maintenance), "maintenance"),
            (member(4, LocalMembership::NotListed), "not_listed"),
            (member(4, LocalMembership::Offline), "offline"),
            (member(4, LocalMembership::Online), "online"),
        ] {
            let s = probe.status(Some(sample.clone()), snapshot);
            assert_eq!(s["netmap_status"], expected);
            assert_eq!(s["service_ready"], true);
            assert_eq!(s["ready"], expected == "online");
            assert_eq!(s["netmap_online"].is_null(), expected == "unknown");
            if expected == "online" {
                assert_eq!(s["network_epoch"], 4);
                assert_eq!(s["netmap_epoch"], 2);
                assert_eq!(s["netmap_version"], 1);
            }
        }
        for local in [
            None,
            Some(json!({"health_code":2,"shards":2,"read_only_shards":0})),
            Some(json!({"health_code":2,"epoch":4,"shards":2})),
            Some(json!({"health_code":2,"epoch":4,"shards":1,"read_only_shards":0})),
            Some(json!({"health_code":2,"epoch":4,"shards":2,"read_only_shards":1})),
            Some(json!({"health_code":0,"epoch":4,"shards":2,"read_only_shards":0})),
        ] {
            let s = probe.status(local, member(4, LocalMembership::Online));
            assert_eq!(s["service_ready"], false);
            assert_eq!(s["ready"], false);
        }
    }

    #[test]
    fn monitor_dials_only_local_plain_grpc_and_enabled_metrics() {
        let mut cfg: toml::Table = toml::from_str(
            r#"
            [prometheus]
            enabled=false
            address="127.0.0.1:8888"
            [[grpc]]
            endpoint="192.0.2.1:1234"
            [[grpc]]
            endpoint="localhost:1234"
            [[grpc]]
            endpoint="127.0.0.1:1234"
            [grpc.tls]
            enabled=true
        "#,
        )
        .unwrap();
        let disabled = Probes::from_native(&cfg);
        assert!(disabled.metrics.is_none() && disabled.grpc.is_none());
        cfg.get_mut("prometheus").unwrap()["enabled"] = toml::Value::Boolean(true);
        assert_eq!(
            Probes::from_native(&cfg).metrics,
            Some("127.0.0.1:8888".parse().unwrap())
        );
        for (addr, local) in [
            ("0.0.0.0:8888", "127.0.0.1:8888"),
            ("[::]:8888", "[::1]:8888"),
        ] {
            assert_eq!(loopback(addr), Some(local.parse().unwrap()));
        }
        for bad in ["127.0.0.1:0", "name.invalid:443", "192.0.2.1:8080"] {
            assert!(loopback(bad).is_none());
        }
    }
}
