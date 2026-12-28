use super::header_cache::{HeaderCache, HeaderCacheTip};
use super::rules::{
    BlockValidationError, validate_block_version, validate_primary_index,
    validate_timestamp_progression,
};
use super::transaction_witness::StandardWitnessVerification;
use super::witness::load_contract_verification;
use crate::application_engine::ApplicationEngine;
use crate::error::CoreResult;
use crate::helper::Helper;
use crate::{LedgerContract, PolicyContract};
use neo_cryptography::Crypto;
use neo_primitives::codec::IoResult;
use neo_primitives::{CallFlags, TriggerType, UInt160, UInt256, Verifiable};
use neo_protocol::payloads::Header;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::signing_data;
use neo_protocol::witness::Witness;
use neo_storage::persistence::{PersistenceDataCache, StoreCache};
use parking_lot::Mutex;
use rayon::prelude::*;
use std::sync::Arc;
use tracing::debug;

/// Default GAS limit allocated to block header witness verification.
pub const HEADER_VERIFY_GAS: i64 = 300_000_000;

/// Process-wide single-entry cache for the verification script of the latest
/// version-1 header committee (matches C# `Header.s_script` / `s_scriptLock`).
static LAST_V1_SCRIPT_CACHE: Mutex<Option<(UInt160, Arc<[u8]>)>> = Mutex::new(None);

#[derive(Debug)]
enum HeaderSelfValidationFailure {
    Version(BlockValidationError),
    PrimaryIndex(BlockValidationError),
}

impl HeaderSelfValidationFailure {
    fn name(&self) -> &'static str {
        match self {
            Self::Version(_) => "version",
            Self::PrimaryIndex(_) => "primary_index",
        }
    }

    fn error(&self) -> &BlockValidationError {
        match self {
            Self::Version(error) | Self::PrimaryIndex(error) => error,
        }
    }
}

/// Validates `header` version progression, primary index, height, previous hash, and timestamp progression.
pub fn validate_header_against_previous_versioned(
    header: &Header,
    settings: &ProtocolSettings,
    prev_version: u32,
    prev_index: u32,
    prev_hash: &UInt256,
    prev_timestamp: u64,
) -> Result<(), &'static str> {
    if header.version() > 1 {
        return Err("unsupported header version");
    }
    // Neo v3.11.6 (`Header.VerifyUnsigned`, PR #4874): version transition 0 -> 1 is one-way.
    if header.version() < prev_version {
        return Err("header version decreased");
    }
    validate_header_against_previous(header, settings, prev_index, prev_hash, prev_timestamp)
}

/// Validates `header` primary index, height, previous hash, and timestamp progression against its predecessor.
pub fn validate_header_against_previous(
    header: &Header,
    settings: &ProtocolSettings,
    prev_index: u32,
    prev_hash: &UInt256,
    prev_timestamp: u64,
) -> Result<(), &'static str> {
    if header.primary_index() as i32 >= settings.validators_count {
        return Err("primary index exceeds validators count");
    }
    let Some(expected_index) = prev_index.checked_add(1) else {
        return Err("previous index overflow");
    };
    if expected_index != header.index() {
        return Err("inconsistent block index");
    }
    if prev_hash != header.prev_hash() {
        return Err("previous hash mismatch");
    }
    if let Err(e) = validate_timestamp_progression(header.timestamp(), prev_timestamp) {
        tracing::debug!(
            target: "neo::header",
            index = header.index(),
            timestamp = header.timestamp(),
            prev_timestamp,
            error = %e,
            "Timestamp progression validation failed"
        );
        return Err("non-increasing timestamp");
    }
    Ok(())
}

fn validate_self(
    header: &Header,
    settings: &ProtocolSettings,
) -> Result<(), HeaderSelfValidationFailure> {
    validate_block_version(header.version()).map_err(HeaderSelfValidationFailure::Version)?;
    // Header.Verify applies no wall-clock or structural witness-script checks.
    validate_primary_index(header.primary_index(), settings.validators_count)
        .map_err(HeaderSelfValidationFailure::PrimaryIndex)?;
    Ok(())
}

fn log_self_validation_failure(
    header: &Header,
    settings: &ProtocolSettings,
    failure: &HeaderSelfValidationFailure,
    cached: bool,
) {
    let validation = failure.name();
    let error = failure.error();
    if cached {
        tracing::warn!(
            target: "neo",
            index = header.index(),
            timestamp = header.timestamp(),
            primary_index = header.primary_index(),
            validators_count = settings.validators_count,
            validation,
            error = %error,
            "Header self validation failed (cached)"
        );
    } else {
        debug!(
            target: "neo",
            index = header.index(),
            timestamp = header.timestamp(),
            primary_index = header.primary_index(),
            validators_count = settings.validators_count,
            validation,
            error = %error,
            "Header self validation failed"
        );
    }
}

/// Reads `(current_height, exec_fee_factor)` once for header witness fee calculation.
///
/// C# `Header.Verify` delegates to `VerifyWitnesses` -> `ApplicationEngine.Create(Verification)`,
/// which reads `Policy.GetExecPicoFeeFactor` at `persistingIndex = CurrentIndex + 1`.
/// A missing or corrupt current-block pointer fails closed instead of substituting
/// a synthetic height that would flip Faun/Echidna fee gates.
pub fn header_witness_fee_params(
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
) -> CoreResult<(u32, i64)> {
    let height = LedgerContract::new().current_index(snapshot)?;
    let verify_height = height.saturating_add(1);
    let exec_fee_factor = PolicyContract::new()
        .get_exec_fee_factor_with_decimals_snapshot(snapshot, settings, verify_height)
        .unwrap_or(
            (PolicyContract::DEFAULT_EXEC_FEE_FACTOR * crate::application_engine::FEE_FACTOR as u32)
                as i64,
        );
    Ok((height, exec_fee_factor))
}

fn resolve_header_witness_fee_params(
    fee_params: Option<(u32, i64)>,
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
) -> Option<(u32, i64)> {
    match fee_params {
        Some(params) => Some(params),
        None => header_witness_fee_params(snapshot, settings).ok(),
    }
}

/// Verifies a header's witness against `script_hash` using the VM verification trigger and `gas_limit`.
pub fn verify_header_witness_against_hash(
    header: &Header,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    script_hash: &UInt160,
    witness: &Witness,
    gas_limit: i64,
) -> bool {
    verify_header_witness_against_hash_with_fee(
        header,
        settings,
        snapshot,
        script_hash,
        witness,
        gas_limit,
        None,
    )
}

fn verify_header_witness_against_hash_with_fee(
    header: &Header,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    script_hash: &UInt160,
    witness: &Witness,
    gas_limit: i64,
    fee_params: Option<(u32, i64)>,
) -> bool {
    debug!(target: "neo", %script_hash, gas_limit, "verifying witness against script hash");
    if gas_limit < 0 {
        debug!(target: "neo", %script_hash, gas_limit, "gas limit below zero");
        return false;
    }
    // C# v3.11.2 `Header.Verify` calls `VerifyWitnesses(..., 3_00000000L, capGas: false)`:
    // the caller-provided budget is applied verbatim and must NOT be capped to
    // `Helper.MaxVerificationGas` (1.5 GAS) the way transaction verification is.
    let verification_gas = gas_limit;
    let sign_result = signing_data::get_sign_data(header, settings.network);
    if let Ok(sign_data) = sign_result {
        let sw = super::transaction_witness::verify_standard_witness_uncached(
            script_hash,
            witness,
            &sign_data,
        );
        match sw {
            Ok(StandardWitnessVerification::Signature) => {
                let Some((height, exec_fee_factor)) =
                    resolve_header_witness_fee_params(fee_params, snapshot, settings)
                else {
                    return false;
                };
                let verify_height = height.saturating_add(1);
                let cost =
                    Helper::signature_contract_cost(settings, verify_height, exec_fee_factor);
                return cost <= verification_gas;
            }
            Ok(StandardWitnessVerification::MultiSignature(parameters)) => {
                let Some((height, exec_fee_factor)) =
                    resolve_header_witness_fee_params(fee_params, snapshot, settings)
                else {
                    return false;
                };
                let verify_height = height.saturating_add(1);
                let cost = Helper::multi_signature_contract_cost(
                    settings,
                    verify_height,
                    exec_fee_factor,
                    &parameters,
                );
                return cost <= verification_gas;
            }
            Ok(StandardWitnessVerification::NonStandard) => {}
            Err(_) => return false,
        }
    }
    if let Err(e) = neo_vm::validate_strict_script(witness.invocation_script()) {
        tracing::warn!(target: "neo", %script_hash, error = %e, invocation_len = witness.invocation_script().len(), "invocation script is invalid");
        return false;
    }
    let container: Arc<dyn Verifiable> = Arc::new(header.clone());
    let snapshot_arc = Arc::new(snapshot.clone_cache());
    let mut engine = match ApplicationEngine::new(
        TriggerType::Verification,
        Some(container),
        snapshot_arc,
        None,
        settings.clone(),
        verification_gas,
        None,
        super::witness::ledger_native_services(),
    ) {
        Ok(engine) => engine,
        Err(e) => {
            tracing::warn!(target: "neo", %script_hash, error = %e, "failed to create application engine");
            return false;
        }
    };
    let verification_script = witness.verification_script().to_vec();
    if verification_script.is_empty() {
        if let Err(error) = load_contract_verification(&mut engine, snapshot, script_hash) {
            debug!(target: "neo", %script_hash, error = %error, "contract verification could not be loaded");
            return false;
        }
    } else {
        if engine.is_native_contract_hash(script_hash) {
            tracing::warn!(target: "neo", %script_hash, "native contract witness must use empty verification script");
            return false;
        }
        let witness_script_hash = witness.script_hash();
        debug!(target: "neo", %witness_script_hash, %script_hash, "comparing witness script hash with expected script hash");
        if witness_script_hash != *script_hash {
            tracing::warn!(target: "neo", %witness_script_hash, %script_hash, "witness script hash mismatch");
            return false;
        }
        if let Err(e) = neo_vm::validate_strict_script(&verification_script) {
            tracing::warn!(target: "neo", %script_hash, error = %e, verification_len = verification_script.len(), "verification script is invalid");
            return false;
        }
        if engine
            .load_script_with_state(verification_script, -1, 0, |state| {
                state.call_flags = CallFlags::READ_ONLY;
                state.script_hash = Some(*script_hash);
            })
            .is_err()
        {
            debug!(target: "neo", %script_hash, "failed to load verification script with state");
            return false;
        }
    }
    if engine
        .load_script_with_state(witness.invocation_script().to_vec(), -1, 0, |state| {
            state.call_flags = CallFlags::NONE;
        })
        .is_err()
    {
        debug!(target: "neo", %script_hash, "failed to load invocation script with state");
        return false;
    }
    if let Err(e) = engine.execute() {
        tracing::warn!(target: "neo", %script_hash, error = %e, "engine execution failed");
        return false;
    }
    let result_item = if engine.result_stack().len() == 1 {
        engine.result_stack().peek(0).ok().cloned()
    } else {
        None
    };
    match result_item {
        Some(item) => match item.as_bool() {
            Ok(result) => {
                debug!(target: "neo", %script_hash, result, "witness verification result from stack");
                result
            }
            Err(err) => {
                debug!(target: "neo", %script_hash, ?err, "failed to read boolean result from stack");
                false
            }
        },
        None => {
            debug!(target: "neo", %script_hash, "result stack item missing");
            false
        }
    }
}

/// Resolves the verification script carried by `header` when its hash matches `script_hash`
/// and remembers it for subsequent scriptless version-1 headers (`Header.ScriptFor`).
fn script_for_v1_header(header: &Header, script_hash: &UInt160) -> Option<Arc<[u8]>> {
    let script = header.witness.verification_script();
    let hash = UInt160::from_bytes(&Crypto::hash160(script)).ok()?;
    if hash != *script_hash {
        return None;
    }
    let shared: Arc<[u8]> = Arc::from(script);
    *LAST_V1_SCRIPT_CACHE.lock() = Some((*script_hash, Arc::clone(&shared)));
    Some(shared)
}

/// Walks persisted headers backward from `start_hash` to find the verification script
/// matching `script_hash` (`Header.FindPersistedVerificationScript`).
fn find_persisted_v1_verification_script(
    snapshot: &PersistenceDataCache,
    start_hash: &UInt256,
    script_hash: &UInt160,
) -> Option<Arc<[u8]>> {
    let ledger = LedgerContract::new();
    let mut next_hash = *start_hash;
    while let Some(trimmed) = ledger
        .get_trimmed_block(snapshot, &next_hash)
        .ok()
        .flatten()
    {
        let current = trimmed.header;
        if !current.witness.verification_script().is_empty() {
            return script_for_v1_header(&current, script_hash);
        }
        if current.prev_hash().is_zero() {
            return None;
        }
        next_hash = *current.prev_hash();
    }
    None
}

/// Resolves the verification script for a scriptless version-1 header following `prev`
/// (`Header.FindVerificationScript`, Neo `v3.11.6` PR #4874).
fn find_v1_verification_script(
    snapshot: &PersistenceDataCache,
    header_cache: Option<&HeaderCache>,
    prev: &Header,
) -> Option<Arc<[u8]>> {
    let target_hash = *prev.next_consensus();
    if let Some((cached_hash, cached_script)) = LAST_V1_SCRIPT_CACHE.lock().as_ref()
        && *cached_hash == target_hash
    {
        return Some(Arc::clone(cached_script));
    }
    let ledger = LedgerContract::new();
    let mut current = prev.clone();
    loop {
        if !current.witness.verification_script().is_empty() {
            return script_for_v1_header(&current, &target_hash);
        }
        if current.prev_hash().is_zero() {
            return None;
        }
        if current.index() >= 1
            && let Some(parent) = header_cache.and_then(|c| c.get(current.index() - 1))
            && parent.try_hash().ok().as_ref() == Some(current.prev_hash())
        {
            current = parent;
            continue;
        }
        let recorded = ledger.get_last_header_with_script(snapshot).ok().flatten();
        if let Some(rec) = recorded
            && rec.index() < current.index()
        {
            return script_for_v1_header(&rec, &target_hash);
        }
        return find_persisted_v1_verification_script(snapshot, current.prev_hash(), &target_hash);
    }
}

/// Fast slice-based standard witness verification for headers; returns `Some(ok)` for
/// standard single-/multi-sig witnesses and `None` when VM fallback is required.
#[inline]
fn try_verify_header_standard_slices(
    header: &Header,
    settings: &ProtocolSettings,
    script_hash: &UInt160,
    invocation: &[u8],
    verification: &[u8],
    gas_limit: i64,
    fee_height: u32,
    exec_fee_factor: i64,
) -> Option<bool> {
    if gas_limit < 0 {
        return Some(false);
    }
    let Ok(sign_data) = signing_data::get_sign_data(header, settings.network) else {
        return None;
    };
    match super::transaction_witness::verify_standard_witness_slices_uncached(
        script_hash,
        invocation,
        verification,
        &sign_data,
    ) {
        Ok(StandardWitnessVerification::Signature) => {
            let verify_height = fee_height.saturating_add(1);
            Some(
                Helper::signature_contract_cost(settings, verify_height, exec_fee_factor)
                    <= gas_limit,
            )
        }
        Ok(StandardWitnessVerification::MultiSignature(parameters)) => {
            let verify_height = fee_height.saturating_add(1);
            Some(
                Helper::multi_signature_contract_cost(
                    settings,
                    verify_height,
                    exec_fee_factor,
                    &parameters,
                ) <= gas_limit,
            )
        }
        Ok(StandardWitnessVerification::NonStandard) => None,
        Err(_) => Some(false),
    }
}

/// Verifies the witness of a `header` against `prev`, applying version-1 script omission
/// rules (`Neo v3.11.6`, `Header.VerifyWitness`, PR #4874).
fn verify_header_witness_for_prev(
    header: &Header,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    prev: &Header,
    header_cache: Option<&HeaderCache>,
    gas_limit: i64,
    fee_params: Option<(u32, i64)>,
) -> bool {
    let script_hash = prev.next_consensus();
    if header.version() == 0 {
        return verify_header_witness_against_hash_with_fee(
            header,
            settings,
            snapshot,
            script_hash,
            &header.witness,
            gas_limit,
            fee_params,
        );
    }

    // Version 1 header witness script omission rules.
    let prev_prev = if header.index() >= 2 {
        header_cache
            .and_then(|c| c.get(header.index() - 2))
            .filter(|h| h.try_hash().ok().as_ref() == Some(prev.prev_hash()))
            .or_else(|| {
                LedgerContract::new()
                    .get_trimmed_block(snapshot, prev.prev_hash())
                    .ok()
                    .flatten()
                    .map(|tb| tb.header)
            })
    } else {
        LedgerContract::new()
            .get_trimmed_block(snapshot, prev.prev_hash())
            .ok()
            .flatten()
            .map(|tb| tb.header)
    };

    let carries_the_script = prev.version() == 0
        || prev_prev
            .as_ref()
            .is_some_and(|pp| pp.next_consensus() != prev.next_consensus());
    if carries_the_script {
        if header.witness.verification_script().is_empty() {
            return false;
        }
        return verify_header_witness_against_hash_with_fee(
            header,
            settings,
            snapshot,
            script_hash,
            &header.witness,
            gas_limit,
            fee_params,
        );
    }

    if !header.witness.verification_script().is_empty() {
        return false;
    }
    let Some(script) = find_v1_verification_script(snapshot, header_cache, prev) else {
        return false;
    };
    if let Some((fee_height, exec_fee_factor)) =
        resolve_header_witness_fee_params(fee_params, snapshot, settings)
        && let Some(ok) = try_verify_header_standard_slices(
            header,
            settings,
            script_hash,
            header.witness.invocation_script(),
            &script,
            gas_limit,
            fee_height,
            exec_fee_factor,
        )
    {
        return ok;
    }
    let synthetic =
        Witness::new_with_scripts(header.witness.invocation_script().to_vec(), script.to_vec());
    verify_header_witness_against_hash_with_fee(
        header,
        settings,
        snapshot,
        script_hash,
        &synthetic,
        gas_limit,
        fee_params,
    )
}

/// Verifies a contiguous batch of headers (including version-1 script-omitting headers)
/// using a two-phase pipeline:
/// 1. Sequential structural validation and version-1 verification-script resolution
///    (zero ECDSA work, O(N) over the batch).
/// 2. Parallel Rayon ECDSA witness verification for standard single-/multi-sig
///    witnesses, falling back cleanly to canonical serial verification for any
///    non-standard or cold-cache header.
///
/// Returns per-header verification results matching sequential prefix semantics:
/// once any header fails, callers insert only the leading `true` prefix.
#[allow(clippy::too_many_arguments)]
pub fn verify_header_batch_parallel(
    cached_prev: Option<&Header>,
    run: &[Header],
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
    header_cache: Option<&HeaderCache>,
    fee_height: u32,
    exec_fee_factor: i64,
) -> Vec<bool> {
    if run.is_empty() {
        return Vec::new();
    }
    let snapshot = store_cache.data_cache();

    enum HeaderPlan {
        Fail,
        Serial,
        Standard {
            script_hash: UInt160,
            inherited_script: Option<Arc<[u8]>>,
        },
    }

    // Resolve the verification script for a scriptless v1 header at `pos` inside `run`.
    let resolve_v1_script_for_batch = |pos: usize,
                                       prev: &Header,
                                       active_script: &Option<(UInt160, Arc<[u8]>)>|
     -> Option<Arc<[u8]>> {
        let target_hash = *prev.next_consensus();
        if let Some((h, s)) = active_script
            && *h == target_hash
        {
            return Some(Arc::clone(s));
        }
        // Walk backward inside `run[..pos]` before consulting HeaderCache / store.
        let mut idx = pos;
        while idx > 0 {
            idx -= 1;
            let h = &run[idx];
            if !h.witness.verification_script().is_empty() {
                let vscript = h.witness.verification_script();
                let hash = UInt160::from_bytes(&Crypto::hash160(vscript)).ok()?;
                return (hash == target_hash).then(|| Arc::from(vscript));
            }
        }
        let prev_for_lookup = cached_prev.unwrap_or(prev);
        find_v1_verification_script(snapshot, header_cache, prev_for_lookup)
    };

    let mut plans = Vec::with_capacity(run.len());
    let mut active_script: Option<(UInt160, Arc<[u8]>)> = LAST_V1_SCRIPT_CACHE.lock().clone();
    let mut learned_scripts: Vec<(usize, UInt160, Arc<[u8]>)> = Vec::new();

    for (pos, header) in run.iter().enumerate() {
        let prev = if pos > 0 {
            Some(&run[pos - 1])
        } else {
            cached_prev
        };
        let Some(prev) = prev else {
            // Cold header_cache on the first header: delegate to full `verify_header`
            // (which resolves predecessor from store_cache).
            plans.push(HeaderPlan::Serial);
            // If `run[0]` carries a v1 verification script, keep `active_script` in sync
            // only if its hash matches `prev` (unknown here, so leave lookup to batch walk).
            continue;
        };

        if let Err(error) = validate_self(header, settings) {
            log_self_validation_failure(header, settings, &error, true);
            plans.push(HeaderPlan::Fail);
            break;
        }
        let Ok(prev_hash) = prev.try_hash() else {
            plans.push(HeaderPlan::Fail);
            break;
        };
        if validate_header_against_previous_versioned(
            header,
            settings,
            prev.version(),
            prev.index(),
            &prev_hash,
            prev.timestamp(),
        )
        .is_err()
        {
            plans.push(HeaderPlan::Fail);
            break;
        }

        let script_hash = *prev.next_consensus();
        if header.version() == 0 {
            plans.push(HeaderPlan::Standard {
                script_hash,
                inherited_script: None,
            });
            continue;
        }

        // Version-1 header script omission rules (Neo v3.11.6 PR #4874).
        let prev_prev_owned: Option<Header>;
        let prev_prev: Option<&Header> = if pos >= 2 {
            Some(&run[pos - 2])
        } else if pos == 1 && cached_prev.is_some() {
            cached_prev
        } else if header.index() >= 2 {
            prev_prev_owned = header_cache
                .and_then(|c| c.get(header.index() - 2))
                .filter(|h| h.try_hash().ok().as_ref() == Some(prev.prev_hash()))
                .or_else(|| {
                    LedgerContract::new()
                        .get_trimmed_block(snapshot, prev.prev_hash())
                        .ok()
                        .flatten()
                        .map(|tb| tb.header)
                });
            prev_prev_owned.as_ref()
        } else {
            prev_prev_owned = LedgerContract::new()
                .get_trimmed_block(snapshot, prev.prev_hash())
                .ok()
                .flatten()
                .map(|tb| tb.header);
            prev_prev_owned.as_ref()
        };

        let carries_the_script = prev.version() == 0
            || prev_prev.is_some_and(|pp| pp.next_consensus() != prev.next_consensus());
        if carries_the_script {
            let vscript = header.witness.verification_script();
            if vscript.is_empty() {
                plans.push(HeaderPlan::Fail);
                break;
            }
            if let Ok(h) = UInt160::from_bytes(&Crypto::hash160(vscript))
                && h == script_hash
            {
                let shared: Arc<[u8]> = Arc::from(vscript);
                active_script = Some((script_hash, Arc::clone(&shared)));
                learned_scripts.push((pos, script_hash, shared));
            }
            plans.push(HeaderPlan::Standard {
                script_hash,
                inherited_script: None,
            });
        } else {
            if !header.witness.verification_script().is_empty() {
                plans.push(HeaderPlan::Fail);
                break;
            }
            let Some(script) = resolve_v1_script_for_batch(pos, prev, &active_script) else {
                plans.push(HeaderPlan::Fail);
                break;
            };
            active_script = Some((script_hash, Arc::clone(&script)));
            plans.push(HeaderPlan::Standard {
                script_hash,
                inherited_script: Some(script),
            });
        }
    }

    // Phase 2: Verify `pos = 0` first to short-circuit forged batches without
    // burning Rayon workers on 2,000 signatures, then verify remaining entries
    // in bounded waves of 64 with early abort on the first invalid header.
    const VERIFY_WAVE_SIZE: usize = 64;
    let plan_count = plans.len();
    let eval_plan_parallel = |pos: usize, plan: &HeaderPlan| -> Option<bool> {
        match plan {
            HeaderPlan::Fail => Some(false),
            HeaderPlan::Serial => None,
            HeaderPlan::Standard {
                script_hash,
                inherited_script,
            } => {
                let header = &run[pos];
                let vscript: &[u8] = inherited_script
                    .as_deref()
                    .unwrap_or_else(|| header.witness.verification_script());
                try_verify_header_standard_slices(
                    header,
                    settings,
                    script_hash,
                    header.witness.invocation_script(),
                    vscript,
                    HEADER_VERIFY_GAS,
                    fee_height,
                    exec_fee_factor,
                )
            }
        }
    };
    let resolve_plan = |pos: usize, par_res: Option<bool>| -> bool {
        match par_res {
            Some(res) => res,
            None => {
                let prev = if pos > 0 {
                    Some(&run[pos - 1])
                } else {
                    cached_prev
                };
                match prev {
                    Some(previous) => {
                        if run[pos].version() == 1 {
                            if let HeaderPlan::Standard {
                                script_hash,
                                ref inherited_script,
                            } = plans[pos]
                            {
                                if let Some(script) = inherited_script {
                                    let synthetic = Witness::new_with_scripts(
                                        run[pos].witness.invocation_script().to_vec(),
                                        script.to_vec(),
                                    );
                                    verify_header_witness_against_hash_with_fee(
                                        &run[pos],
                                        settings,
                                        snapshot,
                                        &script_hash,
                                        &synthetic,
                                        HEADER_VERIFY_GAS,
                                        Some((fee_height, exec_fee_factor)),
                                    )
                                } else {
                                    // Phase 1 already validated self, linkage, version progression,
                                    // and `carries_the_script` using `&run[pos - 2]` before `run`
                                    // is inserted into `header_cache`.
                                    verify_header_witness_against_hash_with_fee(
                                        &run[pos],
                                        settings,
                                        snapshot,
                                        &script_hash,
                                        &run[pos].witness,
                                        HEADER_VERIFY_GAS,
                                        Some((fee_height, exec_fee_factor)),
                                    )
                                }
                            } else {
                                verify_header_after_with_fee_and_cache(
                                    previous,
                                    &run[pos],
                                    settings,
                                    store_cache,
                                    header_cache,
                                    fee_height,
                                    exec_fee_factor,
                                )
                            }
                        } else {
                            verify_header_after_with_fee_and_cache(
                                previous,
                                &run[pos],
                                settings,
                                store_cache,
                                header_cache,
                                fee_height,
                                exec_fee_factor,
                            )
                        }
                    }
                    None => verify_header(&run[pos], settings, store_cache),
                }
            }
        }
    };

    let mut verified = vec![false; run.len()];
    let mut last_ok_pos: Option<usize> = None;
    if plan_count > 0 {
        if !resolve_plan(0, eval_plan_parallel(0, &plans[0])) {
            return verified;
        }
        verified[0] = true;
        last_ok_pos = Some(0);

        let mut start = 1usize;
        while start < plan_count {
            let end = (start + VERIFY_WAVE_SIZE).min(plan_count);
            let wave_results: Vec<Option<bool>> = plans[start..end]
                .par_iter()
                .enumerate()
                .map(|(offset, plan)| eval_plan_parallel(start + offset, plan))
                .collect();
            let mut failed = false;
            for (offset, res) in wave_results.into_iter().enumerate() {
                let pos = start + offset;
                if !resolve_plan(pos, res) {
                    failed = true;
                    break;
                }
                verified[pos] = true;
                last_ok_pos = Some(pos);
            }
            if failed {
                break;
            }
            start = end;
        }
    }

    // Only publish verified v1 scripts into the global cache.
    if let Some(max_ok) = last_ok_pos
        && let Some((_, hash, script)) = learned_scripts
            .into_iter()
            .rev()
            .find(|(pos, _, _)| *pos <= max_ok)
    {
        *LAST_V1_SCRIPT_CACHE.lock() = Some((hash, script));
    }

    verified
}

/// Verifies a version-1 header's witness by resolving its predecessor from `header_cache` or `snapshot`
/// (`Header.VerifyWitness(settings, snapshot, headerCache, datoshi)`).
pub fn verify_header_witness_v1(
    header: &Header,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    header_cache: Option<&HeaderCache>,
    gas_limit: i64,
) -> bool {
    if header.index() == 0 {
        return false;
    }
    let prev = header_cache
        .and_then(|c| c.get(header.index() - 1))
        .or_else(|| {
            LedgerContract::new()
                .get_trimmed_block(snapshot, header.prev_hash())
                .ok()
                .flatten()
                .map(|tb| tb.header)
        });
    let Some(prev) = prev else {
        return false;
    };
    if prev.try_hash().ok().as_ref() != Some(header.prev_hash()) {
        return false;
    }
    verify_header_witness_for_prev(
        header,
        settings,
        snapshot,
        &prev,
        header_cache,
        gas_limit,
        None,
    )
}

/// Validates `header` and verifies its witness against the previous trimmed block in `store_cache`.
pub fn verify_header(
    header: &Header,
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
) -> bool {
    if let Err(error) = validate_self(header, settings) {
        log_self_validation_failure(header, settings, &error, false);
        return false;
    }
    let prev_trimmed = match LedgerContract::new()
        .get_trimmed_block(store_cache, header.prev_hash())
    {
        Ok(Some(block)) => block,
        Ok(None) => {
            debug!(target: "neo", index = header.index(), prev_hash = %header.prev_hash(), "verify: get_trimmed_block returned None for prev_hash");
            return false;
        }
        Err(err) => {
            debug!(target: "neo", index = header.index(), prev_hash = %header.prev_hash(), error = %err, "verify: get_trimmed_block failed");
            return false;
        }
    };
    let prev_index = prev_trimmed.index();
    let prev_hash = match prev_trimmed.try_hash() {
        Ok(hash) => hash,
        Err(error) => {
            debug!(target: "neo", index = header.index(), error = %error, "verify: failed to hash previous trimmed block");
            return false;
        }
    };
    let prev_header = &prev_trimmed.header;
    let prev_timestamp = prev_header.timestamp();
    let script_hash = *prev_header.next_consensus();
    if let Err(reason) = validate_header_against_previous_versioned(
        header,
        settings,
        prev_header.version(),
        prev_index,
        &prev_hash,
        prev_timestamp,
    ) {
        debug!(target: "neo", index = header.index(), %prev_hash, prev_index, %reason, "header failed validation against previous block");
        return false;
    }
    let verified = verify_header_witness_for_prev(
        header,
        settings,
        store_cache.data_cache(),
        prev_header,
        None,
        HEADER_VERIFY_GAS,
        None,
    );
    if !verified {
        debug!(target: "neo", index = header.index(), %script_hash, prev_index, %prev_hash, "header witness verification failed against previous block");
    }
    verified
}

/// Verifies `header` against the tail of `header_cache`, falling back to `store_cache` when empty
/// or when the cached tip does not link to `header`.
///
/// Matching C# `Header.Verify(settings, snapshot, headerCache)`, this function does not mutate
/// `header_cache` — callers explicitly insert only future headers (`index > current_height + 1`).
pub fn verify_header_with_cache(
    header: &Header,
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
    header_cache: &HeaderCache,
) -> bool {
    let cached_prev = header_cache.last_tip();
    if cached_prev.is_none() {
        debug!(
            target: "neo",
            index = header.index(),
            "header_cache empty, falling back to full verification"
        );
    }
    match cached_prev {
        Some(tip) => {
            let extends_tip = header.index() == tip.index.saturating_add(1)
                && tip
                    .hash
                    .as_ref()
                    .is_ok_and(|prev_hash| prev_hash == header.prev_hash());
            if extends_tip {
                if header.version() == 1 {
                    let Some(prev_header) = header_cache.last() else {
                        return verify_header(header, settings, store_cache);
                    };
                    if let Err(error) = validate_self(header, settings) {
                        log_self_validation_failure(header, settings, &error, true);
                        return false;
                    }
                    let Ok(prev_hash) = tip.hash else {
                        return false;
                    };
                    if validate_header_against_previous_versioned(
                        header,
                        settings,
                        prev_header.version(),
                        prev_header.index(),
                        &prev_hash,
                        prev_header.timestamp(),
                    )
                    .is_err()
                    {
                        return false;
                    }
                    return verify_header_witness_for_prev(
                        header,
                        settings,
                        store_cache.data_cache(),
                        &prev_header,
                        Some(header_cache),
                        HEADER_VERIFY_GAS,
                        None,
                    );
                }
                verify_header_after_tip(tip, header, settings, store_cache)
            } else {
                debug!(
                    target: "neo",
                    index = header.index(),
                    cached_index = tip.index,
                    "cached header does not link to header, falling back to full verification"
                );
                verify_header(header, settings, store_cache)
            }
        }
        None => verify_header(header, settings, store_cache),
    }
}

/// Verifies `header` as the successor of `prev_header`.
///
/// This is the cached branch of [`verify_header_with_cache`] with the previous
/// header supplied by the caller, so a run of headers can be checked as a
/// chain without going through the shared cache: inside a run each header is
/// the predecessor of the next. Only pass a header that is already known to be
/// verified, or one that precedes `header` in a run whose first header is
/// checked against the cache or the store.
///
/// Takes only shared references, so the headers of one run can be checked on
/// several threads at once.
pub fn verify_header_after(
    prev_header: &Header,
    header: &Header,
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
) -> bool {
    verify_header_after_inner(prev_header, header, settings, store_cache, None, None)
}

/// Verifies `header` as the successor of `prev_header`, optionally consulting
/// `header_cache` to resolve version-1 ancestor headers (`prev_prev` for
/// `NextConsensus` transitions and earlier script-carrying headers) that are
/// not yet persisted in `store_cache`.
pub fn verify_header_after_with_cache(
    prev_header: &Header,
    header: &Header,
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
    header_cache: Option<&HeaderCache>,
) -> bool {
    verify_header_after_inner(
        prev_header,
        header,
        settings,
        store_cache,
        header_cache,
        None,
    )
}

/// Stateless fast-path check for verifying `header` against `prev_header` on
/// parallel worker threads during offline `.acc` / `.acc.zip` import.
///
/// Returns `true` only when self-validation, predecessor linkage, standard
/// single-/multi-sig ECDSA witness verification (without polluting
/// `VerifiedWitnessCache`), and the `HEADER_VERIFY_GAS` cost bound all pass
/// without needing store access. Returns `false` for non-standard witnesses,
/// `high_pushint8` multisigs, or any failure so the caller falls back to full
/// store-backed [`verify_header_after`] (which fails closed if invalid).
#[must_use]
pub fn verify_header_after_stateless(
    prev_header: &Header,
    header: &Header,
    settings: &ProtocolSettings,
    exec_fee_factor: i64,
) -> bool {
    if header.version() != 0 {
        return false;
    }
    if validate_self(header, settings).is_err() {
        return false;
    }
    let Ok(prev_hash) = prev_header.try_hash() else {
        return false;
    };
    if validate_header_against_previous_versioned(
        header,
        settings,
        prev_header.version(),
        prev_header.index(),
        &prev_hash,
        prev_header.timestamp(),
    )
    .is_err()
    {
        return false;
    }
    let Ok(sign_data) = signing_data::get_sign_data(header, settings.network) else {
        return false;
    };
    let script_hash = *prev_header.next_consensus();
    let verify_height = prev_header.index().saturating_add(1);
    match super::transaction_witness::verify_standard_witness_uncached(
        &script_hash,
        &header.witness,
        &sign_data,
    ) {
        Ok(StandardWitnessVerification::Signature) => {
            Helper::signature_contract_cost(settings, verify_height, exec_fee_factor)
                <= HEADER_VERIFY_GAS
        }
        Ok(StandardWitnessVerification::MultiSignature(parameters)) => {
            Helper::multi_signature_contract_cost(
                settings,
                verify_height,
                exec_fee_factor,
                &parameters,
            ) <= HEADER_VERIFY_GAS
        }
        _ => false,
    }
}

/// Verifies `header` as the successor of `prev_header` using pre-fetched `(current_height, exec_fee_factor)`.
pub fn verify_header_after_with_fee(
    prev_header: &Header,
    header: &Header,
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
    current_height: u32,
    exec_fee_factor: i64,
) -> bool {
    verify_header_after_inner(
        prev_header,
        header,
        settings,
        store_cache,
        None,
        Some((current_height, exec_fee_factor)),
    )
}

/// Verifies `header` as the successor of `prev_header` using pre-fetched
/// `(current_height, exec_fee_factor)` and an optional `header_cache` for
/// version-1 ancestor and script resolution during headers-first sync.
pub fn verify_header_after_with_fee_and_cache(
    prev_header: &Header,
    header: &Header,
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
    header_cache: Option<&HeaderCache>,
    current_height: u32,
    exec_fee_factor: i64,
) -> bool {
    verify_header_after_inner(
        prev_header,
        header,
        settings,
        store_cache,
        header_cache,
        Some((current_height, exec_fee_factor)),
    )
}

fn verify_header_after_inner(
    prev_header: &Header,
    header: &Header,
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
    header_cache: Option<&HeaderCache>,
    fee_params: Option<(u32, i64)>,
) -> bool {
    if header.version() == 1 {
        if let Err(error) = validate_self(header, settings) {
            log_self_validation_failure(header, settings, &error, true);
            return false;
        }
        let Ok(prev_hash) = prev_header.try_hash() else {
            return false;
        };
        if validate_header_against_previous_versioned(
            header,
            settings,
            prev_header.version(),
            prev_header.index(),
            &prev_hash,
            prev_header.timestamp(),
        )
        .is_err()
        {
            return false;
        }
        return verify_header_witness_for_prev(
            header,
            settings,
            store_cache.data_cache(),
            prev_header,
            header_cache,
            HEADER_VERIFY_GAS,
            fee_params,
        );
    }
    verify_header_after_fields(
        header,
        settings,
        store_cache,
        fee_params,
        prev_header.version(),
        prev_header.try_hash(),
        prev_header.index(),
        prev_header.timestamp(),
        *prev_header.next_consensus(),
    )
}

fn verify_header_after_tip(
    tip: HeaderCacheTip,
    header: &Header,
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
) -> bool {
    verify_header_after_fields(
        header,
        settings,
        store_cache,
        None,
        tip.version,
        tip.hash,
        tip.index,
        tip.timestamp,
        tip.next_consensus,
    )
}

#[allow(clippy::too_many_arguments)]
fn verify_header_after_fields(
    header: &Header,
    settings: &ProtocolSettings,
    store_cache: &StoreCache,
    fee_params: Option<(u32, i64)>,
    prev_version: u32,
    prev_hash: IoResult<UInt256>,
    prev_index: u32,
    prev_timestamp: u64,
    script_hash: UInt160,
) -> bool {
    if let Err(error) = validate_self(header, settings) {
        log_self_validation_failure(header, settings, &error, true);
        return false;
    }
    let prev_hash = match prev_hash {
        Ok(hash) => hash,
        Err(error) => {
            tracing::warn!(target: "neo", index = header.index(), error = %error, "failed to hash cached previous header");
            return false;
        }
    };
    debug!(target: "neo", index = header.index(), prev_index, %prev_hash, "verifying header index {} against previous index {prev_index}", header.index());
    debug!(target: "neo", index = header.index(), prev_index, %prev_hash, "attempting validate_against_previous");
    if let Err(reason) = validate_header_against_previous_versioned(
        header,
        settings,
        prev_version,
        prev_index,
        &prev_hash,
        prev_timestamp,
    ) {
        tracing::warn!(target: "neo", index = header.index(), %prev_hash, prev_index, %reason, "header failed validation against cached previous");
        return false;
    }
    debug!(target: "neo", index = header.index(), prev_index, %prev_hash, %script_hash, "verifying witness against script_hash: {script_hash}");
    let verified = verify_header_witness_against_hash_with_fee(
        header,
        settings,
        store_cache.data_cache(),
        &script_hash,
        &header.witness,
        HEADER_VERIFY_GAS,
        fee_params,
    );
    if !verified {
        tracing::warn!(target: "neo", index = header.index(), %script_hash, prev_index, %prev_hash, failed_check = "verify_witness_against_hash", "header witness verification failed against cached previous");
    }
    verified
}
