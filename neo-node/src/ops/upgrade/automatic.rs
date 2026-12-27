//! A running, opted-in N3 child checks GitHub after normal startup. Its
//! supervisor owns a separate hand-off directory for each child. A stopped
//! check or an old process can never leave an automatic plan in the operator's
//! queue. Manual height plans take precedence, including during the drain.

mod preflight;
#[cfg(test)]
mod tests;
pub(crate) use preflight::print_compatibility;

use super::{
    DEFAULT_UPGRADE_REPO, MAX_BINARY_BYTES, MAX_METADATA_BYTES, UpgradePlan, UpgradeState,
    build_http_client, is_newer_version, lock_upgrade_dir, read_upgrade_plan, read_upgrade_state,
    release, sha256_file_hex, validate_release_tag, write_file_durable,
};
use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{info, warn};

pub(crate) const HANDOFF_ENV: &str = "NEO_AUTOUPGRADE_HANDOFF";
const HANDOFF: &str = "candidate.json";
const STATUS: &str = "autoupgrade-status.json";
pub(crate) const DELAY_ENV: &str = "NEO_AUTOUPGRADE_DELAY";
pub(crate) const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const RETRY: Duration = Duration::from_secs(15 * 60);
const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Current,
    ManualPlan,
    ManualUpgradeRequired,
    RolledBack,
    Staged,
    Failed,
    RateLimited,
}

#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct Status {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub checked_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_check_at_ms: Option<u64>,
    result: Outcome,
}

impl Status {
    pub(crate) fn summary(&self) -> String {
        format!(
            "{:?} (checked v{}, latest {}, at {} ms UTC)",
            self.result,
            self.current_version,
            self.latest_version.as_deref().unwrap_or("unknown"),
            self.checked_at_ms
        )
    }

    fn record(&self, root: &Path) -> Result<()> {
        write_file_durable(&root.join(STATUS), &serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }
}

pub(crate) fn status(dir: &Path) -> Result<Option<Status>> {
    let path = dir.join(STATUS);
    if !path.try_exists()? {
        return Ok(None);
    }
    ensure!(
        path.metadata()?.len() <= MAX_METADATA_BYTES,
        "oversized automatic update status"
    );
    Ok(Some(serde_json::from_slice(&std::fs::read(path)?)?))
}

/// Read-only preflight: missing directories can be created by a supervisor,
/// but an existing file anywhere along the path prevents a handoff.
pub(crate) fn validate_directory(dir: &Path) -> Result<()> {
    let dir = std::path::absolute(dir).context("invalid --upgrade-dir")?;
    for path in dir.ancestors() {
        match path.metadata() {
            Ok(meta) => {
                ensure!(meta.is_dir(), "--upgrade-dir must resolve to a directory");
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {}
            Err(e) => return Err(e).context("cannot inspect --upgrade-dir or its parent"),
        }
    }
    anyhow::bail!("no parent directory for --upgrade-dir")
}

/// A supervisor can continue to serve without the automatic checker when
/// it cannot provision a handoff. Keep Agent reporting and startup in sync.
pub(crate) fn worker_dir(requested: bool) -> Option<PathBuf> {
    if !requested || std::env::var_os(crate::ops::supervisor::SUPERVISED_CHILD_ENV).is_none() {
        return None;
    }
    std::env::var_os(HANDOFF_ENV).map(PathBuf::from)
}

/// Each new child gets an empty directory. The watchdog retains ownership
/// until after an acknowledged swap, or removes it on a normal shutdown.
pub(crate) fn handoff(dir: &Path) -> Result<tempfile::TempDir> {
    let directory = std::path::absolute(dir)?;
    std::fs::create_dir_all(&directory)?;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    Ok(builder.prefix(".auto-").tempdir_in(directory)?)
}

#[derive(Serialize, Deserialize)]
struct Candidate {
    plan: UpgradePlan,
    previous_sha256: String,
}

fn eligible(
    release: &release::Release,
    current: &str,
    state: &UpgradeState,
) -> Result<Option<Outcome>> {
    let tag = validate_release_tag(&release.tag_name)?;
    ensure!(
        tag == release.tag_name
            && !release.draft
            && !release.prerelease
            && release.html_url
                == format!("https://github.com/{DEFAULT_UPGRADE_REPO}/releases/tag/{tag}"),
        "expected a published stable release from the official repository"
    );
    let proposed = Version::parse(tag.strip_prefix(['v', 'V']).unwrap_or(tag))?;
    ensure!(
        proposed.pre.is_empty(),
        "automatic upgrades skip prerelease versions"
    );
    if !is_newer_version(tag, current)? {
        return Ok(Some(Outcome::Current));
    }
    let running = Version::parse(current)?;
    if proposed.major != running.major || (running.major == 0 && proposed.minor != running.minor) {
        return Ok(Some(Outcome::ManualUpgradeRequired));
    }
    if let Some(failed) = &state.last_rollback_from_version
        && matches!(
            is_newer_version(tag, super::binary_version(failed)),
            Ok(false)
        )
    {
        return Ok(Some(Outcome::RolledBack));
    }
    Ok(None)
}

impl Candidate {
    /// Called on a blocking worker only after the archive and checksum agree.
    fn prepare(
        package: release::Package,
        scratch: &Path,
        work: &Path,
        tag: String,
        active: &Path,
        args: &[std::ffi::OsString],
    ) -> Result<Self> {
        let candidate = work.join(format!("neo-node{}", std::env::consts::EXE_SUFFIX));
        package.unpack(scratch, &candidate)?;
        let sha256 = sha256_file_hex(&candidate, MAX_BINARY_BYTES)?;
        preflight::candidate(&candidate, &tag, args)?;
        ensure!(
            sha256 == sha256_file_hex(&candidate, MAX_BINARY_BYTES)?,
            "candidate changed during preflight"
        );
        let previous_sha256 = sha256_file_hex(active, MAX_BINARY_BYTES)?;
        ensure!(
            sha256 != previous_sha256,
            "candidate is identical to the running executable"
        );
        // Do not drain a serving node if this deployment cannot update its
        // executable (common with a system package or a read-only container).
        tempfile::Builder::new()
            .prefix(".neo-upgrade-test-")
            .tempfile_in(active.parent().context("missing executable parent")?)
            .context("node installation directory is not writable")?;
        Ok(Self {
            previous_sha256,
            plan: UpgradePlan {
                target_version: tag,
                binary_path: candidate,
                sha256,
                apply_at_height: None,
                staged_at_ms: neo_primitives::time_provider::unix_millis(),
                trigger_pid: Some(std::process::id()),
                source: package.url,
            },
        })
    }

    /// Recheck all mutable decisions after downloading and before shutdown.
    fn publish(self, root: &Path, work: &Path, release: &release::Release) -> Result<Outcome> {
        let _lock = lock_upgrade_dir(root)?;
        if read_upgrade_plan(root)?.is_some() {
            return Ok(Outcome::ManualPlan);
        }
        if let Some(outcome) = eligible(release, CURRENT, &read_upgrade_state(root)?)? {
            return Ok(outcome);
        }
        write_file_durable(&work.join(HANDOFF), &serde_json::to_vec(&self)?)?;
        Ok(Outcome::Staged)
    }
}

/// The caller holds the normal upgrade lock and has already excluded a
/// manually staged plan. Recheck both binaries before modifying either.
pub(super) fn checked_handoff(work: &Path, pid: u32, target: &Path) -> Result<Option<UpgradePlan>> {
    let path = work.join(HANDOFF);
    if !path.try_exists()? {
        return Ok(None);
    }
    ensure!(
        path.metadata()?.len() <= MAX_METADATA_BYTES,
        "oversized auto-upgrade handoff"
    );
    let candidate: Candidate = serde_json::from_slice(&std::fs::read(path)?)?;
    let plan = candidate.plan;
    ensure!(
        plan.trigger_pid == Some(pid) && plan.binary_path.parent() == Some(work),
        "candidate was not acknowledged by this child"
    );
    ensure!(
        sha256_file_hex(target, MAX_BINARY_BYTES)? == candidate.previous_sha256,
        "the installed binary changed during auto-upgrade"
    );
    Ok(Some(plan))
}

async fn check(root: &Path, work: &Path, latest: &mut Option<String>) -> Result<Outcome> {
    if read_upgrade_plan(root)?.is_some() {
        return Ok(Outcome::ManualPlan);
    }
    let client = build_http_client()?;
    let release = release::latest(&client, DEFAULT_UPGRADE_REPO).await?;
    let decision = eligible(&release, CURRENT, &read_upgrade_state(root)?)?;
    *latest = Some(release.tag_name.clone());
    if let Some(reason) = decision {
        return Ok(reason);
    }
    // Only attempt an unattended update on release.yml's native ABI matrix.
    if !cfg!(any(
        all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(
                all(target_os = "linux", target_env = "gnu"),
                target_os = "macos"
            )
        ),
        all(
            target_arch = "x86_64",
            target_os = "windows",
            target_env = "msvc"
        )
    )) {
        return Ok(Outcome::ManualUpgradeRequired);
    }
    let (package, integrity) = release::Package::official(&release)?;
    let tag = release.tag_name.clone();
    let scratch = tempfile::tempdir_in(work)?;
    info!(target: "neo::upgrade", %tag, "downloading stable node release");
    package
        .download(&client, scratch.path(), Some(&integrity))
        .await?;
    // Keep publishing out of the blocking task. A stop or a manual plan
    // can cancel this future while candidate preflight is still running.
    let destination = work.to_owned();
    let candidate = tokio::task::spawn_blocking(move || {
        let active = std::env::current_exe()?;
        let args = std::env::args_os().skip(1).collect::<Vec<_>>();
        Candidate::prepare(package, scratch.path(), &destination, tag, &active, &args)
    })
    .await?;
    match candidate {
        Ok(candidate) => candidate.publish(root, work, &release),
        Err(error) if error.is::<preflight::Incompatible>() => {
            warn!(target: "neo::upgrade", %error, "release requires a manual upgrade");
            Ok(Outcome::ManualUpgradeRequired)
        }
        Err(error) => Err(error),
    }
}

fn retry(error: &anyhow::Error, failures: u32) -> (Outcome, Duration) {
    let fetch = error.downcast_ref::<super::FetchError>();
    let limited = fetch.is_some_and(|e| e.status == 429 || e.status == 403 && e.retry_after > 0);
    let result = if limited {
        Outcome::RateLimited
    } else {
        Outcome::Failed
    };
    let backoff = RETRY.saturating_mul(1 << failures.min(5)).min(INTERVAL);
    let requested = fetch.map_or(0, |e| e.retry_after);
    // Avoid overflow for bogus header values. No check is more urgent
    // than the server's reset time within a full year.
    (
        result,
        backoff.max(Duration::from_secs(requested.min(365 * 86400))),
    )
}

/// Return only once this child has handed off an eligible update. Dropping
/// this future cancels a pending network request without delaying normal stop.
pub(crate) async fn wait(root: &Path, work: PathBuf, stagger: bool) {
    info!(target: "neo::upgrade", current = CURRENT, repository = DEFAULT_UPGRADE_REPO,
        "automatic upgrade checks enabled");
    if let Some(delay) = std::env::var(DELAY_ENV).ok().and_then(|s| s.parse().ok()) {
        tokio::time::sleep(INTERVAL.min(Duration::from_secs(delay))).await;
    }
    // Do not synchronize maintenance windows for signing nodes booted
    // together. Operators still coordinate quorum-sensitive deployments.
    if stagger {
        let jitter = u16::from_le_bytes(neo_primitives::random::random_array::<2>()) % 900;
        tokio::time::sleep(Duration::from_secs(30 + u64::from(jitter))).await;
    }
    let mut failures = 0u32;
    loop {
        let mut latest = None;
        let (result, delay) = match check(root, &work, &mut latest).await {
            Ok(result) => {
                failures = 0;
                (result, INTERVAL)
            }
            Err(error) => {
                let attempt = retry(&error, failures);
                failures = failures.saturating_add(1);
                warn!(target: "neo::upgrade", %error, retry_secs=attempt.1.as_secs(),
                    "automatic upgrade deferred; keeping the running node");
                attempt
            }
        };
        let now = neo_primitives::time_provider::unix_millis();
        let report = Status {
            current_version: CURRENT.into(),
            latest_version: latest,
            checked_at_ms: now,
            next_check_at_ms: (result != Outcome::Staged)
                .then(|| now.saturating_add(delay.as_secs().saturating_mul(1000))),
            result,
        };
        info!(target: "neo::upgrade", latest = ?report.latest_version, ?result,
            "automatic upgrade check finished");
        if let Err(error) = report.record(root) {
            warn!(target: "neo::upgrade", %error, "could not record automatic upgrade check");
        }
        if result == Outcome::Staged {
            return;
        }
        tokio::time::sleep(delay).await;
    }
}
