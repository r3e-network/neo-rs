//! Pure-Rust Linux 6.7+ `configfs-tsm` attestation report client.
//!
//! Directly interacts with `/sys/kernel/config/tsm/report/<entry>/`:
//! creates a unique temporary entry directory (removed automatically via RAII on
//! drop), writes the 64-byte `inblob` challenge, reads the kernel `provider`
//! string, raw hardware-signed `outblob` (TDX Quote v4, SEV-SNP report, or ARM
//! CCA token), and optional `auxblob` (e.g., SEV-SNP extended certificate chain).
//!
//! Zero `unsafe`, zero sidecar polling, zero vendor C++ libraries.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::tee::error::{TeeError, TeeResult};

/// Default Linux `configfs-tsm` report mount root.
pub const TSM_REPORT_ROOT: &str = "/sys/kernel/config/tsm/report";

static ENTRY_SEQ: AtomicU64 = AtomicU64::new(0);

/// Raw attestation report returned by Linux `configfs-tsm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsmReport {
    /// Kernel provider name (`"tdx_guest"`, `"sev_guest"`, `"cca_guest"`, ...).
    pub provider: String,
    /// Raw signed hardware report bytes (`outblob`).
    pub outblob: Vec<u8>,
    /// Optional auxiliary certificate bundle bytes (`auxblob`).
    pub auxblob: Option<Vec<u8>>,
}

struct EntryGuard {
    path: PathBuf,
}

impl Drop for EntryGuard {
    fn drop(&mut self) {
        if fs::remove_dir(&self.path).is_err() {
            let _ = fs::remove_file(self.path.join("inblob"));
            let _ = fs::remove_dir(&self.path);
        }
    }
}

/// Returns `true` when the Linux `configfs-tsm` report interface exists locally.
#[must_use]
pub fn is_available() -> bool {
    Path::new(TSM_REPORT_ROOT).is_dir()
}

/// Probes the active kernel `configfs-tsm` provider string at `root`, if present.
#[must_use]
pub fn probe_provider_at(root: &Path) -> Option<String> {
    if !root.is_dir() {
        return None;
    }
    let seq = ENTRY_SEQ.fetch_add(1, Ordering::Relaxed);
    let entry_dir = root.join(format!("neo-tsm-probe-{}-{seq}", std::process::id()));
    fs::create_dir(&entry_dir).ok()?;
    let _guard = EntryGuard {
        path: entry_dir.clone(),
    };
    let provider = fs::read_to_string(entry_dir.join("provider")).ok()?;
    let trimmed = provider.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Probes the default kernel `/sys/kernel/config/tsm/report` provider string.
#[must_use]
pub fn probe_provider() -> Option<String> {
    probe_provider_at(Path::new(TSM_REPORT_ROOT))
}

/// Returns `true` when `root` exposes a `configfs-tsm` provider listed in `accepted`.
#[must_use]
pub fn has_provider_at(root: &Path, accepted: &[&str]) -> bool {
    probe_provider_at(root).is_some_and(|p| accepted.iter().any(|a| *a == p))
}

/// Returns `true` when `/sys/kernel/config/tsm/report` exposes one of `accepted`.
#[must_use]
pub fn has_provider(accepted: &[&str]) -> bool {
    has_provider_at(Path::new(TSM_REPORT_ROOT), accepted)
}

/// Requests a fresh hardware-signed report from the default kernel
/// `/sys/kernel/config/tsm/report` interface binding `report_data`.
pub fn request_tsm_report(report_data: &[u8; 64]) -> TeeResult<TsmReport> {
    request_tsm_report_at(Path::new(TSM_REPORT_ROOT), report_data)
}

/// Requests a fresh report from `root` (parameterized for deterministic tests).
pub fn request_tsm_report_at(root: &Path, report_data: &[u8; 64]) -> TeeResult<TsmReport> {
    if !root.is_dir() {
        return Err(TeeError::FeatureNotEnabled(format!(
            "Linux configfs-tsm interface not present at '{}'",
            root.display()
        )));
    }
    let seq = ENTRY_SEQ.fetch_add(1, Ordering::Relaxed);
    let entry_dir = root.join(format!("neo-tsm-{}-{seq}", std::process::id()));
    fs::create_dir(&entry_dir).map_err(|e| {
        TeeError::AttestationFailed(format!(
            "failed to create configfs-tsm entry '{}': {e}",
            entry_dir.display()
        ))
    })?;
    let _guard = EntryGuard {
        path: entry_dir.clone(),
    };

    fs::write(entry_dir.join("inblob"), report_data).map_err(|e| {
        TeeError::AttestationFailed(format!("failed to write configfs-tsm inblob: {e}"))
    })?;
    let provider = fs::read_to_string(entry_dir.join("provider"))
        .map_err(|e| {
            TeeError::AttestationFailed(format!("failed to read configfs-tsm provider: {e}"))
        })?
        .trim()
        .to_string();
    let outblob = fs::read(entry_dir.join("outblob")).map_err(|e| {
        TeeError::AttestationFailed(format!("failed to read configfs-tsm outblob: {e}"))
    })?;
    if outblob.is_empty() {
        return Err(TeeError::AttestationFailed(
            "configfs-tsm returned an empty outblob".to_string(),
        ));
    }
    let aux_path = entry_dir.join("auxblob");
    let auxblob = match fs::read(&aux_path) {
        Ok(bytes) if !bytes.is_empty() => Some(bytes),
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(TeeError::AttestationFailed(format!(
                "failed to read configfs-tsm auxblob: {e}"
            )));
        }
    };

    Ok(TsmReport {
        provider,
        outblob,
        auxblob,
    })
}

/// Ensures `report.provider` matches one of the accepted kernel provider names.
pub fn ensure_provider(report: &TsmReport, accepted: &[&str]) -> TeeResult<()> {
    if accepted.iter().any(|p| report.provider == *p) {
        return Ok(());
    }
    Err(TeeError::AttestationFailed(format!(
        "configfs-tsm provider mismatch: got '{}', expected one of {accepted:?}",
        report.provider
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_tsm_report_protocol_fails_closed_on_missing_or_wrong_provider() {
        let missing = Path::new("Z:\\definitely_missing_configfs_tsm_root");
        assert!(request_tsm_report_at(missing, &[0x11; 64]).is_err());

        // Verify exact RAII lifecycle and provider matching when files are absent.
        let temp = tempfile::tempdir().unwrap();
        let err = request_tsm_report_at(temp.path(), &[0x22; 64]).unwrap_err();
        assert!(err.to_string().contains("provider"));
        // EntryGuard must have cleaned up the temporary entry directory.
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);

        let sample = TsmReport {
            provider: "sev_guest".to_string(),
            outblob: vec![1, 2, 3],
            auxblob: None,
        };
        assert!(ensure_provider(&sample, &["sev_guest"]).is_ok());
        assert!(ensure_provider(&sample, &["tdx_guest"]).is_err());

        assert!(probe_provider_at(missing).is_none());
        assert!(!has_provider_at(missing, &["tdx_guest"]));
        assert!(probe_provider_at(temp.path()).is_none());
        assert!(!has_provider_at(temp.path(), &["tdx_guest"]));
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }
}
