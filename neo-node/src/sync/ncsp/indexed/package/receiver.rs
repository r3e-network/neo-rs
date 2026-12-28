//! Apply the same package requirements as a receiving node, without opening
//! its stores, provisioning a wallet, fetching anchors or starting services.
use super::{Audit, Package};
use crate::cli::InspectTarget;
use crate::config::{NodeConfig, NodeRole, StorageBackend};
use crate::sync::ncsp::indexed::{Requirements, policy::Policy};
use crate::sync::ncsp::resolve_trusted_state_root;
use anyhow::{Result, ensure};
use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use std::path::Path;

#[derive(serde::Serialize)]
pub(super) struct Receiver {
    role: Option<NodeRole>,
    network: u32,
    in_memory: bool,
    package_compatible: bool,
    package_pin_checked: bool,
    state_root_pin_checked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    root_authority: Option<neo_system::snapshot_history::SnapshotRootAuthority>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proof_required: Option<bool>,
    #[serde(skip)]
    pub(super) policy: Option<Policy>,
    requirements: Requirements,
}

pub(crate) fn load_target(target: &InspectTarget) -> Result<NodeConfig> {
    let mut config = NodeConfig::load_deployment_with_profile(
        target.network.as_deref(),
        target.config.as_deref(),
        target.role,
        target.network_magic,
        |_| {},
    )
    .map_err(|error| {
        // TOML errors can contain an entire line from the receiving profile.
        if error.is::<toml::de::Error>() {
            anyhow::anyhow!("invalid target TOML for NCSP")
        } else {
            error
        }
    })?;
    ensure!(
        config.role != Some(NodeRole::NeoFs),
        "NeoFS storage nodes do not import N3 checkpoints"
    );
    if let Some(magic) = target.network_magic {
        ensure!(
            (config.network.private_committee.is_none() && config.role.is_none())
                || config.network.network_magic == Some(magic),
            "cannot override network_magic after resolving a role or private committee"
        );
        config.network.network_magic = Some(magic);
    }
    if target.state_root_full_state {
        let state = config.state_service.get_or_insert_with(Default::default);
        state.enabled = true;
        state.full_state = Some(true);
    }
    let settings = config.protocol_settings();
    if let Some(role) = config.role {
        ensure!(
            matches!(settings.network, MAINNET_MAGIC | TESTNET_MAGIC)
                || config.network.private_committee.is_some()
                || (role == NodeRole::Dev && settings.seed_list.is_empty()),
            "private role {role} requires a target TOML with its standby committee"
        );
    }
    if let Some(backend) = &target.backend {
        config.storage.backend = Some(backend.clone());
    }
    Ok(config)
}

pub(super) fn check(
    target: &InspectTarget,
    package: &Package,
    expected_file: Option<[u8; 32]>,
) -> Result<(Audit, Option<Receiver>)> {
    if target == &InspectTarget::default() {
        return Ok((Audit::default(), None));
    }
    let mut config = load_target(target)?;
    let settings = config.protocol_settings();
    let history = &package.manifest.history;
    package.check_chain(
        settings.network,
        neo_execution::ledger::create_genesis_block(&settings).hash(),
    )?;
    let pin = config.fast_sync.package_sha256;
    ensure!(
        pin.is_none_or(|p| p == package.digest),
        "indexed NCSP package SHA-256 does not match the target profile"
    );
    let anchor = resolve_trusted_state_root(
        target.trusted_state_root.as_deref(),
        config.fast_sync.trusted_state_root.as_deref(),
    )?;
    if let Some((height, root)) = anchor {
        ensure!(
            height == history.height && root.to_string() == history.state_root,
            "indexed NCSP tip does not match the trusted state root"
        );
        config.fast_sync.trusted_state_root = Some(format!("{height}:{root}"));
    }
    // The caller already checked --expect-sha256 against the same file.
    config.fast_sync.package_sha256 = pin.or(expected_file);
    let policy = Policy::load(&config.fast_sync, Path::new(""))?;
    if let Some(local) = &policy {
        local.check_package(package)?;
    }
    let requirements = Requirements::from_config(&config, &settings)?;
    requirements.check(history)?;
    let backend = config.storage.backend.as_deref();
    Ok((
        Audit::for_chain(&settings, history.height),
        Some(Receiver {
            role: config.role,
            network: settings.network,
            in_memory: StorageBackend::resolve(backend)? == StorageBackend::Memory,
            package_compatible: true,
            package_pin_checked: config.fast_sync.package_sha256.is_some(),
            state_root_pin_checked: anchor.is_some(),
            root_authority: policy.as_ref().map(|p| p.root_authority),
            proof_required: policy.as_ref().map(Policy::proof_required),
            policy,
            requirements,
        }),
    ))
}
