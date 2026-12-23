//! One-shot library runtime flags applied at node startup.

use super::*;

/// Transfers explicit operator environment switches into library crates once at
/// node startup so libraries stay free of hidden `std::env::var` reads.
pub(super) fn configure_library_runtime_flags() {
    use neo_execution::env_flags::ExecutionRuntimeFlags;

    neo_mpt::cache::set_full_state_fast_commit_enabled(!crate::env::is_set(
        "NEO_RS_DISABLE_FULL_STATE_FAST_COMMIT",
    ));

    let trace_block_range = crate::env::value("NEO_TRACE_BLOCK").and_then(|raw| {
        if let Some((start, end)) = raw.split_once('-') {
            Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
        } else {
            let block = raw.parse().ok()?;
            Some((block, block))
        }
    });
    let gas_watch_account = crate::env::value("NEO_GAS_WATCH_ACCOUNT").and_then(|raw| {
        match neo_primitives::UInt160::parse(&raw) {
            Ok(value) => Some(value),
            Err(err) => {
                tracing::warn!(
                    target: "neo",
                    account = %raw,
                    error = %err,
                    "invalid NEO_GAS_WATCH_ACCOUNT; gas watch disabled"
                );
                None
            }
        }
    });
    neo_execution::env_flags::configure(ExecutionRuntimeFlags {
        persist_profile: crate::env::flag("NEO_PERSIST_PROFILE", false),
        trace_call_native: crate::env::flag("NEO_TRACE_CALL_NATIVE", false),
        trace_storage_get: crate::env::is_set("NEO_TRACE_STORAGE_GET"),
        trace_storage_put: crate::env::is_set("NEO_TRACE_STORAGE_PUT"),
        contract_metadata_cache: !crate::env::is_set("NEO_RS_DISABLE_CONTRACT_METADATA_CACHE"),
        contract_script_cache: !crate::env::is_set("NEO_RS_DISABLE_CONTRACT_SCRIPT_CACHE"),
        contract_state_cache: !crate::env::is_set("NEO_RS_DISABLE_CONTRACT_STATE_CACHE"),
        contract_query_cache: !crate::env::is_set("NEO_RS_DISABLE_CONTRACT_QUERY_CACHE"),
        native_fee_cache: !crate::env::is_set("NEO_RS_DISABLE_NATIVE_FEE_CACHE"),
        trace_block_range,
        gas_watch_account,
    });

    neo_p2p::memory_pressure::configure_default_rss_limits(
        crate::env::parse("NEO_P2P_RSS_LIMIT_MB"),
        crate::env::parse("NEO_RSS_BUDGET_MIB"),
    );

    let fixture_compat = crate::env::value("NEO_LISTPLUGINS_COMPAT").is_some_and(|raw| {
        matches!(
            raw.to_ascii_lowercase().as_str(),
            "fixture" | "fixtures" | "legacy"
        )
    });
    neo_rpc_server::configure_list_plugins(fixture_compat, crate::env::value("NEO_PLUGIN_VERSION"));

    #[cfg(feature = "tee-sgx")]
    neo_keystore::tee::sgx_env::configure_sgx_env(neo_keystore::tee::sgx_env::SgxRuntimeEnv {
        quote_hex: crate::env::value("NEO_TEE_SGX_QUOTE_HEX"),
        quote_path: crate::env::value("NEO_TEE_SGX_QUOTE_PATH").map(std::path::PathBuf::from),
        allow_host_sealing_key: crate::env::flag("NEO_TEE_ALLOW_HOST_SEALING_KEY", false),
        sealing_key_hex: crate::env::value("NEO_TEE_SGX_SEALING_KEY_HEX"),
        sealing_key_path: crate::env::value("NEO_TEE_SGX_SEALING_KEY_PATH")
            .map(std::path::PathBuf::from),
        qv_lib_path: crate::env::value("NEO_TEE_SGX_QV_LIB_PATH"),
        allow_non_terminal_qv: crate::env::flag("NEO_TEE_SGX_ALLOW_NON_TERMINAL_QV", false),
        allow_expired_collateral: crate::env::flag("NEO_TEE_SGX_ALLOW_EXPIRED_COLLATERAL", false),
        quote_service_enabled: crate::env::flag("NEO_TEE_SGX_QUOTE_SERVICE", false),
        quote_timeout_ms: crate::env::parse("NEO_TEE_SGX_QUOTE_TIMEOUT_MS"),
        quote_poll_ms: crate::env::parse("NEO_TEE_SGX_QUOTE_POLL_MS"),
    });
}
