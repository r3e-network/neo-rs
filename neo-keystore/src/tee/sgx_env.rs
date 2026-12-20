//! Explicit SGX host configuration supplied by the host binary (`neo-node`).
//!
//! Eliminates hidden `std::env::var` reads inside the `neo-wallets` library.

use parking_lot::RwLock;
use std::path::PathBuf;

/// Operator-supplied SGX quote/key paths and DCAP policy flags.
#[derive(Debug, Clone, Default)]
pub struct SgxRuntimeEnv {
    /// Hex-encoded quote override (`NEO_TEE_SGX_QUOTE_HEX`).
    pub quote_hex: Option<String>,
    /// Quote file path override (`NEO_TEE_SGX_QUOTE_PATH`).
    pub quote_path: Option<PathBuf>,
    /// Allow host-held sealing key (`NEO_TEE_ALLOW_HOST_SEALING_KEY`).
    pub allow_host_sealing_key: bool,
    /// Hex-encoded host sealing key (`NEO_TEE_SGX_SEALING_KEY_HEX`).
    pub sealing_key_hex: Option<String>,
    /// Host sealing key file path (`NEO_TEE_SGX_SEALING_KEY_PATH`).
    pub sealing_key_path: Option<PathBuf>,
    /// Custom `libsgx_dcap_quoteverify.so` path (`NEO_TEE_SGX_QV_LIB_PATH`).
    pub qv_lib_path: Option<String>,
    /// Allow non-terminal DCAP QV results (`NEO_TEE_SGX_ALLOW_NON_TERMINAL_QV`).
    pub allow_non_terminal_qv: bool,
    /// Allow expired DCAP collateral (`NEO_TEE_SGX_ALLOW_EXPIRED_COLLATERAL`).
    pub allow_expired_collateral: bool,
    /// Enable the operator quote service handshake (`NEO_TEE_SGX_QUOTE_SERVICE`).
    pub quote_service_enabled: bool,
    /// Quote service timeout override in ms (`NEO_TEE_SGX_QUOTE_TIMEOUT_MS`).
    pub quote_timeout_ms: Option<u64>,
    /// Quote service poll interval override in ms (`NEO_TEE_SGX_QUOTE_POLL_MS`).
    pub quote_poll_ms: Option<u64>,
}

static SGX_ENV: RwLock<Option<SgxRuntimeEnv>> = RwLock::new(None);

/// Configures explicit SGX host parameters for this process.
pub fn configure_sgx_env(env: SgxRuntimeEnv) {
    *SGX_ENV.write() = Some(env);
}

pub(crate) fn current() -> SgxRuntimeEnv {
    SGX_ENV.read().clone().unwrap_or_default()
}
