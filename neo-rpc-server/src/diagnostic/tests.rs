use super::*;

#[test]
fn deep_tree_exceeding_node_cap_snapshots_iteratively_and_marks_truncated() {
    let mut state = DiagnosticState::default();
    let hash = UInt160::from([0x11; 20]);
    state.trace_nodes.push(TraceNode {
        kind: TraceKind::Root { hash },
        caller: None,
        calls: Vec::new(),
        context_loaded_count: 1,
    });
    state.trace_root = Some(0);
    state.current_trace = Some(0);

    let mut current = 0usize;
    // Build a deep chain reaching MAX_DIAGNOSTIC_NODES without overflow.
    for _ in 1..MAX_DIAGNOSTIC_NODES {
        state.push_trace_child(
            current,
            TraceKind::Invocation {
                hash,
                method: "step".to_string(),
                args: Vec::new(),
                return_value: None,
                is_native: false,
            },
            true,
        );
        current = state.current_trace.expect("current trace updated");
    }
    assert_eq!(state.trace_nodes.len(), MAX_DIAGNOSTIC_NODES);

    let root = state.root_snapshot().expect("root snapshot");
    let mut depth = 0usize;
    let mut cursor = Some(&root);
    while let Some(node) = cursor {
        depth += 1;
        cursor = node.children.first();
    }
    assert_eq!(depth, MAX_DIAGNOSTIC_NODES);
    assert!(!root.truncated);

    // One more invocation hits MAX_DIAGNOSTIC_NODES and marks root truncated.
    state.push_trace_child(
        current,
        TraceKind::Invocation {
            hash,
            method: "overflow".to_string(),
            args: Vec::new(),
            return_value: None,
            is_native: false,
        },
        true,
    );
    let truncated_root = state.root_snapshot().expect("truncated snapshot");
    assert!(truncated_root.truncated);
}

#[test]
fn initialize_context_load_does_not_duplicate_invoked_contract_node() {
    let mut diag = Diagnostic::new();
    let script = neo_vm::Script::new(vec![neo_vm::OpCode::RET.byte()], false).expect("script");
    let entry_hash = UInt160::from([0x10; 20]);
    let child_hash = UInt160::from([0x20; 20]);

    let rc = neo_vm::ReferenceCounter::new();
    let root_ctx = ExecutionContext::new(script.clone(), -1, &rc);
    root_ctx
        .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new)
        .lock()
        .script_hash = Some(entry_hash);
    diag.context_loaded(&root_ctx);

    // Native/contract cross-call pushes an Invocation node, then loads its method
    // context plus an `_initialize` context before returning.
    {
        let mut inner = diag.inner.lock();
        inner.push_trace_child(
            0,
            TraceKind::Invocation {
                hash: child_hash,
                method: "work".to_string(),
                args: Vec::new(),
                return_value: None,
                is_native: false,
            },
            true,
        );
    }

    let child_ctx = ExecutionContext::new(script.clone(), 0, &rc);
    child_ctx
        .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new)
        .lock()
        .script_hash = Some(child_hash);
    diag.context_loaded(&child_ctx);

    let init_ctx = ExecutionContext::new(script, 0, &rc);
    init_ctx
        .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new)
        .lock()
        .script_hash = Some(child_hash);
    diag.context_loaded(&init_ctx);

    diag.context_unloaded(&init_ctx);
    diag.context_unloaded(&child_ctx);
    diag.context_unloaded(&root_ctx);

    let invoked = diag.invocation_root().expect("invoked root");
    assert_eq!(invoked.hash, entry_hash);
    assert_eq!(invoked.children.len(), 1);
    assert_eq!(invoked.children[0].hash, child_hash);
    assert!(invoked.children[0].children.is_empty());
}

#[test]
fn diagnostic_caps_captured_item_bytes_and_marks_truncated() {
    let mut state = DiagnosticState::default();
    let oversized =
        neo_vm::StackItem::from_byte_string(vec![0xAB; MAX_DIAGNOSTIC_ITEM_BYTES + 1024]);
    let bounded = state.clone_bounded_item(&oversized);
    assert_ne!(bounded, oversized);
    assert!(state.trace_truncated);
    assert!(state.captured_bytes <= MAX_DIAGNOSTIC_TOTAL_BYTES);

    let mut budget_state = DiagnosticState::default();
    let chunk = neo_vm::StackItem::from_byte_string(vec![0xCD; 200 * 1024]);
    for _ in 0..30 {
        let _ = budget_state.clone_bounded_item(&chunk);
    }
    assert!(budget_state.trace_truncated);
    assert!(budget_state.captured_bytes <= MAX_DIAGNOSTIC_TOTAL_BYTES);
}

#[test]
fn invocation_node_with_only_syscall_children_marks_has_calls_like_csharp() {
    let mut state = DiagnosticState::default();
    let root_hash = UInt160::from([0x10; 20]);
    let child_hash = UInt160::from([0x20; 20]);
    state.trace_nodes.push(TraceNode {
        kind: TraceKind::Root { hash: root_hash },
        caller: None,
        calls: Vec::new(),
        context_loaded_count: 1,
    });
    state.trace_root = Some(0);
    state.current_trace = Some(0);

    state.push_trace_child(
        0,
        TraceKind::Invocation {
            hash: child_hash,
            method: "writeKey".to_string(),
            args: Vec::new(),
            return_value: None,
            is_native: false,
        },
        true,
    );
    let child_idx = state.current_trace.expect("child current trace");
    state.push_trace_child(
        child_idx,
        TraceKind::Syscall {
            name: "System.Storage.GetContext".to_string(),
            args: Vec::new(),
            result: None,
        },
        false,
    );

    let root = state.root_snapshot().expect("root snapshot");
    assert_eq!(root.children.len(), 1);
    assert!(root.children[0].has_calls);
    assert!(root.children[0].children.is_empty());

    let json = crate::smart_contract::helpers::diagnostic_invocation_opt_to_json(Some(root));
    assert_eq!(json["call"][0]["call"], serde_json::json!([]));
}
