use crate::serialization::stack_item_json::stack_item_rpc_json;
use neo_cryptography::Crypto;
use neo_execution::application_engine::ApplicationEngine;
use neo_execution::diagnostic::Diagnostic as EngineDiagnostic;
use neo_execution::execution_context_state::ExecutionContextState;
use neo_primitives::UInt160;
use neo_vm::{ExecutionContext, ExecutionEngine, Instruction, OpCode, StackItem};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

/// Maximum number of invocation-tree nodes captured per diagnostic run so
/// adversarial `CALL` loops cannot allocate unbounded memory or stack frames.
pub(crate) const MAX_DIAGNOSTIC_NODES: usize = 16_384;
// Each frame adds an object and a child array. Reserve the rest of a
// 128-level JSON document for VM values (up to 64), arguments and envelopes.
// The capture budget and the internal snapshot remain independent.
pub(crate) const MAX_DIAGNOSTIC_JSON_FRAMES: usize = 24;
/// Maximum cumulative payload bytes deep-cloned across all diagnostic trace nodes.
pub(crate) const MAX_DIAGNOSTIC_TOTAL_BYTES: usize = 4 * 1024 * 1024;
/// Maximum estimated byte size for a single captured diagnostic stack item.
pub(crate) const MAX_DIAGNOSTIC_ITEM_BYTES: usize = 256 * 1024;

/// Diagnostics helper mirroring `Neo.Plugins.RpcServer.Diagnostics.Diagnostic`.
#[derive(Clone, Default)]
pub struct Diagnostic {
    inner: Arc<Mutex<DiagnosticState>>,
}

struct DiagnosticState {
    trace_nodes: Vec<TraceNode>,
    trace_root: Option<usize>,
    current_trace: Option<usize>,
    trace_truncated: bool,
    saw_dynamic_script: bool,
    saw_failed_witness_or_transfer: bool,
    context_depth: usize,
    pending_transfer_depth: Option<usize>,
    open_transfer_depths: Vec<usize>,
    checked_transfer_ret_depth: Option<usize>,
    pending_implicit_transfer_rv: bool,
    captured_bytes: usize,
    opcode_counts: Box<[u64; 256]>,
    syscall_counts: BTreeMap<String, u64>,
    syscall_gas_inclusive: BTreeMap<String, u64>,
    pending_syscalls: Vec<(String, u64)>,
}

impl Default for DiagnosticState {
    fn default() -> Self {
        Self {
            trace_nodes: Vec::new(),
            trace_root: None,
            current_trace: None,
            trace_truncated: false,
            saw_dynamic_script: false,
            saw_failed_witness_or_transfer: false,
            context_depth: 0,
            pending_transfer_depth: None,
            open_transfer_depths: Vec::new(),
            checked_transfer_ret_depth: None,
            pending_implicit_transfer_rv: false,
            captured_bytes: 0,
            opcode_counts: Box::new([0u64; 256]),
            syscall_counts: BTreeMap::new(),
            syscall_gas_inclusive: BTreeMap::new(),
            pending_syscalls: Vec::new(),
        }
    }
}

pub(crate) struct DiagnosticInvocation {
    pub(crate) hash: UInt160,
    pub(crate) children: Vec<DiagnosticInvocation>,
    pub(crate) has_calls: bool,
    pub(crate) truncated: bool,
}

impl Drop for DiagnosticInvocation {
    fn drop(&mut self) {
        // A snapshot can be discarded before rendering, e.g. when the trace
        // exceeds its byte budget. Reuse this vector as a work list so each
        // descendant is dropped with no children, even for a 16K-deep chain.
        while let Some(mut node) = self.children.pop() {
            self.children.append(&mut node.children);
        }
    }
}

enum TraceKind {
    Root {
        hash: UInt160,
    },
    Invocation {
        hash: UInt160,
        method: String,
        args: Vec<StackItem>,
        return_value: Option<StackItem>,
        is_native: bool,
    },
    DynamicScript {
        hash: UInt160,
        args: Vec<StackItem>,
        return_value: Option<StackItem>,
    },
    InternalCall {
        position: i32,
        args: Vec<StackItem>,
    },
    Syscall {
        name: String,
        args: Vec<StackItem>,
        result: Option<StackItem>,
    },
}

struct TraceNode {
    kind: TraceKind,
    caller: Option<usize>,
    calls: Vec<usize>,
    context_loaded_count: isize,
}

fn syscall_signature(name: &str) -> Option<(usize, bool)> {
    match name {
        "System.Contract.GetCallFlags" => Some((0, true)),
        "System.Contract.CreateStandardAccount" => Some((1, true)),
        "System.Contract.CreateMultisigAccount" => Some((2, true)),
        "System.Contract.NativeOnPersist" | "System.Contract.NativePostPersist" => Some((0, false)),
        "System.Crypto.CheckSig" | "System.Crypto.CheckMultisig" => Some((2, true)),
        "System.Iterator.Next" | "System.Iterator.Value" => Some((1, true)),
        "System.Runtime.Platform"
        | "System.Runtime.GetNetwork"
        | "System.Runtime.GetAddressVersion"
        | "System.Runtime.GetTrigger"
        | "System.Runtime.GetTime"
        | "System.Runtime.GetScriptContainer"
        | "System.Runtime.GetExecutingScriptHash"
        | "System.Runtime.GetCallingScriptHash"
        | "System.Runtime.GetEntryScriptHash"
        | "System.Runtime.GetInvocationCounter"
        | "System.Runtime.GetInvocationStack"
        | "System.Runtime.GetRandom"
        | "System.Runtime.GasLeft"
        | "System.Runtime.CurrentSigners" => Some((0, true)),
        "System.Runtime.CheckWitness" | "System.Runtime.GetNotifications" => Some((1, true)),
        "System.Runtime.Log" | "System.Runtime.BurnGas" => Some((1, false)),
        "System.Runtime.Notify" => Some((2, false)),
        "System.Storage.GetContext" | "System.Storage.GetReadOnlyContext" => Some((0, true)),
        "System.Storage.AsReadOnly" | "System.Storage.Local.Get" => Some((1, true)),
        "System.Storage.Local.Delete" => Some((1, false)),
        "System.Storage.Get" | "System.Storage.Local.Find" => Some((2, true)),
        "System.Storage.Delete" | "System.Storage.Local.Put" => Some((2, false)),
        "System.Storage.Find" | "System.Storage.Local.FindWithStart" => Some((3, true)),
        "System.Storage.Put" => Some((3, false)),
        "System.Storage.FindWithStart" => Some((4, true)),
        _ => None,
    }
}

fn stack_item_trace_json_budgeted(
    item: &StackItem,
    max_stack_size: Option<usize>,
    remaining_budget: &mut usize,
) -> Result<Value, String> {
    if *remaining_budget == 0 {
        return Err("diagnostic response size budget exhausted".to_string());
    }
    let effective_limit =
        Some(max_stack_size.map_or(*remaining_budget, |m| m.min(*remaining_budget)));
    let value = match stack_item_rpc_json(item, effective_limit) {
        Ok(value) => value,
        Err(err) => Value::String(format!("error: {err}")),
    };
    let rendered_len = serde_json::to_string(&value).map_or(usize::MAX, |s| s.len());
    if rendered_len > *remaining_budget {
        *remaining_budget = 0;
        return Err("diagnostic response size budget exhausted".to_string());
    }
    *remaining_budget -= rendered_len;
    Ok(value)
}

impl DiagnosticState {
    fn estimate_item_bytes(item: &StackItem, cap: usize) -> usize {
        let mut total = 0usize;
        let mut seen = std::collections::HashSet::<(u8, usize)>::new();
        let mut work = vec![item.clone()];

        while let Some(curr) = work.pop() {
            let cost = match &curr {
                StackItem::Null
                | StackItem::Boolean(_)
                | StackItem::Pointer(_)
                | StackItem::InteropInterface(_) => 8,
                StackItem::Integer(_) => 32,
                StackItem::ByteString(bytes) => bytes.len().saturating_add(16),
                StackItem::Buffer(buffer) => buffer.len().saturating_add(16),
                StackItem::Array(array) => {
                    let key = (0u8, array.id());
                    if seen.insert(key) {
                        array.with_items(|items| {
                            work.extend(items.iter().cloned());
                            items.len().saturating_mul(16).saturating_add(32)
                        })
                    } else {
                        16
                    }
                }
                StackItem::Struct(structure) => {
                    let key = (1u8, structure.id());
                    if seen.insert(key) {
                        structure.with_items(|items| {
                            work.extend(items.iter().cloned());
                            items.len().saturating_mul(16).saturating_add(32)
                        })
                    } else {
                        16
                    }
                }
                StackItem::Map(map) => {
                    let key = (2u8, map.id());
                    if seen.insert(key) {
                        map.with_items(|entries| {
                            for (k, v) in entries.iter() {
                                work.push(k.clone());
                                work.push(v.clone());
                            }
                            entries.len().saturating_mul(32).saturating_add(32)
                        })
                    } else {
                        16
                    }
                }
            };
            total = total.saturating_add(cost);
            if total > cap {
                return total;
            }
        }
        total
    }

    fn clone_bounded_item(&mut self, item: &StackItem) -> StackItem {
        if self.trace_truncated {
            return StackItem::from_byte_string(b"<truncated>".as_slice());
        }
        let est = Self::estimate_item_bytes(item, MAX_DIAGNOSTIC_ITEM_BYTES);
        if est > MAX_DIAGNOSTIC_ITEM_BYTES
            || self.captured_bytes.saturating_add(est) > MAX_DIAGNOSTIC_TOTAL_BYTES
        {
            self.trace_truncated = true;
            return StackItem::from_byte_string(b"<truncated>".as_slice());
        }
        self.captured_bytes = self.captured_bytes.saturating_add(est);
        item.deep_clone()
    }

    fn push_trace_child(&mut self, parent: usize, kind: TraceKind, make_current: bool) {
        if self.trace_truncated || self.trace_nodes.len() >= MAX_DIAGNOSTIC_NODES {
            self.trace_truncated = true;
            return;
        }
        let child = self.trace_nodes.len();
        self.trace_nodes.push(TraceNode {
            kind,
            caller: Some(parent),
            calls: Vec::new(),
            context_loaded_count: 0,
        });
        self.trace_nodes[parent].calls.push(child);
        if make_current {
            self.current_trace = Some(child);
        }
    }

    fn root_snapshot(&self) -> Option<DiagnosticInvocation> {
        let root_index = self.trace_root?;
        let TraceKind::Root { hash: root_hash } = self.trace_nodes[root_index].kind else {
            return None;
        };

        struct BuildFrame {
            index: usize,
            effective_hash: UInt160,
            child_cursor: usize,
            built_children: Vec<DiagnosticInvocation>,
        }

        let mut stack = vec![BuildFrame {
            index: root_index,
            effective_hash: root_hash,
            child_cursor: 0,
            built_children: Vec::with_capacity(self.trace_nodes[root_index].calls.len()),
        }];

        loop {
            let next_child = {
                let frame = stack.last_mut().expect("frame present");
                let node = &self.trace_nodes[frame.index];
                let mut found = None;
                while frame.child_cursor < node.calls.len() {
                    let child = node.calls[frame.child_cursor];
                    frame.child_cursor += 1;
                    let child_hash = match &self.trace_nodes[child].kind {
                        TraceKind::Root { hash }
                        | TraceKind::Invocation { hash, .. }
                        | TraceKind::DynamicScript { hash, .. } => Some(*hash),
                        TraceKind::InternalCall { .. } => Some(frame.effective_hash),
                        TraceKind::Syscall { .. } => None,
                    };
                    if let Some(effective_hash) = child_hash {
                        found = Some((child, effective_hash));
                        break;
                    }
                }
                found
            };

            if let Some((child_index, effective_hash)) = next_child {
                stack.push(BuildFrame {
                    index: child_index,
                    effective_hash,
                    child_cursor: 0,
                    built_children: Vec::with_capacity(self.trace_nodes[child_index].calls.len()),
                });
                continue;
            }

            let finished = stack.pop().expect("finished frame present");
            let built = DiagnosticInvocation {
                hash: finished.effective_hash,
                children: finished.built_children,
                has_calls: !self.trace_nodes[finished.index].calls.is_empty(),
                truncated: finished.index == root_index && self.trace_truncated,
            };

            if let Some(parent) = stack.last_mut() {
                parent.built_children.push(built);
            } else {
                return Some(built);
            }
        }
    }

    fn trace_snapshot_json(
        &self,
        max_stack_size: Option<usize>,
        remaining_budget: &mut usize,
    ) -> Result<Value, String> {
        struct Frame {
            index: usize,
            child_cursor: usize,
            built_calls: Vec<Value>,
        }

        let Some(root_index) = self.trace_root else {
            return Ok(Value::Null);
        };

        let mut truncated = self.trace_truncated;
        let mut stack = vec![Frame {
            index: root_index,
            child_cursor: 0,
            built_calls: Vec::with_capacity(self.trace_nodes[root_index].calls.len()),
        }];

        loop {
            let at_limit = stack.len() == MAX_DIAGNOSTIC_JSON_FRAMES;
            let next_child = {
                let frame = stack.last_mut().expect("trace frame present");
                let node = &self.trace_nodes[frame.index];
                if !at_limit && frame.child_cursor < node.calls.len() {
                    let child = node.calls[frame.child_cursor];
                    frame.child_cursor += 1;
                    Some(child)
                } else {
                    None
                }
            };

            if let Some(child_index) = next_child {
                stack.push(Frame {
                    index: child_index,
                    child_cursor: 0,
                    built_calls: Vec::with_capacity(self.trace_nodes[child_index].calls.len()),
                });
                continue;
            }

            let finished = stack.pop().expect("finished trace frame present");
            let node = &self.trace_nodes[finished.index];
            let cut = at_limit && !node.calls.is_empty();
            truncated |= cut;
            let mut built = Self::trace_node_to_json(
                &node.kind,
                finished.built_calls,
                max_stack_size,
                remaining_budget,
            )?;
            if cut || (truncated && finished.index == root_index) {
                built["truncated"] = Value::Bool(true);
            }

            if let Some(parent) = stack.last_mut() {
                parent.built_calls.push(built);
            } else {
                return Ok(built);
            }
        }
    }

    fn trace_node_to_json(
        kind: &TraceKind,
        calls: Vec<Value>,
        max_stack_size: Option<usize>,
        remaining_budget: &mut usize,
    ) -> Result<Value, String> {
        const NODE_WRAPPER_OVERHEAD: usize = 48;
        if *remaining_budget < NODE_WRAPPER_OVERHEAD {
            *remaining_budget = 0;
            return Err("diagnostic response size budget exhausted".to_string());
        }
        *remaining_budget -= NODE_WRAPPER_OVERHEAD;

        let mut obj = Map::new();
        match kind {
            TraceKind::Root { .. } => {
                obj.insert("type".to_string(), Value::String("root".to_string()));
                obj.insert("calls".to_string(), Value::Array(calls));
            }
            TraceKind::Invocation {
                hash,
                method,
                args,
                return_value,
                is_native,
            } => {
                obj.insert("type".to_string(), Value::String("invocation".to_string()));
                obj.insert("hash".to_string(), Value::String(hash.to_string()));
                obj.insert("method".to_string(), Value::String(method.clone()));
                let mut rendered_args = Vec::with_capacity(args.len());
                for item in args {
                    rendered_args.push(stack_item_trace_json_budgeted(
                        item,
                        max_stack_size,
                        remaining_budget,
                    )?);
                }
                obj.insert("args".to_string(), Value::Array(rendered_args));
                let ret = match return_value.as_ref() {
                    Some(item) => {
                        stack_item_trace_json_budgeted(item, max_stack_size, remaining_budget)?
                    }
                    None => Value::Null,
                };
                obj.insert("return".to_string(), ret);
                obj.insert("isNative".to_string(), Value::Bool(*is_native));
                obj.insert("calls".to_string(), Value::Array(calls));
            }
            TraceKind::DynamicScript {
                hash,
                args,
                return_value,
            } => {
                obj.insert("type".to_string(), Value::String("dynamic".to_string()));
                obj.insert("hash".to_string(), Value::String(hash.to_string()));
                let mut rendered_args = Vec::with_capacity(args.len());
                for item in args {
                    rendered_args.push(stack_item_trace_json_budgeted(
                        item,
                        max_stack_size,
                        remaining_budget,
                    )?);
                }
                obj.insert("args".to_string(), Value::Array(rendered_args));
                let ret = match return_value.as_ref() {
                    Some(item) => {
                        stack_item_trace_json_budgeted(item, max_stack_size, remaining_budget)?
                    }
                    None => Value::Null,
                };
                obj.insert("return".to_string(), ret);
                obj.insert("calls".to_string(), Value::Array(calls));
            }
            TraceKind::InternalCall { position, args } => {
                obj.insert("type".to_string(), Value::String("call".to_string()));
                obj.insert("position".to_string(), json!(position));
                let mut rendered_args = Vec::with_capacity(args.len());
                for item in args {
                    rendered_args.push(stack_item_trace_json_budgeted(
                        item,
                        max_stack_size,
                        remaining_budget,
                    )?);
                }
                obj.insert("args".to_string(), Value::Array(rendered_args));
                obj.insert("calls".to_string(), Value::Array(calls));
            }
            TraceKind::Syscall { name, args, result } => {
                obj.insert("type".to_string(), Value::String("syscall".to_string()));
                obj.insert("name".to_string(), Value::String(name.clone()));
                let mut rendered_args = Vec::with_capacity(args.len());
                for item in args {
                    rendered_args.push(stack_item_trace_json_budgeted(
                        item,
                        max_stack_size,
                        remaining_budget,
                    )?);
                }
                obj.insert("args".to_string(), Value::Array(rendered_args));
                let res = match result.as_ref() {
                    Some(item) => {
                        stack_item_trace_json_budgeted(item, max_stack_size, remaining_budget)?
                    }
                    None => Value::Null,
                };
                obj.insert("result".to_string(), res);
            }
        }
        Ok(Value::Object(obj))
    }
}

impl Diagnostic {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(DiagnosticState::default())),
        }
    }

    pub(crate) fn invocation_root(&self) -> Option<DiagnosticInvocation> {
        self.inner.lock().root_snapshot()
    }

    #[allow(dead_code)]
    pub(crate) fn trace_root_json(&self, max_stack_size: Option<usize>) -> Value {
        let mut budget = MAX_DIAGNOSTIC_TOTAL_BYTES;
        self.trace_root_json_budgeted(max_stack_size, &mut budget)
            .unwrap_or_else(|err| Value::String(format!("error: {err}")))
    }

    pub(crate) fn trace_root_json_budgeted(
        &self,
        max_stack_size: Option<usize>,
        remaining_budget: &mut usize,
    ) -> Result<Value, String> {
        self.inner
            .lock()
            .trace_snapshot_json(max_stack_size, remaining_budget)
    }

    pub(crate) fn saw_dynamic_script(&self) -> bool {
        self.inner.lock().saw_dynamic_script
    }

    pub(crate) fn saw_failed_witness_or_transfer(&self) -> bool {
        self.inner.lock().saw_failed_witness_or_transfer
    }

    pub(crate) fn was_truncated(&self) -> bool {
        self.inner.lock().trace_truncated
    }

    /// Returns a compact flamegraph-style breakdown of executed opcodes and
    /// syscalls (exact counts plus inclusive gas delta observed around each
    /// `SYSCALL` instruction).
    pub(crate) fn flamegraph_json(&self) -> Value {
        let inner = self.inner.lock();
        let mut opcodes: Vec<(u8, u64)> = inner
            .opcode_counts
            .iter()
            .enumerate()
            .filter_map(|(op, &count)| (count > 0).then_some((op as u8, count)))
            .collect();
        opcodes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let total_opcodes: u64 = opcodes.iter().map(|(_, c)| *c).sum();
        let opcode_breakdown: Vec<Value> = opcodes
            .into_iter()
            .map(|(byte, count)| {
                let name = OpCode::from_u8(byte)
                    .map_or_else(|| format!("0x{byte:02x}"), |op| format!("{op:?}"));
                json!({ "opcode": name, "count": count })
            })
            .collect();

        let mut syscalls: Vec<(String, u64, u64)> = inner
            .syscall_counts
            .iter()
            .map(|(name, &count)| {
                let gas = inner.syscall_gas_inclusive.get(name).copied().unwrap_or(0);
                (name.clone(), count, gas)
            })
            .collect();
        syscalls.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        let total_syscalls: u64 = syscalls.iter().map(|(_, c, _)| *c).sum();
        let syscall_breakdown: Vec<Value> = syscalls
            .into_iter()
            .map(|(name, count, gas)| {
                json!({
                    "syscall": name,
                    "count": count,
                    "inclusiveGasObserved": gas,
                })
            })
            .collect();

        json!({
            "totalOpcodes": total_opcodes,
            "totalSyscalls": total_syscalls,
            "opcodeBreakdown": opcode_breakdown,
            "syscallBreakdown": syscall_breakdown,
        })
    }
}

impl fmt::Debug for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Diagnostic").finish()
    }
}

// Implements the neo-smart-contract engine `Diagnostic` trait. The local struct keeps the
// shorter name used across the RPC layer, so the trait is imported under an alias.
impl EngineDiagnostic for Diagnostic {
    fn initialized(&mut self, _engine: &mut ApplicationEngine) {}

    fn disposed(&mut self) {}

    fn context_loaded(&mut self, context: &ExecutionContext) {
        let script_hash = {
            let state_arc = context
                .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);

            state_arc.lock().script_hash
        };

        let mut inner = self.inner.lock();
        let prev_depth = inner.context_depth;
        inner.context_depth = prev_depth.saturating_add(1);
        if inner.pending_transfer_depth == Some(prev_depth) {
            inner.pending_transfer_depth = None;
            let callee_depth = inner.context_depth;
            inner.open_transfer_depths.push(callee_depth);
        }
        if !inner.trace_truncated {
            let trace_idx = match inner.current_trace {
                Some(idx) => idx,
                None => {
                    let root_hash = script_hash.unwrap_or_else(UInt160::zero);
                    inner.trace_nodes.clear();
                    inner.trace_nodes.push(TraceNode {
                        kind: TraceKind::Root { hash: root_hash },
                        caller: None,
                        calls: Vec::new(),
                        context_loaded_count: 0,
                    });
                    inner.trace_root = Some(0);
                    inner.current_trace = Some(0);
                    0
                }
            };
            inner.trace_nodes[trace_idx].context_loaded_count += 1;
        }
    }

    fn context_unloaded(&mut self, context: &ExecutionContext) {
        let mut inner = self.inner.lock();
        let unloaded_depth = inner.context_depth;
        if inner.open_transfer_depths.contains(&unloaded_depth)
            && inner.checked_transfer_ret_depth != Some(unloaded_depth)
            && context.rvcount() != 0
        {
            inner.pending_implicit_transfer_rv = true;
        }
        inner.checked_transfer_ret_depth = None;
        inner.context_depth = inner.context_depth.saturating_sub(1);
        let depth = inner.context_depth;
        inner.open_transfer_depths.retain(|&d| d <= depth);
        if inner.pending_transfer_depth.is_some_and(|d| d > depth) {
            inner.pending_transfer_depth = None;
        }
        if !inner.trace_truncated
            && let Some(idx) = inner.current_trace
            && let Some(node) = inner.trace_nodes.get_mut(idx)
        {
            node.context_loaded_count -= 1;
            if node.context_loaded_count == 0 {
                inner.current_trace = node.caller;
            }
        }
    }

    fn pre_execute_instruction(&mut self, _instruction: &Instruction) {}

    fn pre_execute_instruction_with_engine(
        &mut self,
        engine: &ExecutionEngine,
        instruction: &Instruction,
    ) {
        let mut inner = self.inner.lock();
        inner.checked_transfer_ret_depth = None;
        inner.pending_implicit_transfer_rv = false;
        let op_byte = instruction.opcode.byte() as usize;
        inner.opcode_counts[op_byte] = inner.opcode_counts[op_byte].saturating_add(1);
        if instruction.opcode == OpCode::SYSCALL {
            let name = engine
                .interop_service()
                .and_then(|s| s.syscall_name(instruction.token_u32()))
                .map_or_else(
                    || format!("0x{:08x}", instruction.token_u32()),
                    str::to_string,
                );
            if name == "System.Runtime.LoadScript" {
                inner.saw_dynamic_script = true;
            } else if name == "System.Contract.Call"
                && engine
                    .peek(1)
                    .ok()
                    .and_then(|item| item.as_bytes().ok())
                    .is_some_and(|bytes| bytes == b"transfer")
            {
                inner.pending_transfer_depth = Some(inner.context_depth);
            }
            *inner.syscall_counts.entry(name.clone()).or_insert(0) += 1;
            inner.pending_syscalls.push((name, engine.gas_consumed()));
        }

        let Some(current_ctx) = engine.current_context() else {
            return;
        };

        if instruction.opcode == OpCode::CALLT {
            let state_arc = current_ctx
                .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
            let is_transfer = state_arc
                .lock()
                .contract
                .as_ref()
                .and_then(|c| c.nef.tokens.get(instruction.token_u16() as usize))
                .is_some_and(|token| token.method == "transfer");
            if is_transfer {
                inner.pending_transfer_depth = Some(inner.context_depth);
            }
        } else if instruction.opcode == OpCode::RET
            && inner.open_transfer_depths.contains(&inner.context_depth)
        {
            inner.checked_transfer_ret_depth = Some(inner.context_depth);
            if current_ctx.rvcount() != 0
                && current_ctx
                    .peek(0)
                    .is_ok_and(|top| matches!(top.as_bool(), Ok(false)))
            {
                inner.saw_failed_witness_or_transfer = true;
            }
        }

        if inner.trace_truncated {
            return;
        }
        let Some(current_idx) = inner.current_trace else {
            return;
        };

        match instruction.opcode {
            OpCode::CALL => {
                let pos = (current_ctx.instruction_pointer() as i32)
                    .wrapping_add(i32::from(instruction.token_i8()));
                inner.push_trace_child(
                    current_idx,
                    TraceKind::InternalCall {
                        position: pos,
                        args: Vec::new(),
                    },
                    true,
                );
            }
            OpCode::CALL_L => {
                let pos = (current_ctx.instruction_pointer() as i32)
                    .wrapping_add(instruction.token_i32());
                inner.push_trace_child(
                    current_idx,
                    TraceKind::InternalCall {
                        position: pos,
                        args: Vec::new(),
                    },
                    true,
                );
            }
            OpCode::CALLA => {
                if let Ok(StackItem::Pointer(pointer)) = engine.peek(0) {
                    inner.push_trace_child(
                        current_idx,
                        TraceKind::InternalCall {
                            position: pointer.position() as i32,
                            args: Vec::new(),
                        },
                        true,
                    );
                }
            }
            OpCode::CALLT => {
                let state_arc = current_ctx
                    .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
                let token = {
                    let state = state_arc.lock();
                    state
                        .contract
                        .as_ref()
                        .and_then(|c| c.nef.tokens.get(instruction.token_u16() as usize))
                        .cloned()
                };
                if let Some(token) = token {
                    let mut args = Vec::with_capacity(token.parameters_count as usize);
                    for i in 0..(token.parameters_count as usize) {
                        if let Ok(item) = engine.peek(i) {
                            args.push(inner.clone_bounded_item(&item));
                        }
                    }
                    inner.push_trace_child(
                        current_idx,
                        TraceKind::Invocation {
                            hash: token.hash,
                            method: token.method,
                            args,
                            return_value: None,
                            is_native: false,
                        },
                        true,
                    );
                }
            }
            OpCode::SYSCALL => {
                let Some(name) = engine
                    .interop_service()
                    .and_then(|s| s.syscall_name(instruction.token_u32()))
                    .map(str::to_string)
                else {
                    return;
                };
                match name.as_str() {
                    "System.Contract.Call" => {
                        let Ok(hash_item) = engine.peek(0) else {
                            return;
                        };
                        let Ok(hash_bytes) = hash_item.as_bytes() else {
                            return;
                        };
                        let Ok(hash) = UInt160::from_bytes(&hash_bytes) else {
                            return;
                        };
                        let Ok(method_item) = engine.peek(1) else {
                            return;
                        };
                        let Ok(method_bytes) = method_item.as_bytes() else {
                            return;
                        };
                        let Ok(method) = String::from_utf8(method_bytes) else {
                            return;
                        };
                        let Ok(args_item) = engine.peek(3) else {
                            return;
                        };
                        let Ok(arg_items) = args_item.as_array() else {
                            return;
                        };
                        let mut args = Vec::with_capacity(arg_items.len());
                        for item in &arg_items {
                            args.push(inner.clone_bounded_item(item));
                        }
                        inner.push_trace_child(
                            current_idx,
                            TraceKind::Invocation {
                                hash,
                                method,
                                args,
                                return_value: None,
                                is_native: false,
                            },
                            true,
                        );
                    }
                    "System.Contract.CallNative" => {
                        if let Some(TraceNode {
                            kind: TraceKind::Invocation { is_native, .. },
                            ..
                        }) = inner.trace_nodes.get_mut(current_idx)
                        {
                            *is_native = true;
                        }
                    }
                    "System.Runtime.LoadScript" => {
                        let Ok(script_item) = engine.peek(0) else {
                            return;
                        };
                        let Ok(script_bytes) = script_item.as_bytes() else {
                            return;
                        };
                        let hash = UInt160::from(Crypto::hash160(&script_bytes));
                        let Ok(args_item) = engine.peek(2) else {
                            return;
                        };
                        let Ok(arg_items) = args_item.as_array() else {
                            return;
                        };
                        let mut args = Vec::with_capacity(arg_items.len());
                        for item in &arg_items {
                            args.push(inner.clone_bounded_item(item));
                        }
                        inner.push_trace_child(
                            current_idx,
                            TraceKind::DynamicScript {
                                hash,
                                args,
                                return_value: None,
                            },
                            true,
                        );
                    }
                    _ => {
                        let param_count = syscall_signature(&name).map_or(0, |(p, _)| p);
                        let mut args = Vec::with_capacity(param_count);
                        for i in 0..param_count {
                            if let Ok(item) = engine.peek(i) {
                                args.push(inner.clone_bounded_item(&item));
                            } else {
                                return;
                            }
                        }
                        inner.push_trace_child(
                            current_idx,
                            TraceKind::Syscall {
                                name,
                                args,
                                result: None,
                            },
                            false,
                        );
                    }
                }
            }
            OpCode::INITSLOT => {
                let param_count = instruction.operand().get(1).copied().unwrap_or(0) as usize;
                let mut peeked = Vec::with_capacity(param_count);
                for i in 0..param_count {
                    if let Ok(item) = engine.peek(i) {
                        peeked.push(inner.clone_bounded_item(&item));
                    } else {
                        return;
                    }
                }
                if let Some(TraceNode {
                    kind: TraceKind::InternalCall { args, .. },
                    ..
                }) = inner.trace_nodes.get_mut(current_idx)
                {
                    args.extend(peeked);
                }
            }
            OpCode::RET => {
                if current_ctx.rvcount() == 0 {
                    return;
                }
                let Ok(top) = current_ctx.peek(0) else {
                    return;
                };
                if let Some(node) = inner.trace_nodes.get(current_idx)
                    && !matches!(
                        node.kind,
                        TraceKind::Invocation { .. } | TraceKind::DynamicScript { .. }
                    )
                {
                    return;
                }
                let cloned = inner.clone_bounded_item(&top);
                if let Some(node) = inner.trace_nodes.get_mut(current_idx) {
                    match &mut node.kind {
                        TraceKind::Invocation { return_value, .. }
                        | TraceKind::DynamicScript { return_value, .. } => {
                            *return_value = Some(cloned);
                        }
                        TraceKind::Root { .. }
                        | TraceKind::InternalCall { .. }
                        | TraceKind::Syscall { .. } => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn post_execute_instruction(&mut self, _instruction: &Instruction) {}

    fn post_execute_instruction_with_engine(
        &mut self,
        engine: &ExecutionEngine,
        instruction: &Instruction,
    ) {
        if instruction.opcode == OpCode::RET {
            let mut inner = self.inner.lock();
            if std::mem::take(&mut inner.pending_implicit_transfer_rv)
                && engine
                    .peek(0)
                    .is_ok_and(|top| matches!(top.as_bool(), Ok(false)))
            {
                inner.saw_failed_witness_or_transfer = true;
            }
            return;
        }
        if instruction.opcode != OpCode::SYSCALL {
            return;
        }
        let mut inner = self.inner.lock();
        if let Some((name, gas_before)) = inner.pending_syscalls.pop() {
            let check_false = (name == "System.Runtime.CheckWitness"
                || (name == "System.Contract.Call"
                    && inner.pending_transfer_depth.take().is_some()))
                && engine
                    .peek(0)
                    .is_ok_and(|top| matches!(top.as_bool(), Ok(false)));
            if check_false {
                inner.saw_failed_witness_or_transfer = true;
            }
            let delta = engine.gas_consumed().saturating_sub(gas_before);
            let entry = inner.syscall_gas_inclusive.entry(name).or_insert(0);
            *entry = entry.saturating_add(delta);
        }
        if inner.trace_truncated {
            return;
        }
        let Some(current_idx) = inner.current_trace else {
            return;
        };
        let Some(last_child_idx) = inner
            .trace_nodes
            .get(current_idx)
            .and_then(|node| node.calls.last().copied())
        else {
            return;
        };
        let Some(name) = engine
            .interop_service()
            .and_then(|s| s.syscall_name(instruction.token_u32()))
        else {
            return;
        };
        if !syscall_signature(name).is_some_and(|(_, has_return)| has_return) {
            return;
        }
        if let Ok(top) = engine.peek(0) {
            let cloned = inner.clone_bounded_item(&top);
            if let Some(TraceNode {
                kind: TraceKind::Syscall { result, .. },
                ..
            }) = inner.trace_nodes.get_mut(last_child_idx)
            {
                *result = Some(cloned);
            }
        }
    }

    fn call_from_native(&mut self, hash: &UInt160, method: &str, args: &[StackItem]) {
        let mut inner = self.inner.lock();
        if inner.trace_truncated {
            return;
        }
        let Some(current_idx) = inner.current_trace else {
            return;
        };
        let mut cloned_args = Vec::with_capacity(args.len());
        for item in args {
            cloned_args.push(inner.clone_bounded_item(item));
        }
        inner.push_trace_child(
            current_idx,
            TraceKind::Invocation {
                hash: *hash,
                method: method.to_string(),
                args: cloned_args,
                return_value: None,
                is_native: false,
            },
            true,
        );
    }
}

#[cfg(test)]
mod tests;
