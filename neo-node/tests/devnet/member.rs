//! Attach an independent role to an existing private development chain.
use super::{ChildNode, Network, isolated_command, transfer};
use anyhow::{Context, Result, bail};
use neo_cryptography::Hex;
use neo_protocol::ProtocolSettings;
use neo_wallets::{KeyPair, Nep6Wallet, Wallet};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::time::sleep;
use zeroize::Zeroizing;

fn provision(dir: &Path, net: &Network, identity: &KeyPair) -> Result<()> {
    let settings = ProtocolSettings {
        network: net.magic,
        ..ProtocolSettings::default_settings()
    };
    let wallet = Nep6Wallet::create(None, None, settings.into());
    wallet.create_account(identity.private_key())?;
    let pwd = Zeroizing::new(Hex::encode(neo_primitives::random::random_array::<32>()));
    wallet.export(
        dir.join("identity.json").to_str().context("test file")?,
        &pwd,
    )?;
    wallet.lock();
    let pass_file = dir.join("identity.password");
    fs::write(&pass_file, pwd.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&pass_file, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub(super) fn launch(
    net: &Network,
    role: &str,
    identity: Option<&KeyPair>,
    extra: &str,
) -> Result<ChildNode> {
    launch_at(net, role, identity, extra, 0)
}

pub(super) fn launch_at(
    net: &Network,
    role: &str,
    identity: Option<&KeyPair>,
    extra: &str,
    slot: u16,
) -> Result<ChildNode> {
    let mut cmd = command_at(net, role, identity, extra, slot)?;
    Ok(ChildNode(Some(cmd.spawn()?)))
}

pub(super) fn command_at(
    net: &Network,
    role: &str,
    identity: Option<&KeyPair>,
    extra: &str,
    slot: u16,
) -> Result<Command> {
    anyhow::ensure!(slot < 4);
    // The signing helper sorts by public key. Preserve the manifest order
    // when rebuilding the chain's original standby committee and peers.
    let mut members = transfer::committee(net)?;
    members.sort_by_key(|(_, id)| *id);
    let count = members.len();
    let committee: Vec<_> = members
        .iter()
        .map(|(key, _)| Hex::encode(key.as_bytes()))
        .collect();
    let seeds: Vec<_> = (1..=net.size)
        .map(|id| format!("127.0.0.1:{}", net.base + id as u16))
        .collect();
    let loopback = if count > 1 {
        "max_connections_per_address=16\n"
    } else {
        ""
    };
    let dir = if slot == 0 {
        net.root.path().join(role)
    } else {
        net.root.path().join(format!("{role}-{slot}"))
    };
    let resume = dir.exists();
    let profile = format!(
        r#"
role="{role}"
[network]
network_type="private"
network_magic={}
validators_count={count}
standby_committee={committee:?}
[blockchain]
block_time=2000
[p2p]
listen_address="127.0.0.1"
listen_port={}
min_desired_connections={count}
{loopback}seed_nodes={seeds:?}
[telemetry.metrics]
enabled=true
bind_address="127.0.0.1"
port={}
[storage]
backend="mdbx"
path="data"
mdbx_max_map_size_gib=8
mdbx_growth_step_mib=16
[fast_sync]
auto=false
{extra}
"#,
        net.magic,
        net.base + 32 + 3 * slot,
        net.base + 33 + 3 * slot
    );
    if resume {
        anyhow::ensure!(
            fs::read_to_string(dir.join("node.toml"))? == profile,
            "private role profile changed before restart"
        );
    } else {
        fs::create_dir(&dir)?;
        fs::write(dir.join("node.toml"), profile)?;
    }
    let mut cmd = isolated_command();
    cmd.current_dir(&dir)
        .args(["--config", "node.toml", "--stop-on-eof", "--no-fast-sync"]);
    if let Some(key) = identity {
        if !resume {
            provision(&dir, net, key)?;
        }
        cmd.args([
            "--wallet",
            "identity.json",
            "--wallet-password-file",
            "identity.password",
            "--role-public-key",
            &Hex::encode(key.compressed_public_key()),
        ]);
    }
    cmd.env("RUST_LOG", "warn")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    Ok(cmd)
}

/// Exercise the elected key outside the launcher while its managed process is
/// stopped. The other three members know only its original listening port, so
/// no reverse dial or launcher topology task can mask failed seed discovery.
pub(super) async fn rejoin_from_anchor(net: &Network, minimum: u64) -> Result<()> {
    assert_eq!(net.size, 4);
    let dir = net.root.path().join("chain/node-1");
    let mut profile: toml::Value = toml::from_str(&fs::read_to_string(dir.join("node.toml"))?)?;
    assert_eq!(profile["dbft"]["min_sync_peers"].as_integer(), Some(2));
    profile["role"] = "candidate".into();
    profile["p2p"]["listen_port"] = i64::from(net.base + 32).into();
    profile["telemetry"]["metrics"]["port"] = i64::from(net.base + 33).into();
    fs::write(dir.join("candidate.toml"), toml::to_string(&profile)?)?;
    let launch = || -> Result<ChildNode> {
        let child = isolated_command()
            .current_dir(&dir)
            .args([
                "--config",
                "candidate.toml",
                "--wallet-password-file",
                "wallet.password",
                "--no-fast-sync",
                "--stop-on-eof",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?;
        Ok(ChildNode(Some(child)))
    };

    let mut candidate = launch()?;
    let first = state(net, "validating", minimum).await?;
    assert_eq!(first["role"], "candidate");
    candidate.shutdown()?;
    let anchor: Value = serde_json::from_slice(&fs::read(dir.join("data/anchors.jsonl"))?)?;
    let address = anchor["endpoint"]
        .as_str()
        .context("one persisted anchor")?;
    assert!(
        profile["p2p"]["seed_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|seed| seed.as_str() == Some(address))
    );

    let live = net
        .ready(3, first["observed_height"].as_u64().unwrap())
        .await?;
    let checkpoint = live["common_height"].as_u64().unwrap();
    let mut candidate = launch()?;
    let resumed = state(net, "validating", checkpoint).await?;
    let height = resumed["observed_height"].as_u64().unwrap();
    assert_eq!(resumed["signing_height"], height + 1);
    assert_eq!(resumed["ready"], true);
    assert!(resumed.get("initial_sync_peers").is_none());
    assert!(resumed.get("min_sync_peers").is_none());
    let peers = net
        .rpc(1, "getconnectioncount", serde_json::json!([]))
        .await?;
    assert!(peers.as_u64().unwrap() >= 2);
    let hash = net
        .rpc(1, "getblockhash", serde_json::json!([checkpoint]))
        .await?;
    assert_eq!(hash, live["common_hash"]);
    eprintln!("restored one anchor, rejoined at {height} with {peers} peers");
    candidate.shutdown()
}

pub(super) async fn state(net: &Network, expected: &str, minimum: u64) -> Result<Value> {
    state_at(net, expected, minimum, 0).await
}

pub(super) async fn state_at(
    net: &Network,
    expected: &str,
    minimum: u64,
    slot: u16,
) -> Result<Value> {
    let mut last = Value::Null;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while tokio::time::Instant::now() < deadline {
        if let Ok(reply) = net
            .client
            .get(format!(
                "http://127.0.0.1:{}/healthz",
                net.base + 33 + 3 * slot
            ))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            let body: Value = reply.json().await?;
            last = body["role_status"].clone();
            // Standalone operator profiles must not disclose the local vote
            // progress on an unauthenticated listener.
            assert!(body.get("consensus").is_none());
            assert!(last.get("consensus").is_none());
            if last["state"] == expected
                && body["peer_count"].as_u64().unwrap_or(0) > 0
                && last["observed_height"]
                    .as_u64()
                    .is_some_and(|h| h >= minimum)
            {
                eprintln!("role {last}");
                return Ok(last);
            }
        }
        sleep(Duration::from_millis(500)).await;
    }
    bail!("role expected {expected} at or above {minimum}, observed {last}")
}
