//! A devnet directory is a durable chain identity. Stage its validators together,
//! and never silently regenerate missing material on a subsequent invocation.

use super::{DevnetArgs, NodeCli, reserve_ports};
use anyhow::{Context, Result, ensure};
use neo_cryptography::Hex;
use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use neo_primitives::durable_fs::ExclusiveFileLock;
use neo_protocol::ProtocolSettings;
use neo_wallets::{Contract, KeyPair, Nep6Wallet, Wallet as _};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Network {
    version: u8,
    pub magic: u32,
    pub base_port: u16,
    pub block_time_ms: u32,
    pub validators: Vec<String>,
}

pub(super) struct Layout {
    pub root: PathBuf,
    pub network: Network,
    _lock: ExclusiveFileLock,
}

fn write_new(path: &Path, data: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

fn private_directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)?;
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "expected a local directory at {}",
        path.display()
    );
    Ok(())
}

fn wallet(dir: &Path, id: usize, magic: u32) -> Result<String> {
    private_directory(dir)?;
    let settings = ProtocolSettings {
        network: magic,
        ..ProtocolSettings::default_settings()
    };
    let key = KeyPair::generate().context("could not generate a validator key")?;
    let public_key = Hex::encode(key.compressed_public_key());
    let wallet = Nep6Wallet::create(
        Some(format!("Devnet validator {id}")),
        None,
        settings.into(),
    );
    let account = wallet.create_account(key.private_key())?;
    wallet.set_default_account(&account.script_hash())?;
    let mut bytes = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(bytes.as_mut());
    let password = Zeroizing::new(Hex::encode(bytes.as_slice()));
    let path = dir.join("wallet.json");
    wallet.export(
        path.to_str().context("invalid devnet wallet path")?,
        &password,
    )?;
    wallet.lock();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }
    write_new(&dir.join("wallet.password"), password.as_bytes())?;
    Ok(public_key)
}

impl DevnetArgs {
    fn destination(&self) -> PathBuf {
        self.directory
            .clone()
            .unwrap_or_else(|| PathBuf::from(".neo-devnet").join(self.nodes.to_string()))
    }

    /// Check the public manifest and configured ports only. The service user
    /// acquires the directory lock, binds sockets and loads wallets at startup.
    pub(in crate::ops) fn validate_service(&self, work_dir: &Path, cli: &NodeCli) -> Result<()> {
        let destination = work_dir.join(self.destination());
        if destination.try_exists()? {
            ensure!(
                fs::symlink_metadata(&destination)?.is_dir(),
                "expected a local directory at {}",
                destination.display()
            );
        }
        Network::resolve(&destination.join("chain"), self, cli)?;
        Ok(())
    }
}

impl Layout {
    pub(super) fn open(args: &DevnetArgs, cli: &NodeCli) -> Result<Self> {
        let destination = args.destination();
        private_directory(&destination)?;
        let parent = fs::canonicalize(&destination)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(parent.join(".devnet.lock"))?;
        let lock = ExclusiveFileLock::try_acquire(lock)
            .context("another devnet is using this directory")?;
        let root = parent.join("chain");
        let (mut network, existing) = Network::resolve(&root, args, cli)?;
        if !existing {
            // A failed first launch must not leave a permanent network whose
            // member ports cannot be corrected without choosing another path.
            if !args.init_only {
                drop(reserve_ports(&network, network.ids())?);
            }
            let staging = tempfile::Builder::new()
                .prefix(".creating-")
                .tempdir_in(&parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(staging.path(), fs::Permissions::from_mode(0o700))?;
            }
            // --directory can point inside an arbitrary Git checkout. Protect
            // even partially-created credentials before generating any keys.
            write_new(&staging.path().join(".gitignore"), b"*\n")?;
            network.initialize(staging.path())?;
            fs::rename(staging.path(), &root)?;
        }
        let layout = Self {
            root,
            network,
            _lock: lock,
        };
        for id in layout.network.ids() {
            layout.check_validator(id)?;
        }
        Ok(layout)
    }

    pub(super) fn node(&self, id: usize) -> PathBuf {
        self.root.join(format!("node-{id}"))
    }

    pub(super) fn check_validator(&self, id: usize) -> Result<()> {
        ensure!(self.network.ids().contains(&id), "unknown validator");
        let path = self.node(id);
        ensure!(
            fs::symlink_metadata(&path)?.is_dir(),
            "missing validator directory {id}"
        );
        for (name, limit) in [
            ("node.toml", 64 * 1024),
            ("wallet.json", 64 * 1024),
            ("wallet.password", 64),
        ] {
            let metadata = fs::symlink_metadata(path.join(name))
                .with_context(|| format!("missing {name} for validator {id}"))?;
            ensure!(
                metadata.is_file() && (1..=limit).contains(&metadata.len()),
                "invalid {name} for validator {id}"
            );
            if name == "wallet.password" {
                ensure!(
                    metadata.len() == 64,
                    "invalid wallet password file for validator {id}"
                );
            }
        }
        let profile = fs::read_to_string(path.join("node.toml"))?;
        ensure!(
            profile == self.network.profile(id),
            "node-{id}/node.toml differs from this managed network. Restore it before starting the validator"
        );
        let config = crate::config::NodeConfig::parse_deployment(&profile, None, None)?;
        let point = config.role_key()?.context("missing devnet validator key")?;
        let contract = Contract::create_signature_contract(point);
        // The supervisor checks the public NEP-6 metadata in locked form. It
        // never needs the wallet password or a copy of the private key.
        let text = Zeroizing::new(fs::read_to_string(path.join("wallet.json"))?);
        let wallet = Nep6Wallet::from_json(&text, config.protocol_settings().into())
            .map_err(|_| anyhow::anyhow!("invalid wallet for validator {id}"))?;
        let (accounts, total) = wallet.get_accounts_bounded(1);
        ensure!(
            total == 1
                && accounts.first().is_some_and(|account| account.has_key()
                    && account.script_hash() == contract.script_hash()
                    && account
                        .contract()
                        .is_some_and(|c| c.script_hash() == contract.script_hash())),
            "node-{id} wallet does not match the devnet validator"
        );
        Ok(())
    }
}

impl Network {
    fn resolve(root: &Path, args: &DevnetArgs, cli: &NodeCli) -> Result<(Self, bool)> {
        let existing = root.try_exists()?;
        let network = if existing {
            ensure!(
                fs::symlink_metadata(root)?.is_dir(),
                "expected a devnet chain directory"
            );
            let manifest = root.join("network.json");
            let metadata = fs::symlink_metadata(&manifest)
                .context("missing network.json, refusing to replace an existing chain")?;
            ensure!(
                metadata.is_file() && metadata.len() <= 64 * 1024,
                "expected a local devnet manifest up to 64 KiB"
            );
            let network: Network = serde_json::from_slice(&fs::read(&manifest)?)?;
            ensure!(
                network.version == 1
                    && network.validators.len() == usize::from(args.nodes)
                    && args.base_port.is_none_or(|p| p == network.base_port)
                    && args
                        .block_time_ms
                        .is_none_or(|ms| ms == network.block_time_ms),
                "devnet settings do not match the existing chain. Choose another --directory for a new network"
            );
            network.validate_parameters()?;
            // Only canonical public keys may be interpolated into generated TOML.
            // The profile parser also decodes the curve points and checks uniqueness.
            ensure!(
                network
                    .validators
                    .iter()
                    .all(|key| key.len() == 66 && key.as_bytes().iter().all(u8::is_ascii_hexdigit)),
                "invalid public key in devnet manifest"
            );
            network
        } else {
            Network::new(args)?
        };
        if !args.init_only {
            crate::ops::listeners::validate_devnet(
                cli,
                network.ids().flat_map(|id| network.ports(id)),
            )?;
        }
        Ok((network, existing))
    }

    fn validate_parameters(&self) -> Result<()> {
        ensure!(
            !matches!(self.magic, 0 | MAINNET_MAGIC | TESTNET_MAGIC),
            "invalid private magic"
        );
        ensure!(
            matches!(self.validators.len(), 1 | 4 | 7),
            "unsupported devnet size"
        );
        ensure!(
            (1024..=65508).contains(&self.base_port),
            "choose --base-port between 1024 and 65508"
        );
        ensure!(
            (1000..=60000).contains(&self.block_time_ms),
            "choose --block-time-ms between 1000 and 60000"
        );
        Ok(())
    }

    fn new(args: &DevnetArgs) -> Result<Self> {
        let mut magic = OsRng.next_u32();
        while matches!(magic, 0 | MAINNET_MAGIC | TESTNET_MAGIC) {
            magic = OsRng.next_u32();
        }
        let network = Self {
            version: 1,
            magic,
            base_port: args
                .base_port
                .unwrap_or(24000 + u16::from(args.nodes) * 100),
            block_time_ms: args.block_time_ms.unwrap_or(2000),
            validators: vec![String::new(); usize::from(args.nodes)],
        };
        network.validate_parameters()?;
        Ok(network)
    }

    fn initialize(&mut self, root: &Path) -> Result<()> {
        use rayon::prelude::*;
        let magic = self.magic;
        self.validators = self
            .ids()
            .into_par_iter()
            .map(|id| wallet(&root.join(format!("node-{id}")), id, magic))
            .collect::<Result<_>>()?;
        for id in self.ids() {
            let profile = self.profile(id);
            crate::config::NodeConfig::parse_deployment(&profile, None, None)?;
            write_new(
                &root.join(format!("node-{id}/node.toml")),
                profile.as_bytes(),
            )?;
        }
        write_new(
            &root.join("network.json"),
            &serde_json::to_vec_pretty(self)?,
        )?;
        Ok(())
    }

    pub(super) fn ids(&self) -> std::ops::RangeInclusive<usize> {
        1..=self.validators.len()
    }

    pub(super) fn ports(&self, id: usize) -> [u16; 3] {
        let p = self.base_port + id as u16;
        [p, p + 10, p + 20]
    }

    fn profile(&self, id: usize) -> String {
        let [p2p, rpc, health] = self.ports(id);
        let peers = self.validators.len() - 1;
        let seeds = self
            .ids()
            .filter(|&peer| peer != id)
            .map(|peer| format!("127.0.0.1:{}", self.ports(peer)[0]))
            .collect::<Vec<_>>();
        let key = &self.validators[id - 1];
        let validators = &self.validators;
        let count = validators.len();
        let magic = self.magic;
        let interval = self.block_time_ms;
        let minimum = neo_consensus::required_signatures(count) - 1;
        format!(
            r#"# Managed by neo-node devnet. Test keys and storage are local to this chain.
role = "consensus"
role_public_key = "{key}"

[network]
network_type = "private"
network_magic = {magic}
validators_count = {count}
standby_committee = {validators:?}

[blockchain]
block_time = {interval}

[p2p]
listen_address = "127.0.0.1"
listen_port = {p2p}
min_desired_connections = {peers}
max_connections = 16
max_connections_per_address = 16
seed_nodes = {seeds:?}

[rpc]
enabled = true
bind_address = "127.0.0.1"
port = {rpc}
cors_enabled = false
allowed_ips = ["127.0.0.1"]

[telemetry.metrics]
enabled = true
bind_address = "127.0.0.1"
port = {health}

[storage]
backend = "mdbx"
path = "data"
mdbx_max_map_size_gib = 8
mdbx_growth_step_mib = 16

[fast_sync]
auto = false

[dbft]
enabled = true
auto_start = true
min_sync_peers = {minimum}

[unlock_wallet]
is_active = true
path = "wallet.json"

[application_logs]
enabled = true
"#
        )
    }
}
