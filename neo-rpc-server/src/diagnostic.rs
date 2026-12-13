use neo_cryptography::Crypto;
use neo_primitives::UInt160;
use neo_rpc_client::serialization::stack_item_json::stack_item_rpc_json;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::diagnostic::Diagnostic as EngineDiagnostic;
use neo_smart_contract::execution_context_state::ExecutionContextState;
use neo_vm::{ExecutionContext, ExecutionEngine, Instruction, OpCode, StackItem};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::fmt;
use std::sync::Arc;

/// Maximum number of invocation-tree nodes captured per diagnostic run so
/// adversarial `CALL` loops cannot allocate unbounded memory or stack frames.
pub(crate) const MAX_DIAGNOSTIC_NODES: usize = 16_384;

/// Diagnostics helper mirroring `Neo.Plugins.RpcServer.Diagnostics.Diagnostic`.
#[derive(Clone, Default)]
pub struct Diagnostic {
    inner: Arc<Mutex<DiagnosticState>>,
}

#[derive(Default)]
struct DiagnosticState {
    trace_nodes: Vec<TraceNode>,
    trace_root: Option<usize>,
    current_trace: Option<usize>,
    trace_truncated: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct DiagnosticInvocation {
    pub(crate) hash: UInt160,
    pub(crate) children: Vec<DiagnosticInvocation>,
    pub(crate) truncated: bool,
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

fn stack_item_trace_json(item: &StackItem, max_stack_size: Option<usize>) -> Value {
    stack_item_rpc_json(item, max_stack_size)
        .unwrap_or_else(|err| Value::String(format!("error: {err}")))
}

impl DiagnosticState {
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
                truncated: finished.index == root_index && self.trace_truncated,
            };

            if let Some(parent) = stack.last_mut() {
                parent.built_children.push(built);
            } else {
                return Some(built);
            }
        }
    }

    fn trace_snapshot_json(&self, max_stack_size: Option<usize>) -> Value {
        struct Frame {
            index: usize,
            child_cursor: usize,
            built_calls: Vec<Value>,
        }

        let Some(root_index) = self.trace_root else {
            return Value::Null;
        };

        let mut stack = vec![Frame {
            index: root_index,
            child_cursor: 0,
            built_calls: Vec::with_capacity(self.trace_nodes[root_index].calls.len()),
        }];

        loop {
            let next_child = {
                let frame = stack.last_mut().expect("trace frame present");
                let node = &self.trace_nodes[frame.index];
                if frame.child_cursor < node.calls.len() {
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
            let built = Self::trace_node_to_json(
                &self.trace_nodes[finished.index].kind,
                finished.built_calls,
                max_stack_size,
            );

            if let Some(parent) = stack.last_mut() {
                parent.built_calls.push(built);
            } else {
                return built;
            }
        }
    }

    fn trace_node_to_json(
        kind: &TraceKind,
        calls: Vec<Value>,
        max_stack_size: Option<usize>,
    ) -> Value {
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
                obj.insert(
                    "args".to_string(),
                    Value::Array(
                        args.iter()
                            .map(|item| stack_item_trace_json(item, max_stack_size))
                            .collect(),
                    ),
                );
                obj.insert(
                    "return".to_string(),
                    return_value.as_ref().map_or(Value::Null, |item| {
                        stack_item_trace_json(item, max_stack_size)
                    }),
                );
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
                obj.insert(
                    "args".to_string(),
                    Value::Array(
                        args.iter()
                            .map(|item| stack_item_trace_json(item, max_stack_size))
                            .collect(),
                    ),
                );
                obj.insert(
                    "return".to_string(),
                    return_value.as_ref().map_or(Value::Null, |item| {
                        stack_item_trace_json(item, max_stack_size)
                    }),
                );
                obj.insert("calls".to_string(), Value::Array(calls));
            }
            TraceKind::InternalCall { position, args } => {
                obj.insert("type".to_string(), Value::String("call".to_string()));
                obj.insert("position".to_string(), json!(position));
                obj.insert(
                    "args".to_string(),
                    Value::Array(
                        args.iter()
                            .map(|item| stack_item_trace_json(item, max_stack_size))
                            .collect(),
                    ),
                );
                obj.insert("calls".to_string(), Value::Array(calls));
            }
            TraceKind::Syscall { name, args, result } => {
                obj.insert("type".to_string(), Value::String("syscall".to_string()));
                obj.insert("name".to_string(), Value::String(name.clone()));
                obj.insert(
                    "args".to_string(),
                    Value::Array(
                        args.iter()
                            .map(|item| stack_item_trace_json(item, max_stack_size))
                            .collect(),
                    ),
                );
                obj.insert(
                    "result".to_string(),
                    result.as_ref().map_or(Value::Null, |item| {
                        stack_item_trace_json(item, max_stack_size)
                    }),
                );
            }
        }
        Value::Object(obj)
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

    pub(crate) fn trace_root_json(&self, max_stack_size: Option<usize>) -> Value {
        self.inner.lock().trace_snapshot_json(max_stack_size)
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

    fn context_unloaded(&mut self, _context: &ExecutionContext) {
        let mut inner = self.inner.lock();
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
        let Some(current_ctx) = engine.current_context() else {
            return;
        };

        let mut inner = self.inner.lock();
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
                            args.push(item.deep_clone());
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
                        let args = arg_items.iter().map(StackItem::deep_clone).collect();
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
                        let args = arg_items.iter().map(StackItem::deep_clone).collect();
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
                                args.push(item.deep_clone());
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
                        peeked.push(item.deep_clone());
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
                if let Some(node) = inner.trace_nodes.get_mut(current_idx) {
                    match &mut node.kind {
                        TraceKind::Invocation { return_value, .. }
                        | TraceKind::DynamicScript { return_value, .. } => {
                            *return_value = Some(top.deep_clone());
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
        if instruction.opcode != OpCode::SYSCALL {
            return;
        }
        let mut inner = self.inner.lock();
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
        if let Ok(top) = engine.peek(0)
            && let Some(TraceNode {
                kind: TraceKind::Syscall { result, .. },
                ..
            }) = inner.trace_nodes.get_mut(last_child_idx)
        {
            *result = Some(top.deep_clone());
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
        let cloned_args = args.iter().map(StackItem::deep_clone).collect();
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
