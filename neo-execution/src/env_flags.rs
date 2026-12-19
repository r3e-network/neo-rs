//! Explicit process-level runtime switches for `neo-execution`.
//!
//! Library code never reads `std::env::var` directly; host binaries (such as
//! `neo-node`) populate these switches once at startup via [`configure`].

use neo_primitives::UInt160;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

static PERSIST_PROFILE: AtomicBool = AtomicBool::new(false);
static TRACE_CALL_NATIVE: AtomicBool = AtomicBool::new(false);
static TRACE_EXTERNAL_VM: AtomicBool = AtomicBool::new(false);
static TRACE_STORAGE_GET: AtomicBool = AtomicBool::new(false);
static TRACE_STORAGE_PUT: AtomicBool = AtomicBool::new(false);
static ENABLE_EXTERNAL_VM: AtomicBool = AtomicBool::new(false);
static CONTRACT_METADATA_CACHE: AtomicBool = AtomicBool::new(true);
static CONTRACT_SCRIPT_CACHE: AtomicBool = AtomicBool::new(true);
static CONTRACT_STATE_CACHE: AtomicBool = AtomicBool::new(true);
static CONTRACT_QUERY_CACHE: AtomicBool = AtomicBool::new(true);
static NATIVE_FEE_CACHE: AtomicBool = AtomicBool::new(true);
static NATIVE_STRICT_SECURITY: AtomicBool = AtomicBool::new(cfg!(test));
static TRACE_BLOCK_RANGE: OnceLock<Option<(u32, u32)>> = OnceLock::new();
static GAS_WATCH_ACCOUNT: OnceLock<Option<UInt160>> = OnceLock::new();

/// Diagnostic and cache toggles supplied explicitly by the host binary.
#[derive(Debug, Clone)]
pub struct ExecutionRuntimeFlags {
    /// Emit native persistence timing profiles.
    pub persist_profile: bool,
    /// Emit native call traces.
    pub trace_call_native: bool,
    /// Emit external VM traces.
    pub trace_external_vm: bool,
    /// Trace `Storage.Get` calls.
    pub trace_storage_get: bool,
    /// Trace `Storage.Put` calls.
    pub trace_storage_put: bool,
    /// Enable the experimental external VM bridge.
    pub enable_external_vm: bool,
    /// Enable the process-wide contract metadata cache.
    pub contract_metadata_cache: bool,
    /// Enable the process-wide parsed script cache.
    pub contract_script_cache: bool,
    /// Enable the process-wide contract state cache.
    pub contract_state_cache: bool,
    /// Enable the process-wide contract query cache.
    pub contract_query_cache: bool,
    /// Enable the process-wide native fee cache.
    pub native_fee_cache: bool,
    /// Enable extra strict native security checks (defaults to `cfg!(test)`).
    pub native_strict_security: bool,
    /// Optional inclusive block range to trace.
    pub trace_block_range: Option<(u32, u32)>,
    /// Optional account hash to trace GAS mutations for.
    pub gas_watch_account: Option<UInt160>,
}

impl Default for ExecutionRuntimeFlags {
    fn default() -> Self {
        Self {
            persist_profile: false,
            trace_call_native: false,
            trace_external_vm: false,
            trace_storage_get: false,
            trace_storage_put: false,
            enable_external_vm: false,
            contract_metadata_cache: true,
            contract_script_cache: true,
            contract_state_cache: true,
            contract_query_cache: true,
            native_fee_cache: true,
            native_strict_security: cfg!(test),
            trace_block_range: None,
            gas_watch_account: None,
        }
    }
}

/// Applies host-supplied runtime flags (safe to call before starting workers).
pub fn configure(flags: ExecutionRuntimeFlags) {
    PERSIST_PROFILE.store(flags.persist_profile, Ordering::Relaxed);
    TRACE_CALL_NATIVE.store(flags.trace_call_native, Ordering::Relaxed);
    TRACE_EXTERNAL_VM.store(flags.trace_external_vm, Ordering::Relaxed);
    TRACE_STORAGE_GET.store(flags.trace_storage_get, Ordering::Relaxed);
    TRACE_STORAGE_PUT.store(flags.trace_storage_put, Ordering::Relaxed);
    ENABLE_EXTERNAL_VM.store(flags.enable_external_vm, Ordering::Relaxed);
    CONTRACT_METADATA_CACHE.store(flags.contract_metadata_cache, Ordering::Relaxed);
    CONTRACT_SCRIPT_CACHE.store(flags.contract_script_cache, Ordering::Relaxed);
    CONTRACT_STATE_CACHE.store(flags.contract_state_cache, Ordering::Relaxed);
    CONTRACT_QUERY_CACHE.store(flags.contract_query_cache, Ordering::Relaxed);
    NATIVE_FEE_CACHE.store(flags.native_fee_cache, Ordering::Relaxed);
    NATIVE_STRICT_SECURITY.store(flags.native_strict_security, Ordering::Relaxed);
    let _ = TRACE_BLOCK_RANGE.set(flags.trace_block_range);
    let _ = GAS_WATCH_ACCOUNT.set(flags.gas_watch_account);
}

/// Whether native persistence profiling is enabled.
#[inline]
pub fn persist_profile_enabled() -> bool {
    PERSIST_PROFILE.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn trace_call_native_enabled() -> bool {
    TRACE_CALL_NATIVE.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn trace_external_vm_enabled() -> bool {
    TRACE_EXTERNAL_VM.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn trace_storage_get_enabled() -> bool {
    TRACE_STORAGE_GET.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn trace_storage_put_enabled() -> bool {
    TRACE_STORAGE_PUT.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn external_vm_enabled() -> bool {
    ENABLE_EXTERNAL_VM.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn contract_metadata_cache_enabled() -> bool {
    CONTRACT_METADATA_CACHE.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn contract_script_cache_enabled() -> bool {
    CONTRACT_SCRIPT_CACHE.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn contract_state_cache_enabled() -> bool {
    CONTRACT_STATE_CACHE.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn contract_query_cache_enabled() -> bool {
    CONTRACT_QUERY_CACHE.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn native_fee_cache_enabled() -> bool {
    NATIVE_FEE_CACHE.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn native_strict_security_enabled() -> bool {
    NATIVE_STRICT_SECURITY.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn trace_block_range() -> Option<(u32, u32)> {
    TRACE_BLOCK_RANGE.get().copied().flatten()
}

#[inline]
pub(crate) fn gas_watch_account() -> Option<&'static UInt160> {
    GAS_WATCH_ACCOUNT.get().and_then(Option::as_ref)
}
