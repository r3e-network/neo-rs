//! Configuration and state types for the TEE enclave runtime.

use crate::tee::error::{EnclaveInitError, TeeError, TeeResult};
use crate::tee::providers::TeeBackend;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Enclave configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnclaveConfig {
    /// Selected TEE backend (defaults to [`TeeBackend::IntelSgx`], preserving fail-closed behavior).
    #[serde(default)]
    pub backend: TeeBackend,
    /// Path to store sealed data
    pub sealed_data_path: PathBuf,
    /// Enable debug mode (allows inspection of enclave memory)
    pub debug_mode: bool,
    /// Maximum heap size for the enclave (in MB)
    pub heap_size_mb: usize,
    /// Number of TCS (Thread Control Structures)
    pub tcs_count: usize,
    /// Enable simulation mode
    pub simulation: bool,
    /// Expected MRENCLAVE for verification (optional, for production)
    pub expected_mrenclave: Option<[u8; 32]>,
    /// Expected MRSIGNER for verification (optional)
    pub expected_mrsigner: Option<[u8; 32]>,
    /// Allow debug mode in production (default: false)
    pub allow_debug_in_production: bool,
    /// Minimum ISV SVN (security version) allowed
    pub min_isv_svn: u16,
    /// Opt-in to an in-memory OS CSPRNG session sealing key bound into a live
    /// hardware Quote's `report_data` for CVM/enclave backends (`IntelTdx`,
    /// `AmdSevSnp`, `AwsNitro`). Defaults to `false` so persistent wallets fail
    /// closed instead of silently losing sealed state on restart.
    #[serde(default)]
    pub allow_ephemeral_cvm_key: bool,
}

impl Default for EnclaveConfig {
    fn default() -> Self {
        Self {
            backend: TeeBackend::IntelSgx,
            sealed_data_path: PathBuf::from("./tee_data"),
            debug_mode: false,
            heap_size_mb: 256,
            tcs_count: 4,
            simulation: false,
            expected_mrenclave: None,
            expected_mrsigner: None,
            allow_debug_in_production: false,
            min_isv_svn: 1,
            allow_ephemeral_cvm_key: false,
        }
    }
}

impl EnclaveConfig {
    /// Validate the configuration
    pub fn validate(&self) -> TeeResult<()> {
        // Validate heap size
        if self.heap_size_mb == 0 || self.heap_size_mb > 4096 {
            return Err(TeeError::enclave_init_error(
                EnclaveInitError::InvalidConfiguration,
                format!(
                    "Invalid heap_size_mb: {}, must be between 1 and 4096",
                    self.heap_size_mb
                ),
            ));
        }

        // Validate TCS count
        if self.tcs_count == 0 || self.tcs_count > 256 {
            return Err(TeeError::enclave_init_error(
                EnclaveInitError::InvalidConfiguration,
                format!(
                    "Invalid tcs_count: {}, must be between 1 and 256",
                    self.tcs_count
                ),
            ));
        }

        // Validate sealed data path
        if self.sealed_data_path.as_os_str().is_empty() {
            return Err(TeeError::enclave_init_error(
                EnclaveInitError::InvalidConfiguration,
                "sealed_data_path cannot be empty",
            ));
        }

        // Check debug mode restrictions
        if self.debug_mode && !self.simulation && !self.allow_debug_in_production {
            return Err(TeeError::enclave_init_error(
                EnclaveInitError::DebugNotAllowed,
                "Debug mode not allowed in production (set allow_debug_in_production=true to override)",
            ));
        }

        Ok(())
    }

    /// Check if MRENCLAVE verification is required
    pub fn requires_mrenclave_verification(&self) -> bool {
        self.expected_mrenclave.is_some() && !self.simulation
    }

    /// Check if MRSIGNER verification is required
    pub fn requires_mrsigner_verification(&self) -> bool {
        self.expected_mrsigner.is_some() && !self.simulation
    }
}

/// Current state of the enclave
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnclaveState {
    /// Enclave not initialized
    Uninitialized,
    /// Enclave is initializing
    Initializing,
    /// Enclave is ready for operations
    Ready,
    /// Enclave encountered an error
    Error,
    /// Enclave is shutting down
    ShuttingDown,
}

/// Detailed initialization result
#[derive(Debug, Clone)]
pub struct InitResult {
    /// Final enclave state after initialization
    pub state: EnclaveState,
    /// Whether the sealing key was successfully derived
    pub sealing_key_derived: bool,
    /// Whether the monotonic counter was successfully loaded
    pub counter_loaded: bool,
    /// Whether hardware attestation is available on this system
    pub hardware_attestation_available: bool,
}
