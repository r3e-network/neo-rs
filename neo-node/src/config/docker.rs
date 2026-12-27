//! Small, read-only protocol used by scripts/docker-entrypoint.sh. Parse the
//! declared TOML before choosing image defaults. In particular, an omitted
//! network and an explicit MainNet would look identical after role resolution.

use std::ffi::{OsStr, OsString};
use std::fs;

use anyhow::{Context, Result, ensure};

use super::node_config::role_network_magic;
use super::{NodeConfig, NodeRole};

/// Only inspect one file. Caller options and environment overrides belong to
/// the real startup command, which still validates the entire configuration.
pub(crate) fn docker_defaults(mut args: impl Iterator<Item = OsString>) -> Result<String> {
    ensure!(
        args.next().as_deref() == Some(OsStr::new("--config")),
        "expected --docker-defaults --config PATH"
    );
    let path = args.next().context("missing Docker profile path")?;
    ensure!(args.next().is_none(), "unexpected Docker profile arguments");
    let text = fs::read_to_string(path).context("cannot read Docker profile")?;
    describe(&text).map_err(|_| {
        // TOML diagnostics can contain a source line with a secret. Neither
        // this probe nor its fixed-width response should echo profile data.
        anyhow::anyhow!("invalid Docker profile, check the node configuration")
    })
}

fn describe(text: &str) -> Result<String> {
    let config: NodeConfig = toml::from_str(text)?;
    if config.role == Some(NodeRole::NeoFs) {
        return Ok("neofs".to_owned());
    }
    let magic = role_network_magic(&config.network, None)?;
    // A legacy unnamed deployment fills a missing magic from --network
    // before consulting network_type. Preserve that distinction for storage.
    let network = match (config.network.network_magic, magic) {
        (None, Some(value)) => format!("type-{value}"),
        (Some(value), _) => value.to_string(),
        _ => "-".to_owned(),
    };
    let declared = |present| if present { "set" } else { "-" };
    let number = |value: Option<u32>| value.map_or_else(|| "-".into(), |v| v.to_string());
    Ok(format!(
        "n3 {network} {} {} {}",
        declared(config.storage.path.is_some()),
        declared(config.storage.backend.is_some() || config.role == Some(NodeRole::Dev)),
        number(config.rpc.port.map(u32::from)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};

    #[test]
    fn distinguishes_omissions_and_uses_typed_network_aliases() {
        assert_eq!(describe("").unwrap(), "n3 - - - -");
        assert_eq!(describe("role='full'").unwrap(), "n3 - - - -");
        assert_eq!(describe("role='neofs'").unwrap(), "neofs");
        assert_eq!(
            describe("role='dev'\n[network]\nNetwork=99102612").unwrap(),
            "n3 99102612 - set -"
        );
        assert_eq!(
            describe("network = { NetworkType='main' }\n[storage]\ndata_dir='local'\nEngine='mdbx'\n[rpc]\nPort=50000").unwrap(),
            format!("n3 type-{MAINNET_MAGIC} set set 50000")
        );
        assert_eq!(
            describe("[network]\nnetwork_type='testnet'").unwrap(),
            format!("n3 type-{TESTNET_MAGIC} - - -")
        );
        assert_eq!(
            describe(&format!(
                "[network]\nnetwork_type='test'\nnetwork_magic={TESTNET_MAGIC}"
            ))
            .unwrap(),
            format!("n3 {TESTNET_MAGIC} - - -")
        );
        assert_eq!(
            describe("[network]\nnetwork_type='private'").unwrap(),
            "n3 type-1313165136 - - -"
        );
        assert!(describe("[network]\nnetwork_magic=0").is_err());
        assert!(describe("[network]\nnetwork_type='test'\nnetwork_magic=123").is_err());
    }

    #[test]
    fn probe_never_prints_paths_or_config_contents_or_dispatches_extra_flags() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node profile.toml");
        let args = || [OsString::from("--config"), path.clone().into_os_string()].into_iter();
        fs::write(&path, "[storage]\npath='private dir'").unwrap();
        assert_eq!(docker_defaults(args()).unwrap(), "n3 - set - -");
        assert!(docker_defaults(args().chain([OsString::from("--web")])).is_err());
        assert!(docker_defaults(args().take(1)).is_err());
        assert!(docker_defaults(args().skip(1)).is_err());
        fs::write(&path, "unknown='private literal'").unwrap();
        let error = docker_defaults(args()).unwrap_err();
        assert!(!format!("{error:#}").contains("private literal"));
    }
}
