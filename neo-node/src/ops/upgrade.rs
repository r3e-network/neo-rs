//! Self-upgrade manager (`neo-node upgrade`) and Cosmovisor-style staged swap state.
//!
//! Provides zero-touch release checking, SHA-256 verified binary staging,
//! pre-swap `--version` / `--check-config` preflight validation, atomic
//! inode-swap installation (avoiding `ETXTBSY` on live Linux nodes),
//! height-scheduled upgrade triggers, and verified instant rollback.

use crate::cli::UpgradeCommand;
use crate::ops::schema_version::{SCHEMA_METADATA_FILE, STORAGE_SCHEMA_VERSION, SchemaMetadata};
use anyhow::{Context, Result, bail};
use neo_primitives::durable_fs::write_file_durable;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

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
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        bail!("invalid release tag '{tag}'");
    }
    Ok(trimmed)
}

/// Returns `true` when `url` is HTTPS targeting a trusted GitHub release host.
#[must_use]
pub(crate) fn is_trusted_github_url(url: &url::Url) -> bool {
    if url.scheme() != "https" {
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

/// Parses a SemVer string (`v1.2.3`, `1.2.3-rc.1`) into `(major, minor, patch, is_prerelease)`.
#[must_use]
pub(crate) fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let (core, is_pre) = match trimmed.split_once(['-', '+']) {
        Some((c, rest)) => (c, !rest.is_empty() && trimmed.contains('-')),
        None => (trimmed, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, is_pre))
}

/// Returns `true` when `candidate` is strictly newer than `current` under SemVer.
#[must_use]
pub(crate) fn is_newer_version(candidate: &str, current: &str) -> bool {
    let (Some((cmaj, cmin, cpat, cpre)), Some((maj, min, pat, pre))) =
        (parse_semver(candidate), parse_semver(current))
    else {
        return candidate.trim().trim_start_matches('v') != current.trim().trim_start_matches('v');
    };
    match (cmaj, cmin, cpat).cmp(&(maj, min, pat)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        // Stable release (pre == false) is newer than prerelease (pre == true).
        std::cmp::Ordering::Equal => !cpre && pre,
    }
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
    if !path.exists() {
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

/// Atomically persists `upgrade-plan.json`.
pub(crate) fn write_upgrade_plan(upgrade_dir: &Path, plan: &UpgradePlan) -> Result<()> {
    std::fs::create_dir_all(upgrade_dir).with_context(|| {
        format!(
            "failed to create upgrade directory '{}'",
            upgrade_dir.display()
        )
    })?;
    let mut bytes = serde_json::to_vec_pretty(plan)?;
    bytes.push(b'\n');
    write_file_durable(&upgrade_dir.join(UPGRADE_PLAN_FILE), &bytes)?;
    Ok(())
}

/// Removes `upgrade-plan.json` if present.
pub(crate) fn clear_upgrade_plan(upgrade_dir: &Path) {
    let _ = std::fs::remove_file(upgrade_dir.join(UPGRADE_PLAN_FILE));
}

/// Reads `upgrade-state.json`, returning default empty state when absent.
pub(crate) fn read_upgrade_state(upgrade_dir: &Path) -> Result<UpgradeState> {
    let path = upgrade_dir.join(UPGRADE_STATE_FILE);
    if !path.exists() {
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

/// Atomically persists `upgrade-state.json`.
pub(crate) fn write_upgrade_state(upgrade_dir: &Path, state: &UpgradeState) -> Result<()> {
    std::fs::create_dir_all(upgrade_dir).with_context(|| {
        format!(
            "failed to create upgrade directory '{}'",
            upgrade_dir.display()
        )
    })?;
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    write_file_durable(&upgrade_dir.join(UPGRADE_STATE_FILE), &bytes)?;
    Ok(())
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
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create install dir '{}'", parent.display()))?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("neo-node");
    let tmp_path = parent.join(format!(
        ".{file_name}.upgrade-{}-{}.tmp",
        std::process::id(),
        neo_primitives::time_provider::unix_millis()
    ));

    {
        let mut src = std::fs::File::open(source)
            .with_context(|| format!("failed to open source binary '{}'", source.display()))?;
        let mut dst = std::fs::File::create(&tmp_path)
            .with_context(|| format!("failed to create temp binary '{}'", tmp_path.display()))?;
        std::io::copy(&mut src, &mut dst)
            .with_context(|| format!("failed to copy binary to '{}'", tmp_path.display()))?;
        dst.sync_all()
            .with_context(|| format!("failed to fsync '{}'", tmp_path.display()))?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("failed to chmod 0755 '{}'", tmp_path.display()))?;
    }

    #[cfg(windows)]
    let displaced_path = if target.exists() {
        // Windows refuses replacing an in-use executable directly; rename the
        // old binary aside into a unique per-swap filename so back-to-back upgrades
        // or canary rollbacks never collide with an in-use `.old` file, and never
        // delete `target` before `tmp_path` is moved into place.
        let stamp = neo_primitives::time_provider::unix_millis();
        let displaced = parent.join(format!(".{file_name}.old-{}-{stamp}", std::process::id()));
        if let Err(err) = std::fs::rename(target, &displaced) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err).with_context(|| {
                format!(
                    "failed displacing active binary '{}' to '{}'",
                    target.display(),
                    displaced.display()
                )
            });
        }
        Some(displaced)
    } else {
        None
    };

    if let Err(err) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        #[cfg(windows)]
        if let Some(ref displaced) = displaced_path {
            let _ = std::fs::rename(displaced, target);
        }
        return Err(err).with_context(|| {
            format!(
                "failed to atomically replace '{}' with '{}'",
                target.display(),
                source.display()
            )
        });
    }
    Ok(())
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

/// Runs preflight smoke verification on a candidate binary (`--version`, plus
/// optional `--config <cfg> --check-config`) before touching any live process.
fn preflight_candidate_binary(binary: &Path, config: Option<&Path>) -> Result<String> {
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

async fn fetch_bounded_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    let parsed = url::Url::parse(url).with_context(|| format!("invalid upgrade URL '{url}'"))?;
    if !is_trusted_github_url(&parsed) {
        bail!("refusing untrusted or non-HTTPS upgrade URL '{url}'");
    }
    let mut resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("HTTP GET '{url}' failed"))?;
    if !resp.status().is_success() {
        bail!("HTTP GET '{url}' returned status {}", resp.status());
    }
    if resp.content_length().is_some_and(|len| len > max_bytes) {
        bail!("response from '{url}' exceeds maximum permitted size ({max_bytes} bytes)");
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| format!("failed reading response body from '{url}'"))?
    {
        if (out.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
            bail!("response from '{url}' exceeds maximum permitted size ({max_bytes} bytes)");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn fetch_latest_release_tag(
    client: &reqwest::Client,
    repo: &str,
) -> Result<(String, String)> {
    let repo = validate_github_repo(repo)?;
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let bytes = fetch_bounded_bytes(client, &url, MAX_METADATA_BYTES).await?;
    let json: serde_json::Value =
        serde_json::from_slice(&bytes).context("failed to parse GitHub release metadata JSON")?;
    let tag = json
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("GitHub release metadata missing tag_name"))?
        .to_string();
    let html_url = json
        .get("html_url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok((tag, html_url))
}

fn read_storage_schema(storage_dir: Option<&Path>) -> Option<SchemaMetadata> {
    let path = storage_dir?.join(SCHEMA_METADATA_FILE);
    let raw = std::fs::read(path).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn extract_binary_from_zip(archive_path: &Path, bin_name: &str, dest_path: &Path) -> Result<()> {
    let file = std::fs::File::open(archive_path)?;
    let mut zip = zip::ZipArchive::new(file).context("failed to open release zip archive")?;
    for idx in 0..zip.len() {
        let entry = zip.by_index(idx)?;
        let Some(safe_path) = entry.enclosed_name() else {
            continue;
        };
        if safe_path.file_name().and_then(|n| n.to_str()) == Some(bin_name) && entry.is_file() {
            if entry.size() > MAX_BINARY_BYTES {
                bail!("archive entry '{bin_name}' exceeds {MAX_BINARY_BYTES} bytes");
            }
            let mut out = std::fs::File::create(dest_path)?;
            let mut limited = entry.take(MAX_BINARY_BYTES + 1);
            let written = std::io::copy(&mut limited, &mut out)?;
            if written > MAX_BINARY_BYTES {
                bail!("extracted '{bin_name}' exceeds {MAX_BINARY_BYTES} bytes");
            }
            out.sync_all()?;
            return Ok(());
        }
    }
    bail!(
        "release zip '{}' does not contain '{bin_name}'",
        archive_path.display()
    )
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
    let mut out_file = std::fs::File::create(dest_path)
        .with_context(|| format!("failed to create '{}'", dest_path.display()))?;
    let mut limited = stdout.take(MAX_BINARY_BYTES + 1);
    let copied = std::io::copy(&mut limited, &mut out_file);
    drop(out_file);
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
            let (latest_tag, release_url) = rt.block_on(fetch_latest_release_tag(&client, repo))?;
            let current = env!("CARGO_PKG_VERSION");
            let update_available = is_newer_version(&latest_tag, current);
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
                    println!("Next step       : neo-node upgrade stage --version {latest_tag}");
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
            let staged_dir = dir.join("staged");
            std::fs::create_dir_all(&staged_dir)?;
            let bin_ext = if cfg!(windows) { ".exe" } else { "" };
            let staged_bin = staged_dir.join(format!("neo-node{bin_ext}"));

            let (target_version, source_label) = if let Some(local_bin) = binary {
                if !local_bin.is_file() {
                    bail!("local binary '{}' does not exist", local_bin.display());
                }
                let actual = sha256_file_hex(local_bin, MAX_BINARY_BYTES)?;
                if let Some(expected) = sha256 {
                    let norm = expected.trim().to_ascii_lowercase();
                    if actual != norm {
                        bail!("local binary SHA-256 mismatch: expected {norm}, got {actual}");
                    }
                }
                atomic_replace_binary(local_bin, &staged_bin)?;
                let ver = version.clone().unwrap_or_else(|| "local".to_string());
                (ver, format!("local:{}", local_bin.display()))
            } else {
                let repo = validate_github_repo(repo)?;
                let (target, ext, _) = host_release_target()?;
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let client = build_http_client()?;
                let tag = match version.as_deref() {
                    None | Some("latest" | "") => {
                        rt.block_on(fetch_latest_release_tag(&client, repo))?.0
                    }
                    Some(v) if v.starts_with('v') => v.to_string(),
                    Some(v) => format!("v{v}"),
                };
                validate_release_tag(&tag)?;
                let pkg_name = format!("neo-rs-{tag}-{target}");
                let asset = format!("{pkg_name}.{ext}");
                let base_url = format!("https://github.com/{repo}/releases/download/{tag}");
                let archive_url = format!("{base_url}/{asset}");
                let sum_url = format!("{archive_url}.sha256");

                let archive_bytes =
                    rt.block_on(fetch_bounded_bytes(&client, &archive_url, MAX_BINARY_BYTES))?;
                let sum_bytes =
                    rt.block_on(fetch_bounded_bytes(&client, &sum_url, MAX_METADATA_BYTES))?;
                let expected_archive_sha = String::from_utf8_lossy(&sum_bytes)
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if expected_archive_sha.len() != 64 {
                    bail!("release checksum file '{sum_url}' does not contain a valid SHA-256");
                }
                let archive_tmp = staged_dir.join(&asset);
                {
                    let mut f = std::fs::File::create(&archive_tmp)?;
                    f.write_all(&archive_bytes)?;
                    f.sync_all()?;
                }
                let actual_archive_sha = sha256_file_hex(&archive_tmp, MAX_BINARY_BYTES)?;
                if actual_archive_sha != expected_archive_sha {
                    let _ = std::fs::remove_file(&archive_tmp);
                    bail!(
                        "release archive SHA-256 mismatch for '{asset}': expected {expected_archive_sha}, got {actual_archive_sha}"
                    );
                }

                let bin_name = format!("neo-node{bin_ext}");
                let extracted_tmp = staged_dir.join(format!(".{bin_name}.extracted"));
                let extract_res = if ext == "zip" {
                    extract_binary_from_zip(&archive_tmp, &bin_name, &extracted_tmp)
                } else {
                    extract_binary_from_targz(&archive_tmp, &pkg_name, &bin_name, &extracted_tmp)
                };
                let _ = std::fs::remove_file(&archive_tmp);
                extract_res?;

                atomic_replace_binary(&extracted_tmp, &staged_bin)?;
                let _ = std::fs::remove_file(&extracted_tmp);
                (tag, archive_url)
            };

            let reported_version = preflight_candidate_binary(&staged_bin, config.as_deref())?;
            let bin_sha256 = sha256_file_hex(&staged_bin, MAX_BINARY_BYTES)?;
            let plan = UpgradePlan {
                target_version: if target_version == "local" {
                    reported_version.clone()
                } else {
                    target_version
                },
                binary_path: staged_bin.clone(),
                sha256: bin_sha256.clone(),
                apply_at_height: *apply_at_height,
                staged_at_ms: neo_primitives::time_provider::unix_millis(),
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
                        "  Trigger  : immediate swap under --supervise, or run `neo-node upgrade apply`"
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
            verify_staged_plan(&plan)?;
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
                    "  Rollback : {} (via `neo-node upgrade rollback`)",
                    prev.display()
                );
            }
            println!(
                "Next step: send SIGTERM / `systemctl restart neo-node` (with --shutdown-drain-secs 15 for zero-downtime LB failover)"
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
            if *json {
                let payload = serde_json::json!({
                    "current_version": env!("CARGO_PKG_VERSION"),
                    "current_exe": current_exe,
                    "upgrade_dir": dir,
                    "storage_schema_supported": STORAGE_SCHEMA_VERSION,
                    "storage_schema_on_disk": schema,
                    "staged_plan": plan,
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

/// Backs up `target` (when present) into `<upgrade_dir>/backups/`, atomically
/// promotes `plan.binary_path` onto `target`, updates `upgrade-state.json`, and
/// clears `upgrade-plan.json`.
pub(crate) fn apply_verified_plan(
    upgrade_dir: &Path,
    plan: &UpgradePlan,
    target: &Path,
) -> Result<UpgradeState> {
    verify_staged_plan(plan)?;
    let mut state = read_upgrade_state(upgrade_dir)?;
    let now_ms = neo_primitives::time_provider::unix_millis();

    if target.is_file() {
        let backups_dir = upgrade_dir.join("backups");
        std::fs::create_dir_all(&backups_dir)?;
        let prev_ver = state
            .active_version
            .clone()
            .unwrap_or_else(|| format!("v{}", env!("CARGO_PKG_VERSION")));
        let bin_ext = if cfg!(windows) { ".exe" } else { "" };
        let backup_path = backups_dir.join(format!("neo-node-prev-{now_ms}{bin_ext}"));
        let prev_sha = sha256_file_hex(target, MAX_BINARY_BYTES)?;
        std::fs::copy(target, &backup_path).with_context(|| {
            format!(
                "failed to back up '{}' to '{}'",
                target.display(),
                backup_path.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&backup_path, std::fs::Permissions::from_mode(0o755));
        }
        state.previous_version = Some(prev_ver);
        state.previous_binary = Some(backup_path.clone());
        state.previous_sha256 = Some(prev_sha);
        prune_old_backups(&backups_dir, Some(&backup_path), MAX_UPGRADE_BACKUPS);
    }

    atomic_replace_binary(&plan.binary_path, target)?;
    state.active_version = Some(plan.target_version.clone());
    state.active_binary = Some(target.to_path_buf());
    state.active_sha256 = Some(plan.sha256.clone());
    state.last_upgraded_at_ms = Some(now_ms);
    write_upgrade_state(upgrade_dir, &state)?;
    clear_upgrade_plan(upgrade_dir);
    Ok(state)
}

/// Verifies the recorded rollback binary's SHA-256 and atomically restores it onto `target`.
pub(crate) fn rollback_to_previous(
    upgrade_dir: &Path,
    target: &Path,
    reason: &str,
) -> Result<UpgradeState> {
    let mut state = read_upgrade_state(upgrade_dir)?;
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
    if let Some(expected) = state.previous_sha256.as_deref() {
        let actual = sha256_file_hex(&prev_path, MAX_BINARY_BYTES)?;
        if actual != expected.to_ascii_lowercase() {
            bail!(
                "rollback binary SHA-256 mismatch for '{}': expected {expected}, got {actual}",
                prev_path.display()
            );
        }
    }
    atomic_replace_binary(&prev_path, target)?;
    clear_upgrade_plan(upgrade_dir);
    state.active_version = state.previous_version.clone();
    state.active_binary = Some(target.to_path_buf());
    state.active_sha256 = state.previous_sha256.clone();
    state.last_rollback_at_ms = Some(neo_primitives::time_provider::unix_millis());
    state.last_rollback_reason = Some(reason.to_string());
    write_upgrade_state(upgrade_dir, &state)?;
    Ok(state)
}

fn prune_old_backups(backups_dir: &Path, keep_protected: Option<&Path>, max_keep: usize) {
    let Ok(entries) = std::fs::read_dir(backups_dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| p.is_file())
        .collect();
    if files.len() <= max_keep {
        return;
    }
    // Filenames embed unix_millis (`neo-node-prev-<ms>`), so lexicographic sort
    // orders oldest -> newest deterministically.
    files.sort();
    let excess = files.len().saturating_sub(max_keep);
    for old in files.into_iter().take(excess) {
        if keep_protected.is_some_and(|p| p == old) {
            continue;
        }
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
    fn semver_comparison_orders_releases_and_prereleases() {
        assert!(is_newer_version("v1.2.1", "1.2.0"));
        assert!(is_newer_version("v2.0.0", "v1.9.9"));
        assert!(is_newer_version("1.2.0", "1.2.0-rc.1"));
        assert!(!is_newer_version("1.2.0", "v1.2.0"));
        assert!(!is_newer_version("v1.1.9", "1.2.0"));
        assert!(!is_newer_version("1.2.0-rc.2", "1.2.0"));
    }

    #[test]
    fn should_trigger_plan_respects_height_and_immediate_mode() {
        let immediate = UpgradePlan {
            target_version: "v1.3.0".to_string(),
            binary_path: PathBuf::from("staged/neo-node"),
            sha256: "0".repeat(64),
            apply_at_height: None,
            staged_at_ms: 1,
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
