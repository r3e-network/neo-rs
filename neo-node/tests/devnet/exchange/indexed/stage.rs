//! Restore the ledger before a consensus operator provisions any signing identity.
use super::*;
use neo_storage::persistence::{
    StoreCache, StoreProvider,
    providers::{MdbxConfig, MdbxStoreProvider},
    storage::StorageConfig,
};
use std::fs;

// Check the durable checkpoint with no service, wallet or peer running on the
// target. Drop every reader before the next invocation opens the same store.
fn installed_history(path: &Path, network: u32) -> Result<Value> {
    let config = StorageConfig {
        path: path.to_path_buf(),
        read_only: true,
        ..Default::default()
    };
    let store = MdbxStoreProvider::new(MdbxConfig::from_storage_config(config)).get_store("")?;
    let cache = StoreCache::new_from_snapshot(store.try_snapshot()?);
    let tip = neo_execution::LedgerContract::new().current_index(&cache)?;
    let installed = SnapshotHistory::read_bound(&cache, network, tip)
        .map_err(anyhow::Error::msg)?
        .context("missing staged NCSP checkpoint")?;
    assert_eq!(tip, installed.height);
    Ok(serde_json::to_value(installed)?)
}

pub(super) async fn consensus(
    net: &Network,
    package: &Path,
    policy: &Path,
    history: &SnapshotHistory,
    report: &Value,
    public: &str,
) -> Result<()> {
    // Keep index trust in TOML. Both paths read the same keyless profile and
    // override its default data directory with the same explicit target.
    let mut check = member::command_at(net, "consensus", None, "trust_indexes=true", 0)?;
    let dir = check
        .get_current_dir()
        .context("consensus profile")?
        .to_owned();
    let profile = fs::read(dir.join("node.toml"))?;
    let storage = dir.join("staged");
    check
        .args(["--role", "consensus", "--check-config", "--storage"])
        .arg(&storage);
    reject(check, "requires --wallet").await?;
    ensure!(!storage.try_exists()?);

    let stage_in = |work: &Path, pin: &str, policy_path: Option<&Path>| {
        let mut cmd = isolated_command();
        cmd.current_dir(work)
            .args(["ncsp", "stage", "--package"])
            .arg(package)
            .args(["--role", "consensus", "--config", "node.toml", "--storage"])
            .arg(work.join("staged"))
            .args(["--ncsp-package-sha256", pin]);
        if let Some(policy_path) = policy_path {
            cmd.args([
                "--trusted-state-root",
                &format!("{}:{}", history.height, history.state_root),
                "--ncsp-policy",
            ])
            .arg(policy_path);
        } else {
            // A stale pin for another node in the same terminal is not part
            // of this explicitly selected, witnessed receiver profile.
            cmd.env("NEO_TRUSTED_STATE_ROOT", format!("0:0x{}", "ab".repeat(32)));
        }
        set_reference(&mut cmd, net, public);
        cmd
    };
    let stage = |pin: &str, policy_path: Option<&Path>| stage_in(&dir, pin, policy_path);

    // The CLI and the policy agree on the wrong pin. Only checking the
    // signed package bytes can detect the discrepancy.
    let pin = report["package_sha256"]
        .as_str()
        .context("missing file pin")?;
    let wrong = "ab".repeat(32);
    assert_ne!(pin, wrong);
    let mut mismatch: Value = serde_json::from_slice(&fs::read(policy)?)?;
    mismatch["package_sha256"] = json!(wrong);
    let bad_policy = net.root.path().join("wrong-package-policy.json");
    fs::write(&bad_policy, serde_json::to_vec(&mismatch)?)?;
    reject(
        stage(&wrong, Some(&bad_policy)),
        "package SHA-256 does not match the required file",
    )
    .await?;
    ensure!(
        !storage.try_exists()?,
        "bad file pin created a staging directory"
    );

    // Keep the actual private chain and signed archive. The archive includes
    // receipts, but this consensus receiver does not mount ApplicationLogs.
    ensure!(history.application_logs.is_some());
    let next = history.height.checked_add(1).context("no next block")?;
    let base = std::str::from_utf8(&profile)?;
    for (field, from) in [
        ("transactions_from", next),
        ("application_logs_from", history.height),
    ] {
        let case = tempfile::tempdir_in(net.root.path())?;
        let work = case.path();
        fs::write(
            work.join("node.toml"),
            format!(
                "{base}\n[fast_sync.require_history]\n{field}={from}\n\
                 [application_logs]\nenabled=false\n"
            ),
        )?;
        reject(stage_in(work, pin, Some(policy)), field).await?;
        for name in ["staged", "data"] {
            ensure!(
                !work.join(name).try_exists()?,
                "{field} rejection created {name}"
            );
        }
    }

    // Simulate a separate live process holding the target, before the
    // competing restore has even opened MDBX. The file stays on disk.
    fs::create_dir(&storage)?;
    let owner = fs::File::create_new(storage.join(".neo-rs-writer.lock"))?;
    owner.try_lock()?;
    reject(stage(pin, None), "database is already in use").await?;
    reject(stage(pin, Some(policy)), "database is already in use").await?;
    ensure!(
        !storage.join("mdbx.dat").exists(),
        "busy database was initialized"
    );
    drop(owner);

    let bytes = maintenance(stage(pin, Some(policy)), "keyless consensus staging").await?;
    assert_eq!(std::str::from_utf8(&bytes)?.lines().count(), 1);
    let result: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(result["schema"], "neo-rs.ncsp.stage.v1");
    assert_eq!(result["role"], "consensus");
    assert_eq!(result["network"], net.magic);
    assert_eq!(result["height"], history.height);
    assert_eq!(result["signing_started"], false);
    assert_eq!(result["listeners_started"], false);
    let installed = installed_history(&storage, net.magic)?;
    assert_eq!(result["history"], installed);
    check_policy_history(&installed, history, report);

    reject(stage(pin, Some(policy)), "requires an empty primary store").await?;
    assert_eq!(installed_history(&storage, net.magic)?, installed);
    assert_eq!(fs::read(dir.join("node.toml"))?, profile);
    for name in ["data", "identity.json", "identity.password", "wallet.json"] {
        ensure!(
            !dir.join(name).try_exists()?,
            "stage unexpectedly created {name}"
        );
    }
    Ok(())
}
