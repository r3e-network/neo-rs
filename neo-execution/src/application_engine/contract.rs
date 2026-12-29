//! ApplicationEngine.Contract - ports Neo.SmartContract.ApplicationEngine.Contract.cs
use super::helper::{vm_pop, vm_pop_bytes, vm_pop_integer, vm_push_bytes, vm_push_integer};
use super::native_interop::Bls12381Interop;
use super::*;
use crate::iterators::IteratorInterop;
use neo_cryptography::Hex;
use neo_vm::binary_serializer::BinarySerializer;
use num_bigint::BigInt;
use num_traits::{ToPrimitive, Zero};
const SYSTEM_CONTRACT_CALL_PRICE: i64 = 1 << 15;
fn native_call_trace_enabled() -> bool {
    crate::env_flags::trace_call_native_enabled()
}
pub(crate) fn register_contract_interops(
    engine: &mut dyn super::state::InteropRegistration,
) -> VmResult<()> {
    engine.register_host_service_huyao(
        "System.Contract.Call",
        SYSTEM_CONTRACT_CALL_PRICE,
        op_code_prices_v1::CONTRACT_CALL_PRICE,
        CallFlags::READ_STATES | CallFlags::ALLOW_CALL,
        contract_call_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Contract.GetCallFlags",
        1 << 10,
        op_code_prices_v1::GET_CALL_FLAGS_PRICE,
        CallFlags::NONE,
        contract_get_call_flags_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Contract.CreateStandardAccount",
        0,
        op_code_prices_v1::CREATE_STANDARD_ACCOUNT_PRICE,
        CallFlags::NONE,
        contract_create_standard_account_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Contract.CreateMultisigAccount",
        0,
        op_code_prices_v1::CREATE_MULTISIG_ACCOUNT_BASE_PRICE,
        CallFlags::NONE,
        contract_create_multisig_account_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Contract.CallNative",
        0,
        op_code_prices_v1::CALL_NATIVE_PRICE,
        CallFlags::NONE,
        contract_call_native_handler,
    )?;
    engine.register_host_service(
        "System.Contract.NativeOnPersist",
        0,
        CallFlags::STATES,
        contract_native_on_persist_handler,
    )?;
    engine.register_host_service(
        "System.Contract.NativePostPersist",
        0,
        CallFlags::STATES,
        contract_native_post_persist_handler,
    )?;
    Ok(())
}
fn contract_call_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    // C# parity (Neo.Extensions.ScriptBuilderExtensions.EmitDynamicCall):
    // stack before SYSCALL: [args_array, call_flags, method, contract_hash]
    // parameters are consumed in declaration order:
    //   CallContract(UInt160 contractHash, string method, CallFlags callFlags, Array args)
    // so we must pop: hash -> method -> flags -> args.
    let result = (|| {
        let (hash_item, method_item, flags_item, args_item) =
            if let Some([h, m, f, a]) = engine.try_pop_4().map_err(|e| e.to_string())? {
                (h, m, f, a)
            } else {
                let h = engine.pop().map_err(|e| e.to_string())?;
                let m = engine.pop().map_err(|e| e.to_string())?;
                let f = engine.pop().map_err(|e| e.to_string())?;
                let a = engine.pop().map_err(|e| e.to_string())?;
                (h, m, f, a)
            };

        let contract_hash = match &hash_item {
            StackItem::ByteString(bytes) => {
                if bytes.len() != 20 {
                    return Err("Contract hash must be 20 bytes".to_string());
                }
                UInt160::from_bytes(bytes).map_err(|e| format!("Invalid contract hash: {e}"))?
            }
            _ => {
                let hash_bytes = hash_item.as_bytes().map_err(|e| e.to_string())?;
                if hash_bytes.len() != 20 {
                    return Err("Contract hash must be 20 bytes".to_string());
                }
                UInt160::from_bytes(&hash_bytes)
                    .map_err(|e| format!("Invalid contract hash: {e}"))?
            }
        };

        let method_owned: String;
        let method: &str = match &method_item {
            StackItem::ByteString(bytes) => {
                std::str::from_utf8(bytes).map_err(|e| format!("Invalid UTF-8 string: {e}"))?
            }
            _ => {
                let bytes = method_item.as_bytes().map_err(|e| e.to_string())?;
                method_owned =
                    String::from_utf8(bytes).map_err(|e| format!("Invalid UTF-8 string: {e}"))?;
                method_owned.as_str()
            }
        };

        let call_flags_value = match &flags_item {
            StackItem::Integer(i) if i.to_i64().is_some() => i.to_i64().unwrap_or_default(),
            _ => flags_item
                .as_int()
                .map_err(|e| e.to_string())?
                .to_i64()
                .ok_or_else(|| "Integer out of i64 range".to_string())?,
        };
        if call_flags_value < 0 || call_flags_value > u8::MAX as i64 {
            return Err("Invalid call flags value".to_string());
        }
        let call_flags = CallFlags::from_bits(call_flags_value as u8)
            .ok_or_else(|| "Call flags contain unsupported bits".to_string())?;

        let args = match args_item {
            StackItem::Array(arr) => arr.into_items(),
            StackItem::Struct(s) => s.into_items(),
            other => {
                return Err(format!(
                    "Expected Array or Struct, got {:?}",
                    other.stack_item_type()
                ));
            }
        };

        app.call_contract_dynamic_with_vm(engine, &contract_hash, method, call_flags, args)
            .map_err(|e| e.to_string())
    })();
    interop_service_result("System.Contract.Call", result)
}
fn contract_get_call_flags_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = (|| {
        let flags = app.get_current_call_flags().map_err(|e| e.to_string())?;
        vm_push_integer(engine, i64::from(flags.bits()))?;
        Ok(())
    })();
    interop_service_result("System.Contract.GetCallFlags", result)
}
fn contract_create_standard_account_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = (|| {
        let pub_key_bytes = vm_pop_bytes(engine)?;
        let account = app
            .create_standard_account(&pub_key_bytes)
            .map_err(|e| e.to_string())?;
        vm_push_bytes(engine, account.as_byte_slice().as_slice())
    })();
    interop_service_result("System.Contract.CreateStandardAccount", result)
}
fn contract_create_multisig_account_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    // C# parity (Neo.SmartContract.ApplicationEngine.Contract.cs):
    //   CreateMultisigAccount(int m, ECPoint[] pubKeys)
    // Parameters are consumed in declaration order: pop m first (top of stack),
    // then pubKeys. Caller's SWAP between LDLOC0/LDARG0 confirms m-on-top layout.
    let result = (|| {
        let m = vm_pop_integer(engine)?;
        let item = vm_pop(engine)?;
        let public_keys_items = match item {
            StackItem::Array(arr) => {
                let items = arr.items();
                if items.len() > 1024 {
                    return Err(format!(
                        "Array length {} exceeds maximum allowed length of 1024.",
                        items.len()
                    ));
                }
                if items.iter().any(StackItem::is_null) {
                    return Err("The element of `publicKeys` can't be null.".to_string());
                }
                items
            }
            StackItem::Struct(s) => {
                let items = s.items();
                if items.len() > 1024 {
                    return Err(format!(
                        "Array length {} exceeds maximum allowed length of 1024.",
                        items.len()
                    ));
                }
                if items.iter().any(StackItem::is_null) {
                    return Err("The element of `publicKeys` can't be null.".to_string());
                }
                items
            }
            other => {
                let count = other
                    .as_int()
                    .map_err(|e| e.to_string())?
                    .to_i64()
                    .ok_or_else(|| "Multisig public key count out of range".to_string())?;
                if !(0..=1024).contains(&count) {
                    return Err(format!(
                        "Array length {count} exceeds maximum allowed length of 1024."
                    ));
                }
                let mut items = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let elem = vm_pop(engine)?;
                    if elem.is_null() {
                        return Err("The element of `publicKeys` can't be null.".to_string());
                    }
                    items.push(elem);
                }
                items
            }
        };
        // C# v3.11.2: a negative or > i32::MAX threshold throws OverflowException / fails
        // combined parameter validation; never truncate i64 to i32.
        let Ok(m) = i32::try_from(m) else {
            return Err("Invalid multisig threshold".to_string());
        };
        let account = app
            .create_multisig_account(m, public_keys_items)
            .map_err(|e| e.to_string())?;
        vm_push_bytes(engine, account.as_byte_slice().as_slice())?;
        Ok(())
    })();
    interop_service_result("System.Contract.CreateMultisigAccount", result)
}
fn contract_call_native_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = (|| -> Result<(), String> {
        let version_item = engine.pop().map_err(|e| e.to_string())?;
        match &version_item {
            StackItem::Integer(v) if v.is_zero() => {}
            _ => {
                let version_big = version_item.as_int().map_err(|e| e.to_string())?;
                if !version_big.is_zero() {
                    return Err(format!("Unsupported native contract version {version_big}"));
                }
            }
        }
        let (state_arc, stack_len) = {
            let context = engine
                .current_context()
                .ok_or_else(|| "No current execution context".to_string())?;
            let state_arc = context
                .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
            let stack_len = context.evaluation_stack().len();
            (state_arc, stack_len)
        };
        let (
            script_hash,
            method_name_owned,
            native_contract,
            native_method_index,
            arg_count,
            return_type,
            parameter_types_owned,
        ) =
            {
                let mut state = state_arc.lock();
                let script_hash = state
                    .script_hash
                    .ok_or_else(|| "Native contract context missing script hash".to_string())?;
                let native_method_index = state.native_method_index.take();
                let native_contract = native_method_index.and_then(|_| state.contract.clone());
                let method_name_owned =
                    if native_contract.is_some() {
                        state.method_name.take()
                    } else {
                        Some(state.method_name.take().ok_or_else(|| {
                            "Native contract context missing method name".to_string()
                        })?)
                    };
                let arg_count = state.argument_count;
                state.argument_count = 0;
                let return_type = state.return_type.take();
                let parameter_types_owned = std::mem::take(&mut state.parameter_types);
                (
                    script_hash,
                    method_name_owned,
                    native_contract,
                    native_method_index,
                    arg_count,
                    return_type,
                    parameter_types_owned,
                )
            };
        let native_method = native_contract
            .as_deref()
            .zip(native_method_index)
            .and_then(|(c, idx)| c.manifest.abi.methods.get(idx));
        let method_name_ref = native_method
            .map(|m| m.name.as_str())
            .or(method_name_owned.as_deref())
            .ok_or_else(|| "Native contract context missing method name".to_string())?;
        let param_type_at = |index: usize| -> Option<ContractParameterType> {
            match native_method {
                Some(m) => m.parameters.get(index).map(|p| p.param_type),
                None => parameter_types_owned.get(index).copied(),
            }
        };
        if native_call_trace_enabled() {
            let caller_hash = app.get_calling_script_hash().unwrap_or_else(UInt160::zero);
            let current_hash = app.current_script_hash().unwrap_or_else(UInt160::zero);
            let param_types_dbg: Vec<ContractParameterType> =
                (0..arg_count).filter_map(param_type_at).collect();
            eprintln!(
                "call_native begin contract={script_hash} method={method_name_ref} arg_count={arg_count} param_types={param_types_dbg:?} current={current_hash} caller={caller_hash}"
            );
        }
        if arg_count > stack_len {
            return Err(format!(
                "Native contract expected {arg_count} argument(s) but stack contains {stack_len}"
            ));
        }
        // Check active contract, method existence, RequiredCallFlags, and charge
        // upfront CpuFee/StorageFee BEFORE marshaling parameters (matches C#
        // NativeContract.Invoke).
        let prepared = app
            .prepare_native_contract_call_with_vm(engine, script_hash, method_name_ref, arg_count)
            .map_err(|e| e.to_string())?;
        let return_nullable = prepared.nullable;
        let huyao_enabled = app.is_hardfork_enabled(neo_protocol::hardfork::Hardfork::HfHuyao);
        let trace_enabled = native_call_trace_enabled();
        let limits = *engine.limits();
        // Stack-buffer up to 8 peeked arguments to avoid per-call Vec heap allocations
        // on the 99.9% common case (`arg_count <= 8`, including zero-arg calls).
        const INLINE_ARGS: usize = 8;
        let mut inline_peeked: [StackItem; INLINE_ARGS] = std::array::from_fn(|_| StackItem::Null);
        let mut heap_peeked: Vec<StackItem> = Vec::new();
        if arg_count <= INLINE_ARGS {
            for (index, slot) in inline_peeked.iter_mut().take(arg_count).enumerate() {
                // C# NativeContract.Invoke uses EvaluationStack.Peek(i) and only pops
                // arguments after any queued callbacks finish cleanly, preserving stack
                // references and HF_Huyao refsDelta during callbacks.
                *slot = engine.peek(index).map_err(|e| e.to_string())?;
            }
        } else {
            heap_peeked.reserve(arg_count);
            for index in 0..arg_count {
                heap_peeked.push(engine.peek(index).map_err(|e| e.to_string())?);
            }
        }

        let (total_pops, return_item) = {
            let peeked_slice: &[StackItem] = if arg_count <= INLINE_ARGS {
                &inline_peeked[..arg_count]
            } else {
                &heap_peeked
            };
            if trace_enabled {
                for (index, item) in peeked_slice.iter().enumerate() {
                    let stack_type = item.stack_item_type();
                    let bytes_len = item.as_bytes().map(|value| value.len());
                    eprintln!(
                        "call_native stack_item[{index}] vm_type={stack_type:?} as_bytes_len={bytes_len:?}"
                    );
                }
            }
            let profiler = app.profiler.clone();
            let started = profiler.as_ref().map(|_| std::time::Instant::now());
            if let Some(direct_result) = app.try_invoke_prepared_native_stack_items_with_vm(
                engine,
                &prepared,
                peeked_slice,
                huyao_enabled,
            ) {
                if let (Some(profiler), Some(started)) = (profiler, started) {
                    profiler.record_contract_call(
                        script_hash,
                        &prepared.method.name,
                        arg_count,
                        started.elapsed(),
                    );
                }
                let item = direct_result.map_err(|e| e.to_string())?;
                if trace_enabled {
                    eprintln!(
                        "call_native result(stack_item) contract={script_hash} method={} vm_type={:?}",
                        prepared.method.name,
                        item.stack_item_type()
                    );
                }
                (
                    arg_count,
                    return_type
                        .filter(|rt| *rt != ContractParameterType::Void)
                        .map(|_| item),
                )
            } else {
                let mut args = Vec::with_capacity(arg_count);
                let mut extra_pops: usize = 0;
                let mut marshal_one = |index: usize, item: StackItem| -> Result<(), String> {
                    let bytes = match param_type_at(index) {
                        Some(ContractParameterType::Any) => Vec::new(),
                        Some(ContractParameterType::InteropInterface) => {
                            stack_item_to_interop_bytes(item)?
                        }
                        Some(param_type) => {
                            let is_nullable = is_native_param_nullable(
                                prepared.native.name(),
                                &prepared.method.name,
                                index,
                                huyao_enabled,
                            );
                            let max_array_len = native_param_max_array_length(
                                prepared.native.name(),
                                &prepared.method.name,
                                index,
                            );
                            marshal_native_argument(
                                item,
                                param_type,
                                is_nullable,
                                max_array_len,
                                &limits,
                                engine,
                                arg_count,
                                &mut extra_pops,
                            )?
                        }
                        None => ApplicationEngine::stack_item_to_bytes(item)?,
                    };
                    if trace_enabled {
                        let preview_len = bytes.len().min(24);
                        eprintln!(
                            "call_native arg[{index}] type={:?} len={} preview=0x{}",
                            param_type_at(index),
                            bytes.len(),
                            Hex::encode(&bytes[..preview_len])
                        );
                    }
                    args.push(bytes);
                    Ok(())
                };
                if arg_count <= INLINE_ARGS {
                    for (index, slot) in inline_peeked.iter_mut().take(arg_count).enumerate() {
                        let item = std::mem::replace(slot, StackItem::Null);
                        marshal_one(index, item)?;
                    }
                } else {
                    for (index, item) in heap_peeked.into_iter().enumerate() {
                        marshal_one(index, item)?;
                    }
                }
                let call_method = if profiler.is_some() || trace_enabled {
                    Some(prepared.method.clone())
                } else {
                    None
                };
                let call_result =
                    app.invoke_prepared_native_contract_with_vm(engine, prepared, &args);
                if let (Some(profiler), Some(started), Some(m)) =
                    (profiler, started, call_method.as_ref())
                {
                    profiler.record_contract_call(
                        script_hash,
                        &m.name,
                        arg_count,
                        started.elapsed(),
                    );
                }
                let result_bytes = call_result.map_err(|e| e.to_string())?;
                if trace_enabled {
                    let preview_len = result_bytes.len().min(24);
                    eprintln!(
                        "call_native result contract={script_hash} method={} len={} preview=0x{}",
                        call_method.as_ref().map_or("", |m| m.name.as_str()),
                        result_bytes.len(),
                        Hex::encode(&result_bytes[..preview_len])
                    );
                }
                let item = if let Some(ret_type) = return_type {
                    decode_native_result(ret_type, result_bytes, engine.limits(), return_nullable)?
                } else {
                    None
                };
                (arg_count.saturating_add(extra_pops), item)
            }
        };
        if let Some(ref item) = return_item
            && let Ok(interop) = item.as_interface::<IteratorInterop>()
        {
            app.track_iterator_token(interop.id(), interop.weak_token());
        }
        if app.pending_native_calls.is_empty() {
            for _ in 0..total_pops {
                let _ = engine.pop().map_err(|e| e.to_string())?;
            }
            if let Some(item) = return_item {
                engine.push(item).map_err(|e| e.to_string())?;
            }
        } else {
            let native_frame_depth = engine.invocation_stack().len();
            // Load any queued calls requested by the native method (e.g. NEP-17 callbacks)
            // while keeping the native parameters on the evaluation stack until completion.
            app.process_pending_native_calls_with_vm(engine)
                .map_err(|e| e.to_string())?;
            app.pending_native_completions
                .push(super::PendingNativeCompletion {
                    native_frame_depth,
                    arg_count: total_pops,
                    return_item,
                });
        }
        Ok(())
    })();
    interop_service_result("System.Contract.CallNative", result)
}

/// Run the two read-only token tracker calls in a disposable RPC engine.
/// No caller-supplied script or handler can be installed. The deployed ID and
/// ABI still govern System.Contract.Call (including the Huyao disk-read fee).
pub fn run_rpc_native_token_metadata(
    snapshot: &PersistenceDataCache,
    block: &Block,
    settings: &ProtocolSettings,
    asset: UInt160,
    gas: i64,
    timeout: Duration,
) -> Result<(i64, Option<Vec<StackItem>>)> {
    let result =
        run_rpc_native_token_metadata_with_status(snapshot, block, settings, asset, gas, timeout)?;
    Ok((result.fee_consumed, result.stack))
}

/// Execution result of the read-only decimals and symbol calls.
#[derive(Debug)]
pub struct RpcNativeTokenMetadata {
    /// GAS consumed, including on a fault.
    pub fee_consumed: i64,
    /// Result items are available only after HALT.
    pub stack: Option<Vec<StackItem>>,
    /// The VM reported an execution deadline fault.
    pub timed_out: bool,
}

/// Like [`run_rpc_native_token_metadata`], preserving the VM's deadline signal.
pub fn run_rpc_native_token_metadata_with_status(
    snapshot: &PersistenceDataCache,
    block: &Block,
    settings: &ProtocolSettings,
    asset: UInt160,
    gas: i64,
    timeout: Duration,
) -> Result<RpcNativeTokenMetadata> {
    use crate::native::{GasToken, NeoToken};

    struct ActiveToken(ContractState);

    fn call_native(app: &mut ApplicationEngine, vm: &mut ExecutionEngine) -> VmResult<()> {
        // Neo v3.11.6 NativeContract.Invoke dispatches by the active script's
        // syscall IP, just after PUSH0. Never infer a method from an arbitrary
        // script, a nested call or a name supplied by the stored manifest.
        if let [_, context] = vm.invocation_stack()
            && let Some(ActiveToken(token)) = app.get_state::<ActiveToken>()
            && context.script().as_bytes() == token.nef.script
            && let Some(method) = token.manifest.abi.methods.iter().find(|method| {
                method.parameters.is_empty()
                    && matches!(method.name.as_str(), "decimals" | "symbol")
                    && usize::try_from(method.offset)
                        .ok()
                        .and_then(|i| i.checked_add(1))
                        == Some(context.instruction_pointer())
            })
        {
            let shared = context
                .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
            let mut state = shared.lock();
            if state.is_dynamic_call
                && state.argument_count == 0
                && state.script_hash == Some(token.hash)
                && state
                    .contract
                    .as_ref()
                    .is_some_and(|deployed| deployed.hash == token.hash)
            {
                state.native_method_index = None;
                state.method_name = Some(method.name.clone());
            }
        }
        contract_call_native_handler(app, vm)
    }

    if asset != NeoToken::contract_hash() && asset != GasToken::contract_hash() {
        return Err(Error::invalid_operation(
            "Unsupported native metadata target",
        ));
    }
    let mut app = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(snapshot.clone()),
        Some(block.clone()),
        settings.clone(),
        gas,
        None,
        crate::default_native_services(),
    )?;
    let active = app
        .native_registry
        .get(&asset)
        .and_then(|token| {
            token.contract_state_with(&|hf, h| app.is_hardfork_enabled_at(hf, h), block.index())
        })
        .ok_or_else(|| Error::invalid_operation("Inactive native metadata target"))?;
    app.set_state(ActiveToken(active));
    // Only this engine gets a private table. Keep both original syscall prices
    // and the required flags, and let the normal handler validate and charge.
    let syscall = neo_vm::interop_hash("System.Contract.CallNative");
    let entry = app
        .interop_handlers
        .get(syscall)
        .ok_or_else(|| Error::invalid_operation("Missing CallNative interop"))?;
    app.interop_handlers.to_mut().insert(
        syscall,
        HostInteropHandler {
            handler: call_native,
            ..entry
        },
    );

    let mut script = neo_vm::ScriptBuilder::new();
    for method in ["decimals", "symbol"] {
        script
            .emit_opcode(OpCode::NEWARRAY0)
            .emit_push_int(i64::from(CallFlags::ALL.bits()))
            .emit_push(method.as_bytes())
            .emit_push(asset.as_byte_slice())
            .emit_syscall_hash(neo_vm::interop_hash("System.Contract.Call"));
    }
    app.load_script(script.into_array(), CallFlags::ALL, None)?;
    let deadline = std::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| Error::invalid_operation("Invalid metadata timeout"))?;
    app.set_execution_deadline(Some(deadline));
    let stack = (app.execute_allow_fault() == VMState::HALT).then(|| app.take_result_stack());
    Ok(RpcNativeTokenMetadata {
        fee_consumed: app.fee_consumed(),
        stack,
        timed_out: app.execution_timed_out(),
    })
}

fn is_native_param_nullable(
    contract_name: &str,
    method: &str,
    index: usize,
    huyao_enabled: bool,
) -> bool {
    matches!(
        (contract_name, method, index),
        ("ContractManagement", "update", 0 | 1)
            | ("NeoToken", "vote", 1)
            | ("Notary", "withdraw", 1)
            | ("OracleContract", "request", 1)
    ) || (huyao_enabled
        && contract_name == "Treasury"
        && matches!(method, "onNEP17Payment" | "onNEP11Payment")
        && index == 0)
}

fn native_param_max_array_length(contract_name: &str, method: &str, index: usize) -> Option<usize> {
    match (contract_name, method, index) {
        ("RoleManagement", "designateAsRole", 1) => Some(32),
        _ => None,
    }
}

fn marshal_native_argument(
    item: StackItem,
    param_type: ContractParameterType,
    is_nullable: bool,
    max_array_len: Option<usize>,
    limits: &ExecutionEngineLimits,
    engine: &ExecutionEngine,
    arg_count: usize,
    extra_pops: &mut usize,
) -> Result<Vec<u8>, String> {
    match param_type {
        ContractParameterType::Boolean => {
            if matches!(item, StackItem::Null) {
                return Err("The argument can't be null.".to_string());
            }
            let value = item.as_bool().map_err(|e| e.to_string())?;
            Ok(vec![u8::from(value)])
        }
        ContractParameterType::Integer => match &item {
            StackItem::Null => Err("The argument can't be null.".to_string()),
            StackItem::Integer(_) | StackItem::Boolean(_) | StackItem::ByteString(_) => {
                let value = item.as_int().map_err(|e| e.to_string())?;
                Ok(if value.is_zero() {
                    Vec::new()
                } else {
                    value.to_signed_bytes_le()
                })
            }
            _ => Err("Specified cast is not valid.".to_string()),
        },
        ContractParameterType::ByteArray
        | ContractParameterType::String
        | ContractParameterType::Hash160
        | ContractParameterType::Hash256
        | ContractParameterType::PublicKey
        | ContractParameterType::Signature => match &item {
            StackItem::Null => {
                if is_nullable {
                    Ok(Vec::new())
                } else {
                    Err("The argument can't be null.".to_string())
                }
            }
            StackItem::ByteString(_)
            | StackItem::Buffer(_)
            | StackItem::Integer(_)
            | StackItem::Boolean(_) => {
                let bytes = item.as_bytes().map_err(|e| e.to_string())?;
                match param_type {
                    ContractParameterType::Hash160 if bytes.len() != 20 => Err(format!(
                        "Invalid UInt160 length: expected 20 bytes, got {}",
                        bytes.len()
                    )),
                    ContractParameterType::Hash256 if bytes.len() != 32 => Err(format!(
                        "Invalid UInt256 length: expected 32 bytes, got {}",
                        bytes.len()
                    )),
                    _ => Ok(bytes),
                }
            }
            _ => Err("Specified cast is not valid.".to_string()),
        },
        ContractParameterType::Array => match &item {
            StackItem::Null => {
                if is_nullable {
                    Ok(Vec::new())
                } else {
                    Err("The argument can't be null.".to_string())
                }
            }
            StackItem::Array(arr) => {
                let items = arr.items();
                if let Some(max_len) = max_array_len
                    && items.len() > max_len
                {
                    return Err(format!(
                        "Array length {} exceeds maximum allowed length of {max_len}.",
                        items.len()
                    ));
                }
                if items.iter().any(StackItem::is_null) {
                    return Err("The element can't be null.".to_string());
                }
                BinarySerializer::serialize(&item, limits).map_err(|e| e.clone())
            }
            StackItem::Struct(s) => {
                let items = s.items();
                if let Some(max_len) = max_array_len
                    && items.len() > max_len
                {
                    return Err(format!(
                        "Array length {} exceeds maximum allowed length of {max_len}.",
                        items.len()
                    ));
                }
                if items.iter().any(StackItem::is_null) {
                    return Err("The element can't be null.".to_string());
                }
                BinarySerializer::serialize(&item, limits).map_err(|e| e.clone())
            }
            _ => {
                let count = item
                    .as_int()
                    .map_err(|e| e.to_string())?
                    .to_i64()
                    .ok_or_else(|| "Array count out of range".to_string())?;
                let max_allowed = max_array_len.map_or_else(
                    || i64::from(limits.max_stack_size),
                    |m| (m as i64).min(i64::from(limits.max_stack_size)),
                );
                if count < 0 || count > max_allowed {
                    return Err("Invalid array element count".to_string());
                }
                let mut elements = Vec::with_capacity(count as usize);
                let base = arg_count.saturating_add(*extra_pops);
                for j in 0..(count as usize) {
                    let elem = engine.peek(base + j).map_err(|e| e.to_string())?;
                    if elem.is_null() {
                        return Err("The element can't be null.".to_string());
                    }
                    elements.push(elem);
                }
                *extra_pops = extra_pops.saturating_add(count as usize);
                let array_item = StackItem::from_array(elements);
                BinarySerializer::serialize(&array_item, limits).map_err(|e| e.clone())
            }
        },
        ContractParameterType::Map => match &item {
            StackItem::Null => {
                if is_nullable {
                    Ok(Vec::new())
                } else {
                    Err("The argument can't be null.".to_string())
                }
            }
            StackItem::Map(_) => BinarySerializer::serialize(&item, limits).map_err(|e| e.clone()),
            _ => Err("Specified cast is not valid.".to_string()),
        },
        ContractParameterType::Void => Err("Void is not a valid native parameter type".to_string()),
        ContractParameterType::Any | ContractParameterType::InteropInterface => {
            unreachable!("handled before marshal_native_argument")
        }
    }
}

fn decode_native_result(
    return_type: ContractParameterType,
    result: Vec<u8>,
    limits: &ExecutionEngineLimits,
    nullable: bool,
) -> Result<Option<StackItem>, String> {
    match return_type {
        ContractParameterType::Void => Ok(None),
        ContractParameterType::Boolean => {
            let value = result.iter().any(|byte| *byte != 0);
            Ok(Some(StackItem::from_bool(value)))
        }
        ContractParameterType::Integer => {
            if nullable && result.is_empty() {
                // C# `BigInteger?` returning null pushes `StackItem.Null`.
                return Ok(Some(StackItem::null()));
            }
            let big = BigInt::from_signed_bytes_le(&result);
            Ok(Some(StackItem::from_int(big)))
        }
        ContractParameterType::ByteArray => {
            if nullable && result.is_empty() {
                // C# `byte[]?` returning null pushes `StackItem.Null`.
                return Ok(Some(StackItem::null()));
            }
            if result.len() > limits.max_item_size as usize {
                return Err(format!(
                    "Native contract byte array result exceeds MaxItemSize: {}/{}",
                    result.len(),
                    limits.max_item_size
                ));
            }
            Ok(Some(StackItem::from_byte_string(result)))
        }
        ContractParameterType::String => {
            if result.len() > limits.max_item_size as usize {
                return Err(format!(
                    "Native contract string result exceeds MaxItemSize: {}/{}",
                    result.len(),
                    limits.max_item_size
                ));
            }
            std::str::from_utf8(&result)
                .map_err(|_| "Invalid UTF-8 string returned by native contract".to_string())?;
            Ok(Some(StackItem::from_byte_string(result)))
        }
        ContractParameterType::Array | ContractParameterType::Map | ContractParameterType::Any => {
            if result.is_empty() {
                // Neo native methods use an empty payload to encode `null` results
                // for stack types such as Array/Map/Any (e.g., getContract miss).
                return Ok(Some(StackItem::null()));
            }
            match BinarySerializer::deserialize(&result, limits, None) {
                Ok(item) => Ok(Some(item)),
                Err(_) => {
                    if result.len() > limits.max_item_size as usize {
                        return Err(format!(
                            "Native contract result exceeds MaxItemSize: {}/{}",
                            result.len(),
                            limits.max_item_size
                        ));
                    }
                    Ok(Some(StackItem::from_byte_string(result)))
                }
            }
        }
        ContractParameterType::InteropInterface => {
            if result.len() == 4 {
                let id = BigInt::from_signed_bytes_le(&result);
                let iterator_id = id
                    .to_u32()
                    .ok_or_else(|| "Iterator identifier out of range".to_string())?;
                // Native model: a native-contract InteropInterface result is an
                // iterator object presented to the VM as `StackItemType::InteropInterface`
                // (matches a C# native method returning an `IIterator`). The actual
                // iterator state lives in the engine `storage_iterators` table keyed by id.
                return Ok(Some(StackItem::from_interface(IteratorInterop::new(
                    iterator_id,
                ))));
            }
            let bls = Bls12381Interop::from_encoded_bytes(&result).map_err(|e| e.to_string())?;
            Ok(Some(StackItem::from_interface(bls)))
        }
        _ => Ok(Some(StackItem::from_byte_string(result))),
    }
}
fn stack_item_to_interop_bytes(item: StackItem) -> Result<Vec<u8>, String> {
    match &item {
        StackItem::InteropInterface(_) => {
            if let Ok(interop) = item.as_interface::<IteratorInterop>() {
                return Ok(interop.id().to_le_bytes().to_vec());
            }
            if let Ok(bls) = item.as_interface::<Bls12381Interop>() {
                return Ok(bls.to_encoded_bytes());
            }
            Err("Stack item is not a supported InteropInterface".to_string())
        }
        StackItem::Integer(_) => {
            // Fallback: a raw integer iterator id pushed by a host path.
            let id = item
                .as_int()
                .map_err(|e| e.to_string())?
                .to_u32()
                .ok_or_else(|| "Iterator identifier out of range".to_string())?;
            Ok(id.to_le_bytes().to_vec())
        }
        _ => Err("Stack item is not an InteropInterface".to_string()),
    }
}
fn contract_native_on_persist_handler(
    app: &mut ApplicationEngine,
    _engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = app.native_on_persist().map_err(|e| e.to_string());
    interop_service_result("System.Contract.NativeOnPersist", result)
}
fn contract_native_post_persist_handler(
    app: &mut ApplicationEngine,
    _engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = app.native_post_persist().map_err(|e| e.to_string());
    interop_service_result("System.Contract.NativePostPersist", result)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decode_native_result_array_empty_is_null() {
        let item = decode_native_result(
            ContractParameterType::Array,
            Vec::new(),
            &ExecutionEngineLimits::default(),
            true,
        )
        .expect("decode")
        .expect("stack item");
        assert!(item.is_null());
    }
    #[test]
    fn decode_native_result_any_empty_is_null() {
        let item = decode_native_result(
            ContractParameterType::Any,
            Vec::new(),
            &ExecutionEngineLimits::default(),
            true,
        )
        .expect("decode")
        .expect("stack item");
        assert!(item.is_null());
    }
    #[test]
    fn decode_native_result_any_invalid_payload_preserves_raw_bytes() {
        let item = decode_native_result(
            ContractParameterType::Any,
            vec![0xff],
            &ExecutionEngineLimits::default(),
            true,
        )
        .expect("decode")
        .expect("stack item");
        assert_eq!(item.as_bytes().expect("bytes"), vec![0xff]);
    }
    #[test]
    fn decode_native_result_any_deserializes_stack_item_payloads() {
        let original = StackItem::from_array(vec![StackItem::from_int(BigInt::from(1u8))]);
        let encoded = BinarySerializer::serialize(&original, &ExecutionEngineLimits::default())
            .expect("encode");
        let decoded = decode_native_result(
            ContractParameterType::Any,
            encoded,
            &ExecutionEngineLimits::default(),
            true,
        )
        .expect("decode")
        .expect("stack item");
        assert!(matches!(decoded, StackItem::Array(_)));
    }
    #[test]
    fn decode_native_result_array_payload_roundtrips() {
        let original = StackItem::from_array(vec![StackItem::from_int(BigInt::from(1u8))]);
        let encoded = BinarySerializer::serialize(&original, &ExecutionEngineLimits::default())
            .expect("encode");
        let decoded = decode_native_result(
            ContractParameterType::Array,
            encoded,
            &ExecutionEngineLimits::default(),
            true,
        )
        .expect("decode")
        .expect("stack item");
        assert!(matches!(decoded, StackItem::Array(_)));
    }

    #[test]
    fn call_native_trace_enabled_matches_untraced_for_any_and_nullable_args() {
        use neo_primitives::WitnessScope;
        use neo_protocol::payloads::{Signer, Transaction};
        use neo_protocol::protocol_settings::ProtocolSettings;
        use neo_storage::StorageKey;
        use neo_storage::persistence::ReadOnlyStoreGeneric;
        use neo_vm::{OpCode, ScriptBuilder};

        struct TraceGuard(bool);
        impl Drop for TraceGuard {
            fn drop(&mut self) {
                let _ = crate::env_flags::set_trace_call_native_for_test(self.0);
            }
        }

        fn run_with_trace(
            trace: bool,
        ) -> (
            neo_vm::VmState,
            i64,
            Vec<(UInt160, String, Vec<u8>)>,
            Vec<u8>,
        ) {
            let mut settings = ProtocolSettings::testnet();
            settings
                .hardforks
                .insert(neo_protocol::hardfork::Hardfork::HfEchidna, 0);
            let cache = Arc::new(PersistenceDataCache::new(false));
            let genesis = crate::genesis::create_genesis_block(&settings);
            let mut persist = ApplicationEngine::new(
                TriggerType::OnPersist,
                None,
                Arc::clone(&cache),
                Some(genesis.clone()),
                settings.clone(),
                50_000_000_000,
                None,
                crate::native::composition::default_native_services(),
            )
            .expect("persist");
            persist.native_on_persist().expect("on persist");

            let bft = crate::native::NativeHelpers::get_bft_address(&settings.standby_validators());
            let recipient = UInt160::from_bytes(&[0x55; 20]).expect("recipient");
            let gas_hash = crate::GasToken::new().hash();
            let neo_hash = crate::NeoToken::new().hash();

            let mut sb = ScriptBuilder::new();
            // GasToken.transfer(bft, recipient, 1, "memo-any") -> exercises Any arg
            sb.emit_push(b"memo-any");
            sb.emit_push_int(1);
            sb.emit_push(recipient.as_byte_slice());
            sb.emit_push(bft.as_byte_slice());
            sb.emit_push_int(4);
            sb.emit_opcode(OpCode::PACK);
            sb.emit_push_int(CallFlags::ALL.bits() as i64);
            sb.emit_push(b"transfer");
            sb.emit_push(gas_hash.as_byte_slice());
            sb.emit_syscall("System.Contract.Call").expect("syscall");
            sb.emit_opcode(OpCode::DROP);
            // NeoToken.vote(bft, null) -> exercises nullable PublicKey arg
            sb.emit_opcode(OpCode::PUSHNULL);
            sb.emit_push(bft.as_byte_slice());
            sb.emit_push_int(2);
            sb.emit_opcode(OpCode::PACK);
            sb.emit_push_int(CallFlags::ALL.bits() as i64);
            sb.emit_push(b"vote");
            sb.emit_push(neo_hash.as_byte_slice());
            sb.emit_syscall("System.Contract.Call").expect("syscall");
            let script = sb.to_array();

            let mut tx = Transaction::new();
            tx.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
            let _guard = TraceGuard(crate::env_flags::set_trace_call_native_for_test(trace));
            let mut engine = ApplicationEngine::new(
                TriggerType::Application,
                Some(Arc::new(tx)),
                Arc::clone(&cache),
                Some(genesis),
                settings,
                200_000_000_000,
                None,
                crate::native::composition::default_native_services(),
            )
            .expect("engine");
            engine
                .load_script(script, CallFlags::ALL, None)
                .expect("load script");
            let _ = engine.execute();
            let state = engine.state();
            let gas_consumed = engine.gas_consumed();
            let notifications = engine
                .notifications()
                .iter()
                .map(|n| {
                    let state_bytes = BinarySerializer::serialize(
                        &StackItem::from_array(n.state.clone()),
                        engine.execution_limits(),
                    )
                    .expect("serialize notification");
                    (n.script_hash, n.event_name.to_string(), state_bytes)
                })
                .collect();
            let balance_bytes = cache
                .try_get(&StorageKey::new(
                    crate::GasToken::new().id(),
                    [vec![20u8], recipient.as_byte_slice().to_vec()].concat(),
                ))
                .map_or_default(|item| item.value_bytes().into_owned());
            (state, gas_consumed, notifications, balance_bytes)
        }

        let untraced = run_with_trace(false);
        let traced = run_with_trace(true);
        assert_eq!(untraced.0, neo_vm::VmState::HALT);
        assert_eq!(traced, untraced);
        assert_eq!(traced.2.len(), 2);
    }

    #[test]
    fn test_fetch_contract_no_undeployed_native() {
        let mut settings = ProtocolSettings::default();
        settings.hardforks.insert(Hardfork::HfHuyao, 10);
        settings.hardforks.insert(Hardfork::HfEchidna, 10);
        let store = Arc::new(neo_storage::persistence::providers::memory_store::MemoryStore::new());
        let cache = Arc::new(neo_storage::persistence::PersistenceDataCache::new(false));
        let mut genesis = neo_protocol::payloads::Header::new();
        genesis.set_index(9);
        let persisting = neo_protocol::payloads::Block::from_parts(genesis, Vec::new());
        let mut engine = ApplicationEngine::new(
            TriggerType::Verification,
            None,
            cache,
            Some(persisting),
            settings,
            100_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");
        let notary_hash = crate::Notary::new().hash();
        let err = engine.fetch_contract(&notary_hash).unwrap_err();
        assert!(err.to_string().contains("Contract not found"));
        let _ = store;
    }
}
