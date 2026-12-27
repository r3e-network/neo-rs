//! Compare the service settings shown by the console with the cold-start profile.

use super::{
    AdminNodeFacts, JsonSource, NodeConfig, SignPurpose, SignerProviderKind, profile_source,
    roles_report,
};
use crate::cli::NodeCli;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

// These are the local policy inputs set by the wallet form. Neither the
// journal location nor the key selectors belong in the roles response.
#[derive(PartialEq)]
struct LocalSigningPolicy {
    journal: String,
    max_fee: u64,
    purposes: Vec<SignPurpose>,
    accounts: Vec<(String, String, Vec<SignPurpose>)>,
}

fn local_policy(config: &NodeConfig) -> Option<LocalSigningPolicy> {
    let service = config.signer_service.as_ref().filter(|s| s.enabled)?;
    let accounts: Vec<_> = service
        .providers
        .iter()
        .filter(|p| p.enabled && p.kind == SignerProviderKind::Nep6)
        .flat_map(|p| &p.keys)
        .map(|k| {
            (
                k.account.clone(),
                k.public_key_hex.clone(),
                k.purposes.clone(),
            )
        })
        .collect();
    (!accounts.is_empty()).then(|| LocalSigningPolicy {
        journal: service.state_path.clone(),
        max_fee: service.max_fee_units,
        purposes: service.required_purposes.clone(),
        accounts,
    })
}

fn wallet_path(config: &NodeConfig) -> Option<&str> {
    config
        .unlock_wallet
        .path
        .as_deref()
        .filter(|_| config.unlock_wallet.is_active)
}

/// Only keys on the service forms. Use the same conditions as apply_cli_overrides.
/// Do not publish command-line values or the original command.
fn overrides(cli: &NodeCli, id: &str) -> Vec<&'static str> {
    let mut fields = Vec::new();
    let mut pin = |condition, field| {
        if condition {
            fields.push(field);
        }
    };
    match id {
        "p2p" => {
            pin(cli.listen_port.is_some(), "listen_port");
            pin(cli.max_connections.is_some(), "max_connections");
            pin(cli.min_connections.is_some(), "min_desired_connections");
            pin(
                cli.max_connections_per_address.is_some(),
                "max_connections_per_address",
            );
            pin(cli.disable_compression, "enable_compression");
        }
        "rpc" => pin(cli.rpc_port.is_some(), "port"),
        "state_service" => {
            pin(
                cli.state_root || cli.state_root_path.is_some() || cli.state_root_full_state,
                "enabled",
            );
            pin(cli.state_root_full_state, "full_state");
        }
        _ => {}
    }
    fields
}

pub(super) fn service_settings(
    profile: &Path,
    active: &NodeConfig,
    cli: Arc<NodeCli>,
    network: String,
    facts: AdminNodeFacts,
) -> JsonSource {
    let autopilot = cli.autopilot;
    let startup = roles_report(active, &network, facts, autopilot);
    let wallet = wallet_path(active).map(str::to_owned);
    let policy = local_policy(active);
    profile_source(profile, active, Arc::clone(&cli), move |config| {
        let mut next = roles_report(config, &network, facts, autopilot);
        let initial = startup["roles"].as_array().into_iter().flatten();
        for service in next["roles"].as_array_mut().into_iter().flatten() {
            if let Some(before) = initial.clone().find(|s| s["id"] == service["id"]) {
                service["startup_config"] = before["config"].clone();
                service["overrides"] =
                    json!(overrides(&cli, service["id"].as_str().unwrap_or_default()));
            }
        }
        next["wallet_pinned"] = json!(facts.wallet_pinned);
        next["wallet_changed"] =
            json!(!facts.wallet_pinned && wallet_path(config) != wallet.as_deref());
        next["signer_changed"] = json!(local_policy(config) != policy);
        next["next_boot"] = config.role_preview();
        next
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_rpc_server::admin::config_api::profile_revision;
    use serde_json::Value;

    #[test]
    fn boot_comparison_tracks_service_and_identity_edits_but_respects_host_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.toml");
        let original = r#"
role = "dev"
[p2p]
max_connections = 31
listen_port = 21121
[mempool]
max_transactions = 1000
[unlock_wallet]
path = "private-wallet.json"
is_active = true
[signer_service]
enabled = true
state_path = "private-journal"
[[signer_service.providers]]
id = "local-nep6"
type = "nep6"
enabled = true
[[signer_service.providers.keys]]
account = "private-account-1"
public_key_hex = "private-pubkey"
"#;
        std::fs::write(&path, original).unwrap();
        let mut cli = NodeCli {
            listen_port: Some(21333),
            ..Default::default()
        };
        let mut active =
            NodeConfig::load_deployment_with_profile(None, Some(&path), None, None, |text| {
                cli.startup_profile_revision = Some(profile_revision(text));
            })
            .unwrap();
        crate::startup::cli::apply_deployment_overrides(&mut cli, &mut active).unwrap();
        let options = crate::admin::profile::deployment_options(&cli, &active);
        let source = |wallet_pinned| {
            service_settings(
                &path,
                &active,
                Arc::clone(&options),
                "private".into(),
                AdminNodeFacts {
                    wallet_pinned,
                    ..Default::default()
                },
            )
        };
        let read = source(false);
        let locked = source(true);
        let service = |data: &Value, name: &str| {
            data["roles"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["id"] == name)
                .unwrap()
                .clone()
        };
        let before = read();
        assert_eq!(before["profile_changed"], false);
        assert_eq!(before["wallet_changed"], false);
        assert_eq!(before["signer_changed"], false);
        let edited = original
            .replace("31\n", "64\n")
            .replace("21121", "21444")
            .replace("1000", "999")
            .replace("private-wallet", "private-other")
            .replace("private-account-1", "private-account-2");
        std::fs::write(&path, &edited).unwrap();
        let after = read();
        assert_eq!(after["profile_changed"], true);
        assert_eq!(after["wallet_changed"], true);
        assert_eq!(locked()["wallet_changed"], false);
        assert_eq!(after["signer_changed"], true);
        assert_eq!(after["next_boot"], before["next_boot"]);
        let p2p = service(&after, "p2p");
        assert_eq!(p2p["overrides"], json!(["listen_port"]));
        assert_eq!(p2p["startup_config"]["listen_port"], 21333);
        assert_eq!(p2p["config"]["listen_port"], 21333);
        assert_eq!(p2p["startup_config"]["max_connections"], 31);
        assert_eq!(p2p["config"]["max_connections"], 64);
        let pool = service(&after, "mempool");
        assert_eq!(pool["startup_config"]["max_transactions"], 1000);
        assert_eq!(pool["config"]["max_transactions"], 999);
        assert!(!before.to_string().contains("private-"));
        assert!(!after.to_string().contains("private-"));
        std::fs::write(&path, format!("{original}\n# comment only")).unwrap();
        let comment = read();
        assert_eq!(comment["profile_changed"], true);
        assert_eq!(comment["roles"], before["roles"]);
        assert_eq!(comment["signer_changed"], false);
        std::fs::write(&path, original).unwrap();
        assert_eq!(read(), before);
    }
}
