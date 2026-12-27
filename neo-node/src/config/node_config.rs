//! NodeConfig implementation and utility functions.
//!
//! This module contains the impl block for NodeConfig (load, save, protocol_settings, etc.)
//! along with free utility functions.

use anyhow::{Context, Result, bail};
use neo_oracle::OracleServiceSettings;
use neo_p2p::p2p::ChannelsConfig;
use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use neo_protocol::ProtocolSettings;
use neo_rpc_server::application_logs::ApplicationLogsSettings;
use neo_rpc_server::tokens_tracker::TokensTrackerSettings;
use neo_storage::persistence::storage::{CompressionAlgorithm, StorageConfig};
use neo_system::state_service::StateServiceSettings;
use serde_json::{Value, json};
use std::{
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

use super::plugin_settings::{
    application_logs_section_settings, dbft_section_settings,
    load_application_logs_plugin_settings, load_dbft_plugin_settings,
    load_oracle_service_plugin_settings, load_state_service_plugin_settings,
    load_tokens_tracker_plugin_settings, oracle_service_section_settings,
    state_service_section_settings, tokens_tracker_section_settings, validate_oracle_nodes,
};
use super::sections::*;

impl NodeConfig {
    #[cfg(test)]
    pub(crate) fn load_deployment(
        network: Option<&str>,
        path: Option<&Path>,
        role: Option<super::NodeRole>,
        network_magic: Option<u32>,
    ) -> Result<Self> {
        Self::load_deployment_with_profile(network, path, role, network_magic, |_| {})
    }

    /// Observe the parsed bytes once. A second disk read can race a profile edit.
    pub(crate) fn load_deployment_with_profile(
        network: Option<&str>,
        path: Option<&Path>,
        role: Option<super::NodeRole>,
        network_magic: Option<u32>,
        on_profile: impl FnOnce(&str),
    ) -> Result<Self> {
        if let Some(path) = path {
            let text = fs::read_to_string(path)
                .with_context(|| format!("unable to read configuration at {}", path.display()))?;
            let config = Self::parse_deployment_with_magic(&text, network, role, network_magic)
                .with_context(|| format!("invalid node configuration in {}", path.display()))?;
            on_profile(&text);
            Ok(config)
        } else {
            // The unprofiled CLI has historically defaulted to MainNet.
            let network = network.or(role.is_none().then_some("mainnet"));
            Self::parse_deployment_with_magic("", network, role, network_magic)
        }
    }

    /// Preserve standalone TOML semantics when neither a network nor a role is selected.
    pub(crate) fn parse_deployment(
        text: &str,
        network: Option<&str>,
        role: Option<super::NodeRole>,
    ) -> Result<Self> {
        Self::parse_deployment_with_magic(text, network, role, None)
    }

    pub(crate) fn parse_deployment_with_magic(
        text: &str,
        network: Option<&str>,
        role: Option<super::NodeRole>,
        network_magic: Option<u32>,
    ) -> Result<Self> {
        let mut loaded: Self = toml::from_str(text)?;
        if network.is_some() && loaded.network.private_committee.is_some() {
            bail!("a private committee cannot inherit a public --network profile");
        }
        if let (Some(cli), Some(file)) = (role, loaded.role)
            && cli != file
        {
            bail!("--role {cli} conflicts with configured role {file}");
        }
        let role = role.or(loaded.role);
        let raw: toml::Table = toml::from_str(text)?;
        loaded.p2p.seed_nodes_explicit = raw
            .get("p2p")
            .and_then(toml::Value::as_table)
            .is_some_and(|t| t.contains_key("seed_nodes") || t.contains_key("SeedList"));
        if role.is_none() && network.is_none() {
            return Ok(loaded);
        }
        if role == Some(super::NodeRole::NeoFs) {
            if raw
                .keys()
                .any(|key| !matches!(key.as_str(), "role" | "neofs_node"))
            {
                bail!(
                    "role neofs accepts only role and [neofs_node] in its wrapper. Configure all storage services in the native TOML"
                );
            }
            loaded.role = role;
            return Ok(loaded);
        }
        // A named role derives ports, seeds, protocol and storage together.
        // Unnamed profiles retain the historical late handshake override.
        let magic = if role.is_some() {
            role_network_magic(&loaded.network, network_magic)?
        } else {
            loaded.network.network_magic
        };
        let mut base = match (network, magic) {
            (Some(name), _) => Self::built_in_profile(name)?,
            (None, Some(TESTNET_MAGIC)) => Self::built_in_profile("testnet")?,
            (None, None | Some(MAINNET_MAGIC)) => Self::built_in_profile("mainnet")?,
            // A private network must never inherit public seeds.
            (None, Some(_)) => {
                let mut base = Self::default();
                base.network.network_type = Some("private".to_owned());
                base.network.network_magic = magic;
                base
            }
        };
        if let Some(role) = role {
            if magic.is_some() && magic != base.network.network_magic {
                bail!("role {role} network conflicts with the selected network profile");
            }
            loaded.apply_role_defaults(role, &raw, &mut base)?;
        }

        if loaded.network.network_type.is_none() {
            loaded.network.network_type = base.network.network_type;
        }
        if loaded.network.network_magic.is_none() {
            loaded.network.network_magic = base.network.network_magic;
        }
        if loaded.storage.path.is_none() {
            loaded.storage.path = base.storage.path;
        }
        if loaded.storage.backend.is_none() {
            loaded.storage.backend = base.storage.backend;
        }
        if loaded.blockchain.block_time.is_none() {
            loaded.blockchain.block_time = base.blockchain.block_time;
        }
        if loaded.blockchain.max_transactions_per_block.is_none() {
            loaded.blockchain.max_transactions_per_block =
                base.blockchain.max_transactions_per_block;
        }
        if loaded.p2p.listen_port.is_none() {
            loaded.p2p.listen_port = base.p2p.listen_port;
        }
        if loaded.p2p.max_connections.is_none() {
            loaded.p2p.max_connections = base.p2p.max_connections;
        }
        if loaded.p2p.min_desired_connections.is_none() {
            loaded.p2p.min_desired_connections = base.p2p.min_desired_connections;
        }
        if loaded.p2p.max_connections_per_address.is_none() {
            loaded.p2p.max_connections_per_address = base.p2p.max_connections_per_address;
        }
        if loaded.p2p.enable_compression.is_none() {
            loaded.p2p.enable_compression = base.p2p.enable_compression;
        }
        if loaded.p2p.broadcast_history_limit.is_none() {
            loaded.p2p.broadcast_history_limit = base.p2p.broadcast_history_limit;
        }
        if !loaded.p2p.seed_nodes_explicit {
            loaded.p2p.seed_nodes = base.p2p.seed_nodes;
        }

        let raw_rpc = raw.get("rpc").and_then(toml::Value::as_table);
        let rpc_has_enabled =
            raw_rpc.is_some_and(|t| t.contains_key("enabled") || t.contains_key("Enabled"));
        if !rpc_has_enabled {
            loaded.rpc.enabled = base.rpc.enabled;
        }
        if loaded.rpc.bind_address.is_none() {
            loaded.rpc.bind_address = base.rpc.bind_address;
        }
        if loaded.rpc.port.is_none() {
            loaded.rpc.port = base.rpc.port;
        }
        if loaded.rpc.cors_enabled.is_none() {
            loaded.rpc.cors_enabled = base.rpc.cors_enabled;
        }
        if loaded.rpc.max_gas_invoke.is_none() {
            loaded.rpc.max_gas_invoke = base.rpc.max_gas_invoke;
        }
        if loaded.rpc.max_iterator_result_items.is_none() {
            loaded.rpc.max_iterator_result_items = base.rpc.max_iterator_result_items;
        }
        let rpc_has_disabled = raw_rpc.is_some_and(|t| {
            t.contains_key("disabled_methods") || t.contains_key("DisabledMethods")
        });
        if !rpc_has_disabled {
            loaded.rpc.disabled_methods = base.rpc.disabled_methods;
        }

        if loaded.state_service.is_none() {
            loaded.state_service = base.state_service;
        }
        if loaded.mempool.is_none() {
            loaded.mempool = base.mempool;
        }
        Ok(loaded)
    }

    /// Returns a built-in zero-config golden profile (`mainnet` or `testnet`).
    ///
    /// Allows `neo-node` / `neo-node run --network mainnet` (or `testnet`) to start
    /// without requiring any external TOML file on disk.
    pub(crate) fn built_in_profile(network: &str) -> Result<Self> {
        let mut config = Self::default();
        match network.trim().to_ascii_lowercase().as_str() {
            "mainnet" | "main" => {
                let settings = ProtocolSettings::mainnet();
                config.network.network_type = Some("MainNet".to_string());
                config.network.network_magic = Some(MAINNET_MAGIC);
                config.storage.path = Some("./data/mainnet".to_string());
                config.blockchain.block_time = Some(15_000);
                config.blockchain.max_transactions_per_block = Some(200);
                config.p2p.listen_port = Some(10_333);
                config.p2p.max_connections = Some(100);
                config.p2p.min_desired_connections = Some(10);
                config.p2p.enable_compression = Some(true);
                config.p2p.broadcast_history_limit = Some(100_000);
                config.p2p.seed_nodes = settings.seed_list;
                config.rpc.enabled = true;
                config.rpc.bind_address = Some("127.0.0.1".to_string());
                config.rpc.port = Some(10_332);
                config.rpc.cors_enabled = Some(false);
                config.rpc.max_gas_invoke = Some(50.0);
                config.rpc.max_iterator_result_items = Some(100);
                config.rpc.disabled_methods = vec!["openwallet".to_string()];
                config.state_service = Some(StateServiceSection {
                    enabled: true,
                    full_state: Some(false),
                    ..StateServiceSection::default()
                });
                config.mempool = Some(MempoolSection {
                    max_transactions: Some(50_000),
                    ..MempoolSection::default()
                });
            }
            "testnet" | "test" => {
                let settings = ProtocolSettings::testnet();
                config.network.network_type = Some("TestNet".to_string());
                config.network.network_magic = Some(TESTNET_MAGIC);
                config.storage.path = Some("./data/testnet".to_string());
                config.blockchain.block_time = Some(15_000);
                config.blockchain.max_transactions_per_block = Some(5_000);
                config.p2p.listen_port = Some(20_333);
                config.p2p.max_connections = Some(64);
                config.p2p.min_desired_connections = Some(16);
                config.p2p.max_connections_per_address = Some(3);
                config.p2p.enable_compression = Some(true);
                config.p2p.broadcast_history_limit = Some(50_000);
                config.p2p.seed_nodes = settings.seed_list;
                config.rpc.enabled = true;
                config.rpc.bind_address = Some("127.0.0.1".to_string());
                config.rpc.port = Some(20_332);
                config.rpc.cors_enabled = Some(false);
                config.rpc.max_gas_invoke = Some(50.0);
                config.rpc.max_iterator_result_items = Some(100);
                config.state_service = Some(StateServiceSection {
                    enabled: true,
                    full_state: Some(false),
                    ..StateServiceSection::default()
                });
                config.mempool = Some(MempoolSection {
                    max_transactions: Some(50_000),
                    ..MempoolSection::default()
                });
            }
            other => {
                bail!("unsupported --network profile '{other}' (expected 'mainnet' or 'testnet')")
            }
        }
        #[cfg(feature = "mdbx")]
        {
            config.storage.backend = Some("mdbx".to_string());
        }
        Ok(config)
    }

    /// Converts the parsed config into `ProtocolSettings`, overriding the defaults.
    pub(crate) fn protocol_settings(&self) -> ProtocolSettings {
        // First, determine base settings from network_type or infer from magic
        let network_magic = self.network.network_magic.or_else(|| {
            self.network
                .network_type
                .as_deref()
                .and_then(infer_magic_from_type)
        });

        let base_settings = match network_magic {
            Some(TESTNET_MAGIC) => ProtocolSettings::testnet(),
            Some(MAINNET_MAGIC) => ProtocolSettings::mainnet(),
            _ => {
                // Fallback to network_type if magic doesn't match known values
                match self
                    .network
                    .network_type
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                {
                    Some(ref ty) if ty == "testnet" || ty == "test" => ProtocolSettings::testnet(),
                    Some(ref ty) if ty == "privatenet" || ty == "private" => {
                        ProtocolSettings::default_settings()
                    }
                    _ => ProtocolSettings::mainnet(),
                }
            }
        };

        let mut settings = base_settings;

        // Override with explicit network_magic if provided
        if let Some(magic) = self.network.network_magic {
            settings.network = magic;
        }
        if let Some((committee, validators)) = &self.network.private_committee {
            settings.standby_committee.clone_from(committee);
            settings.validators_count = i32::from(*validators);
        }

        if self.role.is_some() || self.p2p.seed_nodes_explicit || !self.p2p.seed_nodes.is_empty() {
            settings.seed_list.clone_from(&self.p2p.seed_nodes);
        }

        if let Some(milliseconds) = self.blockchain.block_time {
            settings.milliseconds_per_block = u32::try_from(milliseconds).unwrap_or(u32::MAX);
        }

        if let Some(max_tx) = self.blockchain.max_transactions_per_block {
            settings.max_transactions_per_block = max_tx;
        }

        if let Some(mempool) = &self.mempool
            && let Some(max_mempool) = mempool.max_transactions
        {
            settings.memory_pool_max_transactions = i32::try_from(max_mempool).unwrap_or(i32::MAX);
        }

        settings
    }

    /// Builds the `ChannelsConfig` used to start the P2P subsystem.
    pub(crate) fn channels_config(&self) -> ChannelsConfig {
        let mut config = ChannelsConfig::default();

        if let Some(port) = self.p2p.listen_port {
            let bind_ip = self
                .p2p
                .listen_address
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse::<IpAddr>().ok())
                .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            config.tcp = Some(SocketAddr::new(bind_ip, port));
        }

        if let Some(enable) = self.p2p.enable_compression {
            config.enable_compression = enable;
        }

        if let Some(min_conn) = self.p2p.min_desired_connections {
            config.min_desired_connections = min_conn;
        }

        if let Some(max_conn) = self.p2p.max_connections {
            config.max_connections = max_conn;
        }

        if let Some(max_per_address) = self.p2p.max_connections_per_address {
            config.max_connections_per_address = max_per_address;
        }
        if let Some(max_hashes) = self.p2p.max_known_hashes {
            config.max_known_hashes = max_hashes;
        }
        if let Some(limit) = self.p2p.broadcast_history_limit {
            config.broadcast_history_limit = limit;
        }

        config
    }

    /// Returns the configured storage path, if any.
    pub(crate) fn storage_path(&self) -> Option<String> {
        self.storage.path.clone()
    }

    /// Resolves the `openwallet` jail directory for the RPC plugin JSON.
    ///
    /// Explicit `[rpc] wallet_directory` wins. Otherwise defaults to
    /// `{storage.path}/wallets`, creating the directory when needed so the
    /// RPC jail can canonicalize. Returns `None` only when neither is set
    /// (RPC then refuses `openwallet` outside unit tests).
    fn resolve_rpc_wallet_directory(&self) -> Option<String> {
        match self.rpc.wallet_directory.as_deref().map(str::trim) {
            // Explicit `wallet_directory = ""` permanently jails off `openwallet`
            // (used by `--rpc-exchange` and zero-wallet custody profiles).
            Some("") => return None,
            Some(configured) => {
                let path = PathBuf::from(configured);
                let _ = fs::create_dir_all(&path);
                return Some(configured.to_string());
            }
            None => {}
        }

        let storage = self.storage.path.as_deref()?.trim();
        if storage.is_empty() {
            return None;
        }
        let wallet_dir = PathBuf::from(storage).join("wallets");
        let _ = fs::create_dir_all(&wallet_dir);
        Some(wallet_dir.to_string_lossy().into_owned())
    }

    /// Returns the configured backend identifier, if provided.
    pub(crate) fn storage_backend(&self) -> Option<&str> {
        self.storage.backend.as_deref()
    }

    /// Builds the storage configuration used by persistent providers.
    pub(crate) fn storage_config(&self) -> StorageConfig {
        let mut config = StorageConfig::default();
        if let Some(path) = &self.storage.path {
            config.path = PathBuf::from(path);
        }
        if let Some(cache_mb) = self.storage.cache_size {
            config.cache_size = Some(megabytes_to_bytes(cache_mb));
        }
        // Passed through verbatim: `0` is the documented "no row cache" value
        // and must not be read as "unset, derive it from the block cache".
        if let Some(row_cache_mb) = self.storage.row_cache_size {
            config.row_cache_size_bytes = Some(megabytes_to_bytes(u64::from(row_cache_mb)));
        }
        if let Some(write_mb) = self.storage.write_buffer_size {
            config.write_buffer_size = Some(megabytes_to_bytes(write_mb));
        }
        if let Some(max_files) = self.storage.max_open_files {
            config.max_open_files = Some(max_files);
        }
        if let Some(compression) = self.storage.compression.as_deref()
            && let Some(algorithm) = parse_compression(compression)
        {
            config.compression_algorithm = algorithm;
        }
        if let Some(read_only) = self.storage.read_only {
            config.read_only = read_only;
        }
        if let Some(gib) = std::env::var("NEO_MDBX_MAX_MAP_SIZE_GIB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&v| v > 0)
            .or(self.storage.mdbx_max_map_size_gib.filter(|&v| v > 0))
        {
            const GIB: u64 = 1024 * 1024 * 1024;
            if let Ok(bytes) = usize::try_from(gib.saturating_mul(GIB)) {
                config.mdbx_max_map_size_bytes = Some(bytes);
            }
        }
        if let Some(mib) = self.storage.mdbx_growth_step_mib.filter(|&v| v > 0) {
            const MIB: u64 = 1024 * 1024;
            if let Ok(bytes) = isize::try_from(mib.saturating_mul(MIB)) {
                config.mdbx_growth_step_bytes = Some(bytes);
            }
        }
        if let Some(readers) = self.storage.mdbx_max_readers.filter(|&v| v > 0) {
            config.mdbx_max_readers = Some(readers);
        }
        config
    }

    /// Reports whether the deprecated `[storage.prefetch]` table explicitly set
    /// `enabled = true` so startup can warn that the layered read cache was removed.
    pub(crate) fn storage_prefetch_deprecated_enabled(&self) -> bool {
        self.storage.prefetch.enabled.unwrap_or(false)
    }

    /// Returns ApplicationLogs settings if enabled via node or plugin config.
    pub(crate) fn application_logs_settings(
        &self,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Option<ApplicationLogsSettings>> {
        if let Some(section) = &self.application_logs {
            if !section.enabled {
                return Ok(None);
            }
            return Ok(Some(application_logs_section_settings(
                section,
                protocol_settings.network,
            )));
        }

        load_application_logs_plugin_settings(protocol_settings.network)
    }

    /// Returns StateService settings if enabled via node or plugin config.
    pub(crate) fn state_service_settings(
        &self,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Option<StateServiceSettings>> {
        if let Some(section) = &self.state_service {
            if !section.enabled {
                return Ok(None);
            }
            return Ok(Some(state_service_section_settings(
                section,
                protocol_settings.network,
            )));
        }

        load_state_service_plugin_settings(protocol_settings.network)
    }

    /// Returns TokensTracker settings if enabled via node or plugin config.
    pub(crate) fn tokens_tracker_settings(
        &self,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Option<TokensTrackerSettings>> {
        if let Some(section) = &self.tokens_tracker {
            if !section.enabled {
                return Ok(None);
            }
            return Ok(Some(tokens_tracker_section_settings(
                section,
                protocol_settings.network,
            )));
        }

        load_tokens_tracker_plugin_settings(protocol_settings.network)
    }

    /// Returns OracleService settings if enabled via node or plugin config.
    pub(crate) fn oracle_service_settings(
        &self,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Option<OracleServiceSettings>> {
        if let Some(section) = &self.oracle_service {
            if !section.enabled {
                return Ok(None);
            }
            let settings = oracle_service_section_settings(section, protocol_settings.network);
            validate_oracle_nodes(&settings.nodes)?;
            return Ok(Some(settings));
        }

        let settings = load_oracle_service_plugin_settings(protocol_settings.network)?;
        if let Some(settings) = settings.as_ref() {
            validate_oracle_nodes(&settings.nodes)?;
        }
        Ok(settings)
    }

    /// Returns dBFT (consensus) settings if enabled via node or plugin config.
    pub(crate) fn dbft_settings(
        &self,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Option<DbftSettings>> {
        if let Some(section) = &self.dbft {
            if section.auto_recover.is_some()
                && (!section.enabled
                    || !matches!(
                        self.role,
                        Some(super::NodeRole::Consensus | super::NodeRole::Candidate)
                    ))
            {
                bail!("dbft.auto_recover requires enabled dBFT with role consensus or candidate");
            }
            if !section.enabled {
                return Ok(None);
            }
            let mut settings = dbft_section_settings(section, protocol_settings.network);
            if matches!(
                self.role,
                Some(super::NodeRole::Consensus | super::NodeRole::Candidate)
            ) {
                let standby = self.role == Some(super::NodeRole::Candidate);
                let account = self.role_key()?.map(|key| {
                    neo_execution::Contract::create_signature_contract(key).script_hash()
                });
                if standby && account.is_none() {
                    bail!("candidate standby requires role_public_key");
                }
                let public_network =
                    matches!(protocol_settings.network, MAINNET_MAGIC | TESTNET_MAGIC);
                let default_peers = if public_network {
                    3
                } else {
                    u16::from(protocol_settings.validators_count > 1)
                };
                let peers = section.min_sync_peers.unwrap_or(default_peers);
                if public_network && peers == 0 {
                    bail!("dbft.min_sync_peers must be positive on mainnet and testnet");
                }
                if self
                    .p2p
                    .max_connections
                    .is_some_and(|max| usize::from(peers) > max)
                {
                    bail!("dbft.min_sync_peers cannot exceed p2p.max_connections");
                }
                settings.role = Some(DbftRole {
                    account,
                    standby,
                    min_sync_peers: peers.into(),
                    auto_recover: section.auto_recover.unwrap_or(true),
                });
            } else if section.min_sync_peers.is_some() {
                bail!("dbft.min_sync_peers requires role consensus or candidate");
            }
            return Ok(Some(settings));
        }

        if let Some(consensus) = &self.consensus {
            if !consensus.enabled {
                return Ok(None);
            }
            let section = DbftSection {
                enabled: consensus.enabled,
                auto_start: consensus.auto_start,
                ..DbftSection::default()
            };
            return Ok(Some(dbft_section_settings(
                &section,
                protocol_settings.network,
            )));
        }

        load_dbft_plugin_settings(protocol_settings.network)
    }

    /// Trimmed RPC credential text, or empty when unset / whitespace-only.
    fn rpc_credential(value: &Option<zeroize::Zeroizing<String>>) -> String {
        value
            .as_deref()
            .map_or_else(String::new, |secret| secret.trim().to_string())
    }

    /// Whether RPC basic auth will be enforced for this profile.
    ///
    /// Auth is on when `auth_enabled` is set, or when both `rpc_user` and
    /// `rpc_pass` are non-blank — operators who set credentials alone expect
    /// them to apply even if they left `auth_enabled = false`.
    pub(crate) fn rpc_auth_effectively_enabled(&self) -> bool {
        if self.rpc.auth_enabled {
            return true;
        }
        let user = Self::rpc_credential(&self.rpc.rpc_user);
        let password = Self::rpc_credential(&self.rpc.rpc_pass);
        !user.is_empty() && !password.is_empty()
    }

    /// Why an authenticated RPC server cannot be started with the configured
    /// credentials, or `None` when they are usable. Startup and `--check-config`
    /// both report it, so a template is rejected before any port is opened.
    pub(crate) fn rpc_auth_problem(&self) -> Option<String> {
        let user = Self::rpc_credential(&self.rpc.rpc_user);
        let password = Self::rpc_credential(&self.rpc.rpc_pass);
        let has_user = !user.is_empty();
        let has_pass = !password.is_empty();

        // Fail closed: a lone user or password is never intentional.
        if has_user != has_pass {
            return Some(
                "rpc.rpc_user and rpc.rpc_pass must both be set (non-blank). \
                 Use --rpc-user <USER> and --rpc-pass-file <PATH>"
                    .into(),
            );
        }

        if !self.rpc_auth_effectively_enabled() {
            return None;
        }

        if !has_user || !has_pass {
            return Some(
                "RPC authentication requires non-blank rpc_user and rpc_pass. \
                 Set both with --rpc-user <USER> and --rpc-pass-file <PATH>"
                    .into(),
            );
        }
        // The deployment templates ship this placeholder; starting with it would
        // expose an authenticated endpoint under a publicly known login.
        let lower = password.to_ascii_lowercase();
        if lower.starts_with("change_me") || lower.starts_with("change-me") {
            return Some(
                "rpc.rpc_pass is still the template placeholder CHANGE_ME; set a real credential "
                    .into(),
            );
        }
        if self.rpc.cors_enabled.unwrap_or(false) && self.rpc.allow_origins.is_empty() {
            return Some(
                "rpc.cors_enabled with empty allow_origins ('*') is forbidden when RPC authentication is enabled; specify explicit origins or disable CORS"
                    .into(),
            );
        }
        None
    }

    /// Builds the RPC server configuration JSON in memory so plaintext
    /// credentials (`rpc_pass`, `ssl_cert_password`) are never spilled to disk.
    pub(crate) fn build_rpc_server_plugin_config_value(
        &self,
        settings: &ProtocolSettings,
    ) -> Result<Option<Value>> {
        if !self.rpc.enabled {
            return Ok(None);
        }

        if let Some(problem) = self.rpc_auth_problem() {
            bail!("{problem}");
        }

        Ok(Some(json!({
            "PluginConfiguration": {
                "Servers": [self.build_rpc_server_entry(settings)],
                "UnhandledExceptionPolicy": self
                    .rpc
                    .unhandled_exception_policy
                    .clone()
                    .unwrap_or_else(|| "Ignore".to_string())
            }
        })))
    }

    fn build_rpc_server_entry(&self, settings: &ProtocolSettings) -> Value {
        let mut server = serde_json::Map::new();
        server.insert("network".into(), json!(settings.network));
        server.insert(
            "bind_address".into(),
            json!(self.rpc.bind_address.as_deref().unwrap_or("127.0.0.1")),
        );
        server.insert("port".into(), json!(self.rpc.port.unwrap_or(10332)));
        // Same default as the RPC server crate: open CORS on an RPC endpoint
        // that answers to every web page the operator visits.
        server.insert(
            "enable_cors".into(),
            json!(self.rpc.cors_enabled.unwrap_or(false)),
        );
        if !self.rpc.allow_origins.is_empty() {
            server.insert("allow_origins".into(), json!(self.rpc.allow_origins));
        }
        if !self.rpc.allowed_ips.is_empty() {
            server.insert("allowed_ips".into(), json!(self.rpc.allowed_ips));
        }
        server.insert(
            "max_concurrent_connections".into(),
            json!(self.rpc.max_connections.unwrap_or(40)),
        );
        if let Some(body_size) = self.rpc.max_request_body_size {
            server.insert("max_request_body_size".into(), json!(body_size));
        }
        // Forwarded only when set so the RPC server keeps its own defaults.
        for (key, value) in [
            ("max_requests_per_second", self.rpc.max_requests_per_second),
            ("rate_limit_burst", self.rpc.rate_limit_burst),
            (
                "admission_requests_per_second",
                self.rpc.admission_requests_per_second,
            ),
            ("admission_burst", self.rpc.admission_burst),
        ] {
            if let Some(value) = value {
                server.insert(key.into(), json!(value));
            }
        }
        if let Some(max_gas) = self.rpc.max_gas_invoke
            && max_gas.is_finite()
            && max_gas >= 0.0
        {
            server.insert("max_gas_invoke".into(), gas_json_value(max_gas));
        }
        if let Some(max_fee) = self.rpc.max_fee
            && max_fee.is_finite()
            && max_fee >= 0.0
        {
            server.insert("max_fee".into(), gas_json_value(max_fee));
        }
        if let Some(max_iter) = self.rpc.max_iterator_result_items {
            server.insert("max_iterator_result_items".into(), json!(max_iter));
        }
        for (key, value) in [
            ("max_stack_size", self.rpc.max_stack_size),
            ("max_item_response_size", self.rpc.max_item_response_size),
            ("max_result_stack_size", self.rpc.max_result_stack_size),
            ("max_notifications_size", self.rpc.max_notifications_size),
        ] {
            if let Some(value) = value {
                server.insert(key.into(), json!(value));
            }
        }
        server.insert(
            "keep_alive_timeout".into(),
            json!(self.rpc.keep_alive_timeout.unwrap_or(60)),
        );
        server.insert(
            "request_headers_timeout".into(),
            json!(self.rpc.request_headers_timeout.unwrap_or(15)),
        );
        if let Some(session_enabled) = self.rpc.session_enabled {
            server.insert("session_enabled".into(), json!(session_enabled));
        }
        if let Some(max_sessions) = self.rpc.max_sessions {
            server.insert("max_sessions".into(), json!(max_sessions));
        }
        if let Some(expiration) = self.rpc.session_expiration_time {
            server.insert("session_expiration_time".into(), json!(expiration));
        }
        if let Some(page_size) = self.rpc.find_storage_page_size {
            server.insert("find_storage_page_size".into(), json!(page_size));
        }
        if let Some(allow_diagnostic) = self.rpc.allow_diagnostic {
            server.insert("allow_diagnostic".into(), json!(allow_diagnostic));
        }
        if let Some(max_batch) = self.rpc.max_batch_size {
            server.insert("max_batch_size".into(), json!(max_batch));
        }
        if let Some(wallet_directory) = self.resolve_rpc_wallet_directory() {
            server.insert("wallet_directory".into(), json!(wallet_directory));
        }
        // Credentials alone turn auth on (`rpc_auth_effectively_enabled`); do
        // not drop them just because `auth_enabled` was left false in TOML.
        if self.rpc_auth_effectively_enabled() {
            if let Some(user) = &self.rpc.rpc_user {
                server.insert("rpc_user".into(), json!(user));
            }
            if let Some(pass) = &self.rpc.rpc_pass {
                server.insert("rpc_pass".into(), json!(pass));
            }
        }
        if let Some(cert) = &self.rpc.tls_cert_file {
            server.insert("ssl_cert".into(), json!(cert));
        }
        if let Some(cert_password) = &self.rpc.tls_cert_password {
            server.insert("ssl_cert_password".into(), json!(cert_password));
        }
        if !self.rpc.trusted_authorities.is_empty() {
            server.insert(
                "trusted_authorities".into(),
                json!(self.rpc.trusted_authorities),
            );
        }
        if !self.rpc.disabled_methods.is_empty() {
            server.insert(
                "disabled_methods".into(),
                json!(self.rpc.disabled_methods.clone()),
            );
        }
        if let Some(enabled) = self.rpc.enable_experimental_methods {
            server.insert("enable_experimental_methods".into(), json!(enabled));
        }
        if let Some(enabled) = self.rpc.enable_mcp {
            server.insert("enable_mcp".into(), json!(enabled));
        }
        Value::Object(server)
    }
}

pub(super) fn role_network_magic(
    network: &NetworkSection,
    cli_magic: Option<u32>,
) -> Result<Option<u32>> {
    if let (Some(file), Some(cli)) = (network.network_magic, cli_magic)
        && file != cli
    {
        bail!("--network-magic {cli} conflicts with configured network_magic {file}");
    }
    let magic = network.network_magic.or(cli_magic);
    if magic == Some(0) {
        bail!("a deployment role requires a nonzero network_magic");
    }
    let Some(name) = network.network_type.as_deref() else {
        return Ok(magic);
    };
    let inferred = infer_magic_from_type(name)
        .with_context(|| format!("unsupported role network_type '{name}'"))?;
    if let Some(explicit) = magic {
        let conflict = match inferred {
            MAINNET_MAGIC | TESTNET_MAGIC => explicit != inferred,
            _ => matches!(explicit, MAINNET_MAGIC | TESTNET_MAGIC),
        };
        if conflict {
            bail!("network_type '{name}' conflicts with network_magic {explicit}");
        }
    }
    Ok(Some(magic.unwrap_or(inferred)))
}

pub(super) fn infer_magic_from_type(network_type: &str) -> Option<u32> {
    match network_type.to_ascii_lowercase().as_str() {
        "mainnet" | "main" => Some(MAINNET_MAGIC),
        "testnet" | "test" => Some(TESTNET_MAGIC),
        "privatenet" | "private" => Some(0x4E454F50),
        _ => None,
    }
}

fn gas_json_value(value: f64) -> Value {
    if value.fract() == 0.0 && value <= i64::MAX as f64 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn parse_compression(name: &str) -> Option<CompressionAlgorithm> {
    match name.to_ascii_lowercase().as_str() {
        "none" => Some(CompressionAlgorithm::None),
        "lz4" => Some(CompressionAlgorithm::Lz4),
        "zstd" => Some(CompressionAlgorithm::Zstd),
        _ => None,
    }
}

fn megabytes_to_bytes(value_mb: u64) -> usize {
    const MB: u64 = 1024 * 1024;
    let bytes = value_mb.saturating_mul(MB);
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_with_profile_merges_toml_overrides_onto_network_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("override.toml");
        fs::write(
            &path,
            r#"
[state_service]
enabled = false

[fast_sync]
connections = 24
keep_package = true
"#,
        )
        .expect("write override toml");

        let cfg = NodeConfig::load_deployment(Some("mainnet"), Some(&path), None, None)
            .expect("merge profile");
        assert_eq!(cfg.network.network_magic, Some(MAINNET_MAGIC));
        assert_eq!(cfg.storage.backend.as_deref(), Some("mdbx"));
        assert!(!cfg.p2p.seed_nodes.is_empty());
        assert!(cfg.rpc.enabled);
        assert_eq!(cfg.fast_sync.connections, 24);
        assert!(cfg.fast_sync.keep_package);
        assert!(cfg.state_service.is_some_and(|s| !s.enabled));
    }
}
