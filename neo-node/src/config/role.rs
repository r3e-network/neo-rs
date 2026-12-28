//! Deployment roles are local operating profiles. Only the chain elects or designates a node.

use super::{DbftSection, NodeConfig, SignerProviderSection, TelemetryMetricsSection};
use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use neo_cryptography::{ECPoint, Hex};
use neo_keystore::signing::{ALGORITHM_ECDSA_P256_SHA256, SignPurpose};
use neo_protocol::ProtocolSettings;
use serde::{Deserialize, Serialize};
use std::{fmt, path::PathBuf};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum NodeRole {
    /// General N3 full node with latest-state proofs.
    #[default]
    Full,
    /// Read-only authenticated JSON-RPC gateway with wallet and transaction relay disabled.
    Rpc,
    /// Offline-signed withdrawals, deposit logs, balances, proofs and authenticated relay.
    Exchange,
    /// dBFT validator using a provisioned wallet or consensus signer (alias: validator).
    #[serde(alias = "validator")]
    #[value(alias = "validator")]
    Consensus,
    /// Monitor elections. Opt in to dBFT standby with an explicit public key and signer.
    Candidate,
    /// Observe current N3 committee membership without validator duties (alias: committee).
    #[value(alias = "committee")]
    #[serde(alias = "committee")]
    Council,
    /// Serve NeoFS objects and join the storage netmap using the neofs-node runtime.
    #[value(name = "neofs")]
    #[serde(rename = "neofs")]
    NeoFs,
    /// Process oracle requests with a designated wallet and an OracleResponse signer.
    Oracle,
    /// Verify state roots with a designated wallet and a StateRoot signer.
    StateValidator,
    /// Retain historical state proofs, application logs and NEP-11/17 token indexes.
    Archive,
    /// Ephemeral in-memory development node using loopback listeners.
    Dev,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NeoFsNodeSection {
    /// Path to the official storage node profile, relative to the wrapper TOML.
    pub config: PathBuf,
}

impl fmt::Display for NodeRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            self.to_possible_value()
                .expect("all roles are visible")
                .get_name(),
        )
    }
}

impl NodeRole {
    pub(crate) fn catalog() -> String {
        let mut text = String::from("Usage: neo-node run --role <ROLE> [OPTIONS]\n\n");
        for role in Self::value_variants() {
            let entry = role.to_possible_value().expect("all roles are visible");
            text.push_str(&format!(
                "  {:16} {}\n",
                entry.get_name(),
                entry.get_help().expect("role help")
            ));
        }
        text.push_str("\nUse init --role <ROLE> to generate a template or run --role <ROLE> --show-role to inspect defaults.\n");
        text
    }
}

impl NodeConfig {
    /// Hand-picked fields only. Never serialize the config or wallet into diagnostics.
    pub(crate) fn role_preview(&self) -> serde_json::Value {
        let key = self.role_key().ok().flatten();
        let state = self.state_service.as_ref().filter(|s| s.enabled);
        let pool = self.mempool.as_ref();
        // Match dbft_settings, where even a disabled [dbft] takes precedence
        // over the legacy [consensus] section.
        let (dbft, dbft_auto_start) = match (&self.dbft, &self.consensus) {
            (Some(section), _) => (section.enabled, section.auto_start),
            (None, Some(section)) => (section.enabled, section.auto_start),
            _ => (false, None),
        };
        let oracle = self.oracle_service.as_ref().filter(|s| s.enabled);
        let relay = self.rpc.enabled
            && !self
                .rpc
                .disabled_methods
                .iter()
                .any(|m| m.eq_ignore_ascii_case("sendrawtransaction"));
        serde_json::json!({
            "role": self.role,
            "network_magic": self.protocol_settings().network,
            "p2p_port": self.p2p.listen_port,
            "storage_backend": self.storage.backend,
            "storage_path": self.storage.path,
            "execution": self.execution.mode,
            "rpc": {
                "enabled": self.rpc.enabled,
                "port": self.rpc.port,
                "auth_required": self.rpc.auth_enabled || self.rpc_auth_effectively_enabled(),
                "sendrawtransaction": relay,
            },
            "application_logs": self.application_logs.as_ref().is_some_and(|s| s.enabled),
            "tokens_tracker": self.tokens_tracker.as_ref().filter(|s| s.enabled).map(|s| &s.enabled_trackers),
            "state_service": state.is_some(),
            "full_state": state.and_then(|s| s.full_state).unwrap_or(false),
            "state_auto_verify": state.and_then(|s| s.auto_verify).unwrap_or(false),
            "dbft": dbft,
            "dbft_auto_start": dbft && dbft_auto_start.unwrap_or(false),
            "oracle": oracle.is_some(),
            "oracle_auto_start": oracle.and_then(|s| s.auto_start).unwrap_or(false),
            "identity_configured": key.is_some(),
            "role_public_key": key.map(|key|Hex::encode(key.as_bytes())),
            "rebroadcast_interval_secs": pool.and_then(|p| p.rebroadcast_interval_secs),
            "mempool_persistence": crate::startup::mempool_store::configured_path(self).is_some(),
            "metrics": self.telemetry.as_ref().and_then(|t| t.metrics.as_ref()).is_some_and(|m| m.enabled),
        })
    }

    /// Fill only omitted values before applying ordinary network fallbacks.
    /// Presence matters for non-optional booleans and for explicitly empty lists.
    pub(super) fn apply_role_defaults(
        &mut self,
        role: NodeRole,
        raw: &toml::Table,
        network: &mut Self,
    ) -> Result<()> {
        use NodeRole::*;
        let present = |section: &str, keys: &[&str]| {
            raw.get(section)
                .and_then(toml::Value::as_table)
                .is_some_and(|table| keys.iter().any(|k| table.contains_key(*k)))
        };
        let enabled_set = |section| present(section, &["enabled", "Enabled"]);
        self.role = Some(role);
        if role == NeoFs {
            return Ok(());
        }

        // Keep signing roles and the custody gateway independent of plugin
        // config files in the working directory.
        if matches!(
            role,
            Exchange | Candidate | Consensus | Council | Oracle | StateValidator | Rpc
        ) {
            if role != Oracle {
                self.oracle_service.get_or_insert_default();
            }
            if self.dbft.is_some() && self.consensus.is_some() {
                bail!("role {role} accepts either [dbft] or [consensus], not both");
            }
            if let Some(legacy) = self.consensus.take() {
                self.dbft = Some(DbftSection {
                    enabled: legacy.enabled || (!enabled_set("consensus") && role == Consensus),
                    auto_start: legacy.auto_start,
                    ..Default::default()
                });
            } else {
                let dbft = self.dbft.get_or_insert_default();
                if role == Consensus && !enabled_set("dbft") {
                    dbft.enabled = true;
                }
            }
        }

        if !matches!(role, Full | Dev) {
            // These defaults follow the selected network, even for a
            // standalone role TOML without --network.
            let suffix = match network.network.network_magic {
                Some(neo_primitives::constants::MAINNET_MAGIC) => String::new(),
                Some(neo_primitives::constants::TESTNET_MAGIC) => "-testnet".into(),
                Some(magic) => format!("-{magic:08x}"),
                None => "-private".into(),
            };
            let name = if role == Consensus {
                "validator".into()
            } else {
                role.to_string()
            };
            network.storage.path = Some(format!("./data/{name}{suffix}"));
            if self.telemetry.as_ref().is_none_or(|t| t.metrics.is_none()) {
                self.telemetry.get_or_insert_default().metrics = Some(TelemetryMetricsSection {
                    enabled: true,
                    bind_address: Some("127.0.0.1".into()),
                    port: Some(crate::ops::health::DEFAULT_METRICS_PORT),
                });
            }
        }
        let state = self.state_service.get_or_insert_default();
        if !enabled_set("state_service") {
            state.enabled = true;
        }
        state
            .full_state
            .get_or_insert(matches!(role, Archive | Dev));
        if matches!(role, Exchange | Archive) {
            let logs = self.application_logs.get_or_insert_default();
            if !enabled_set("application_logs") {
                logs.enabled = true;
            }
            let tracker = self.tokens_tracker.get_or_insert_default();
            if !enabled_set("tokens_tracker") {
                tracker.enabled = true;
            }
            tracker.track_history.get_or_insert(true);
            // Role preflight historically accepted mixed case. Use the same
            // names in the preview and the case-sensitive runtime.
            let standards = ["NEP-11", "NEP-17"];
            if !present("tokens_tracker", &["enabled_trackers", "EnabledTrackers"]) {
                tracker.enabled_trackers = standards.map(str::to_owned).into();
            } else {
                for name in &mut tracker.enabled_trackers {
                    if standards.iter().any(|s| name.eq_ignore_ascii_case(s)) {
                        name.make_ascii_uppercase();
                    }
                }
            }
        }

        network.rpc.enabled = !matches!(role, Consensus | Candidate | Council | StateValidator);
        match role {
            Exchange => {
                self.rpc.max_connections.get_or_insert(256);
                self.rpc.max_batch_size.get_or_insert(100);
                self.rpc.max_requests_per_second.get_or_insert(1_000);
                self.rpc.rate_limit_burst.get_or_insert(2_000);
                if !present("rpc", &["allowed_ips", "AllowedIps"]) {
                    self.rpc.allowed_ips = vec!["127.0.0.1".into(), "::1".into()];
                }
                let pool = self.mempool.get_or_insert_default();
                pool.max_transactions.get_or_insert(50_000);
                pool.rebroadcast_interval_secs.get_or_insert(30);
                network.p2p.min_desired_connections = Some(16);
            }
            Consensus => {
                self.dbft
                    .get_or_insert_default()
                    .auto_start
                    .get_or_insert(true);
            }
            Oracle => {
                let oracle = self.oracle_service.get_or_insert_default();
                if !enabled_set("oracle_service") {
                    oracle.enabled = true;
                }
                oracle.auto_start.get_or_insert(true);
                oracle.allow_private_host.get_or_insert(false);
            }
            StateValidator => {
                state.auto_verify.get_or_insert(true);
            }
            Rpc => {
                self.rpc.max_requests_per_second.get_or_insert(50);
            }
            Dev => {
                self.storage.backend.get_or_insert_with(|| "memory".into());
                self.p2p
                    .listen_address
                    .get_or_insert_with(|| "127.0.0.1".into());
                network.p2p.seed_nodes.clear();
                network.p2p.min_desired_connections = Some(0);
                if !present("fast_sync", &["auto"]) {
                    self.fast_sync.auto = false;
                }
            }
            Archive => {
                // Historical MPT state requires replay from genesis.
                if !present("fast_sync", &["auto"]) {
                    self.fast_sync.auto = false;
                }
            }
            Candidate | Council | Full | NeoFs => {}
        }
        Ok(())
    }

    /// Index requirements shared by startup and offline snapshot inspection.
    /// Neither credentials nor an open ledger are needed to check these.
    pub(crate) fn validate_role_indexes(&self, settings: &ProtocolSettings) -> Result<()> {
        let Some(role @ (NodeRole::Exchange | NodeRole::Archive)) = self.role else {
            return Ok(());
        };
        let state = self.state_service.as_ref().filter(|s| s.enabled);
        ensure!(
            state.is_some() && self.application_logs.as_ref().is_some_and(|s| s.enabled),
            "{role} requires state_service and application_logs"
        );
        let tracker = self
            .tokens_tracker
            .as_ref()
            .filter(|s| s.enabled)
            .with_context(|| format!("{role} requires tokens_tracker"))?;
        // Resolve only the explicitly enabled section above, never a
        // fallback plugin file. Match the actual runtime's standard gates.
        let runtime = self
            .tokens_tracker_settings(settings)?
            .context("enabled TokensTracker has no runtime settings")?;
        ensure!(
            runtime.enabled_nep17(),
            "{role} requires the NEP-17 token tracker"
        );
        if role == NodeRole::Archive {
            ensure!(
                state.is_some_and(|s| s.full_state == Some(true)),
                "archive requires [state_service] enabled = true and full_state = true"
            );
            ensure!(
                runtime.enabled_nep11(),
                "archive requires the NEP-11 token tracker"
            );
            ensure!(
                tracker.track_history == Some(true),
                "archive requires [tokens_tracker] track_history = true"
            );
        }
        Ok(())
    }

    pub(crate) fn role_key(&self) -> Result<Option<ECPoint>> {
        if let Some(key) = self.role_public_key.as_deref() {
            return parse_public_key(key, "role_public_key").map(Some);
        }
        // Both the service and health probes must use the same identity.
        // Never guess between several keys or follow an unrelated wallet account.
        let purpose = match self.role {
            Some(NodeRole::Oracle) => SignPurpose::OracleResponse,
            Some(NodeRole::StateValidator) => SignPurpose::StateRoot,
            _ => return Ok(None),
        };
        let mut keys = self.role_signers(purpose)?;
        if keys.len() > 1 {
            bail!("multiple role signing keys configured, specify role_public_key");
        }
        Ok(keys.pop().map(|(key, _)| key))
    }

    /// The protocol adapters resolve a canonical single-signature account and
    /// submit N3 sign data. Capability declarations alone cannot bind a role.
    pub(crate) fn role_signers(
        &self,
        purpose: SignPurpose,
    ) -> Result<Vec<(ECPoint, &SignerProviderSection)>> {
        use crate::keystore::signing_provider::NEO_SIGN_DATA_ENCODING;
        let Some(service) = self.signer_service.as_ref().filter(|s| s.enabled) else {
            return Ok(Vec::new());
        };
        let mut keys = Vec::new();
        for provider in service.providers.iter().filter(|p| p.enabled) {
            for key in provider
                .keys
                .iter()
                .filter(|k| k.purposes.contains(&purpose))
            {
                if !provider.purposes.contains(&purpose)
                    || !provider
                        .canonical_encodings
                        .iter()
                        .any(|e| e == NEO_SIGN_DATA_ENCODING)
                    || !provider
                        .algorithms
                        .iter()
                        .any(|a| a == ALGORITHM_ECDSA_P256_SHA256)
                {
                    bail!("signer provider lacks the N3 capabilities for {purpose:?}");
                }
                let point = parse_public_key(&key.public_key_hex, "signer public_key_hex")?;
                let account =
                    neo_execution::Contract::create_signature_contract(point.clone()).script_hash();
                if key.account != account.to_string() {
                    bail!(
                        "signer account must match the canonical single-signature address hash for {purpose:?}"
                    );
                }
                if keys.iter().any(|(key, _)| key == &point) {
                    bail!("duplicate role account for {purpose:?}");
                }
                keys.push((point, provider));
            }
        }
        Ok(keys)
    }
}

pub(crate) fn parse_public_key(input: &str, field: &str) -> Result<ECPoint> {
    let key = input.trim();
    let key = key
        .strip_prefix("0x")
        .or_else(|| key.strip_prefix("0X"))
        .unwrap_or(key);
    if key.len() != 66 || !(key.starts_with("02") || key.starts_with("03")) {
        bail!("{field} must be a compressed 33-byte N3 public key");
    }
    let bytes = Hex::decode(key).with_context(|| format!("invalid {field} hex"))?;
    ECPoint::decode_secp256r1(&bytes).with_context(|| format!("invalid {field}"))
}
