//! NGD data-package fast sync.
//!
//! One-shot chain bootstrap driven by the NGD sync catalog
//! (<https://sync.ngd.network/config.json>). When enabled (via `[fast_sync]`
//! in the profile or `--fast-sync`), the node, before joining the network:
//!
//! 1. fetches the catalog and maps its network (mainnet/testnet magic) to the
//!    matching `n3mainnet` / `n3testnet` package list;
//! 2. picks the smallest package the local chain can resume from — an
//!    increment covering the local height when one fits, otherwise the full
//!    archive (the importer skips records below the local height);
//! 3. downloads it with HTTP range resume, retries, and MD5 verification
//!    (a corrupt file is deleted and the download restarts);
//! 4. extracts the `.acc` payload and imports it through the regular
//!    accelerated importer (fast-sync execution mode, empty-block batching,
//!    high-throughput MDBX batch profile);
//! 5. deletes the package files again unless `[fast_sync] keep_package` is
//!    set, then continues into normal P2P start for the tail sync.
//!
//! An explicit `--import-acc` path takes precedence: the operator already
//! supplied a package, so no automatic selection runs.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use md5::{Digest, Md5};
use neo_cryptography::Hex;
use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use neo_system::NeoSystem;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

use crate::config::FastSyncSection;

/// Download attempts before giving up (each attempt resumes where possible).
const DOWNLOAD_ATTEMPTS: u32 = 10;
/// Pause between failed download attempts.
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// Catalog fetch timeout (the document is a few KiB).
const CATALOG_TIMEOUT: Duration = Duration::from_secs(60);
/// Download progress log interval.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(30);
/// Empty-block write-back batching used for package imports unless the
/// operator set `NEO_IMPORT_EMPTY_BATCH_SIZE` themselves.
const FAST_SYNC_EMPTY_BATCH_SIZE: usize = 2048;
/// Read chunk for streaming MD5 over large package files.
const MD5_CHUNK: usize = 4 * 1024 * 1024;
/// Maximum extracted `.acc` payload size (64 GiB).
#[cfg(test)]
const MAX_ACC_EXTRACT_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Maximum size of the NGD fast-sync catalog JSON document (4 MiB).
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;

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
    start: u32,
    end: u32,
}

impl NgdPackage {
    /// A package is usable only when the catalog filled every field the
    /// bootstrap depends on and `md5` is a 32-character hexadecimal digest.
    fn is_usable(&self) -> bool {
        !self.path.is_empty()
            && self.md5.len() == 32
            && self.md5.bytes().all(|b| b.is_ascii_hexdigit())
            && self.end > self.start
    }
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

/// Runs the automatic NGD package bootstrap on the live system.
///
/// No-op when the local chain already reached the catalog tip; an error when
/// the network has no usable package or the download cannot be completed and
/// verified.
pub(crate) async fn run_ngd_fast_sync(
    system: &Arc<NeoSystem>,
    settings: &FastSyncSection,
    network: u32,
    storage_path: Option<&str>,
) -> Result<()> {
    let network_key = ngd_network_key(network)?;
    let catalog = fetch_catalog(&settings.source_url)
        .await
        .context("fast sync: failed to fetch the NGD sync catalog")?;
    let packages = catalog
        .network(network_key)
        .with_context(|| format!("fast sync: NGD catalog has no '{network_key}' packages"))?;

    let local_height = system.current_block_index();
    let tip = packages.tip();
    if local_height >= tip {
        info!(
            target: "neo::fast_sync",
            local_height,
            tip,
            "fast sync: local chain is at or above the NGD package tip; skipping"
        );
        return Ok(());
    }

    let Some(package) = packages.select(local_height) else {
        bail!(
            "fast sync: no usable NGD package for {network_key} at height {local_height} \
             (catalog tip {tip})"
        );
    };
    info!(
        target: "neo::fast_sync",
        package = %package.path,
        start = package.start,
        end = package.end,
        local_height,
        "fast sync: selected NGD data package"
    );

    let cache_dir = PathBuf::from(&settings.cache_dir);
    fs::create_dir_all(&cache_dir)
        .with_context(|| format!("fast sync: failed to create {}", cache_dir.display()))?;
    let zip_path = cache_dir.join(format!("{}.zip", package.md5.to_lowercase()));
    download_package(&package.path, &zip_path, &package.md5).await?;

    info!(
        target: "neo::fast_sync",
        package = %zip_path.display(),
        "fast sync: streaming NGD data package directly from zip archive"
    );
    let summary = crate::sync::import_acc::import_acc_file_with_default_empty_batch(
        system,
        &zip_path,
        storage_path,
        FAST_SYNC_EMPTY_BATCH_SIZE,
    )
    .context("fast sync: failed to import the NGD data package")?;
    info!(
        target: "neo::fast_sync",
        imported = summary.imported,
        skipped = summary.skipped,
        final_height = summary.final_height,
        elapsed_secs = summary.elapsed_secs,
        "fast sync: import complete"
    );

    if !settings.keep_package {
        let _ = fs::remove_file(&zip_path);
        info!(
            target: "neo::fast_sync",
            "fast sync: removed package archive (set [fast_sync] keep_package = true to keep it)"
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

async fn fetch_catalog(source_url: &str) -> Result<NgdCatalog> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(CATALOG_TIMEOUT)
        .build()?;
    let mut response = client.get(source_url).send().await?.error_for_status()?;
    if let Some(len) = response.content_length()
        && len > MAX_CATALOG_BYTES as u64
    {
        bail!("fast sync catalog content-length {len} exceeds {MAX_CATALOG_BYTES} bytes");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > MAX_CATALOG_BYTES {
            bail!("fast sync catalog exceeds {MAX_CATALOG_BYTES} byte limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    let catalog: NgdCatalog = serde_json::from_slice(&bytes)?;
    Ok(catalog)
}

/// Downloads `url` to `dest` with range resume and MD5 verification.
///
/// An already-verified file is reused as-is. A mismatching complete file is
/// deleted so the next attempt restarts from scratch; a partial file is kept
/// and resumed.
async fn download_package(url: &str, dest: &Path, expected_md5: &str) -> Result<()> {
    if dest.is_file() {
        let path = dest.to_path_buf();
        let existing = tokio::task::spawn_blocking(move || file_md5_hex(&path)).await??;
        if existing.eq_ignore_ascii_case(expected_md5) {
            info!(
                target: "neo::fast_sync",
                path = %dest.display(),
                "fast sync: package archive already verified; reusing it"
            );
            return Ok(());
        }
        // A mismatching local file may be a partial download; resume it and
        // let the post-download verification decide.
        warn!(
            target: "neo::fast_sync",
            path = %dest.display(),
            "fast sync: local package archive does not match the expected MD5; resuming"
        );
    }

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()?;
    for attempt in 1..=DOWNLOAD_ATTEMPTS {
        match download_attempt(&client, url, dest, expected_md5).await {
            Ok(()) => return Ok(()),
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

async fn download_attempt(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected_md5: &str,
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
        // The server no longer has bytes past our offset (corrupt resume
        // point): drop the partial file and fail so the retry starts clean.
        let _ = tokio::fs::remove_file(dest).await;
        bail!("range not satisfiable; partial file discarded");
    }
    if !status.is_success() {
        bail!("HTTP {status}");
    }
    let resuming = status.as_u16() == 206 && resume_from > 0;
    let mut file = if resuming {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(dest)
            .await?
    } else {
        tokio::fs::File::create(dest).await?
    };
    const MAX_ZIP_DOWNLOAD_BYTES: u64 = 16 * 1024 * 1024 * 1024;
    const DOWNLOAD_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

    let total = match response.content_length() {
        Some(len) if resuming => Some(
            resume_from
                .checked_add(len)
                .ok_or_else(|| anyhow::anyhow!("fast sync content length overflow"))?,
        ),
        other => other,
    };
    if total.is_some_and(|bytes| bytes > MAX_ZIP_DOWNLOAD_BYTES) {
        bail!("fast sync package download exceeds maximum byte cap");
    }
    let mut downloaded = if resuming { resume_from } else { 0 };
    if downloaded > MAX_ZIP_DOWNLOAD_BYTES {
        bail!("fast sync resume offset exceeds maximum byte cap");
    }
    let mut inline_md5 = (!resuming).then(Md5::new);
    let mut interval_bytes: u64 = 0;
    let mut last_log = std::time::Instant::now();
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
        if downloaded > MAX_ZIP_DOWNLOAD_BYTES {
            bail!("fast sync package exceeded maximum download cap");
        }
        if let Some(hasher) = inline_md5.as_mut() {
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
            last_log = std::time::Instant::now();
        }
    }
    file.flush().await?;
    drop(file);

    let actual = if let Some(hasher) = inline_md5 {
        Hex::encode(hasher.finalize().as_slice())
    } else {
        let path = dest.to_path_buf();
        tokio::task::spawn_blocking(move || file_md5_hex(&path)).await??
    };
    if !actual.eq_ignore_ascii_case(expected_md5) {
        // A complete-but-corrupt file cannot be repaired by resuming.
        let _ = fs::remove_file(dest);
        bail!("MD5 mismatch: expected {expected_md5}, got {actual}");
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
    // A name the archive cannot decode as UTF-8 is skipped: the package is
    // expected to carry exactly one readable `.acc` entry.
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

#[cfg(test)]
mod tests;
