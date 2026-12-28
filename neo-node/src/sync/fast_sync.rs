//! NGD data-package and custom-URL fast sync.
//!
//! One-shot chain bootstrap driven either by a user-specified package/catalog
//! URL (`--fast-sync-url` / `[fast_sync] url`) or, by default, the signed
//! MainNet `NCSP v3` catalog. An explicit NGD catalog or `.acc` URL keeps the
//! NGD package path. When enabled
//! (via `[fast_sync]` in the profile, `--fast-sync`, or `--fast-sync-url`),
//! before joining the P2P network the node:
//!
//! 1. resolves the download target:
//!    - if `url` points directly to a package archive (path does not end in
//!      `.json`), downloads that package directly (optional `md5` verification
//!      or archive-header sanity check when `md5` is omitted);
//!    - otherwise fetches the catalog JSON (`url` if `.json`, else `source_url`,
//!      else the MainNet `NCSP v3` catalog or the TestNet NGD catalog), maps
//!      the network magic to `n3mainnet` / `n3testnet`,
//!      and picks the smallest package the local chain can resume from;
//! 2. downloads the package with multi-connection HTTP `Range` segments (8 MiB
//!    chunks, crash-resumable `.part` + `.part.meta` bitmap, automatic fallback
//!    to single-stream resume if the server does not support ranged reads),
//!    retries, and MD5 / archive verification;
//! 3. streams the `.acc` payload directly from the `.zip` archive (or raw
//!    `.acc` file) into the accelerated importer;
//! 4. removes the downloaded archive unless `[fast_sync] keep_package` (or
//!    `--fast-sync-keep-package`) is set, then continues into normal P2P start
//!    for the tail sync (or exits when `--import-only` is set).
//!
//! An explicit `--import-acc` path takes precedence: the operator already
//! supplied a local package, so no automatic download runs.

use std::{
    fs,
    io::{Read, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use md5::{Digest, Md5};
use neo_cryptography::{Crypto, Hex};
use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use neo_system::NeoSystem;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tracing::{info, warn};

use crate::config::FastSyncSection;
use crate::sync::ncsp::ImportLayout;

mod catalog_source;
pub(crate) use catalog_source::{effective_fast_sync_url, url_selects_ngd_package};

/// Download attempts for outer single-stream fallback (each attempt resumes where possible).
const DOWNLOAD_ATTEMPTS: u32 = 10;
/// Per-segment retry attempts inside parallel `Range` download.
const SEGMENT_MAX_ATTEMPTS: u32 = 5;
/// Pause between failed download attempts.
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// Catalog fetch timeout (the document is a few KiB).
const CATALOG_TIMEOUT: Duration = Duration::from_secs(60);
/// Range-probe request timeout.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Idle timeout between streamed response chunks.
const DOWNLOAD_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Download progress log interval.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(10);
/// Read chunk for streaming MD5 over large package files.
const MD5_CHUNK: usize = 4 * 1024 * 1024;
/// Maximum downloadable package size (64 GiB, covering compressed and raw `.acc`).
const MAX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Maximum extracted `.acc` payload size (64 GiB).
#[cfg(test)]
const MAX_ACC_EXTRACT_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Maximum size of the NGD fast-sync catalog JSON document (4 MiB).
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
/// Maximum concurrent HTTP `Range` connections allowed.
const MAX_FAST_SYNC_CONNECTIONS: usize = 64;
/// Cap on catalog/package HTTP redirects; each hop is re-checked against SSRF policy.
const FAST_SYNC_MAX_REDIRECTS: usize = 10;
/// Default segment size for concurrent HTTP `Range` downloads (8 MiB).
const DEFAULT_SEGMENT_BYTES: u64 = 8 * 1024 * 1024;
/// Files smaller than this threshold stay on the single-stream path (16 MiB).
const DEFAULT_MIN_PARALLEL_BYTES: u64 = 16 * 1024 * 1024;
/// Flush `.part.meta` bitmap every N completed segments.
const META_CHECKPOINT_INTERVAL: usize = 16;
/// Maximum sane `.acc` block payload size (matches `import_acc::MAX_IMPORT_BLOCK_SIZE`).
const MAX_ACC_BLOCK_SIZE: u32 = 64 * 1024 * 1024;

/// Concurrency and segmentation knobs for package downloads.
#[derive(Debug, Clone, Copy)]
struct DownloadOptions {
    connections: usize,
    segment_bytes: u64,
    min_parallel_bytes: u64,
}

impl DownloadOptions {
    fn from_connections(connections: usize) -> Self {
        Self {
            connections: connections.clamp(1, MAX_FAST_SYNC_CONNECTIONS),
            segment_bytes: DEFAULT_SEGMENT_BYTES,
            min_parallel_bytes: DEFAULT_MIN_PARALLEL_BYTES,
        }
    }
}

/// Resolved download mode from `[fast_sync]` config / CLI flags.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DownloadTarget {
    Catalog {
        catalog_url: String,
    },
    DirectPackage {
        url: String,
        expected_md5: Option<String>,
        file_name: String,
    },
}

/// Crash-resumable metadata persisted beside `<dest>.part`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PartMeta {
    url: String,
    total_len: u64,
    segment_bytes: u64,
    completed: Vec<bool>,
}

/// Marker persisted beside a custom-URL archive verified without an explicit MD5.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct VerifiedMarker {
    url: String,
    size: u64,
}

/// The NGD sync catalog document.
///
/// Unknown networks (e.g. the legacy N2 `mainnet` entry) are ignored, so the
/// document may grow new keys without breaking this parser.
#[derive(Debug, Deserialize)]
struct NgdCatalog {
    #[serde(default)]
    n3mainnet: Option<NgdNetworkPackages>,
    #[serde(default)]
    n3testnet: Option<NgdNetworkPackages>,
}

/// Package lists for one network: one full archive plus tail increments.
#[derive(Debug, Clone, Deserialize)]
struct NgdNetworkPackages {
    full: NgdPackage,
    #[serde(default)]
    increment: Vec<NgdPackage>,
}

/// One downloadable package entry.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct NgdPackage {
    path: String,
    md5: String,
    sha256: String,
    start: u32,
    end: u32,
}

impl NgdPackage {
    /// A package is usable when the catalog filled every required field and
    /// supplies either a 64-hex `sha256` digest or a 32-hex `md5` digest.
    fn is_usable(&self) -> bool {
        !self.path.is_empty()
            && (is_valid_sha256_hex(&self.sha256) || is_valid_md5_hex(&self.md5))
            && self.end > self.start
    }

    /// Preferred verification digest (`sha256` over `md5`).
    fn preferred_checksum(&self) -> String {
        if is_valid_sha256_hex(&self.sha256) {
            self.sha256.to_ascii_lowercase()
        } else {
            self.md5.to_ascii_lowercase()
        }
    }
}

fn is_valid_md5_hex(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn catalog_package_file_name(package: &NgdPackage, url: &reqwest::Url) -> String {
    let lower_path = url.path().to_ascii_lowercase();
    let ext = if lower_path.ends_with(".ncsp") {
        "ncsp"
    } else if lower_path.ends_with(".acc") {
        "acc"
    } else {
        "zip"
    };
    format!("{}.{ext}", package.preferred_checksum())
}

/// Production fast-sync HTTP uses the strict SSRF host policy (no loopback /
/// RFC1918). Unit tests bind `127.0.0.1` download servers, so the test harness
/// relaxes to [`neo_oracle::SsrfHostPolicy::AllowPrivate`] while still blocking
/// link-local and cloud-metadata destinations.
fn fast_sync_ssrf_policy() -> neo_oracle::SsrfHostPolicy {
    if cfg!(test) {
        neo_oracle::SsrfHostPolicy::AllowPrivate
    } else {
        neo_oracle::SsrfHostPolicy::Strict
    }
}

/// Appends `.sig` to the URL path component while preserving any query string
/// or fragment (e.g. pre-signed CDN/object-storage URLs).
fn append_sig_suffix_to_url(url: &str) -> Result<String> {
    let mut parsed =
        reqwest::Url::parse(url).with_context(|| format!("invalid URL '{url}' for .sig lookup"))?;
    let mut new_path = parsed.path().to_string();
    new_path.push_str(".sig");
    parsed.set_path(&new_path);
    Ok(parsed.into())
}

fn validate_http_url_with_policy(
    raw: &str,
    label: &str,
    policy: neo_oracle::SsrfHostPolicy,
) -> Result<reqwest::Url> {
    let parsed =
        reqwest::Url::parse(raw).with_context(|| format!("{label}: invalid URL '{raw}'"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => bail!("{label}: unsupported URL scheme '{other}' (expected http or https)"),
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        bail!("{label}: URL must include a host");
    }
    neo_oracle::validate_url_for_ssrf_with_policy(raw, policy)
        .map_err(|reason| anyhow::anyhow!("{label}: URL blocked by SSRF policy: {reason}"))?;
    Ok(parsed)
}

fn validate_http_url(raw: &str, label: &str) -> Result<reqwest::Url> {
    validate_http_url_with_policy(raw, label, fast_sync_ssrf_policy())
}

/// HTTP client for catalog, signature, and package fetches.
///
/// Installs [`neo_oracle::SsrfGuardDnsResolver`] so DNS rebinding cannot dial a
/// blocked address, and re-validates every redirect hop against the same host
/// policy (IP literals skip the DNS resolver).
fn fast_sync_http_client_builder() -> reqwest::ClientBuilder {
    fast_sync_http_client_builder_with_policy(fast_sync_ssrf_policy())
}

fn fast_sync_http_client_builder_with_policy(
    policy: neo_oracle::SsrfHostPolicy,
) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .dns_resolver(Arc::new(neo_oracle::SsrfGuardDnsResolver::new(policy)))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= FAST_SYNC_MAX_REDIRECTS {
                return attempt.error("too many redirects");
            }
            match neo_oracle::validate_url_for_ssrf_with_policy(attempt.url().as_str(), policy) {
                Ok(()) => attempt.follow(),
                Err(reason) => attempt.error(format!(
                    "fast sync redirect blocked by SSRF policy: {reason}"
                )),
            }
        }))
}

fn url_is_json_catalog(parsed: &reqwest::Url) -> bool {
    parsed.path().to_ascii_lowercase().ends_with(".json")
}

fn direct_package_file_name(
    parsed: &reqwest::Url,
    url: &str,
    expected_md5: Option<&str>,
) -> String {
    let lower_path = parsed.path().to_ascii_lowercase();
    let ext = if lower_path.ends_with(".zip") {
        "zip"
    } else if lower_path.ends_with(".ncsp") {
        "ncsp"
    } else {
        "acc"
    };
    let stem = if let Some(md5) = expected_md5 {
        md5.to_ascii_lowercase()
    } else {
        let digest = Crypto::sha256(url.as_bytes());
        format!("custom-{}", Hex::encode(&digest[..16]))
    };
    format!("{stem}.{ext}")
}

/// Validate explicit v4 download configuration without connecting to a
/// mirror. Private networks may use direct packages but have no NGD key.
pub(crate) fn check_indexed_download(settings: &FastSyncSection, network: u32) -> Result<()> {
    if matches!(
        resolve_download_target(settings, network)?,
        DownloadTarget::Catalog { .. }
    ) {
        ngd_network_key(network)?;
    }
    Ok(())
}

fn resolve_download_target(settings: &FastSyncSection, network: u32) -> Result<DownloadTarget> {
    let raw_url = catalog_source::effective_fast_sync_url(settings, network);
    let parsed = validate_http_url(raw_url, "fast sync")?;

    if url_is_json_catalog(&parsed) {
        return Ok(DownloadTarget::Catalog {
            catalog_url: raw_url.to_string(),
        });
    }

    let expected_md5 = match settings
        .md5
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(md5) => {
            if !is_valid_md5_hex(md5) {
                bail!(
                    "fast sync: invalid --fast-sync-md5 / [fast_sync].md5 '{md5}' (expected 32 hex chars)"
                );
            }
            Some(md5.to_ascii_lowercase())
        }
        None => None,
    };

    let file_name = direct_package_file_name(&parsed, raw_url, expected_md5.as_deref());
    Ok(DownloadTarget::DirectPackage {
        url: raw_url.to_string(),
        expected_md5,
        file_name,
    })
}

impl NgdNetworkPackages {
    /// Highest block any package of this network reaches.
    fn tip(&self) -> u32 {
        self.increment
            .iter()
            .map(|package| package.end)
            .chain([self.full.end])
            .max()
            .unwrap_or(0)
    }

    /// Picks the package to apply on top of `local_height`.
    ///
    /// The importer skips records at or below the local height, so any package
    /// with `start <= local_height < end` fits; the smallest such payload is
    /// the increment with the largest usable start. Otherwise the full archive
    /// is the only remaining option.
    fn select(&self, local_height: u32) -> Option<&NgdPackage> {
        self.increment
            .iter()
            .filter(|package| {
                package.is_usable() && package.start <= local_height && package.end > local_height
            })
            .max_by_key(|package| package.start)
            .or_else(|| self.full.is_usable().then_some(&self.full))
    }
}

/// Maps a network magic to the NGD catalog key.
fn ngd_network_key(network: u32) -> Result<&'static str> {
    match network {
        MAINNET_MAGIC => Ok("n3mainnet"),
        TESTNET_MAGIC => Ok("n3testnet"),
        other => bail!(
            "NGD data-package fast sync supports MainNet and TestNet only \
             (network magic 0x{other:08x})"
        ),
    }
}

/// A stopped first boot may leave only the persistent lock file.
/// Never interpret any database, marker or unreadable entry as fresh.
pub(crate) fn storage_dir_is_fresh(path: &str) -> bool {
    let path = Path::new(path);
    match path.try_exists() {
        Ok(false) => return true,
        Err(_) => return false,
        Ok(true) => {}
    }
    match fs::read_dir(path) {
        Ok(mut entries) => entries.all(|entry| {
            entry.is_ok_and(|e| {
                e.file_name() == crate::startup::STORE_WRITER_LOCK
                    && e.file_type().is_ok_and(|ty| ty.is_file())
                    && e.metadata().is_ok_and(|info| info.len() == 0)
            })
        }),
        Err(_) => false,
    }
}

/// Determines whether fast sync must fetch and verify a detached `.sig`
/// `ML-DSA-65` envelope for a downloaded `NCSP v3` package.
fn fast_sync_requires_ncsp_pqc_sig(version: u8, env_pqc_pin: bool, is_test: bool) -> bool {
    env_pqc_pin || (!is_test && version == 3)
}

/// The signed catalog still publishes one single-height checkpoint from before
/// v3. Keep this exception independent from explicitly trusted v4 indexes.
/// The importer independently verifies the original bytes, signer and anchors.
fn catalog_layout(
    settings: &FastSyncSection,
    network: u32,
    catalog_url: &str,
    package: &NgdPackage,
) -> ImportLayout {
    if network == MAINNET_MAGIC
        && settings.url.as_deref().is_none_or(|s| s.trim().is_empty())
        && settings
            .source_url
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        && catalog_url == catalog_source::NCSP_MAINNET_CATALOG_URL
        && package.start == 0
        && package.end == ImportLayout::CUTOFF_HEIGHT
        && package.path
            == "https://pub-7f54f8494e324512bd06c0d9fa3d86b8.r2.dev/mainnet/mainnet-15929943.ncsp"
        && package
            .sha256
            .eq_ignore_ascii_case(ImportLayout::CUTOFF_SHA256)
    {
        ImportLayout::Mainnet15929943
    } else {
        ImportLayout::V3
    }
}

/// A marked import may have committed part of the tail. Retry from the snapshot.
fn bootstrap_height(system: &NeoSystem) -> u32 {
    if crate::sync::ncsp::has_incomplete_ncsp_import(&system.store()) {
        0
    } else {
        system.current_block_index()
    }
}

fn require_fresh_ncsp_destination(local_height: u32) -> Result<()> {
    if local_height > 0 {
        bail!(
            "fast sync: refusing to overwrite existing chain at height {local_height} with an NCSP snapshot; \
             use --no-fast-sync to continue over P2P or choose a fresh --storage directory"
        );
    }
    Ok(())
}

/// Rejects fast-sync bootstrap of a full-chain `.ncsp` package (`start == 0`)
/// when the local store already has blocks above genesis, preventing accidental
/// store wipes of a lagging chain.
fn ensure_ncsp_bootstrap_allowed_for_height(
    package_path: &str,
    package_start: u32,
    local_height: u32,
) -> Result<()> {
    if package_start == 0 && package_path.to_ascii_lowercase().ends_with(".ncsp") {
        require_fresh_ncsp_destination(local_height)?;
    }
    Ok(())
}

/// A local package can belong to a private network with no NGD catalog.
/// A fresh or interrupted import must still verify the file itself.
pub(crate) fn check_installed_package_pin(
    system: &NeoSystem,
    settings: &FastSyncSection,
) -> Result<bool> {
    settings.validate_package_pin()?;
    anyhow::ensure!(
        settings.package_sha256.is_some(),
        "missing NCSP package pin"
    );
    if bootstrap_height(system) == 0 {
        return Ok(false);
    }
    let key = crate::sync::ncsp::detached_signature::pinned_pubkey_from_env()?;
    installed_indexed_snapshot(system, system.settings().network, key.as_deref(), settings)
}

/// Only the recorded source of a completed v4 restore can satisfy a file
/// pin on restart. A ledger at the same height alone is insufficient.
fn installed_indexed_snapshot(
    system: &NeoSystem,
    network: u32,
    operator: Option<&[u8; neo_cryptography::pqc::ML_DSA_65_PUBLIC_KEY_LEN]>,
    settings: &FastSyncSection,
) -> Result<bool> {
    let height = bootstrap_height(system);
    if height == 0 {
        return Ok(false);
    }
    let view = system.try_read_snapshot()?;
    let history = neo_system::snapshot_history::SnapshotHistory::read_bound(&view, network, height)
        .map_err(anyhow::Error::msg)?
        .filter(|h| h.version == crate::sync::ncsp::indexed::VERSION);
    if let Some(pin) = settings.package_sha256
        && !history
            .as_ref()
            .and_then(|h| h.source.as_ref())
            .is_some_and(|source| {
                source
                    .package_sha256
                    .eq_ignore_ascii_case(&Hex::encode(pin))
            })
    {
        bail!(
            "fast sync: installed indexed NCSP package SHA-256 is missing or does not match the requested pin"
        );
    }
    let Some(history) = history else {
        return Ok(false);
    };
    let ledger = neo_execution::LedgerContract::new();
    if ledger.current_index(&view)? != height
        || ledger.get_block_hash_by_index(&view, height)? != Some(ledger.current_hash(&view)?)
    {
        bail!("fast sync: local ledger tip is inconsistent with the indexed NCSP chain");
    }
    // An operator may explicitly carry the original pins across restarts.
    // Compare them at the imported height, even after additional live blocks.
    if let Some((pinned_height, root)) = crate::sync::ncsp::trusted_state_root_from_env()?
        && (pinned_height != history.height || root.to_string() != history.state_root)
    {
        bail!("fast sync: installed indexed NCSP does not match the trusted state root");
    }
    crate::sync::ncsp::indexed::check_installed_policy(settings, system.settings(), &history)?;
    let Some(source) = history.source else {
        // Older records do not identify the signer. Keep the original path.
        return Ok(false);
    };
    if let Some(key) = operator
        && source.operator_key_sha256 != Hex::encode(Crypto::sha256(key))
    {
        bail!("fast sync: installed indexed NCSP does not match the pinned operator key");
    }
    info!(
        target: "neo::fast_sync",
        local_height = height,
        imported_height = history.height,
        "fast sync: verified installed indexed NCSP source"
    );
    Ok(true)
}

/// Runs the automatic NGD or custom-URL package bootstrap on the live system.
///
/// Ordinary indexed restarts can reuse a completed local import. Explicit
/// import-only runs still resolve the catalog and enforce its height checks.
pub(crate) async fn run_ngd_fast_sync(
    system: &Arc<NeoSystem>,
    settings: &FastSyncSection,
    network: u32,
    storage_path: Option<&str>,
    temp_state_verifier: bool,
    import_only: bool,
) -> Result<()> {
    settings.validate_package_pin()?;
    let target = resolve_download_target(settings, network)?;
    let operator = if settings.trust_indexes {
        let key = crate::sync::ncsp::detached_signature::pinned_pubkey_from_env()?;
        let can_resume = !import_only && matches!(target, DownloadTarget::Catalog { .. });
        if (can_resume || settings.package_sha256.is_some())
            && installed_indexed_snapshot(system, network, key.as_deref(), settings)?
            && can_resume
        {
            ngd_network_key(network)?;
            return Ok(());
        }
        if settings.package_sha256.is_some()
            && [&settings.url, &settings.source_url]
                .into_iter()
                .all(|url| url.as_deref().is_none_or(|s| s.trim().is_empty()))
        {
            bail!(
                "an NCSP package pin requires a local package or an explicit indexed NCSP v4 URL or catalog"
            );
        }
        Some(
            key.context(
                "indexed NCSP requires an explicit operator key in NEO_NCSP_ML_DSA_PUBKEY",
            )?,
        )
    } else {
        None
    };
    let opts = DownloadOptions::from_connections(settings.connections);
    let cache_dir = PathBuf::from(&settings.cache_dir);

    let (download_url, package_path, expected_md5, layout, catalog_tip) = match target {
        DownloadTarget::Catalog { catalog_url } => {
            let network_key = ngd_network_key(network)?;
            let catalog = fetch_catalog(&catalog_url, operator.as_deref())
                .await
                .with_context(|| format!("fast sync: failed to fetch catalog {catalog_url}"))?;
            let packages = catalog
                .network(network_key)
                .with_context(|| format!("fast sync: catalog has no '{network_key}' packages"))?;

            let local_height = bootstrap_height(system);
            if operator.is_some() && packages.full.start != 0 {
                bail!("indexed NCSP catalog must start at genesis");
            }
            let tip = packages.tip();
            if operator.is_some() && tip == 0 {
                bail!("indexed NCSP catalog is empty");
            }
            if local_height >= tip {
                info!(
                    target: "neo::fast_sync",
                    local_height,
                    tip,
                    "fast sync: local chain is at or above the catalog tip; skipping"
                );
                return Ok(());
            }

            let Some(package) = packages.select(local_height) else {
                bail!(
                    "fast sync: no usable package for {network_key} at height {local_height} \
                     (catalog tip {tip})"
                );
            };
            if operator.is_some() {
                if package.start != 0 {
                    bail!("indexed NCSP catalog must start at genesis");
                }
                require_fresh_ncsp_destination(local_height)?;
            }
            let url = validate_http_url(&package.path, "fast sync catalog package")?;
            ensure_ncsp_bootstrap_allowed_for_height(url.path(), package.start, local_height)?;
            info!(
                target: "neo::fast_sync",
                catalog = %catalog_url,
                package = %package.path,
                start = package.start,
                end = package.end,
                local_height,
                connections = opts.connections,
                "fast sync: selected data package from catalog"
            );
            let selected = catalog_layout(settings, network, &catalog_url, package);
            if package
                .sha256
                .eq_ignore_ascii_case(ImportLayout::CUTOFF_SHA256)
                && (settings.trust_indexes || selected != ImportLayout::Mainnet15929943)
            {
                bail!(
                    "the published compact MainNet v2 checkpoint is only accepted via the default catalog without index trust. Select a signed indexed package for execution history"
                );
            }
            let dest = cache_dir.join(catalog_package_file_name(package, &url));
            (
                package.path.clone(),
                dest,
                Some(package.preferred_checksum()),
                selected,
                Some(package.end),
            )
        }
        DownloadTarget::DirectPackage {
            url,
            expected_md5,
            file_name,
        } => {
            // The cache name uses only the parsed URL path for its extension.
            if operator.is_some() || file_name.ends_with(".ncsp") {
                require_fresh_ncsp_destination(bootstrap_height(system))?;
            }
            info!(
                target: "neo::fast_sync",
                url = %url,
                has_md5 = expected_md5.is_some(),
                connections = opts.connections,
                "fast sync: using custom package download URL"
            );
            let dest = cache_dir.join(file_name);
            (url, dest, expected_md5, ImportLayout::V3, None)
        }
    };

    fs::create_dir_all(&cache_dir)
        .with_context(|| format!("fast sync: failed to create {}", cache_dir.display()))?;
    let received = std::time::Instant::now();
    download_package_with_options(&download_url, &package_path, expected_md5.as_deref(), opts)
        .await?;

    info!(
        target: "neo::fast_sync",
        package = %package_path.display(),
        elapsed_ms = received.elapsed().as_secs_f64() * 1_000.0,
        "fast sync: package ready for import"
    );
    if layout == ImportLayout::Mainnet15929943 || crate::sync::ncsp::is_ncsp_file(&package_path)? {
        let mut sig_path = package_path.as_os_str().to_os_string();
        sig_path.push(".sig");
        let sig_path = PathBuf::from(sig_path);
        let env_pqc_pin = operator.is_some()
            || crate::sync::ncsp::detached_signature::pinned_pubkey_from_env()?.is_some();
        let version = crate::sync::ncsp::peek_ncsp_version(&package_path)
            .ok()
            .flatten()
            .unwrap_or(0);
        let indexed = crate::sync::ncsp::indexed::VERSION;
        if settings.trust_indexes && version != indexed {
            bail!("--trust-ncsp-indexes requires an indexed NCSP v{indexed} package");
        }
        if !settings.trust_indexes && version == indexed {
            bail!(
                "indexed NCSP requires --trust-ncsp-indexes and an explicitly pinned operator key"
            );
        }
        if !settings.trust_indexes && version != layout.version() {
            bail!(
                "fast sync: unsupported NCSP version {version} in '{}' (expected v{} for this source)",
                package_path.display(),
                layout.version()
            );
        }
        // An extensionless URL can also deliver an NCSP. Recheck the live store.
        require_fresh_ncsp_destination(bootstrap_height(system))?;
        let require_pqc_sig = settings.trust_indexes
            || layout == ImportLayout::Mainnet15929943
            || fast_sync_requires_ncsp_pqc_sig(version, env_pqc_pin, cfg!(test));
        if !require_pqc_sig && expected_md5.is_some() {
            warn!(
                target: "neo::fast_sync",
                package = %package_path.display(),
                version,
                "NCSP package checksum verified; set NEO_NCSP_ML_DSA_PUBKEY to require detached ML-DSA-65 signature verification"
            );
        }
        if require_pqc_sig {
            let sig_url = append_sig_suffix_to_url(&download_url)?;
            validate_http_url(&sig_url, "fast sync NCSP package signature")?;
            let client = fast_sync_http_client_builder()
                .connect_timeout(Duration::from_secs(30))
                .timeout(CATALOG_TIMEOUT)
                .build()?;
            let sig_resp = client.get(&sig_url).send().await?.error_for_status()?;
            let sig_bytes = read_bounded_bytes(
                sig_resp,
                crate::sync::ncsp::detached_signature::NCSP_SIG_ENVELOPE_LEN,
                "fast sync NCSP package ML-DSA-65 signature",
            )
            .await?;
            fs::write(&sig_path, &sig_bytes)
                .with_context(|| format!("write NCSP package signature {}", sig_path.display()))?;
        }
        let summary = if let Some(key) = operator.as_deref() {
            crate::sync::ncsp::indexed::import_with_key(
                system,
                &package_path,
                key,
                catalog_tip,
                settings,
            )
        } else {
            crate::sync::ncsp::import_downloaded_ncsp(system, &package_path, layout)
        }
        .context("fast sync: failed to verify and import the NCSP package")?;
        if !settings.keep_package {
            let _ = fs::remove_file(&sig_path);
        }
        info!(
            target: "neo::fast_sync",
            final_height = summary.final_height,
            traceable_empty_blocks_folded = summary.traceable_empty_blocks_folded,
            traceable_tx_blocks = summary.traceable_tx_blocks,
            epoch_roots_verified = summary.epoch_roots_verified,
            tip_witness_verified = summary.tip_witness_verified,
            elapsed_secs = summary.elapsed_secs,
            "fast sync: NCSP v{version} import complete"
        );
    } else {
        if settings.trust_indexes {
            bail!("--trust-ncsp-indexes cannot fall back to a block archive");
        }
        if crate::sync::ncsp::has_incomplete_ncsp_import(&system.store()) {
            bail!(
                "fast sync: a block archive cannot resume an incomplete NCSP import. Retry with a verified NCSP package"
            );
        }
        if temp_state_verifier && let Some(handlers) = system.state_commit_handlers() {
            // Downloaded package is a legacy `.acc` archive, not `.ncsp`: silence
            // the temporary StateService verifier so `.acc` import pays zero MPT cost.
            handlers.set_state_root_enabled(false);
            let _ = handlers.shutdown_async_pipeline(Duration::from_secs(30));
        }
        let summary = crate::sync::import_acc::import_acc_file(system, &package_path, storage_path)
            .context("fast sync: failed to import the data package")?;
        crate::startup::log_acc_import_summary(&summary);
        info!(
            target: "neo::fast_sync",
            imported = summary.imported,
            skipped = summary.skipped,
            final_height = summary.final_height,
            elapsed_secs = summary.elapsed_secs,
            "fast sync: import complete"
        );
    }

    if !settings.keep_package {
        let _ = fs::remove_file(&package_path);
        let _ = fs::remove_file(verified_marker_path(&package_path));
        let mut sig_path = package_path.as_os_str().to_os_string();
        sig_path.push(".sig");
        let _ = fs::remove_file(PathBuf::from(sig_path));
        info!(
            target: "neo::fast_sync",
            "fast sync: removed package archive (set [fast_sync] keep_package = true or --fast-sync-keep-package to keep it)"
        );
    }
    Ok(())
}

impl NgdCatalog {
    fn network(&self, key: &str) -> Option<&NgdNetworkPackages> {
        match key {
            "n3mainnet" => self.n3mainnet.as_ref(),
            "n3testnet" => self.n3testnet.as_ref(),
            _ => None,
        }
    }
}

fn part_data_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn part_meta_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part.meta");
    PathBuf::from(os)
}

fn verified_marker_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".verified");
    PathBuf::from(os)
}

async fn read_bounded_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        bail!("{label} content-length {len} exceeds {max_bytes} bytes");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            bail!("{label} exceeds {max_bytes} byte limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn fetch_catalog(
    source_url: &str,
    operator: Option<&[u8; neo_cryptography::pqc::ML_DSA_65_PUBLIC_KEY_LEN]>,
) -> Result<NgdCatalog> {
    validate_http_url(source_url, "fast sync catalog")?;
    let client = fast_sync_http_client_builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(CATALOG_TIMEOUT)
        .build()?;
    let response = client.get(source_url).send().await?.error_for_status()?;
    let bytes = read_bounded_bytes(response, MAX_CATALOG_BYTES, "fast sync catalog").await?;
    // The same explicit operator must attest to both the catalog and
    // package, even at a URL whose ordinary block catalog is unsigned.
    let verify_pk = if let Some(key) = operator {
        Some(Box::new(*key))
    } else {
        let env_pk = crate::sync::ncsp::detached_signature::pinned_pubkey_from_env()?;
        match catalog_source::catalog_signature_policy(source_url) {
            catalog_source::CatalogSignaturePolicy::None => None,
            catalog_source::CatalogSignaturePolicy::Required => {
                Some(crate::sync::ncsp::published_trust::import_verifying_pubkey()?)
            }
            catalog_source::CatalogSignaturePolicy::IfPubkeyPresent => env_pk,
        }
    };
    if let Some(pinned_pk) = verify_pk {
        let sig_url = append_sig_suffix_to_url(source_url)?;
        validate_http_url(&sig_url, "fast sync catalog signature")?;
        let sig_resp = client.get(&sig_url).send().await?.error_for_status()?;
        let sig_bytes = read_bounded_bytes(
            sig_resp,
            crate::sync::ncsp::detached_signature::NCSP_SIG_ENVELOPE_LEN,
            "fast sync catalog ML-DSA-65 signature",
        )
        .await?;
        crate::sync::ncsp::detached_signature::verify_ncsp_catalog_pqc_signature(
            &bytes, &sig_bytes, &pinned_pk,
        )?;
        info!(
            target: "neo::fast_sync",
            catalog = %source_url,
            "fast sync catalog ML-DSA-65 signature verified"
        );
    }
    let catalog: NgdCatalog = serde_json::from_slice(&bytes)?;
    Ok(catalog)
}

/// Parses `Content-Range: bytes 0-0/<total>` (ignoring `*`).
fn parse_content_range_total(header_value: &str) -> Option<u64> {
    let trimmed = header_value.trim();
    let rest = trimmed.strip_prefix("bytes ")?;
    let (_, total_str) = rest.split_once('/')?;
    let total_str = total_str.trim();
    if total_str == "*" {
        return None;
    }
    total_str.parse::<u64>().ok()
}

/// Probes whether `url` supports ranged byte reads and returns the total size.
async fn probe_range_total(client: &reqwest::Client, url: &str) -> Result<Option<u64>> {
    let resp = tokio::time::timeout(
        PROBE_TIMEOUT,
        client
            .get(url)
            .header(reqwest::header::RANGE, "bytes=0-0")
            .send(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("range probe timed out"))??;

    if resp.status().as_u16() != 206 {
        return Ok(None);
    }
    let total = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range_total);
    if total.is_some_and(|n| n > MAX_DOWNLOAD_BYTES) {
        bail!("fast sync package size exceeds {MAX_DOWNLOAD_BYTES} byte cap");
    }
    Ok(total)
}

fn check_verified_marker(dest: &Path, url: &str) -> bool {
    let marker_path = verified_marker_path(dest);
    let Ok(bytes) = fs::read(&marker_path) else {
        return false;
    };
    let Ok(marker) = serde_json::from_slice::<VerifiedMarker>(&bytes) else {
        return false;
    };
    let Ok(meta) = dest.metadata() else {
        return false;
    };
    marker.url == url && meta.len() == marker.size && verify_package_archive_header(dest).is_ok()
}

fn write_verified_marker(dest: &Path, url: &str, size: u64) -> Result<()> {
    let marker = VerifiedMarker {
        url: url.to_string(),
        size,
    };
    let bytes = serde_json::to_vec(&marker)?;
    fs::write(verified_marker_path(dest), bytes)?;
    Ok(())
}

/// Validates that `path` is either a readable `.zip` containing an `.acc` entry
/// or a raw `.acc` payload with a sane `(start, count)` header and first block size.
fn verify_package_archive_header(path: &Path) -> Result<()> {
    use std::io::Seek;

    let mut file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let len = file.metadata()?.len();
    if len < 12 {
        bail!("package file {} is too small ({len} bytes)", path.display());
    }
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;

    if magic == *b"NCSP" {
        if crate::sync::ncsp::peek_ncsp_version(path)? == Some(crate::sync::ncsp::indexed::VERSION)
        {
            return crate::sync::ncsp::indexed::check_header(path);
        }
        return crate::sync::ncsp::verify_ncsp_file_header(path);
    }

    if magic == *b"PK\x03\x04" {
        let archive = zip::ZipArchive::new(file)
            .with_context(|| format!("invalid zip archive {}", path.display()))?;
        let has_acc = archive
            .file_names()
            .filter_map(Result::ok)
            .any(|name| name.to_ascii_lowercase().ends_with(".acc"));
        if !has_acc {
            bail!("zip archive {} contains no .acc entry", path.display());
        }
        return Ok(());
    }

    let mut header = [0u8; 12];
    file.read_exact(&mut header)?;
    let _start = u32::from_le_bytes(header[0..4].try_into().expect("4 bytes"));
    let count = u32::from_le_bytes(header[4..8].try_into().expect("4 bytes"));
    let first_block_size = u32::from_le_bytes(header[8..12].try_into().expect("4 bytes"));
    if count == 0 {
        bail!("raw .acc package {} declares zero blocks", path.display());
    }
    if first_block_size == 0 || first_block_size > MAX_ACC_BLOCK_SIZE {
        bail!(
            "raw .acc package {} has invalid first block size {first_block_size}",
            path.display()
        );
    }
    Ok(())
}

async fn verify_downloaded_file(path: &Path, expected_checksum: Option<&str>) -> Result<()> {
    if let Some(expected) = expected_checksum {
        let owned = path.to_path_buf();
        if is_valid_sha256_hex(expected) {
            let actual = tokio::task::spawn_blocking(move || file_sha256_hex(&owned)).await??;
            if !actual.eq_ignore_ascii_case(expected) {
                bail!("SHA-256 mismatch: expected {expected}, got {actual}");
            }
            return Ok(());
        }
        let actual = tokio::task::spawn_blocking(move || file_md5_hex(&owned)).await??;
        if !actual.eq_ignore_ascii_case(expected) {
            bail!("MD5 mismatch: expected {expected}, got {actual}");
        }
        return Ok(());
    }
    let owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || verify_package_archive_header(&owned)).await??;
    Ok(())
}

fn load_or_init_part_meta(
    meta_path: &Path,
    url: &str,
    total_len: u64,
    segment_bytes: u64,
) -> (PartMeta, bool) {
    let seg_count = total_len.div_ceil(segment_bytes) as usize;
    if let Ok(bytes) = fs::read(meta_path)
        && let Ok(meta) = serde_json::from_slice::<PartMeta>(&bytes)
        && meta.url == url
        && meta.total_len == total_len
        && meta.segment_bytes == segment_bytes
        && meta.completed.len() == seg_count
    {
        return (meta, true);
    }
    (
        PartMeta {
            url: url.to_string(),
            total_len,
            segment_bytes,
            completed: vec![false; seg_count],
        },
        false,
    )
}

fn save_part_meta(meta_path: &Path, meta: &PartMeta) -> Result<()> {
    let bytes = serde_json::to_vec(meta)?;
    let tmp_path = {
        let mut os = meta_path.as_os_str().to_os_string();
        os.push(".tmp");
        PathBuf::from(os)
    };
    fs::write(&tmp_path, bytes)?;
    let _ = fs::remove_file(meta_path);
    fs::rename(&tmp_path, meta_path)?;
    Ok(())
}

fn segment_bounds(seg_idx: usize, segment_bytes: u64, total_len: u64) -> (u64, u64) {
    let start = (seg_idx as u64) * segment_bytes;
    let end = start
        .saturating_add(segment_bytes)
        .min(total_len)
        .saturating_sub(1);
    (start, end)
}

async fn fetch_segment_with_retry(
    client: &reqwest::Client,
    url: &str,
    seg_idx: usize,
    start: u64,
    end: u64,
) -> Result<Option<Vec<u8>>> {
    let expected_len = (end - start + 1) as usize;
    let range_header = format!("bytes={start}-{end}");
    let mut last_err = None;

    for attempt in 1..=SEGMENT_MAX_ATTEMPTS {
        let res = async {
            let response = client
                .get(url)
                .header(reqwest::header::RANGE, &range_header)
                .send()
                .await?;
            let status = response.status();
            if matches!(status.as_u16(), 200 | 416) {
                // The server ignored the range or it no longer fits the resource.
                return Ok(None);
            }
            if status.as_u16() != 206 {
                bail!("expected HTTP 206 for {range_header}, got {status}");
            }
            let mut buf = Vec::with_capacity(expected_len);
            let mut stream = response.bytes_stream();
            while let Some(chunk) = tokio::time::timeout(DOWNLOAD_CHUNK_IDLE_TIMEOUT, stream.next())
                .await
                .map_err(|_| anyhow::anyhow!("segment {seg_idx} stalled while reading chunk"))?
            {
                let chunk = chunk?;
                if buf.len().saturating_add(chunk.len()) > expected_len {
                    bail!("segment {seg_idx} returned more bytes than requested ({expected_len})");
                }
                buf.extend_from_slice(&chunk);
            }
            if buf.len() != expected_len {
                bail!(
                    "segment {seg_idx} short read: got {} bytes, expected {expected_len}",
                    buf.len()
                );
            }
            Ok::<_, anyhow::Error>(Some(buf))
        }
        .await;

        match res {
            Ok(data) => return Ok(data),
            Err(err) => {
                last_err = Some(err);
                if attempt < SEGMENT_MAX_ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt))).await;
                }
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("segment {seg_idx} failed"))).with_context(
        || format!("fast sync: failed downloading segment {seg_idx} ({range_header})"),
    )
}

enum RangeDownload {
    Complete,
    /// The writer saved a non-empty bitmap before a segment exhausted its retries.
    Partial(anyhow::Error),
}

/// Downloads `url` to `dest` concurrently across `opts.connections` HTTP `Range`
/// workers, persisting segment completion in `<dest>.part.meta` for safe resume.
async fn download_parallel_ranges(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    total_len: u64,
    expected_md5: Option<&str>,
    opts: DownloadOptions,
) -> Result<RangeDownload> {
    let part_path = part_data_path(dest);
    let meta_path = part_meta_path(dest);
    let (mut meta, resumed) =
        load_or_init_part_meta(&meta_path, url, total_len, opts.segment_bytes);

    let part_valid = resumed && part_path.metadata().is_ok_and(|m| m.len() == total_len);
    if !part_valid {
        meta.completed.fill(false);
        let file = tokio::fs::File::create(&part_path).await?;
        file.set_len(total_len).await?;
        drop(file);
        save_part_meta(&meta_path, &meta)?;
    }

    let pending: Vec<usize> = meta
        .completed
        .iter()
        .enumerate()
        .filter_map(|(idx, &done)| (!done).then_some(idx))
        .collect();
    let already_bytes: u64 = meta
        .completed
        .iter()
        .enumerate()
        .filter(|&(_, &done)| done)
        .map(|(idx, _)| {
            let (s, e) = segment_bounds(idx, opts.segment_bytes, total_len);
            e - s + 1
        })
        .sum();

    info!(
        target: "neo::fast_sync",
        url = %url,
        total_mb = format_args!("{:.1}", total_len as f64 / (1024.0 * 1024.0)),
        resumed_mb = format_args!("{:.1}", already_bytes as f64 / (1024.0 * 1024.0)),
        pending_segments = pending.len(),
        total_segments = meta.completed.len(),
        connections = opts.connections,
        segment_mb = opts.segment_bytes / (1024 * 1024),
        "fast sync: starting parallel HTTP Range download"
    );

    if !pending.is_empty() {
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<(usize, u64, Vec<u8>)>(opts.connections.max(1));
        let writer_part = part_path.clone();
        let writer_meta_path = meta_path.clone();
        let writer_url = url.to_string();
        let writer_connections = opts.connections;
        let writer_task = tokio::spawn(async move {
            let mut file = tokio::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&writer_part)
                .await?;
            let mut downloaded = already_bytes;
            let mut interval_bytes = 0u64;
            let mut written_since_checkpoint = 0usize;
            let started = Instant::now();
            let mut last_log = Instant::now();

            while let Some((seg_idx, offset, data)) = rx.recv().await {
                file.seek(SeekFrom::Start(offset)).await?;
                file.write_all(&data).await?;
                let len = data.len() as u64;
                downloaded = downloaded.saturating_add(len);
                interval_bytes = interval_bytes.saturating_add(len);
                meta.completed[seg_idx] = true;
                written_since_checkpoint += 1;
                if written_since_checkpoint >= META_CHECKPOINT_INTERVAL {
                    file.flush().await?;
                    save_part_meta(&writer_meta_path, &meta)?;
                    written_since_checkpoint = 0;
                }
                if last_log.elapsed() >= PROGRESS_INTERVAL {
                    let secs = last_log.elapsed().as_secs_f64().max(0.001);
                    let inst_mbps = (interval_bytes as f64 / (1024.0 * 1024.0)) / secs;
                    let pct = (downloaded as f64 * 100.0) / (total_len.max(1) as f64);
                    info!(
                        target: "neo::fast_sync",
                        downloaded_mb = format_args!("{:.1}", downloaded as f64 / (1024.0 * 1024.0)),
                        total_mb = format_args!("{:.1}", total_len as f64 / (1024.0 * 1024.0)),
                        progress_pct = format_args!("{pct:.1}"),
                        rate_mb_per_s = format_args!("{inst_mbps:.2}"),
                        connections = writer_connections,
                        elapsed_secs = format_args!("{:.1}", started.elapsed().as_secs_f64()),
                        "fast sync: downloading package"
                    );
                    interval_bytes = 0;
                    last_log = Instant::now();
                }
            }
            file.flush().await?;
            file.sync_all().await?;
            save_part_meta(&writer_meta_path, &meta)?;
            Ok::<(PartMeta, u64), anyhow::Error>((meta, downloaded))
        });

        let fetch_url = url.to_string();
        let mut stream = futures::stream::iter(pending.into_iter().map(|seg_idx| {
            let client = client.clone();
            let url = fetch_url.clone();
            let (start, end) = segment_bounds(seg_idx, opts.segment_bytes, total_len);
            async move {
                let data = fetch_segment_with_retry(&client, &url, seg_idx, start, end).await?;
                Ok::<_, anyhow::Error>((seg_idx, start, data))
            }
        }))
        .buffer_unordered(opts.connections);

        let mut fetch_err: Option<anyhow::Error> = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok((seg_idx, start, Some(data))) => {
                    if tx.send((seg_idx, start, data)).await.is_err() {
                        fetch_err = Some(anyhow::anyhow!("fast sync writer task exited early"));
                        break;
                    }
                }
                // Drain the writer before falling back to an ordinary GET.
                Ok((_, _, None)) => break,
                Err(err) => {
                    fetch_err = Some(err);
                    break;
                }
            }
        }
        drop(stream);
        drop(tx);
        let (final_meta, _downloaded) = writer_task
            .await
            .context("fast sync writer task panicked")??;
        if let Some(err) = fetch_err {
            if final_meta.completed.iter().any(|&done| done) {
                return Ok(RangeDownload::Partial(err));
            }
            return Err(err);
        }
        if final_meta.completed.iter().any(|&done| !done) {
            bail!("fast sync: server no longer honors byte ranges for {writer_url}");
        }
    }

    if let Err(err) = verify_downloaded_file(&part_path, expected_md5).await {
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(&meta_path);
        return Err(err);
    }

    let _ = fs::remove_file(dest);
    fs::rename(&part_path, dest).with_context(|| {
        format!(
            "fast sync: failed moving {} -> {}",
            part_path.display(),
            dest.display()
        )
    })?;
    let _ = fs::remove_file(&meta_path);
    if expected_md5.is_none() {
        let _ = write_verified_marker(dest, url, total_len);
    }
    info!(
        target: "neo::fast_sync",
        path = %dest.display(),
        size_mb = format_args!("{:.1}", total_len as f64 / (1024.0 * 1024.0)),
        verified_md5 = expected_md5.is_some(),
        "fast sync: package archive downloaded and verified"
    );
    Ok(RangeDownload::Complete)
}

/// Downloads `url` to `dest` with range resume and verification.
///
/// Uses concurrent HTTP `Range` segments when `opts.connections > 1` and the
/// server supports `206 Partial Content` on a file at least
/// `opts.min_parallel_bytes` large; otherwise falls back cleanly to
/// single-stream download with resume.
async fn download_package_with_options(
    url: &str,
    dest: &Path,
    expected_md5: Option<&str>,
    opts: DownloadOptions,
) -> Result<()> {
    if dest.is_file() {
        if let Some(expected) = expected_md5 {
            let path = dest.to_path_buf();
            let is_sha256 = is_valid_sha256_hex(expected);
            let existing = tokio::task::spawn_blocking(move || {
                if is_sha256 {
                    file_sha256_hex(&path)
                } else {
                    file_md5_hex(&path)
                }
            })
            .await??;
            let label = if is_sha256 { "SHA-256" } else { "MD5" };
            if existing.eq_ignore_ascii_case(expected) {
                info!(
                    target: "neo::fast_sync",
                    path = %dest.display(),
                    digest = label,
                    "fast sync: package archive already verified; reusing it"
                );
                return Ok(());
            }
            warn!(
                target: "neo::fast_sync",
                path = %dest.display(),
                digest = label,
                "fast sync: local package archive does not match expected checksum; re-downloading"
            );
        } else if check_verified_marker(dest, url) {
            info!(
                target: "neo::fast_sync",
                path = %dest.display(),
                "fast sync: custom package archive already verified; reusing it"
            );
            return Ok(());
        }
    }

    validate_http_url(url, "fast sync package")?;
    let client = fast_sync_http_client_builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(DOWNLOAD_CHUNK_IDLE_TIMEOUT)
        .pool_max_idle_per_host(opts.connections)
        .build()?;

    let mut attempted_ranges = false;
    if opts.connections > 1 {
        match probe_range_total(&client, url).await {
            Ok(Some(total_len)) if total_len >= opts.min_parallel_bytes => {
                attempted_ranges = true;
                // A single-stream resume sees only `dest`. Give the saved, possibly
                // non-contiguous segments one serial recovery pass first.
                for connections in [opts.connections, 1] {
                    let pass = DownloadOptions {
                        connections,
                        ..opts
                    };
                    let err = match download_parallel_ranges(
                        &client,
                        url,
                        dest,
                        total_len,
                        expected_md5,
                        pass,
                    )
                    .await
                    {
                        Ok(RangeDownload::Complete) => return Ok(()),
                        Ok(RangeDownload::Partial(err)) if connections > 1 => {
                            warn!(
                                target: "neo::fast_sync",
                                error = %err,
                                "fast sync: retrying missing byte ranges on one connection"
                            );
                            continue;
                        }
                        Ok(RangeDownload::Partial(err)) | Err(err) => err,
                    };
                    warn!(
                        target: "neo::fast_sync",
                        error = %err,
                        "fast sync: Range download failed; falling back to single-stream resume"
                    );
                    break;
                }
            }
            Ok(Some(total_len)) => {
                info!(
                    target: "neo::fast_sync",
                    total_bytes = total_len,
                    min_parallel_bytes = opts.min_parallel_bytes,
                    "fast sync: package below parallel threshold; using single-stream download"
                );
            }
            Ok(None) => {
                info!(
                    target: "neo::fast_sync",
                    "fast sync: server did not advertise HTTP 206 Range; using single-stream download"
                );
            }
            Err(err) => {
                warn!(
                    target: "neo::fast_sync",
                    error = %err,
                    "fast sync: range probe failed; using single-stream download"
                );
            }
        }
    }

    for attempt in 1..=DOWNLOAD_ATTEMPTS {
        match download_attempt_single(&client, url, dest, expected_md5).await {
            Ok(()) => {
                if attempted_ranges {
                    let _ = fs::remove_file(part_meta_path(dest));
                    let _ = fs::remove_file(part_data_path(dest));
                }
                return Ok(());
            }
            Err(error) => {
                warn!(
                    target: "neo::fast_sync",
                    attempt,
                    total = DOWNLOAD_ATTEMPTS,
                    error = %error,
                    "fast sync: download attempt failed; retrying"
                );
                if attempt < DOWNLOAD_ATTEMPTS {
                    tokio::time::sleep(RETRY_DELAY).await;
                }
            }
        }
    }
    bail!("fast sync: download failed after {DOWNLOAD_ATTEMPTS} attempts: {url}")
}

#[cfg(test)]
async fn download_package(url: &str, dest: &Path, expected_md5: &str) -> Result<()> {
    download_package_with_options(
        url,
        dest,
        Some(expected_md5),
        DownloadOptions::from_connections(1),
    )
    .await
}

#[cfg(test)]
async fn download_attempt(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected_md5: &str,
) -> Result<()> {
    download_attempt_single(client, url, dest, Some(expected_md5)).await
}

async fn download_attempt_single(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected_md5: Option<&str>,
) -> Result<()> {
    let resume_from = if dest.is_file() {
        dest.metadata()?.len()
    } else {
        0
    };
    let mut request = client.get(url);
    if resume_from > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
    }
    let response = request.send().await?;
    let status = response.status();
    if status.as_u16() == 416 {
        let _ = tokio::fs::remove_file(dest).await;
        bail!("range not satisfiable; partial file discarded");
    }
    if !status.is_success() {
        bail!("HTTP {status}");
    }
    let resuming = if status.as_u16() == 206 && resume_from > 0 {
        let expected_prefix = format!("bytes {resume_from}-");
        let valid_range = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|cr| cr.starts_with(&expected_prefix));
        if !valid_range {
            bail!(
                "HTTP 206 Content-Range mismatch for resume offset {resume_from} (expected prefix '{expected_prefix}')"
            );
        }
        true
    } else {
        false
    };
    let mut file = if resuming {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(dest)
            .await?
    } else {
        tokio::fs::File::create(dest).await?
    };

    let total = match response.content_length() {
        Some(len) if resuming => Some(
            resume_from
                .checked_add(len)
                .ok_or_else(|| anyhow::anyhow!("fast sync content length overflow"))?,
        ),
        other => other,
    };
    if total.is_some_and(|bytes| bytes > MAX_DOWNLOAD_BYTES) {
        bail!("fast sync package download exceeds maximum byte cap");
    }
    let mut downloaded = if resuming { resume_from } else { 0 };
    if downloaded > MAX_DOWNLOAD_BYTES {
        bail!("fast sync resume offset exceeds maximum byte cap");
    }
    let use_inline_sha256 = !resuming && expected_md5.is_some_and(is_valid_sha256_hex);
    let mut inline_md5 = (!resuming && expected_md5.is_some() && !use_inline_sha256).then(Md5::new);
    let mut inline_sha256 = use_inline_sha256.then(neo_cryptography::Sha256Hasher::new);
    let mut interval_bytes: u64 = 0;
    let mut last_log = Instant::now();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = tokio::time::timeout(DOWNLOAD_CHUNK_IDLE_TIMEOUT, stream.next())
        .await
        .map_err(|_| anyhow::anyhow!("fast sync download stalled while reading chunk"))?
    {
        let chunk = chunk?;
        let len = chunk.len() as u64;
        downloaded = downloaded
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("fast sync download size overflow"))?;
        if downloaded > MAX_DOWNLOAD_BYTES {
            bail!("fast sync package exceeded maximum download cap");
        }
        if let Some(hasher) = inline_md5.as_mut() {
            hasher.update(&chunk);
        }
        if let Some(hasher) = inline_sha256.as_mut() {
            hasher.update(&chunk);
        }
        file.write_all(&chunk).await?;
        interval_bytes = interval_bytes.saturating_add(len);
        if last_log.elapsed() >= PROGRESS_INTERVAL {
            let elapsed_secs = last_log.elapsed().as_secs_f64().max(0.001);
            let rate = (interval_bytes as f64 / (1024.0 * 1024.0)) / elapsed_secs;
            info!(
                target: "neo::fast_sync",
                downloaded_mb = (downloaded / 1024 / 1024),
                total_mb = total.map(|len| len / 1024 / 1024),
                rate_mb_per_s = format_args!("{rate:.1}"),
                "fast sync: downloading package"
            );
            interval_bytes = 0;
            last_log = Instant::now();
        }
    }
    file.flush().await?;
    drop(file);

    if let Some(expected) = expected_md5 {
        let is_sha256 = is_valid_sha256_hex(expected);
        let actual = if let Some(hasher) = inline_sha256 {
            Hex::encode(hasher.finalize().as_slice())
        } else if let Some(hasher) = inline_md5 {
            Hex::encode(hasher.finalize().as_slice())
        } else {
            let path = dest.to_path_buf();
            tokio::task::spawn_blocking(move || {
                if is_sha256 {
                    file_sha256_hex(&path)
                } else {
                    file_md5_hex(&path)
                }
            })
            .await??
        };
        let label = if is_sha256 { "SHA-256" } else { "MD5" };
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = fs::remove_file(dest);
            bail!("{label} mismatch: expected {expected}, got {actual}");
        }
    } else if let Err(err) = verify_downloaded_file(dest, None).await {
        let _ = fs::remove_file(dest);
        return Err(err);
    } else {
        let _ = write_verified_marker(dest, url, downloaded);
    }
    info!(
        target: "neo::fast_sync",
        path = %dest.display(),
        size = downloaded,
        "fast sync: package archive downloaded and verified"
    );
    Ok(())
}

/// Extracts the `.acc` payload from the package archive.
///
/// Only the file name of the entry is trusted; directory components of the
/// archive entry are dropped so a malicious archive cannot write outside
/// `cache_dir`.
#[cfg(test)]
fn extract_acc(zip_path: &Path, cache_dir: &Path) -> Result<PathBuf> {
    let file = fs::File::open(zip_path).with_context(|| format!("open {}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)?;
    let entry_name = archive
        .file_names()
        .filter_map(Result::ok)
        .find(|name| name.to_ascii_lowercase().ends_with(".acc"))
        .map(std::borrow::Cow::into_owned)
        .with_context(|| format!("no .acc entry in {}", zip_path.display()))?;
    let file_name = Path::new(&entry_name).file_name().map_or_else(
        || "package.acc".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let out_path = cache_dir.join(file_name);
    let mut entry = archive.by_name(&entry_name)?;
    if entry.size() > MAX_ACC_EXTRACT_BYTES {
        bail!(
            "fast sync archive entry '{}' size {} exceeds {} byte limit",
            entry_name,
            entry.size(),
            MAX_ACC_EXTRACT_BYTES
        );
    }
    let mut out = fs::File::create(&out_path)?;
    if let Err(err) = copy_bounded(&mut entry, &mut out, MAX_ACC_EXTRACT_BYTES) {
        drop(out);
        let _ = fs::remove_file(&out_path);
        return Err(err);
    }
    Ok(out_path)
}

#[cfg(test)]
fn copy_bounded<R: Read, W: std::io::Write>(
    reader: &mut R,
    writer: &mut W,
    limit: u64,
) -> Result<u64> {
    let mut limited = reader.by_ref().take(limit.saturating_add(1));
    let copied = std::io::copy(&mut limited, writer)?;
    if copied > limit {
        bail!("fast sync archive entry exceeds {limit} byte extraction limit");
    }
    Ok(copied)
}

/// Removes the archive, the extracted payload, and the import's offset index.
#[cfg(test)]
fn remove_package_files(zip_path: &Path, acc_path: &Path) {
    let _ = fs::remove_file(zip_path);
    let _ = fs::remove_file(acc_path);
    if let Some(name) = acc_path.file_name().and_then(|name| name.to_str()) {
        let _ = fs::remove_file(acc_path.with_file_name(format!("{name}.offsets")));
    }
}

/// Streaming MD5 hex digest of a (potentially multi-GiB) file.
fn file_md5_hex(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Md5::new();
    let mut chunk = vec![0u8; MD5_CHUNK];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    let digest = hasher.finalize();
    Ok(Hex::encode(digest.as_slice()))
}

/// Streaming SHA-256 hex digest of a (potentially multi-GiB) file.
fn file_sha256_hex(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = neo_cryptography::Sha256Hasher::new();
    let mut chunk = vec![0u8; MD5_CHUNK];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    let digest = hasher.finalize();
    Ok(Hex::encode(digest.as_slice()))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod indexed_tests;
