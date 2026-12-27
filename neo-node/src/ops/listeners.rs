//! Resolve optional listeners consistently for startup, profile previews and the
//! private-network supervisor. Port overrides never enable a service.
use crate::{cli::NodeCli, config::NodeConfig};
use anyhow::{Context, Result, ensure};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

impl NodeCli {
    #[cfg(all(feature = "mcp", feature = "admin"))]
    pub(crate) fn agent_listener(&self) -> Option<SocketAddr> {
        self.agent
            .then(|| (Ipv4Addr::LOCALHOST, self.agent_port.unwrap_or(49342)).into())
    }

    pub(crate) fn explorer_listener(&self) -> Option<u16> {
        self.explorer
            .then_some(self.explorer_port.unwrap_or(super::explorer::DEFAULT_PORT))
    }

    pub(crate) fn state_sync_sidecar_listener(&self) -> Result<Option<SocketAddr>> {
        self.state_sync_sidecar_bind
            .as_deref()
            .map(|raw| {
                raw.parse().with_context(|| {
                    format!("invalid --state-sync-sidecar-bind address '{raw}' (expected IP:PORT)")
                })
            })
            .transpose()
    }

    #[cfg(feature = "admin")]
    fn web_address(&self) -> Result<Option<SocketAddr>> {
        if !self.web {
            return Ok(None);
        }
        let port = self.admin_port.unwrap_or(49340);
        ensure!(port > 0, "--admin-port must be positive");
        let bind: IpAddr = self.admin_bind.parse().context("invalid --admin-bind")?;
        Ok(Some(SocketAddr::new(bind, port)))
    }

    #[cfg(feature = "admin")]
    pub(crate) fn web_listener(&self) -> Result<Option<SocketAddr>> {
        let Some(address) = self.web_address()? else {
            return Ok(None);
        };
        // Service plans and startup must agree even for a devnet or NeoFS
        // service with no N3 preflight. Check flags here, never open a
        // credential or policy file on behalf of another service account.
        let fixed = self.admin_token_file.is_some() || self.admin_token.is_some();
        match (
            self.admin_trusted_proxy,
            self.admin_public_origin.as_deref(),
        ) {
            (None, None) if address.ip().is_loopback() => {}
            (Some(proxy), Some(origin)) if fixed => {
                neo_rpc_server::admin::AdminAccessOptions::validate_proxy(proxy, origin)?;
            }
            _ => anyhow::bail!(
                "remote --web access requires --admin-trusted-proxy, --admin-public-origin and a fixed admin token. For an SSH tunnel, bind to loopback"
            ),
        }
        ensure!(
            !self.admin_signing || fixed,
            "--admin-signing requires a fixed admin token. Use --admin-token-file"
        );
        Ok(Some(address))
    }
}

pub(crate) fn health_listeners(cli: Option<&NodeCli>, config: &NodeConfig) -> Vec<(String, u16)> {
    use super::health;
    let metrics = config
        .telemetry
        .as_ref()
        .and_then(|t| t.metrics.as_ref())
        .filter(|m| m.enabled)
        .map(|m| {
            (
                m.bind_address
                    .clone()
                    .unwrap_or_else(|| health::DEFAULT_BIND.to_string()),
                m.port.unwrap_or(health::DEFAULT_METRICS_PORT),
            )
        });
    let explicit = cli.and_then(|c| c.health_port.map(|port| (c.health_bind.clone(), port)));
    health::listener_addresses(explicit, metrics)
}

fn is_explicit_probe(cli: Option<&NodeCli>, address: &str, port: u16) -> bool {
    cli.is_some_and(|c| c.health_port == Some(port) && c.health_bind == address)
}

pub(crate) struct HealthEndpoint {
    pub id: &'static str,
    pub address: SocketAddr,
    pub listener: Option<tokio::net::TcpListener>,
}

/// Reserve probes before starting a signer or marking the process as running.
/// An explicitly requested probe is required. A profile's optional metrics port
/// can be busy on a multi-node host and must then be reported as unavailable.
pub(crate) async fn reserve_health(
    cli: &NodeCli,
    config: &NodeConfig,
) -> Result<Vec<HealthEndpoint>> {
    let mut endpoints = Vec::new();
    for (address, port) in health_listeners(Some(cli), config) {
        let explicit = is_explicit_probe(Some(cli), &address, port);
        let bind = super::health::resolve_bind(&address, port).map_err(anyhow::Error::msg)?;
        let listener = match tokio::net::TcpListener::bind(bind).await {
            Ok(listener) => Some(listener),
            Err(error) if explicit => {
                return Err(error)
                    .with_context(|| format!("could not bind --health-port on {bind}"));
            }
            Err(error) => {
                tracing::warn!(target: "neo", %bind, %error, "profile metrics listener unavailable");
                None
            }
        };
        let address = match &listener {
            Some(socket) => socket.local_addr()?,
            None => bind,
        };
        endpoints.push(HealthEndpoint {
            id: if explicit { "health" } else { "metrics" },
            address,
            listener,
        });
    }
    Ok(endpoints)
}

#[derive(Default)]
struct Listeners(Vec<(&'static str, SocketAddr)>);
impl Listeners {
    fn add(&mut self, name: &'static str, addr: SocketAddr) -> Result<()> {
        if addr.port() == 0 {
            return Ok(());
        }
        for &(other, socket) in &self.0 {
            let a = addr.ip().to_canonical();
            let b = socket.ip().to_canonical();
            let overlaps = a == b || a.is_unspecified() || b.is_unspecified();
            ensure!(
                socket.port() != addr.port() || !overlaps,
                "Listener port collision: {other} and {name} both bind port {} on overlapping addresses",
                addr.port()
            );
        }
        self.0.push((name, addr));
        Ok(())
    }

    fn web(&mut self, cli: &NodeCli) -> Result<()> {
        #[cfg(all(feature = "mcp", feature = "admin"))]
        if let Some(address) = cli.agent_listener() {
            self.add("--agent", address)?;
        }
        if let Some(port) = cli.explorer_listener() {
            self.add("--explorer", (Ipv4Addr::LOCALHOST, port).into())?;
        }
        #[cfg(feature = "admin")]
        // Rechecking a profile only needs port conflicts. The editor never
        // retains the admin token, token file or proxy options.
        if let Some(address) = cli.web_address()? {
            self.add("--web", address)?;
        }
        Ok(())
    }
}

pub(crate) fn validate(config: &NodeConfig, cli: Option<&NodeCli>) -> Result<()> {
    let mut listeners = Listeners::default();
    if let Some(socket) = config.channels_config().tcp {
        listeners.add("p2p.listen_port", socket)?;
    }
    if config.rpc.enabled {
        let address = config
            .rpc
            .bind_address
            .as_deref()
            .unwrap_or("127.0.0.1")
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']');
        let ip = address.parse().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        listeners.add(
            "rpc.port",
            SocketAddr::new(ip, config.rpc.port.unwrap_or(10332)),
        )?;
    }
    for (address, port) in health_listeners(cli, config) {
        let socket = super::health::resolve_bind(&address, port).map_err(anyhow::Error::msg)?;
        let name = if is_explicit_probe(cli, &address, port) {
            "--health-port"
        } else {
            "telemetry.metrics.port"
        };
        listeners.add(name, socket)?;
    }
    if let Some(cli) = cli {
        listeners.web(cli)?;
        if let Some(address) = cli.state_sync_sidecar_listener()? {
            listeners.add("--state-sync-sidecar-bind", address)?;
        }
    }
    Ok(())
}

pub(crate) fn validate_devnet(cli: &NodeCli, ports: impl Iterator<Item = u16>) -> Result<()> {
    let mut listeners = Listeners::default();
    for port in ports {
        listeners.add("devnet member", (Ipv4Addr::LOCALHOST, port).into())?;
    }
    #[cfg(feature = "admin")]
    let _ = cli.web_listener()?;
    listeners.web(cli)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn validate_flags(args: &[&str]) -> Result<()> {
        let cli = NodeCli::try_parse_from(std::iter::once("neo-node").chain(args.iter().copied()))?;
        let mut profile = NodeConfig::default();
        profile.p2p.listen_port = Some(49341);
        profile.p2p.listen_address = Some("127.0.0.1".into());
        validate(&profile, Some(&cli))
    }

    #[tokio::test]
    async fn reserve_health_distinguishes_required_probes_from_optional_metrics() {
        let taken = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let busy = taken.local_addr().unwrap();
        let profile = NodeConfig::parse_deployment(
            &format!(
                "[telemetry.metrics]\nenabled=true\nbind_address='127.0.0.1'\nport={}",
                busy.port()
            ),
            None,
            None,
        )
        .unwrap();
        let mut cli = NodeCli::try_parse_from([
            "neo-node",
            "--health-port",
            &busy.port().to_string(),
            "--health-bind",
            "127.0.0.1",
        ])
        .unwrap();
        let error = reserve_health(&cli, &profile).await.err().unwrap();
        assert!(error.to_string().contains("--health-port"));
        cli.health_port = Some(0);
        let endpoints = reserve_health(&cli, &profile).await.unwrap();
        assert_eq!(endpoints.len(), 2);
        let probe = &endpoints[0];
        assert_eq!(probe.id, "health");
        assert_ne!(probe.address.port(), 0);
        assert_eq!(
            probe.listener.as_ref().unwrap().local_addr().unwrap(),
            probe.address
        );
        let metrics = &endpoints[1];
        assert_eq!(metrics.id, "metrics");
        assert_eq!(metrics.address, busy);
        assert!(metrics.listener.is_none());
        drop(taken);
        cli.health_port = Some(busy.port());
        let shared = reserve_health(&cli, &profile).await.unwrap();
        assert_eq!(shared.len(), 1);
        assert!(shared[0].listener.is_some());
        assert_eq!(shared[0].address, busy);
    }

    #[test]
    fn sidecar_preflight_rejects_invalid_addresses_and_overlapping_listeners() {
        let flag = "--state-sync-sidecar-bind";
        let invalid = validate_flags(&[flag, "invalid"]).unwrap_err().to_string();
        assert!(invalid.contains(flag) && invalid.contains("IP:PORT"));
        for (address, other, options) in [
            ("127.0.0.1:49341", "p2p.listen_port", &[][..]),
            (
                "0.0.0.0:49342",
                "--health-port",
                &["--health-port", "49342"],
            ),
            (
                "127.0.0.1:49342",
                "--explorer",
                &["--explorer", "--explorer-port", "49342"],
            ),
            #[cfg(feature = "admin")]
            (
                "127.0.0.1:49342",
                "--web",
                &["--web", "--admin-port", "49342"],
            ),
            #[cfg(all(feature = "admin", feature = "mcp"))]
            (
                "127.0.0.1:49342",
                "--agent",
                &["--agent", "--agent-token-file", "read.token"],
            ),
        ] {
            let mut args = vec!["--check-config", flag, address];
            args.extend_from_slice(options);
            let error = validate_flags(&args).unwrap_err().to_string();
            assert!(error.contains(flag) && error.contains(other), "{error}");
        }
        assert!(validate_flags(&[flag, "127.0.0.1:0"]).is_ok());
        assert!(validate_flags(&[flag, "127.0.0.2:49341"]).is_ok());
        assert!(validate_flags(&[flag, "127.0.0.1:49342", "--explorer-port", "49342"]).is_ok());
    }

    #[test]
    fn explorer_port_is_reserved_only_when_requested() {
        assert!(validate_flags(&["--explorer-port", "49341"]).is_ok());
        assert!(
            validate_flags(&["--explorer"])
                .unwrap_err()
                .to_string()
                .contains("--explorer")
        );
        assert!(
            validate_flags(&[
                "--explorer",
                "--explorer-port",
                "49342",
                "--health-port",
                "49342"
            ])
            .is_err()
        );
        assert!(
            validate_flags(&[
                "--explorer",
                "--explorer-port",
                "49342",
                "--health-port",
                "49342",
                "--health-bind",
                "127.0.0.2"
            ])
            .is_ok()
        );
        let cli = NodeCli::try_parse_from(["neo-node", "devnet", "--explorer"]).unwrap();
        assert!(validate_devnet(&cli, [49341].into_iter()).is_err());
    }

    #[cfg(feature = "admin")]
    #[test]
    fn web_is_independent_and_respects_enabled_listeners() {
        assert!(validate_flags(&["--admin-port", "49341"]).is_ok());
        assert!(validate_flags(&["--web", "--explorer-port", "49340"]).is_ok());
        assert!(validate_flags(&["--web", "--explorer", "--explorer-port", "49340"]).is_err());
        assert!(validate_flags(&["--web", "--admin-port", "49341"]).is_err());
        assert!(
            validate_flags(&[
                "--web",
                "--admin-port",
                "49342",
                "--health-port",
                "49342",
                "--health-bind",
                "0.0.0.0"
            ])
            .is_err()
        );
    }
}
