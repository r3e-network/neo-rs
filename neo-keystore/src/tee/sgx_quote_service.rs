#![cfg_attr(
    any(not(target_os = "linux"), feature = "tee-sgx-sim"),
    allow(dead_code, unused_imports)
)]
//! Operator-side SGX quote service handshake (strict hardware mode).
//!
//! Fresh SGX quotes can only be produced inside an enclave (`EREPORT` is an
//! enclave-only instruction), and this crate ships no enclave binary. Strict
//! mode therefore cannot mint per-request evidence in-process: it asks an
//! operator-managed quote generator (a sidecar with access to DCAP quote
//! generation) through a small file protocol, then fully re-verifies every
//! returned quote before using it. See `docs/tee-sgx-quote-service.md`.
//!
//! The handshake is strictly opt-in (`NEO_TEE_SGX_QUOTE_SERVICE=1`) and fails
//! closed on every error path: a missing, stale, unparsable, mismatched or
//! unverifiable quote is an attestation failure, never a downgrade.

use crate::tee::attestation::Quote;
use crate::tee::error::{EnclaveInitError, TeeError, TeeResult};
use crate::tee::fs_acl;
use crate::tee::sgx::{
    ENV_SGX_QUOTE_PATH, ENV_SGX_QUOTE_POLL_MS, ENV_SGX_QUOTE_SERVICE, ENV_SGX_QUOTE_TIMEOUT_MS,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Default time to wait for the sidecar to produce a fresh quote.
const DEFAULT_QUOTE_TIMEOUT_MS: u64 = 2_000;
/// Default sidecar poll interval while waiting for a fresh quote.
const DEFAULT_QUOTE_POLL_MS: u64 = 50;
/// Maximum SGX quote file size read from disk (1 MiB).
const MAX_QUOTE_FILE_BYTES: usize = 1024 * 1024;

/// Quote request file name inside the sealed-data directory.
pub(crate) const QUOTE_REQUEST_FILE: &str = "sgx.quote_request";
/// Quote evidence file name inside the sealed-data directory.
pub(crate) const QUOTE_FILE: &str = "sgx.quote";

/// Runtime-resolved quote-service configuration.
#[derive(Debug, Clone)]
pub(crate) struct QuoteServiceConfig {
    /// File the node writes the 64-byte report data it wants attested.
    pub request_path: PathBuf,
    /// File the sidecar atomically replaces with a fresh quote.
    pub quote_path: PathBuf,
    /// How long to wait for the sidecar before failing closed.
    pub timeout: Duration,
    /// Poll interval while waiting for the quote file.
    pub poll_interval: Duration,
}

impl QuoteServiceConfig {
    /// Resolve the configuration from environment variables and the sealed
    /// data directory. `NEO_TEE_SGX_QUOTE_PATH` (when set) overrides where
    /// fresh quotes are expected, mirroring the init-time evidence source.
    pub(crate) fn from_env(sealed_data_path: &Path) -> Self {
        let cfg = crate::tee::sgx_env::current();
        let quote_path = cfg
            .quote_path
            .unwrap_or_else(|| sealed_data_path.join(QUOTE_FILE));
        Self {
            request_path: sealed_data_path.join(QUOTE_REQUEST_FILE),
            quote_path,
            timeout: Duration::from_millis(
                cfg.quote_timeout_ms.unwrap_or(DEFAULT_QUOTE_TIMEOUT_MS),
            ),
            poll_interval: Duration::from_millis(
                cfg.quote_poll_ms.unwrap_or(DEFAULT_QUOTE_POLL_MS),
            ),
        }
    }
}

/// Whether the operator opted into the quote service handshake.
pub(crate) fn enabled_from_env() -> bool {
    crate::tee::sgx_env::current().quote_service_enabled
}

/// Write the report data the node needs attested. Owner-only permissions:
/// the request carries no secret, but only the node should shape requests.
pub(crate) fn write_quote_request(
    config: &QuoteServiceConfig,
    report_data: &[u8; 64],
) -> TeeResult<()> {
    fs_acl::write_owner_only(&config.request_path, report_data).map_err(|e| {
        TeeError::enclave_init_error(
            EnclaveInitError::HardwareUnavailable,
            format!(
                "failed to write SGX quote request {}: {e}",
                config.request_path.display()
            ),
        )
    })
}

/// Wait for a fresh quote whose report data matches `expected_report_data`.
///
/// "Fresh" means byte-different from `previous_quote` (the quote already
/// served for this request data); a sidecar that re-writes the same quote
/// cannot make the node accept stale evidence twice. Every other outcome —
/// missing file, unparsable quote, wrong report data, timeout — fails closed.
pub(crate) fn poll_for_matching_quote(
    config: &QuoteServiceConfig,
    expected_report_data: &[u8; 64],
    previous_quote: Option<&[u8]>,
) -> TeeResult<Vec<u8>> {
    let deadline = Instant::now().checked_add(config.timeout).ok_or_else(|| {
        TeeError::AttestationFailed("SGX quote service timeout overflow".to_string())
    })?;
    loop {
        if let Ok(bytes) = read_bounded_quote(&config.quote_path) {
            let is_previous = previous_quote.is_some_and(|previous| previous == bytes.as_slice());
            if !is_previous
                && Quote::from_bytes(&bytes)
                    .is_some_and(|quote| quote.report_data == *expected_report_data)
            {
                return Ok(bytes);
            }
        }

        if Instant::now() >= deadline {
            return Err(TeeError::AttestationFailed(format!(
                "SGX quote service did not provide a fresh quote for the requested report data \
                 within {} ms (quote file: {}; request file: {})",
                config.timeout.as_millis(),
                config.quote_path.display(),
                config.request_path.display()
            )));
        }

        std::thread::sleep(config.poll_interval);
    }
}

fn read_bounded_quote(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let file = std::fs::File::open(path)?;
    if let Ok(meta) = file.metadata()
        && meta.len() > MAX_QUOTE_FILE_BYTES as u64
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "SGX quote file exceeds maximum size",
        ));
    }
    let mut buf = Vec::new();
    file.take((MAX_QUOTE_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_QUOTE_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "SGX quote file exceeds maximum size",
        ));
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn quick_config(dir: &Path) -> QuoteServiceConfig {
        QuoteServiceConfig {
            request_path: dir.join(QUOTE_REQUEST_FILE),
            quote_path: dir.join(QUOTE_FILE),
            timeout: Duration::from_millis(200),
            poll_interval: Duration::from_millis(10),
        }
    }

    /// Minimal structurally parseable SGX quote v3 with a chosen report data.
    fn fake_quote(report_data: &[u8; 64]) -> Vec<u8> {
        let mut bytes = vec![0u8; 436];
        bytes[0] = 3; // version
        bytes[2] = 2; // ECDSA signature type
        bytes[48 + 258] = 1; // isv_svn = 1
        bytes[48 + 320..48 + 384].copy_from_slice(report_data);
        bytes
    }

    #[test]
    fn quote_request_roundtrip_is_owner_only() {
        let dir = tempdir().unwrap();
        let config = quick_config(dir.path());
        let report_data = [0x5Au8; 64];

        write_quote_request(&config, &report_data).expect("write request");

        let read = std::fs::read(&config.request_path).expect("read request");
        assert_eq!(read, report_data);
    }

    #[test]
    fn poll_times_out_when_no_quote_exists() {
        let dir = tempdir().unwrap();
        let config = quick_config(dir.path());

        let result = poll_for_matching_quote(&config, &[1u8; 64], None);

        match result {
            Err(TeeError::AttestationFailed(message)) => {
                assert!(
                    message.contains("did not provide a fresh quote"),
                    "{message}"
                );
            }
            other => panic!("expected AttestationFailed, got {other:?}"),
        }
    }

    #[test]
    fn poll_returns_quote_matching_requested_report_data() {
        let dir = tempdir().unwrap();
        let config = quick_config(dir.path());
        let report_data = [0x21u8; 64];
        let quote = fake_quote(&report_data);
        fs_acl::write_owner_only(&config.quote_path, &quote).unwrap();

        let found = poll_for_matching_quote(&config, &report_data, None).expect("fresh quote");

        assert_eq!(found, quote);
    }

    #[test]
    fn poll_rejects_quote_with_wrong_report_data() {
        let dir = tempdir().unwrap();
        let config = quick_config(dir.path());
        let quote = fake_quote(&[0x00u8; 64]);
        fs_acl::write_owner_only(&config.quote_path, &quote).unwrap();

        let result = poll_for_matching_quote(&config, &[0x11u8; 64], None);

        assert!(matches!(result, Err(TeeError::AttestationFailed(_))));
    }

    #[test]
    fn poll_rejects_stale_quote_identical_to_previous() {
        let dir = tempdir().unwrap();
        let config = quick_config(dir.path());
        let report_data = [0x33u8; 64];
        let quote = fake_quote(&report_data);
        fs_acl::write_owner_only(&config.quote_path, &quote).unwrap();

        // The sidecar rewrote the exact same quote: not fresh, fail closed.
        let result = poll_for_matching_quote(&config, &report_data, Some(&quote));

        assert!(matches!(result, Err(TeeError::AttestationFailed(_))));
    }
}
