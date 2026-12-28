//! NCSP compact v3 and opt-in indexed v4 checkpoints. See `indexed` for the
//! separate signed history import path.
//!
//! The v3 format combines:
//! - **Section 1**: `NcspV3Manifest` with cutoff and tip headers, state-validator-signed
//!   `StateRoot` anchors, traceable ledger anchor bounds, and record counts;
//! - **Section 4**: Prefix-delta + Zstd frames of live plain contract state at
//!   `cutoff_height` (verified by rebuilding the MPT in parallel and asserting
//!   `rebuilt_root == cutoff_state_root`);
//! - **Section 5**: Columnar traceable-window headers, unsigned transactions,
//!   historical transaction hashes, and conflict stubs at `cutoff_height`;
//! - **Section 6**: Optional untrusted non-native NEP-17/NEP-11 holder hints
//!   at `cutoff_height` (zero amounts; re-verified locally in NeoVM);
//! - **Section 7**: Optional full replayable tail blocks `cutoff_height + 1 ..= tip_height`
//!   (omitted when `cutoff_height == tip_height` for a single-store state snapshot).

pub(crate) mod detached_signature;
pub(crate) mod external_roots;
mod format;
mod history;
pub(crate) mod indexed;
mod oracle;
pub(crate) mod published_trust;
pub(crate) mod signing_command;
pub(crate) mod signing_key;
mod state_snapshot;
mod v3;
mod verify;
mod window_codec;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(in crate::sync) use tests::indexed_cases::{download_fixture, download_target};

pub(in crate::sync) use format::ImportLayout;
pub(crate) use format::{
    DEFAULT_ZSTD_LEVEL, is_ncsp_file, peek_ncsp_version, verify_ncsp_file_header,
};
pub(in crate::sync) use state_snapshot::trusted_state_root_from_env;
pub(crate) use state_snapshot::{
    has_incomplete_ncsp_import, resolve_trusted_state_root, set_trusted_state_root,
};
pub(crate) use v3::ImportNcspSummary;
pub(in crate::sync) use v3::import_downloaded_ncsp;
pub(crate) use v3::{ExportNcspV3Options, export_ncsp_v3, import_ncsp_v3 as import_ncsp_file};
#[cfg(test)]
pub(crate) use v3::{TokenHintStandard, TokenHolderHint};

/// Both formats require a completed, durable sibling before replacing a
/// previously usable package. Failed exports leave the old file intact.
fn publish<T>(
    output_path: &std::path::Path,
    write: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    use anyhow::Context;
    use std::io::Write;
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let (file, staged) = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("stage NCSP export in {}", parent.display()))?
        .into_parts();
    let result = {
        let mut writer = std::io::BufWriter::new(file);
        let result = write(&mut writer)?;
        writer.flush()?;
        writer.get_ref().sync_all().context("sync NCSP export")?;
        result
    };
    staged
        .persist(output_path)
        .with_context(|| format!("publish NCSP export at {}", output_path.display()))?;
    neo_primitives::durable_fs::sync_parent_directory(output_path)
        .context("sync NCSP directory after publishing the package")?;
    Ok(result)
}

#[cfg(test)]
pub(crate) fn mark_test_import_interrupted(system: &neo_system::NeoSystem) {
    state_snapshot::bootstrap::mark_test_import_interrupted(system);
}

pub(crate) fn import_local(
    system: &std::sync::Arc<neo_system::NeoSystem>,
    path: &std::path::Path,
    settings: &crate::config::FastSyncSection,
) -> anyhow::Result<ImportNcspSummary> {
    settings.validate_package_pin()?;
    if settings.trust_indexes {
        return indexed::import(system, path, settings);
    }
    if peek_ncsp_version(path)? == Some(indexed::VERSION) {
        anyhow::bail!(
            "indexed NCSP requires --trust-ncsp-indexes and an explicitly pinned operator signing key"
        );
    }
    import_ncsp_file(system, path)
}

/// Emit completed phases before RPC or the admin server starts. These fields
/// contain no paths, URLs or transaction data and can be compared across runs.
fn finish_stage(started: &mut std::time::Instant, stage: &'static str) {
    let now = std::time::Instant::now();
    let elapsed_ms = now.duration_since(*started).as_secs_f64() * 1_000.0;
    *started = now;
    tracing::info!(target: "neo::ncsp", stage, elapsed_ms, "NCSP stage complete");
}
