//! Apply the same package requirements as a receiving node, without opening
//! its stores, provisioning a wallet, fetching anchors or starting services.
use super::{Audit, Package};
use crate::cli::InspectTarget;
use crate::config::{NodeConfig, NodeRole};
use crate::sync::ncsp::indexed::Requirements;
use crate::sync::ncsp::state_snapshot::trusted_root::parse_trusted_state_root;
use anyhow::{Result, ensure};
use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};

#[derive(serde::Serialize)]
pub(super) struct Receiver {
    role: Option<NodeRole>,
    network: u32,
    in_memory: bool,
    package_compatible: bool,
    package_pin_checked: bool,
    state_root_pin_checked: bool,
    requirements: Requirements,
}

pub(super) fn check(
    target: &InspectTarget,
    package: &Package,
) -> Result<(Audit, Option<Receiver>)> {
    if target == &InspectTarget::default() {
        return Ok((Audit::default(), None));
    }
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
            anyhow::anyhow!("invalid target TOML for ncsp inspect")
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
    let history = &package.manifest.history;
    ensure!(
        settings.network == history.network
            && neo_execution::ledger::create_genesis_block(&settings)
                .hash()
                .to_string()
                == package.manifest.genesis,
        "wrong network or genesis for indexed NCSP"
    );
    let pin = config.fast_sync.package_sha256;
    ensure!(
        pin.is_none_or(|p| p == package.digest),
        "indexed NCSP package SHA-256 does not match the target profile"
    );
    let mut root_checked = false;
    for anchor in [
        target.trusted_state_root.as_deref(),
        config.fast_sync.trusted_state_root.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let (height, root) = parse_trusted_state_root(anchor)?;
        ensure!(
            height == history.height && root.to_string() == history.state_root,
            "indexed NCSP tip does not match the trusted state root"
        );
        root_checked = true;
    }
    let requirements = Requirements::from_config(&config, &settings)?;
    requirements.check(history)?;
    let backend = target
        .backend
        .as_deref()
        .or(config.storage.backend.as_deref());
    Ok((
        Audit::for_chain(&settings, history.height),
        Some(Receiver {
            role: config.role,
            network: settings.network,
            in_memory: backend.is_some_and(|s| s.eq_ignore_ascii_case("memory")),
            package_compatible: true,
            package_pin_checked: pin.is_some(),
            state_root_pin_checked: root_checked,
            requirements,
        }),
    ))
}
