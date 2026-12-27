//! Self-upgrade manager (`neo-node upgrade`) and Cosmovisor-style staged swap state.
//!
//! Provides zero-touch release checking, SHA-256 verified binary staging,
//! pre-swap `--version` / `--check-config` preflight validation, atomic
//! inode-swap installation (avoiding `ETXTBSY` on live Linux nodes),
//! height-scheduled upgrade triggers, and verified instant rollback.

use crate::cli::UpgradeCommand;
use crate::ops::schema_version::{SCHEMA_METADATA_FILE, STORAGE_SCHEMA_VERSION, SchemaMetadata};
use anyhow::{Context, Result, bail};
use neo_primitives::durable_fs::{replace_file_durable, sync_parent_directory, write_file_durable};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(crate) mod automatic;
mod recovery;
mod release;
pub(super) use recovery::RecoveryImage;
use recovery::{Change, install_and_record};

/// Default GitHub repository queried by `neo-node upgrade check/stage`.
pub(crate) const DEFAULT_UPGRADE_REPO: &str = "r3e-network/neo-rs";
/// Staged upgrade plan read by both `neo-node upgrade apply` and `--supervise`.
pub(crate) const UPGRADE_PLAN_FILE: &str = "upgrade-plan.json";
/// Durable state tracking active binary, previous rollback binary, and audit history.
pub(crate) const UPGRADE_STATE_FILE: &str = "upgrade-state.json";
/// Upper bound for release JSON / state metadata files.
const MAX_METADATA_BYTES: u64 = 1024 * 1024;
/// Upper bound for downloaded release archives or binaries (256 MiB).
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum preflight `--version` / `--check-config` execution time before killing candidate.
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(15);
/// Number of historical rollback binary backups retained in `<upgrade-dir>/backups/`.
const MAX_UPGRADE_BACKUPS: usize = 5;

/// Validates a GitHub `owner/repo` slug against URL/path injection.
pub(crate) fn validate_github_repo(repo: &str) -> Result<&str> {
    let trimmed = repo.trim();
    let Some((owner, name)) = trimmed.split_once('/') else {
        bail!("invalid GitHub repository '{repo}' (expected 'owner/repo')");
    };
    let valid_part = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s != "."
            && s != ".."
            && !s.contains("..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_part(owner) || !valid_part(name) {
        bail!("invalid GitHub repository '{repo}' (contains disallowed characters)");
    }
    Ok(trimmed)
}

/// Validates a GitHub release tag (`v1.2.3`, `1.2.3-rc.1`) against path traversal.
pub(crate) fn validate_release_tag(tag: &str) -> Result<&str> {
    let trimmed = tag.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
    {
        bail!("invalid release tag '{tag}'");
    }
    Ok(trimmed)
}

/// Returns `true` when `url` is HTTPS targeting a trusted GitHub release host.
#[must_use]
pub(crate) fn is_trusted_github_url(url: &url::Url) -> bool {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com"
            | "api.github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "codeload.github.com"
    )
}

/// Staged upgrade plan persisted atomically in `<upgrade-dir>/upgrade-plan.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UpgradePlan {
    pub(crate) target_version: String,
    pub(crate) binary_path: PathBuf,
    pub(crate) sha256: String,
    /// When `Some(height)`, a running supervised node automatically drains and
    /// swaps to the staged binary as soon as committed height reaches `height`.
    /// When `None`, the supervised node drains and swaps immediately.
    pub(crate) apply_at_height: Option<u32>,
    pub(crate) staged_at_ms: u64,
    /// Set by the supervised child that verified this exact plan and began
    /// draining. Staging a replacement always clears the acknowledgement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger_pid: Option<u32>,
    #[serde(default)]
    pub(crate) source: String,
}

/// Persistent audit and rollback metadata in `<upgrade-dir>/upgrade-state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UpgradeState {
    pub(crate) active_version: Option<String>,
    pub(crate) active_binary: Option<PathBuf>,
    pub(crate) active_sha256: Option<String>,
    pub(crate) previous_version: Option<String>,
    pub(crate) previous_binary: Option<PathBuf>,
    pub(crate) previous_sha256: Option<String>,
    pub(crate) last_upgraded_at_ms: Option<u64>,
    pub(crate) last_rollback_at_ms: Option<u64>,
    pub(crate) last_rollback_reason: Option<String>,
    /// A rolled-back release must not immediately be offered again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_rollback_from_version: Option<String>,
}

/// Resolves the managed upgrade directory (`explicit` > `NEO_UPGRADE_DIR` >
/// `<storage>/upgrades` > `$HOME/.neo-node/upgrades`).
#[must_use]
pub(crate) fn resolve_upgrade_dir(explicit: Option<&Path>, storage_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir.to_path_buf();
    }
    if let Ok(env_dir) = std::env::var("NEO_UPGRADE_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(storage) = storage_dir {
        return storage.join("upgrades");
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home).join(".neo-node").join("upgrades");
    }
    PathBuf::from(".neo-node-upgrades")
}

/// Historical local plans stored the full output of `neo-node --version`.
fn binary_version(report: &str) -> &str {
    report.strip_prefix("neo-node ").unwrap_or(report)
}

/// Compares release tags by SemVer precedence, ignoring build metadata.
fn is_newer_version(candidate: &str, current: &str) -> Result<bool> {
    fn parse(raw: &str) -> Result<semver::Version> {
        let tag = raw.trim();
        semver::Version::parse(tag.strip_prefix(['v', 'V']).unwrap_or(tag))
            .with_context(|| format!("invalid SemVer release tag '{raw}'"))
    }
    Ok(parse(candidate)?.cmp_precedence(&parse(current)?).is_gt())
}

/// Computes lowercase hex SHA-256 of a file using streaming reads bounded by `max_bytes`.
pub(crate) fn sha256_file_hex(path: &Path, max_bytes: u64) -> Result<String> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("failed to open '{}' for SHA-256 hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("failed to read '{}' for SHA-256 hashing", path.display()))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            bail!(
                "file '{}' exceeds maximum permitted size of {max_bytes} bytes",
                path.display()
            );
        }
        hasher.update(&buf[..n]);
    }
    Ok(neo_cryptography::Hex::encode(hasher.finalize()))
}

/// Reads `upgrade-plan.json` from `upgrade_dir`, returning `Ok(None)` when absent.
pub(crate) fn read_upgrade_plan(upgrade_dir: &Path) -> Result<Option<UpgradePlan>> {
    let path = upgrade_dir.join(UPGRADE_PLAN_FILE);
    if !path.try_exists()? {
        return Ok(None);
    }
    let meta =
        std::fs::metadata(&path).with_context(|| format!("failed to stat '{}'", path.display()))?;
    if meta.len() > MAX_METADATA_BYTES {
        bail!(
            "upgrade plan '{}' exceeds {MAX_METADATA_BYTES} bytes",
            path.display()
        );
    }
    let raw =
        std::fs::read(&path).with_context(|| format!("failed to read '{}'", path.display()))?;
    let plan: UpgradePlan = serde_json::from_slice(&raw)
        .with_context(|| format!("invalid JSON in '{}'", path.display()))?;
    Ok(Some(plan))
}

/// Serialize the CLI and supervisor across the plan check, binary swap and
/// state publication. Candidate download, preflight and draining run outside.
fn lock_upgrade_dir(dir: &Path) -> Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    let lock = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("upgrade.lock"))?;
    lock.lock().context("lock upgrade directory")?;
    Ok(lock)
}

fn write_upgrade_plan(upgrade_dir: &Path, plan: &UpgradePlan) -> Result<()> {
    let _lock = lock_upgrade_dir(upgrade_dir)?;
    write_plan_locked(upgrade_dir, plan)
}

fn write_plan_locked(upgrade_dir: &Path, plan: &UpgradePlan) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(plan)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_METADATA_BYTES {
        bail!("upgrade plan exceeds {MAX_METADATA_BYTES} bytes");
    }
    write_file_durable(&upgrade_dir.join(UPGRADE_PLAN_FILE), &bytes)?;
    Ok(())
}

/// Removes `upgrade-plan.json` if present.
fn clear_upgrade_plan(upgrade_dir: &Path) {
    let _ = std::fs::remove_file(upgrade_dir.join(UPGRADE_PLAN_FILE));
}

/// Reads `upgrade-state.json`, returning default empty state when absent.
pub(crate) fn read_upgrade_state(upgrade_dir: &Path) -> Result<UpgradeState> {
    let path = upgrade_dir.join(UPGRADE_STATE_FILE);
    if !path.try_exists()? {
        return Ok(UpgradeState::default());
    }
    let meta =
        std::fs::metadata(&path).with_context(|| format!("failed to stat '{}'", path.display()))?;
    if meta.len() > MAX_METADATA_BYTES {
        bail!(
            "upgrade state '{}' exceeds {MAX_METADATA_BYTES} bytes",
            path.display()
        );
    }
    let raw =
        std::fs::read(&path).with_context(|| format!("failed to read '{}'", path.display()))?;
    let state: UpgradeState = serde_json::from_slice(&raw)
        .with_context(|| format!("invalid JSON in '{}'", path.display()))?;
    Ok(state)
}

/// Returns `true` when `plan` should trigger a live graceful swap at `current_height`.
#[must_use]
pub(crate) fn should_trigger_plan_at_height(plan: &UpgradePlan, current_height: u32) -> bool {
    match plan.apply_at_height {
        None => true,
        Some(target_height) => current_height >= target_height,
    }
}

/// Verifies `plan.binary_path` exists and matches `plan.sha256` (fail-closed).
pub(crate) fn verify_staged_plan(plan: &UpgradePlan) -> Result<()> {
    if !plan.binary_path.is_file() {
        bail!(
            "staged upgrade binary '{}' does not exist",
            plan.binary_path.display()
        );
    }
    let expected = plan.sha256.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("upgrade plan contains malformed sha256 '{}'", plan.sha256);
    }
    let actual = sha256_file_hex(&plan.binary_path, MAX_BINARY_BYTES)?;
    if actual != expected {
        bail!(
            "staged upgrade binary SHA-256 mismatch for '{}': expected {expected}, got {actual}",
            plan.binary_path.display()
        );
    }
    Ok(())
}

/// Atomically replaces `target` with `source` via a sibling temporary file so
/// running Linux/macOS daemons never hit `ETXTBSY` ("Text file busy").
pub(crate) fn atomic_replace_binary(source: &Path, target: &Path) -> Result<()> {
    replace_checked(source, target, None, None)
}

/// Verify the copy that will actually be renamed. A manually staged file
/// can be replaced between plan verification and the final installation.
fn replace_checked(
    source: &Path,
    target: &Path,
    sha256: Option<&str>,
    managed_dir: Option<&Path>,
) -> Result<()> {
    let tmp = stage_binary(source, target, sha256)?;
    publish_binary(&tmp, target, managed_dir)
}

fn stage_binary(source: &Path, target: &Path, sha256: Option<&str>) -> Result<tempfile::TempPath> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create install dir '{}'", parent.display()))?;
    if target.try_exists()? && !target.is_file() {
        bail!(
            "install target '{}' is not a regular file",
            target.display()
        );
    }
    let source_file = std::fs::File::open(source)
        .with_context(|| format!("failed to open source binary '{}'", source.display()))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".neo-node-upgrade-")
        .tempfile_in(parent)?;
    let copied = std::io::copy(&mut source_file.take(MAX_BINARY_BYTES + 1), &mut tmp)?;
    if copied > MAX_BINARY_BYTES {
        bail!(
            "binary '{}' exceeds {MAX_BINARY_BYTES} bytes",
            source.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    tmp.as_file().sync_all()?;
    if let Some(expected) = sha256
        && !sha256_file_hex(tmp.path(), MAX_BINARY_BYTES)?.eq_ignore_ascii_case(expected.trim())
    {
        bail!("installation copy differs from the verified binary");
    }
    Ok(tmp.into_temp_path())
}

/// Publish only a prepared file on the installation filesystem.
fn publish_binary(tmp: &Path, target: &Path, _managed_dir: Option<&Path>) -> Result<()> {
    let result = replace_file_durable(tmp, target);

    #[cfg(windows)]
    if result
        .as_ref()
        .is_err_and(|e| matches!(e.raw_os_error(), Some(5 | 32 | 33)))
        && target.is_file()
    {
        // Windows can refuse to replace a running executable. Move only a
        // regular file aside and restore it if the second rename fails.
        let displaced = tmp.with_extension("old");
        std::fs::rename(target, &displaced).context("displace running binary")?;
        if let Err(error) = replace_file_durable(tmp, target) {
            std::fs::rename(&displaced, target).with_context(|| {
                format!(
                    "restore '{}' after failed install: {error}",
                    displaced.display()
                )
            })?;
            return Err(error).context("replace running binary");
        }
        if std::fs::remove_file(&displaced).is_err() && displaced.is_file() {
            // Windows can keep the old supervisor image mapped for the
            // lifetime of this service. Move it into managed retention on
            // the same volume instead of accumulating sibling .old files.
            let archived = _managed_dir
                .and_then(|dir| next_backup_path(dir).ok())
                .is_some_and(|dst| std::fs::rename(&displaced, dst).is_ok());
            if !archived {
                tracing::warn!(target: "neo::upgrade", file=%displaced.display(),
                    "old image still in use; remove after stopping the supervisor");
            }
        }
        return Ok(());
    }
    result.with_context(|| format!("publish replacement for '{}'", target.display()))
}

fn read_bounded_pipe(
    pipe: Option<impl std::io::Read + Send + 'static>,
) -> std::thread::JoinHandle<Vec<u8>> {
    const MAX_PREFLIGHT_OUTPUT_BYTES: u64 = 1024 * 1024;
    std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(p) = pipe {
            let mut limited = p.take(MAX_PREFLIGHT_OUTPUT_BYTES);
            let _ = limited.read_to_end(&mut out);
        }
        out
    })
}

fn run_bounded_command(binary: &Path, args: &[&std::ffi::OsStr]) -> Result<std::process::Output> {
    let mut child = Command::new(binary)
        .args(args)
        // A candidate is not the serving process and must not send readiness
        // notifications or inherit the supervised child's handoff directory.
        .env_remove("NOTIFY_SOCKET")
        .env_remove("WATCHDOG_PID")
        .env_remove("WATCHDOG_USEC")
        .env_remove(automatic::HANDOFF_ENV)
        .env_remove(automatic::DELAY_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn staged binary '{}'", binary.display()))?;
    // Drain stdout and stderr concurrently on bounded reader threads so verbose
    // preflight output can never fill the OS pipe buffer and deadlock the child.
    let stdout_reader = read_bounded_pipe(child.stdout.take());
    let stderr_reader = read_bounded_pipe(child.stderr.take());
    let deadline = std::time::Instant::now() + PREFLIGHT_TIMEOUT;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                bail!(
                    "staged binary '{}' timed out after {}s during preflight",
                    binary.display(),
                    PREFLIGHT_TIMEOUT.as_secs()
                );
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// A remote package must identify the selected release. Local builds may
/// retain an operator-supplied label and are checked separately by digest.
fn released_version<'a>(tag: &'a str, report: &str) -> Result<&'a str> {
    let expected = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    if expected.is_empty() || report.trim() != format!("neo-node {expected}") {
        bail!("downloaded neo-node version does not match the release tag");
    }
    Ok(expected)
}

/// Runs preflight smoke verification on a candidate binary (`--version`, plus
/// optional `--config <cfg> --check-config`) before touching any live process.
fn preflight_candidate_binary(
    binary: &Path,
    config: Option<&Path>,
    release_tag: Option<&str>,
) -> Result<String> {
    let ver_out = run_bounded_command(binary, &[std::ffi::OsStr::new("--version")])?;
    if !ver_out.status.success() {
        bail!(
            "staged binary '{}' --version exited with status {}: {}",
            binary.display(),
            ver_out.status,
            String::from_utf8_lossy(&ver_out.stderr).trim()
        );
    }
    let version_line = String::from_utf8_lossy(&ver_out.stdout).trim().to_string();
    if version_line.is_empty() {
        bail!(
            "staged binary '{}' printed empty --version output",
            binary.display()
        );
    }

    if let Some(tag) = release_tag {
        released_version(tag, &version_line)?;
    }
    if let Some(cfg) = config {
        let check_out = run_bounded_command(
            binary,
            &[
                std::ffi::OsStr::new("--config"),
                cfg.as_os_str(),
                std::ffi::OsStr::new("--check-config"),
            ],
        )?;
        if !check_out.status.success() {
            bail!(
                "staged binary '{}' failed --check-config against '{}': {}",
                binary.display(),
                cfg.display(),
                String::from_utf8_lossy(&check_out.stderr).trim()
            );
        }
    }

    Ok(version_line)
}

fn host_release_target() -> Result<(&'static str, &'static str, &'static str)> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => bail!("unsupported CPU architecture for prebuilt upgrades: {other}"),
    };
    match (std::env::consts::OS, arch) {
        ("linux", "x86_64") => Ok(("x86_64-unknown-linux-gnu", "tar.gz", "")),
        ("linux", "aarch64") => Ok(("aarch64-unknown-linux-gnu", "tar.gz", "")),
        ("macos", "x86_64") => Ok(("x86_64-apple-darwin", "tar.gz", "")),
        ("macos", "aarch64") => Ok(("aarch64-apple-darwin", "tar.gz", "")),
        ("windows", "x86_64") => Ok(("x86_64-pc-windows-msvc", "zip", ".exe")),
        ("windows", "aarch64") => Ok(("aarch64-pc-windows-msvc", "zip", ".exe")),
        (os, arch) => bail!("unsupported platform for prebuilt upgrades: {os}/{arch}"),
    }
}

fn build_http_client() -> Result<reqwest::Client> {
    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("too many upgrade HTTP redirects")
        } else if !is_trusted_github_url(attempt.url()) {
            attempt.error("upgrade redirect targeted untrusted or non-HTTPS host")
        } else {
            attempt.follow()
        }
    });
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(15))
        .redirect(redirect_policy)
        .user_agent(format!("neo-node/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .context("failed to build HTTP client for upgrade manager")
}

#[derive(Debug, thiserror::Error)]
#[error("GitHub returned HTTP {status} (retry after at least {retry_after}s)")]
struct FetchError {
    status: reqwest::StatusCode,
    retry_after: u64,
}

fn retry_after(headers: &reqwest::header::HeaderMap, now_secs: u64) -> u64 {
    let number = |key: &str| headers.get(key)?.to_str().ok()?.parse::<u64>().ok();
    let reset = if number("x-ratelimit-remaining") == Some(0) {
        number("x-ratelimit-reset")
            .map_or(0, |epoch| epoch.saturating_sub(now_secs).saturating_add(1))
    } else {
        0
    };
    reset.max(number("retry-after").unwrap_or_default())
}

async fn fetch_release(client: &reqwest::Client, url: &str) -> Result<reqwest::Response> {
    let parsed = url::Url::parse(url).context("invalid release URL")?;
    if !is_trusted_github_url(&parsed) {
        bail!("refusing untrusted or non-HTTPS release URL");
    }
    let response = client
        .get(parsed)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("fetch GitHub release")?;
    if !response.status().is_success() {
        return Err(FetchError {
            status: response.status(),
            retry_after: retry_after(
                response.headers(),
                neo_primitives::time_provider::unix_millis() / 1000,
            ),
        }
        .into());
    }
    Ok(response)
}

async fn fetch_bounded_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    let mut resp = fetch_release(client, url).await?;
    if resp.content_length().is_some_and(|len| len > max_bytes) {
        bail!("response from '{url}' exceeds maximum permitted size ({max_bytes} bytes)");
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("read release metadata")?
    {
        if (out.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
            bail!("response from '{url}' exceeds maximum permitted size ({max_bytes} bytes)");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn read_storage_schema(storage_dir: Option<&Path>) -> Option<SchemaMetadata> {
    let path = storage_dir?.join(SCHEMA_METADATA_FILE);
    let raw = std::fs::read(path).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn extract_binary_from_zip(
    archive_path: &Path,
    pkg_name: &str,
    bin_name: &str,
    dest_path: &Path,
) -> Result<()> {
    let file = std::fs::File::open(archive_path)?;
    let mut zip = zip::ZipArchive::new(file).context("failed to open release zip archive")?;
    let member = format!("{pkg_name}/{bin_name}");
    let mut found = None;
    for idx in 0..zip.len() {
        let entry = zip.by_index(idx)?;
        if entry.name()?.replace('\\', "/") != member {
            continue;
        }
        if found.is_some()
            || !entry.is_file()
            || entry.is_symlink()
            || !(1..=MAX_BINARY_BYTES).contains(&entry.size())
        {
            bail!("unexpected or duplicate ZIP member '{member}'");
        }
        found = Some(idx);
    }
    let index = found.with_context(|| format!("release ZIP does not contain '{member}'"))?;
    let entry = zip.by_index(index)?;
    let size = entry.size();
    let mut out = std::fs::File::create(dest_path)?;
    let written = std::io::copy(&mut entry.take(size + 1), &mut out)?;
    if written != size {
        bail!("incorrect size for ZIP member '{member}'");
    }
    out.sync_all()?;
    Ok(())
}

fn extract_binary_from_targz(
    archive_path: &Path,
    pkg_name: &str,
    bin_name: &str,
    dest_path: &Path,
) -> Result<()> {
    // Stream the expected member directly from `tar -xzOf` into a size-capped
    // writer so gzip-bombs cannot exhaust disk space before the size limit runs
    // and no temporary extraction directory can leak on error.
    let member = format!("{pkg_name}/{bin_name}");
    let mut out_file = std::fs::File::create(dest_path)
        .with_context(|| format!("failed to create '{}'", dest_path.display()))?;
    let mut child = Command::new("tar")
        .arg("-xzOf")
        .arg(archive_path)
        .arg("--")
        .arg(&member)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("failed to execute `tar` to extract release archive")?;
    let stdout = child
        .stdout
        .take()
        .context("`tar -xzOf` missing stdout pipe")?;
    let stderr_reader = read_bounded_pipe(child.stderr.take());
    let mut limited = stdout.take(MAX_BINARY_BYTES + 1);
    let copied = std::io::copy(&mut limited, &mut out_file);
    drop(out_file);
    // Closing stdout lets tar see a broken pipe if the destination filled
    // up. Waiting with an open, unread pipe would stall the upgrade worker.
    drop(limited);
    if copied.is_err() {
        let _ = child.kill();
    }
    if let Ok(bytes) = copied
        && bytes > MAX_BINARY_BYTES
    {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stderr_reader.join();
        let _ = std::fs::remove_file(dest_path);
        bail!("extracted binary exceeds {MAX_BINARY_BYTES} bytes");
    }
    let status = child.wait()?;
    let stderr = stderr_reader.join().unwrap_or_default();
    let bytes = match copied {
        Ok(n) => n,
        Err(err) => {
            let _ = std::fs::remove_file(dest_path);
            return Err(err).context("failed streaming extracted binary from `tar`");
        }
    };
    if !status.success() || bytes == 0 {
        let _ = std::fs::remove_file(dest_path);
        bail!(
            "`tar -xzOf` failed for '{member}' (status {status}): {}",
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    Ok(())
}

/// Executes `neo-node upgrade <check|stage|apply|rollback|status>`.
pub(crate) fn run_upgrade_command(command: &UpgradeCommand) -> Result<()> {
    match command {
        UpgradeCommand::Check {
            repo,
            storage,
            json,
        } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let client = build_http_client()?;
            let repo = validate_github_repo(repo)?;
            let release = rt.block_on(release::latest(&client, repo))?;
            let (latest_tag, release_url) = (release.tag_name, release.html_url);
            let current = env!("CARGO_PKG_VERSION");
            let update_available = is_newer_version(&latest_tag, current)?;
            let schema = read_storage_schema(storage.as_deref());
            if *json {
                let payload = serde_json::json!({
                    "current_version": current,
                    "latest_version": latest_tag,
                    "update_available": update_available,
                    "release_url": release_url,
                    "storage_schema_supported": STORAGE_SCHEMA_VERSION,
                    "storage_schema_on_disk": schema.as_ref().map(|s| s.schema_version),
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("Current version : v{current}");
                println!("Latest release  : {latest_tag}");
                if update_available {
                    println!("Status          : UPDATE AVAILABLE ({release_url})");
                    println!(
                        "Next step       : neo-node upgrade stage --repo={repo} --version {latest_tag}"
                    );
                } else {
                    println!("Status          : up to date");
                }
                if let Some(meta) = schema {
                    println!(
                        "Storage schema  : v{} ({}, supported v{STORAGE_SCHEMA_VERSION})",
                        meta.schema_version, meta.backend
                    );
                }
            }
            Ok(())
        }
        UpgradeCommand::Stage {
            version,
            binary,
            sha256,
            apply_at_height,
            config,
            upgrade_dir,
            repo,
        } => {
            let dir = resolve_upgrade_dir(upgrade_dir.as_deref(), None);
            let staged_dir = std::path::absolute(dir.join("staged"))?;
            std::fs::create_dir_all(&staged_dir)?;
            // A failed or interrupted preflight must leave the published plan usable.
            let scratch = tempfile::tempdir_in(&staged_dir)?;
            let bin_ext = std::env::consts::EXE_SUFFIX;
            let candidate = scratch.path().join(format!("neo-node{bin_ext}"));

            let (target_version, source_label, expected_sha256) = if let Some(local_bin) = binary {
                if !local_bin.is_file() {
                    bail!("local binary '{}' does not exist", local_bin.display());
                }
                atomic_replace_binary(local_bin, &candidate)?;
                let actual = sha256_file_hex(&candidate, MAX_BINARY_BYTES)?;
                if let Some(expected) = sha256 {
                    let norm = expected.trim().to_ascii_lowercase();
                    if actual != norm {
                        bail!("local binary SHA-256 mismatch: expected {norm}, got {actual}");
                    }
                }
                let ver = version.clone().unwrap_or_else(|| "local".to_string());
                (ver, format!("local:{}", local_bin.display()), actual)
            } else {
                let repo = validate_github_repo(repo)?;
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let client = build_http_client()?;
                let tag = match version.as_deref() {
                    None | Some("latest" | "") => {
                        rt.block_on(release::latest(&client, repo))?.tag_name
                    }
                    Some(v) if v.starts_with(['v', 'V']) => v.to_string(),
                    Some(v) => format!("v{v}"),
                };
                let package = release::Package::new(repo, &tag)?;
                rt.block_on(package.download(&client, scratch.path(), None))?;
                package.unpack(scratch.path(), &candidate)?;
                (
                    tag,
                    package.url,
                    sha256_file_hex(&candidate, MAX_BINARY_BYTES)?,
                )
            };

            let reported_version = preflight_candidate_binary(
                &candidate,
                config.as_deref(),
                binary.is_none().then_some(target_version.as_str()),
            )?;
            let bin_sha256 = sha256_file_hex(&candidate, MAX_BINARY_BYTES)?;
            if bin_sha256 != expected_sha256 {
                bail!("staged candidate changed during preflight");
            }
            let staged_bin = staged_dir.join(format!("neo-node-{bin_sha256}{bin_ext}"));
            std::fs::rename(&candidate, &staged_bin)
                .with_context(|| format!("publish staged binary '{}'", staged_bin.display()))?;
            sync_parent_directory(&staged_bin)?;
            let plan = UpgradePlan {
                target_version: if target_version == "local" {
                    binary_version(&reported_version).to_owned()
                } else {
                    target_version
                },
                binary_path: staged_bin.clone(),
                sha256: bin_sha256.clone(),
                apply_at_height: *apply_at_height,
                staged_at_ms: neo_primitives::time_provider::unix_millis(),
                trigger_pid: None,
                source: source_label,
            };
            write_upgrade_plan(&dir, &plan)?;
            println!("Staged upgrade successfully:");
            println!("  Version  : {}", plan.target_version);
            println!("  Preflight: {reported_version}");
            println!("  Binary   : {}", staged_bin.display());
            println!("  SHA-256  : {bin_sha256}");
            match plan.apply_at_height {
                Some(h) => {
                    println!("  Trigger  : automatic swap at block height {h} (under --supervise)");
                }
                None => {
                    println!(
                        "  Trigger  : immediate swap under --supervise, or use 'neo-node upgrade apply' with the same --upgrade-dir"
                    );
                }
            }
            Ok(())
        }
        UpgradeCommand::Apply {
            upgrade_dir,
            install_path,
        } => {
            let dir = resolve_upgrade_dir(upgrade_dir.as_deref(), None);
            let plan = read_upgrade_plan(&dir)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "no staged upgrade plan found in '{}'; run `neo-node upgrade stage` first",
                    dir.display()
                )
            })?;
            let target = match install_path {
                Some(path) => path.clone(),
                None => std::env::current_exe()
                    .context("failed to resolve current neo-node install path")?,
            };
            let state = apply_verified_plan(&dir, &plan, &target)?;
            println!("Upgrade applied atomically:");
            println!("  Target   : {}", target.display());
            println!(
                "  Version  : {}",
                state.active_version.as_deref().unwrap_or("unknown")
            );
            if let Some(prev) = state.previous_binary.as_ref() {
                println!(
                    "  Backup   : {}\nTo roll back, use 'neo-node upgrade rollback' with the same --upgrade-dir and --install-path.",
                    prev.display()
                );
            }
            println!(
                "Restart the service for this installation and verify its health and block height."
            );
            Ok(())
        }
        UpgradeCommand::Rollback {
            upgrade_dir,
            install_path,
        } => {
            let dir = resolve_upgrade_dir(upgrade_dir.as_deref(), None);
            let target = match install_path {
                Some(path) => path.clone(),
                None => std::env::current_exe()
                    .context("failed to resolve current neo-node install path")?,
            };
            let restored = rollback_to_previous(&dir, &target, "manual operator rollback")?;
            println!("Rollback completed atomically:");
            println!("  Target   : {}", target.display());
            println!(
                "  Restored : {}",
                restored.active_version.as_deref().unwrap_or("previous")
            );
            Ok(())
        }
        UpgradeCommand::Status {
            upgrade_dir,
            storage,
            json,
        } => {
            let dir = resolve_upgrade_dir(upgrade_dir.as_deref(), None);
            let plan = read_upgrade_plan(&dir)?;
            let state = read_upgrade_state(&dir)?;
            let schema = read_storage_schema(storage.as_deref());
            let current_exe = std::env::current_exe().ok();
            let last_check = automatic::status(&dir)?;
            if *json {
                let payload = serde_json::json!({
                    "current_version": env!("CARGO_PKG_VERSION"),
                    "current_exe": current_exe,
                    "upgrade_dir": dir,
                    "storage_schema_supported": STORAGE_SCHEMA_VERSION,
                    "storage_schema_on_disk": schema,
                    "staged_plan": plan,
                    "autoupgrade": last_check,
                    "state": state,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("Current version : v{}", env!("CARGO_PKG_VERSION"));
                if let Some(exe) = current_exe {
                    println!("Executable      : {}", exe.display());
                }
                println!("Upgrade dir     : {}", dir.display());
                if let Some(meta) = schema {
                    println!(
                        "Storage schema  : v{} ({})",
                        meta.schema_version, meta.backend
                    );
                }
                if let Some(check) = last_check {
                    println!("Last auto check : {}", check.summary());
                }
                match plan {
                    Some(p) => {
                        println!(
                            "Staged upgrade  : {} (height={:?}, sha256={})",
                            p.target_version, p.apply_at_height, p.sha256
                        );
                    }
                    None => println!("Staged upgrade  : none"),
                }
                if let Some(prev) = state.previous_binary {
                    println!(
                        "Rollback backup : {} ({})",
                        prev.display(),
                        state.previous_version.as_deref().unwrap_or("unknown")
                    );
                }
                if let Some(reason) = state.last_rollback_reason {
                    println!("Last rollback   : {reason}");
                }
            }
            Ok(())
        }
    }
}

/// A plan can be replaced between the child's checksum check and shutdown.
pub(crate) fn record_upgrade_trigger(dir: &Path, checked: &UpgradePlan, pid: u32) -> Result<bool> {
    let _lock = lock_upgrade_dir(dir)?;
    if read_upgrade_plan(dir)?.as_ref() != Some(checked) {
        return Ok(false);
    }
    // The target may have been installed by another maintenance action
    // before this height. Consume only the plan we verified, without
    // draining the live child or disturbing an existing rollback point.
    let active = sha256_file_hex(&std::env::current_exe()?, MAX_BINARY_BYTES)?;
    if active.eq_ignore_ascii_case(checked.sha256.trim()) {
        let path = dir.join(UPGRADE_PLAN_FILE);
        std::fs::remove_file(&path).context("clear already satisfied upgrade plan")?;
        sync_parent_directory(&path)?;
        tracing::info!(target: "neo::upgrade", target_version = %checked.target_version,
            "staged binary is already installed; continuing without restart");
        return Ok(false);
    }
    let mut triggered = checked.clone();
    triggered.trigger_pid = Some(pid);
    write_plan_locked(dir, &triggered)?;
    Ok(true)
}

/// A child exiting with code 75 only authorizes its own acknowledged plan.
pub(super) fn apply_triggered_plan(
    dir: &Path,
    child_pid: u32,
    target: &Path,
    automatic_work: Option<&Path>,
) -> Result<Option<(UpgradePlan, RecoveryImage)>> {
    let _lock = lock_upgrade_dir(dir)?;
    let manual = read_upgrade_plan(dir)?;
    let (plan, is_manual) = match manual {
        Some(plan) if plan.trigger_pid == Some(child_pid) => (plan, true),
        Some(_) => return Ok(None),
        None => {
            let Some(work) = automatic_work else {
                return Ok(None);
            };
            let Some(plan) = automatic::checked_handoff(work, child_pid, target)? else {
                return Ok(None);
            };
            (plan, false)
        }
    };
    // Keep an immediately restorable file before promoting either source.
    // Drop a failed manual trigger only while this exact plan is locked.
    let install = || -> Result<RecoveryImage> {
        let previous = RecoveryImage::retain(target)?;
        apply_plan_locked(dir, &plan, target, Some(&previous))?;
        Ok(previous)
    };
    let previous = install().inspect_err(|_| {
        if is_manual {
            clear_upgrade_plan(dir);
        }
    })?;
    Ok(Some((plan, previous)))
}

/// Backs up `target` (when present) into `<upgrade_dir>/backups/`, atomically
/// promotes `plan.binary_path` onto `target`, updates `upgrade-state.json`, and
/// clears `upgrade-plan.json`.
fn apply_verified_plan(
    upgrade_dir: &Path,
    plan: &UpgradePlan,
    target: &Path,
) -> Result<UpgradeState> {
    let _lock = lock_upgrade_dir(upgrade_dir)?;
    if read_upgrade_plan(upgrade_dir)?.as_ref() != Some(plan) {
        bail!("upgrade plan changed before installation");
    }
    apply_plan_locked(upgrade_dir, plan, target, None)
}

fn next_backup_path(upgrade_dir: &Path) -> Result<PathBuf> {
    let backups = std::path::absolute(upgrade_dir.join("backups"))?;
    std::fs::create_dir_all(&backups)?;
    let suffix = std::env::consts::EXE_SUFFIX;
    let mut stamp = neo_primitives::time_provider::unix_millis();
    loop {
        let path = backups.join(format!("neo-node-prev-{stamp}{suffix}"));
        if !path.try_exists()? {
            return Ok(path);
        }
        stamp = stamp.checked_add(1).context("backup timestamp overflow")?;
    }
}

// Compare the directory entry we replace, including when the target is
// currently missing. Resolve aliases of its parent, not a final symlink.
fn same_installation(a: &Path, b: &Path) -> Result<bool> {
    let a = std::path::absolute(a)?;
    let b = std::path::absolute(b)?;
    if a == b {
        return Ok(true);
    }
    if a.file_name() != b.file_name() {
        return Ok(false);
    }
    Ok(a.parent()
        .context("invalid installed path")?
        .canonicalize()?
        == b.parent().context("invalid target path")?.canonicalize()?)
}

fn apply_plan_locked(
    upgrade_dir: &Path,
    plan: &UpgradePlan,
    target: &Path,
    previous: Option<&RecoveryImage>,
) -> Result<UpgradeState> {
    verify_staged_plan(plan)?;
    let mut state = read_upgrade_state(upgrade_dir)?;
    let now_ms = neo_primitives::time_provider::unix_millis();

    if target.is_file() {
        let installed = sha256_file_hex(target, MAX_BINARY_BYTES)?;
        if installed.eq_ignore_ascii_case(plan.sha256.trim()) {
            bail!("staged binary is already installed; preserving the previous rollback point");
        }
        let backup_path = next_backup_path(upgrade_dir)?;
        // A separate upgrade tool can manage a different installation. Its
        // version says nothing about an unidentified binary at that path.
        state.previous_version = if state
            .active_sha256
            .as_ref()
            .is_some_and(|hash| hash.eq_ignore_ascii_case(&installed))
        {
            state.active_version.clone()
        } else if std::env::current_exe()
            .is_ok_and(|exe| same_installation(&exe, target).unwrap_or(false))
        {
            Some(format!("v{}", env!("CARGO_PKG_VERSION")))
        } else {
            None
        };
        state.previous_sha256 = Some(installed);
        state.previous_binary = Some(backup_path);
    } else {
        state.previous_version = None;
        state.previous_sha256 = None;
        state.previous_binary = None;
    }

    state.active_version = Some(plan.target_version.clone());
    state.active_binary = Some(std::path::absolute(target)?);
    state.active_sha256 = Some(plan.sha256.clone());
    state.last_upgraded_at_ms = Some(now_ms);
    install_and_record(
        upgrade_dir,
        &state,
        &plan.binary_path,
        target,
        Change::Install(previous),
    )?;
    clear_upgrade_plan(upgrade_dir);
    if let Some(backup) = state.previous_binary.as_deref()
        && let Some(dir) = backup.parent()
    {
        prune_old_backups(dir, Some(backup), MAX_UPGRADE_BACKUPS);
    }
    Ok(state)
}

/// Verifies the recorded rollback binary's SHA-256 and atomically restores it onto `target`.
fn rollback_to_previous(upgrade_dir: &Path, target: &Path, reason: &str) -> Result<UpgradeState> {
    rollback(upgrade_dir, target, reason, None)
}

/// The supervisor may only undo its own installation. A later operator
/// action, including a new height-scheduled plan, takes precedence.
pub(super) fn rollback_canary(
    dir: &Path,
    target: &Path,
    reason: &str,
    expected: &str,
    previous: Option<&RecoveryImage>,
) -> Result<UpgradeState> {
    rollback(dir, target, reason, Some((expected, previous)))
}

fn rollback(
    upgrade_dir: &Path,
    target: &Path,
    reason: &str,
    canary: Option<(&str, Option<&RecoveryImage>)>,
) -> Result<UpgradeState> {
    let _lock = lock_upgrade_dir(upgrade_dir)?;
    let mut state = read_upgrade_state(upgrade_dir)?;
    if let Some(recorded) = state.active_binary.as_deref()
        && !same_installation(recorded, target)?
    {
        bail!(
            "rollback target '{}' differs from the recorded installation '{}'. Check --upgrade-dir and --install-path",
            target.display(),
            recorded.display()
        );
    }
    if let Some((expected, _)) = canary
        && (state.active_sha256.as_deref() != Some(expected)
            || (target.try_exists()?
                && !sha256_file_hex(target, MAX_BINARY_BYTES)?
                    .eq_ignore_ascii_case(expected.trim())))
    {
        bail!("another installation already superseded this canary");
    }
    let prev_path = state.previous_binary.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "no previous backup binary recorded in '{}'",
            upgrade_dir.display()
        )
    })?;
    if !prev_path.is_file() {
        bail!(
            "rollback binary '{}' is missing on disk",
            prev_path.display()
        );
    }
    let actual = sha256_file_hex(&prev_path, MAX_BINARY_BYTES)?;
    if let Some(expected) = state.previous_sha256.as_deref()
        && !actual.eq_ignore_ascii_case(expected)
    {
        bail!(
            "rollback binary SHA-256 mismatch for '{}': expected {expected}, got {actual}",
            prev_path.display()
        );
    }
    // Do not replace the failure record or clear a more recent plan when
    // the operator repeats a completed rollback. A missing target can
    // still be recovered from the same backup.
    if canary.is_none() && target.is_file() && sha256_file_hex(target, MAX_BINARY_BYTES)? == actual
    {
        bail!("rollback binary is already installed; state and pending plans are unchanged");
    }
    if state.active_sha256 != state.previous_sha256 {
        state.last_rollback_from_version = state.active_version.clone();
    }
    state.active_version = state.previous_version.clone();
    state.active_binary = Some(std::path::absolute(target)?);
    state.active_sha256 = state.previous_sha256.clone();
    state.last_rollback_at_ms = Some(neo_primitives::time_provider::unix_millis());
    state.last_rollback_reason = Some(reason.to_string());
    install_and_record(
        upgrade_dir,
        &state,
        &prev_path,
        target,
        Change::Rollback(canary.and_then(|(_, image)| image)),
    )?;
    if canary.is_none() {
        clear_upgrade_plan(upgrade_dir);
    }
    #[cfg(windows)]
    if let Ok(dir) = std::path::absolute(upgrade_dir.join("backups"))
        && prev_path.parent() == Some(dir.as_path())
    {
        prune_old_backups(&dir, Some(&prev_path), MAX_UPGRADE_BACKUPS);
    }
    Ok(state)
}

fn prune_old_backups(backups_dir: &Path, keep_protected: Option<&Path>, max_keep: usize) {
    let Ok(entries) = std::fs::read_dir(backups_dir) else {
        return;
    };
    let mut files: Vec<(u64, PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let filename = entry.file_name();
            let stamp = filename
                .to_str()?
                .strip_prefix("neo-node-prev-")?
                .strip_suffix(std::env::consts::EXE_SUFFIX)?;
            let millis = stamp.parse::<u64>().ok()?;
            (millis.to_string() == stamp).then(|| (millis, entry.path()))
        })
        .collect();
    if files.len() <= max_keep {
        return;
    }
    files.sort_unstable_by_key(|(millis, _)| *millis);
    let excess = files.len().saturating_sub(max_keep);
    for (_, old) in files
        .into_iter()
        .filter(|(_, path)| keep_protected != Some(path.as_path()))
        .take(excess)
    {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_github_repo_tag_and_trusted_urls() {
        assert!(validate_github_repo("r3e-network/neo-rs").is_ok());
        assert!(validate_github_repo("../evil/repo").is_err());
        assert!(validate_github_repo("owner/repo?foo=1").is_err());
        assert!(validate_github_repo("no-slash").is_err());

        assert!(validate_release_tag("v1.2.0").is_ok());
        assert!(validate_release_tag("v1.3.0-rc.1").is_ok());
        assert!(validate_release_tag("../v1.2.0").is_err());
        assert!(validate_release_tag("v1.2.0/evil").is_err());

        assert!(is_trusted_github_url(
            &url::Url::parse("https://github.com/r3e-network/neo-rs").unwrap()
        ));
        assert!(is_trusted_github_url(
            &url::Url::parse("https://objects.githubusercontent.com/asset").unwrap()
        ));
        assert!(!is_trusted_github_url(
            &url::Url::parse("http://github.com/r3e-network/neo-rs").unwrap()
        ));
        assert!(!is_trusted_github_url(
            &url::Url::parse("https://evil.example.com/neo-node").unwrap()
        ));
    }

    #[test]
    fn downloaded_candidate_must_match_the_exact_release_in_both_upgrade_modes() {
        assert_eq!(
            released_version("v1.3.0", "neo-node 1.3.0\r\n").unwrap(),
            "1.3.0"
        );
        assert_eq!(
            released_version("1.3.0-rc.1", "neo-node 1.3.0-rc.1").unwrap(),
            "1.3.0-rc.1"
        );
        for wrong in [
            "",
            "1.3.0",
            "other 1.3.0",
            "neo-node 1.3.0+local",
            "neo-node 1.3.1",
            "neo-node 1.3.0\nextra",
        ] {
            assert!(released_version("v1.3.0", wrong).is_err());
        }
    }

    #[test]
    fn semver_comparison_orders_releases_and_prereleases() {
        let newer = |a, b| is_newer_version(a, b).unwrap();
        assert!(newer("v1.2.1", "1.2.0"));
        assert!(newer("v2.0.0", "v1.9.9"));
        assert!(newer("1.2.0", "1.2.0-rc.1"));
        assert!(!newer("1.2.0", "v1.2.0"));
        assert!(!newer("v1.1.9", "1.2.0"));
        assert!(!newer("1.2.0-rc.2", "1.2.0"));
        assert!(newer("1.2.0-rc.10", "1.2.0-rc.2"));
        assert!(!newer("1.2.0-rc.2", "1.2.0-rc.10"));
        assert!(!newer("1.2.0", "1.2.0+local-build"));
        assert!(is_newer_version("nightly", "1.2.0").is_err());
        assert!(is_newer_version("vv1.3.0", "1.2.0").is_err());
        assert!(is_newer_version("1.03.0", "1.2.0").is_err());
    }

    #[test]
    fn failed_preflight_preserves_previously_staged_binary_and_plan() {
        let dir = tempfile::tempdir().unwrap();
        let staged_dir = dir.path().join("staged");
        std::fs::create_dir(&staged_dir).unwrap();
        let staged = staged_dir.join(format!("neo-node{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&staged, b"previously staged version").unwrap();
        let plan = UpgradePlan {
            target_version: "v1.3.0".into(),
            sha256: sha256_file_hex(&staged, MAX_BINARY_BYTES).unwrap(),
            binary_path: staged,
            apply_at_height: Some(100),
            staged_at_ms: 1,
            trigger_pid: None,
            source: "local".into(),
        };
        write_upgrade_plan(dir.path(), &plan).unwrap();
        let candidate = dir.path().join("invalid-candidate");
        std::fs::write(&candidate, b"invalid executable format").unwrap();
        let result = run_upgrade_command(&UpgradeCommand::Stage {
            version: None,
            binary: Some(candidate),
            sha256: None,
            apply_at_height: Some(200),
            config: None,
            upgrade_dir: Some(dir.path().to_owned()),
            repo: DEFAULT_UPGRADE_REPO.into(),
        });
        assert!(result.is_err());
        assert_eq!(read_upgrade_plan(dir.path()).unwrap(), Some(plan.clone()));
        verify_staged_plan(&plan).expect("the previous plan must still be usable");
    }

    #[test]
    fn pruning_counts_only_managed_backups_and_keeps_the_rollback_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = |stamp| {
            dir.path().join(format!(
                "neo-node-prev-{stamp}{}",
                std::env::consts::EXE_SUFFIX
            ))
        };
        let unrelated = dir.path().join("README.txt");
        std::fs::write(&unrelated, b"operator notes").unwrap();
        for stamp in [9, 10, 20, 30] {
            std::fs::write(path(stamp), b"backup").unwrap();
        }
        prune_old_backups(dir.path(), Some(&path(9)), 2);
        assert!(unrelated.is_file());
        assert!(path(9).is_file());
        assert!(path(30).is_file());
        assert!(!path(10).exists());
        assert!(!path(20).exists());
    }

    #[test]
    fn should_trigger_plan_respects_height_and_immediate_mode() {
        let immediate = UpgradePlan {
            target_version: "v1.3.0".to_string(),
            binary_path: PathBuf::from("staged/neo-node"),
            sha256: "0".repeat(64),
            apply_at_height: None,
            staged_at_ms: 1,
            trigger_pid: None,
            source: "test".to_string(),
        };
        assert!(should_trigger_plan_at_height(&immediate, 0));

        let scheduled = UpgradePlan {
            apply_at_height: Some(16_000_000),
            ..immediate
        };
        assert!(!should_trigger_plan_at_height(&scheduled, 15_999_999));
        assert!(should_trigger_plan_at_height(&scheduled, 16_000_000));
        assert!(should_trigger_plan_at_height(&scheduled, 16_000_005));
    }

    #[test]
    fn rescheduling_during_drain_keeps_the_new_plan_and_current_binary() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("live");
        let candidate = dir.path().join("candidate");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&candidate, b"new").unwrap();
        let now = UpgradePlan {
            target_version: "v1.3.0".into(),
            sha256: sha256_file_hex(&candidate, MAX_BINARY_BYTES).unwrap(),
            binary_path: candidate,
            apply_at_height: Some(100),
            staged_at_ms: 10,
            trigger_pid: None,
            source: "local".into(),
        };
        write_upgrade_plan(dir.path(), &now).unwrap();
        assert!(record_upgrade_trigger(dir.path(), &now, 345).unwrap());
        assert!(
            apply_triggered_plan(dir.path(), 346, &target, None)
                .unwrap()
                .is_none()
        );
        let later = UpgradePlan {
            apply_at_height: Some(200),
            ..now.clone()
        };
        write_upgrade_plan(dir.path(), &later).unwrap();
        assert!(!record_upgrade_trigger(dir.path(), &now, 345).unwrap());
        assert!(
            apply_triggered_plan(dir.path(), 345, &target, None)
                .unwrap()
                .is_none()
        );
        assert!(apply_verified_plan(dir.path(), &now, &target).is_err());
        assert_eq!(
            read_upgrade_plan(dir.path()).unwrap().as_ref(),
            Some(&later)
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(record_upgrade_trigger(dir.path(), &later, 347).unwrap());
        assert!(
            apply_triggered_plan(dir.path(), 347, &target, None)
                .unwrap()
                .is_some()
        );
        assert!(read_upgrade_plan(dir.path()).unwrap().is_none());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
    }

    #[test]
    fn failed_state_write_keeps_active_binary_and_plan_recoverable() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("live");
        let candidate = dir.path().join("candidate");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&candidate, b"new").unwrap();
        let plan = UpgradePlan {
            target_version: "v1.3.0".into(),
            sha256: sha256_file_hex(&candidate, MAX_BINARY_BYTES).unwrap(),
            binary_path: candidate,
            apply_at_height: None,
            staged_at_ms: 42,
            trigger_pid: None,
            source: "local".into(),
        };
        write_upgrade_plan(dir.path(), &plan).unwrap();
        let blocked = dir.path().join(format!("{UPGRADE_STATE_FILE}.tmp"));
        std::fs::create_dir(&blocked).unwrap();
        assert!(apply_verified_plan(dir.path(), &plan, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(read_upgrade_plan(dir.path()).unwrap().as_ref(), Some(&plan));
        std::fs::remove_dir(&blocked).unwrap();
        apply_verified_plan(dir.path(), &plan, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        std::fs::create_dir(&blocked).unwrap();
        assert!(rollback_to_previous(dir.path(), &target, "test").is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        std::fs::remove_dir(&blocked).unwrap();
        rollback_to_previous(dir.path(), &target, "retry").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
    }

    #[test]
    fn install_target_must_not_replace_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("install-dir");
        let source = dir.path().join("binary");
        std::fs::write(&source, b"candidate").unwrap();
        std::fs::create_dir(&target).unwrap();
        assert!(atomic_replace_binary(&source, &target).is_err());
        assert!(target.is_dir());
    }

    #[test]
    fn a_separate_manager_is_not_the_install_or_rollback_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let target = root.join("node");
        let manager = root.join("manager");
        let staged = root.join("candidate");
        std::fs::write(&manager, "manager")?;
        std::fs::write(&target, "foreign build")?;
        std::fs::write(&staged, "new")?;
        let mut plan = UpgradePlan {
            target_version: "v1.3.0".to_owned(),
            binary_path: staged.clone(),
            sha256: sha256_file_hex(&staged, MAX_BINARY_BYTES)?,
            staged_at_ms: 0,
            apply_at_height: None,
            trigger_pid: None,
            source: "test".to_owned(),
        };
        write_upgrade_plan(root, &plan)?;
        let first = apply_verified_plan(root, &plan, &target)?;
        let refused = rollback_to_previous(root, &manager, "wrong directory");
        assert!(
            refused.is_err(),
            "rollback must not overwrite a different installation"
        );
        assert_eq!(std::fs::read(&manager)?, b"manager");
        assert_eq!(read_upgrade_state(root)?, first);
        assert_eq!(
            first.previous_version, None,
            "do not invent a managed version"
        );
        std::fs::write(&staged, "newer")?;
        plan.target_version = "v1.3.1".into();
        plan.sha256 = sha256_file_hex(&staged, MAX_BINARY_BYTES)?;
        write_upgrade_plan(root, &plan)?;
        let second = apply_verified_plan(root, &plan, &target)?;
        assert_eq!(second.previous_version, first.active_version);
        std::fs::write(&target, "local replacement")?;
        std::fs::write(&staged, "latest")?;
        plan.target_version = "v1.3.2".into();
        plan.sha256 = sha256_file_hex(&staged, MAX_BINARY_BYTES)?;
        write_upgrade_plan(root, &plan)?;
        assert_eq!(
            apply_verified_plan(root, &plan, &target)?.previous_version,
            None
        );
        rollback_to_previous(root, &target, "operator")?;
        assert_eq!(std::fs::read(&target)?, b"local replacement");
        Ok(())
    }

    #[test]
    fn verify_apply_and_rollback_enforce_sha256_and_swap_atomically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let upgrade_dir = dir.path().join("upgrades");
        let staged_dir = upgrade_dir.join("staged");
        std::fs::create_dir_all(&staged_dir).expect("mkdir");

        let live_bin = dir.path().join("neo-node-live");
        std::fs::write(&live_bin, b"v1.2.0-binary-bytes").expect("write v1");
        let staged_bin = staged_dir.join("neo-node");
        std::fs::write(&staged_bin, b"v1.3.0-binary-bytes").expect("write v2");
        let v2_sha = sha256_file_hex(&staged_bin, MAX_BINARY_BYTES).expect("hash v2");

        // Mismatched checksum fails closed.
        let bad_plan = UpgradePlan {
            target_version: "v1.3.0".to_string(),
            binary_path: staged_bin.clone(),
            sha256: "f".repeat(64),
            apply_at_height: None,
            staged_at_ms: 100,
            trigger_pid: None,
            source: "test".to_string(),
        };
        assert!(verify_staged_plan(&bad_plan).is_err());

        // Valid plan applies atomically, backs up v1, and clears plan file.
        let good_plan = UpgradePlan {
            sha256: v2_sha.clone(),
            ..bad_plan
        };
        write_upgrade_plan(&upgrade_dir, &good_plan).expect("write plan");
        let applied = apply_verified_plan(&upgrade_dir, &good_plan, &live_bin).expect("apply");
        assert_eq!(applied.active_version.as_deref(), Some("v1.3.0"));
        assert_eq!(std::fs::read(&live_bin).unwrap(), b"v1.3.0-binary-bytes");
        assert!(read_upgrade_plan(&upgrade_dir).unwrap().is_none());

        // Rollback verifies backup checksum and restores v1 bytes atomically.
        let rolled =
            rollback_to_previous(&upgrade_dir, &live_bin, "canary crashed").expect("rollback");
        assert_eq!(std::fs::read(&live_bin).unwrap(), b"v1.2.0-binary-bytes");
        assert_eq!(
            rolled.last_rollback_reason.as_deref(),
            Some("canary crashed")
        );
    }
}
