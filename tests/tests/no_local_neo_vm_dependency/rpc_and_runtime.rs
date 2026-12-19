#[allow(unused_imports)]
use super::common::*;

#[test]
fn nep11_token_ordering_does_not_use_local_bytestring_wrapper() {
    let workspace = workspace_root();
    let stack_item_module = read_source(workspace.join("neo-vm/src/stack_item/mod.rs"));
    let balance_key = read_source(
        workspace.join("neo-rpc-server/src/tokens_tracker/trackers/nep_11/nep11_balance_key.rs"),
    );
    let transfer_key = read_source(
        workspace.join("neo-rpc-server/src/tokens_tracker/trackers/nep_11/nep11_transfer_key.rs"),
    );
    let nep11_module =
        read_source(workspace.join("neo-rpc-server/src/tokens_tracker/trackers/nep_11/mod.rs"));

    assert!(
        !workspace
            .join("neo-core/src/neo_vm/stack_item/byte_string.rs")
            .exists()
            && !stack_item_module.contains("pub mod byte_string")
            && !stack_item_module.contains("pub use byte_string::ByteString"),
        "neo-core should not keep a local ByteString wrapper facade"
    );
    assert!(
        !balance_key.contains("ByteString::new")
            && !transfer_key.contains("ByteString::new")
            && balance_key.contains("token_id_integer")
            && transfer_key.contains("token_id_integer")
            && nep11_module.contains("BigInt::from_signed_bytes_le"),
        "NEP-11 token ordering should use direct signed little-endian token decoding"
    );
}

#[test]
fn local_vm_facade_does_not_keep_unused_debugger_module() {
    let workspace = workspace_root();
    let vm_module = read_source(workspace.join("neo-vm/src/lib.rs"));

    assert!(
        !workspace.join("neo-core/src/neo_vm/debugger.rs").exists(),
        "unused local Debugger wrapper should be deleted instead of widening the local \
         neo_vm facade"
    );
    assert!(
        !vm_module.contains("pub mod debugger")
            && !vm_module.contains("pub use debugger::Debugger"),
        "neo_core::neo_vm should not expose the unused Debugger facade"
    );
    assert!(
        !vm_module.contains("use neo_vm::{Debugger") && !vm_module.contains("Debugger::new"),
        "neo_core::neo_vm docs should not advertise a local Debugger facade after it is deleted"
    );
}

#[test]
fn local_vm_facade_does_not_keep_unused_application_engine_module() {
    let workspace = workspace_root();
    let vm_module = read_source(workspace.join("neo-vm/src/lib.rs"));

    assert!(
        !workspace
            .join("neo-core/src/neo_vm/application_engine.rs")
            .exists(),
        "unused local neo_vm ApplicationEngine facade should be deleted; production \
         blockchain-aware execution is owned by smart_contract::ApplicationEngine"
    );
    assert!(
        !vm_module.contains("pub mod application_engine;")
            && !vm_module.contains("pub use application_engine::{ApplicationEngine")
            && !vm_module.contains("NotificationEvent")
            && !vm_module.contains("TriggerType"),
        "neo_core::neo_vm should not expose local ApplicationEngine, NotificationEvent, \
         or TriggerType facades"
    );
    assert!(
        !vm_module.contains("## Using the `ApplicationEngine`")
            && !vm_module.contains("use neo_vm::{ApplicationEngine")
            && !vm_module.contains("ApplicationEngine"),
        "neo_core::neo_vm docs should not advertise the deleted local ApplicationEngine facade"
    );
}

#[test]
fn local_vm_facade_does_not_reexport_unused_internal_helpers() {
    let workspace = workspace_root();
    let vm_module = read_source(workspace.join("neo-vm/src/lib.rs"));

    for reexport in [
        "pub use jump_table::{InstructionHandler",
        "pub use jump_table::InstructionHandler",
        "VmInteropDescriptor as InteropDescriptor",
        "pub use strongly_connected_components::Tarjan",
    ] {
        assert!(
            !vm_module.contains(reexport),
            "neo_core::neo_vm should not publicly re-export unused internal helper via {reexport}"
        );
    }
}

#[test]
fn local_vm_test_tree_does_not_keep_unwired_or_empty_modules() {
    let workspace = workspace_root();
    let vm_module = read_source(workspace.join("neo-vm/src/lib.rs"));

    assert!(
        !workspace.join("neo-core/src/neo_vm/tests").exists(),
        "local VM test scaffolding should be deleted or moved into package-level tests; \
         ScriptBuilder tests belong with script_builder.rs, not neo_vm::tests"
    );
    assert!(
        !vm_module.contains("pub mod tests"),
        "neo_core::neo_vm should not expose a local tests module"
    );
}

#[test]
fn rpc_final_state_models_use_neo_vm_rs_vmstate_directly() {
    let workspace = workspace_root();
    for relative in [
        "neo-rpc-server/src/client/models/rpc_invoke_result.rs",
        "neo-rpc-server/src/client/models/rpc_application_log.rs",
        "neo-rpc-server/src/client/models/rpc_transaction.rs",
        "neo-rpc-server/src/client/models/vm_state_utils.rs",
    ] {
        let source = fs::read_to_string(workspace.join(relative)).unwrap();
        assert!(
            source.contains("use neo_vm::VmState;"),
            "{relative} should use neo_vm::VmState directly for final RPC VM states"
        );
        assert!(
            !contains_neo_core_vmstate_import(&source),
            "{relative} should not import local neo_core::neo_vm::VMState for final RPC states"
        );
    }

    let helper = read_source(workspace.join("neo-rpc-server/src/client/models/vm_state_utils.rs"));
    assert!(
        helper.contains("pub(super) fn vm_state_to_string(state: VmState)"),
        "RPC VM-state formatting should accept neo_vm::VmState directly"
    );
    assert!(
        helper.contains("pub(super) fn vm_state_from_str(value: &str) -> Option<VmState>"),
        "RPC VM-state parsing should return neo_vm::VmState directly"
    );
    assert!(
        helper.contains("final_name()"),
        "RPC final-state parsing must map HALT/FAULT through neo-vm-rs"
    );
    assert!(
        !helper.contains("VMState::NONE")
            && !helper.contains("VMState::BREAK")
            && !helper.contains("\"NONE\"")
            && !helper.contains("\"BREAK\""),
        "RPC final-result state helper should not preserve local execution/debug states"
    );
}

#[test]
fn rpc_server_final_state_formatting_uses_neo_vm_rs_boundary() {
    let workspace = workspace_root();
    let helper = read_source(workspace.join("neo-rpc-server/src/smart_contract/helpers.rs"));

    assert!(
        helper.contains(".final_name()"),
        "server smart-contract helpers should use neo-vm-rs final-state helpers"
    );
    assert!(
        helper.contains("pub(super) fn final_rpc_vm_state_string"),
        "server smart-contract helpers should centralize final RPC VM-state formatting"
    );
    assert!(
        helper.contains(".final_name()"),
        "server final-state formatting should project local runtime VMState through \
         neo-vm-rs final-state semantics"
    );

    for relative in [
        "neo-rpc-server/src/smart_contract/invocation.rs",
        "neo-rpc-server/src/smart_contract/contract_verify.rs",
    ] {
        let source = fs::read_to_string(workspace.join(relative)).unwrap();
        assert!(
            source.contains("final_rpc_vm_state_string"),
            "{relative} should format response state through the shared neo-vm-rs boundary"
        );
        assert!(
            !source.contains("format!(\"{vm_state:?}\")")
                && !source.contains("format!(\"{:?}\", state)"),
            "{relative} should not format local VMState directly for final RPC JSON"
        );
    }
}

#[test]
fn rpc_server_blockchain_tests_seed_native_state_through_stack_value() {
    let workspace = workspace_root();
    let source = read_source(workspace.join("neo-rpc-server/src/rpc_server_blockchain/tests.rs"));

    assert!(
        source.contains("use neo_vm::{OpCode, StackValue};")
            && source.contains("BinarySerializer::serialize_stack_value"),
        "RPC blockchain tests should seed native-contract storage through neo_vm::StackValue"
    );
    assert!(
        !source.contains("neo_core::neo_vm::StackItem")
            && !source.contains("BinarySerializer::serialize(&array")
            && !source.contains("BinarySerializer::serialize(&item")
            && !source.contains("BinarySerializer::serialize(\n        &invalid_item"),
        "RPC blockchain tests should not build persisted native-state payloads with local \
         StackItem"
    );
}

#[test]
fn rpc_client_stack_models_use_neo_vm_rs_stackvalue_directly() {
    let workspace = workspace_root();
    for relative in [
        "neo-rpc-server/src/client/utility.rs",
        "neo-rpc-server/src/client/utility/stack.rs",
        "neo-rpc-server/src/client/models/rpc_invoke_result.rs",
        "neo-rpc-server/src/client/models/rpc_application_log.rs",
    ] {
        let source = fs::read_to_string(workspace.join(relative)).unwrap();
        assert!(
            source.contains("use neo_vm::StackValue;"),
            "{relative} should use neo_vm::StackValue directly for RPC stack payloads"
        );
        assert!(
            !source.contains("neo_core::neo_vm::StackItem")
                && !source.contains("neo_core::neo_vm::{StackItem")
                && !source.contains("neo_core::neo_vm::{OrderedDictionary")
                && !source.contains("neo_core::neo_vm::stack_item::InteropInterface"),
            "{relative} should not route RPC stack payloads through the local StackItem VM layer"
        );
    }

    let stack = read_source(workspace.join("neo-rpc-server/src/client/utility/stack.rs"));
    assert!(
        stack.contains("StackValue::BigInteger(integer.to_signed_bytes_le())"),
        "RPC stack integer parsing should preserve non-i64 integer strings with \
         neo-vm-rs BigInteger"
    );
    assert!(
        !stack.contains("OrderedDictionary") && !stack.contains("Script::new_relaxed"),
        "RPC stack JSON parsing should not construct local VM map/pointer compatibility objects"
    );
}

#[test]
fn rpc_server_imports_host_runtime_directly_from_neo_vm() {
    let workspace = workspace_root();
    for (relative, symbols) in [
        (
            "neo-rpc-server/src/diagnostic.rs",
            &["ExecutionContext", "Instruction"][..],
        ),
        (
            "neo-rpc-server/src/session.rs",
            &["StackItem", "InteropInterface"][..],
        ),
        (
            "neo-rpc-server/src/rpc_server_tokens_tracker/mod.rs",
            &["ScriptBuilder", "StackItem"][..],
        ),
        (
            "neo-rpc-server/src/smart_contract/helpers.rs",
            &[
                "NotifyEventArgs",
                "ScriptBuilder",
                "StackItem",
                "StackValue",
                "VmState",
            ][..],
        ),
        (
            "neo-rpc-server/src/smart_contract/invocation.rs",
            // VM state is projected through `final_rpc_vm_state_string`, so only
            // the host stack model is imported from neo_vm directly.
            &["StackItem"][..],
        ),
        (
            "neo-rpc-server/src/smart_contract/tests.rs",
            &[
                "InteropInterface",
                "BinarySerializer",
                "ExecutionEngineLimits",
                "Interoperable",
                "OpCode",
                "ScriptBuilder",
            ][..],
        ),
    ] {
        let source = read_source(workspace.join(relative));
        for forbidden in [
            "neo_core::neo_vm",
            "neo_core::vm_runtime",
            "neo_core::script_builder",
            "neo_core::smart_contract::binary_serializer",
        ] {
            assert!(
                !source.contains(forbidden),
                "{relative} must not use a core VM facade: {forbidden}"
            );
        }
        let direct_imports = source
            .split(';')
            .filter_map(|statement| {
                statement
                    .find("use neo_vm::")
                    .map(|start| &statement[start..])
            })
            .collect::<Vec<_>>()
            .join("\n");
        for symbol in symbols {
            assert!(
                direct_imports.contains(symbol),
                "{relative} must import {symbol} directly from neo_vm"
            );
        }
    }
}

#[test]
fn rpc_error_type_does_not_expose_local_vm_error() {
    let workspace = workspace_root();
    let rpc_error = read_source(workspace.join("neo-rpc-server/src/client/error.rs"));

    assert!(
        !rpc_error.contains("neo_core::neo_vm::VmError"),
        "neo-rpc-client should not expose local neo_vm::VmError through its public error type"
    );
    assert!(
        !rpc_error.contains("Vm(#[from]"),
        "neo-rpc-client should map local script-building errors explicitly instead of relying on \
         a blanket From<VmError> conversion"
    );
}

#[test]
fn rpc_server_invoke_arguments_push_neo_vm_rs_stackvalue_directly() {
    let workspace = workspace_root();
    let script_builder = read_source(workspace.join("neo-vm/src/script_builder.rs"));
    assert!(
        script_builder.contains("pub fn emit_push_stack_value")
            && script_builder.contains("StackValue"),
        "ScriptBuilder should accept StackValue directly for callers that no \
         longer need local StackItem identity"
    );

    let helpers = read_source(workspace.join("neo-rpc-server/src/smart_contract/helpers.rs"));
    assert!(
        helpers.contains("contract_parameter_to_stack_value")
            && helpers.contains("emit_push_stack_value(item)"),
        "RPC invoke argument script construction should convert contract parameters to \
         neo_vm::StackValue and push them directly"
    );
    assert!(
        !helpers.contains("contract_parameter_to_stack_item")
            && !helpers.contains("use neo_core::neo_vm::OrderedDictionary;"),
        "RPC invoke argument conversion should not allocate local StackItem maps before \
         script emission"
    );

    let contract_verify =
        read_source(workspace.join("neo-rpc-server/src/smart_contract/contract_verify.rs"));
    assert!(
        contract_verify.contains("contract_parameter_to_stack_value")
            && contract_verify.contains("emit_push_stack_value(&item)")
            && !contract_verify.contains("contract_parameter_to_stack_item")
            && !contract_verify.contains("emit_push_stack_item(item)"),
        "contract verification script construction should share the direct StackValue \
         push path"
    );
}

/// The oracle response-transaction rules (quorum, valid-until window, witness
/// layout, verification pricing, size-based fee math and budget downgrades) are
/// oracle-domain logic and must be implemented once, in `neo-oracle`. The host
/// node may only supply the snapshot, native-contract and engine ports.
#[test]
fn oracle_response_tx_rules_are_owned_by_neo_oracle() {
    let workspace = workspace_root();
    let owner = read_source(workspace.join("neo-system/src/state_service/oracle/response_tx.rs"));
    let host = read_source(workspace.join("neo-system/src/oracle_service/adapters.rs"));

    for required in [
        "pub fn create_response_tx(",
        "let m = required_signatures(n);",
        "try_compute_response_vub(",
        "Contract::create_multi_sig_contract(m, oracle_nodes)",
        "get_fixed_script()",
        "MAX_RESULT_SIZE",
        "OracleResponseCode::ResponseTooLarge",
        "OracleResponseCode::InsufficientFunds",
        "tx.set_system_fee(request.gas_for_response - final_network_fee);",
    ] {
        assert!(
            owner.contains(required),
            "neo-oracle should own the oracle response-transaction rule: {required}"
        );
    }

    assert!(
        host.contains("impl ResponseTxHost for CoreResponseTxBuilder")
            && host.contains("crate::state_service::oracle::create_response_tx("),
        "the host oracle adapter should delegate response-transaction construction to neo-oracle"
    );
    for duplicated in [
        "(n - 1) / 3",
        "OracleResponseCode::ResponseTooLarge",
        "OracleResponseCode::InsufficientFunds",
        "get_fixed_script()",
        "MAX_RESULT_SIZE",
        "fn create_response_tx(",
    ] {
        assert!(
            !host.contains(duplicated),
            "neo-system must not re-implement the oracle response-transaction rules ({duplicated})"
        );
    }
}

/// The quick-format single-signature invocation layout (`PUSHDATA1 0x40
/// <signature>`) is parsed once, by
/// `neo_protocol::contract_scripts::parse_single_signature_invocation`. Ledger
/// witness validation, consensus commit-signature recovery, and the
/// smart-contract witness verifier must delegate to it (directly or via
/// `neo_protocol::contract_scripts::verify_witness_signature`) instead of
/// repeating the opcode and length checks.
///
/// The audit only inspects production code: a `#[cfg(test)]` fixture that
/// builds a witness byte-by-byte is constructing test input, not a second
/// parser, so the test modules are stripped before scanning.
#[test]
fn single_signature_invocation_layout_is_parsed_once() {
    let workspace = workspace_root();

    let canonical = read_source(workspace.join("neo-protocol/src/contract_scripts.rs"));
    assert!(
        canonical.contains(
            "pub fn parse_single_signature_invocation(invocation: &[u8]) -> Option<&[u8]> {"
        ),
        "neo-protocol should own the single-signature invocation layout"
    );
    assert!(
        !read_source(workspace.join("neo-vm/src/script.rs"))
            .contains("pub fn parse_single_signature_invocation("),
        "neo-vm must not keep a duplicate parse_single_signature_invocation definition"
    );

    for relative in [
        "neo-execution/src/ledger/validation/transaction_witness.rs",
        "neo-consensus/src/service/helpers/signatures.rs",
    ] {
        let source = production_source(&read_source(workspace.join(relative)));
        assert!(
            source.contains("parse_single_signature_invocation("),
            "{relative} should delegate the invocation layout to neo-protocol"
        );
        assert!(
            !source.contains("PUSHDATA1.byte()"),
            "{relative} must not re-implement the PUSHDATA1 invocation layout in production code"
        );
    }

    let witness_verification =
        production_source(&read_source(workspace.join("neo-execution/src/witness_verification.rs")));
    assert!(
        witness_verification.contains("neo_protocol::contract_scripts::verify_witness_signature("),
        "neo-execution/src/witness_verification.rs should delegate to neo-protocol"
    );
    assert!(
        !witness_verification.contains("PUSHDATA1.byte()"),
        "neo-execution/src/witness_verification.rs must not re-implement the PUSHDATA1 invocation layout in production code"
    );
}

/// The production-only view keeps everything outside `#[cfg(test)]` items, so a
/// fixture can never mask (or fake) a production delegation.
#[test]
fn production_source_strips_cfg_test_items_only() {
    let source = "fn production() {}\n#[cfg(test)]\nmod tests {\n    fn fixture() { let brace = '}'; }\n}\nfn after() {}\n";
    let stripped = production_source(source);

    assert!(stripped.contains("fn production()"));
    assert!(stripped.contains("fn after()"));
    assert!(!stripped.contains("fixture"));
    assert!(!stripped.contains("#[cfg(test)]"));
}

/// The P2P layer reads canonical chain state through the narrow `P2PContext`
/// capabilities (`current_block_index`, `highest_header_index`,
/// `header_tip_index`, `contains_block`, `contains_ledger_transaction`) instead
/// of taking store snapshots and ledger/header-cache handles. The concrete
/// implementation lives in the system adapter, which owns the ledger and
/// native-contract vocabulary.
#[test]
fn p2p_context_exposes_narrow_chain_queries_only() {
    let workspace = workspace_root();
    let context = read_source(workspace.join("neo-p2p/src/p2p/context.rs"));

    for required in [
        "fn current_block_index(&self) -> u32;",
        "fn highest_header_index(&self) -> u32;",
        "fn header_tip_index(&self) -> Option<u32>;",
        "fn contains_block(&self, hash: &UInt256) -> bool;",
        "fn contains_ledger_transaction(&self, hash: &UInt256) -> bool;",
    ] {
        assert!(
            context.contains(required),
            "P2PContext should expose the narrow chain capability: {required}"
        );
    }

    for leaked in ["StoreCache", "LedgerContext", "HeaderCache"] {
        assert!(
            !context.contains(leaked),
            "P2PContext must not expose the concrete chain-state handle: {leaked}"
        );
    }

    let mut sources = Vec::new();
    collect_rs_files(&workspace.join("neo-p2p/src"), &mut sources);
    assert!(
        !sources.is_empty(),
        "neo-p2p sources should be readable for the boundary audit"
    );
    // The destination-only `ports` leaves are documentation of the typed
    // replacement and name the retired types by design; the actors are what
    // must stop reaching for them.
    for source in sources
        .into_iter()
        .filter(|path| !path.to_string_lossy().contains("ports"))
    {
        let text = read_source(&source);
        for forbidden in [
            "LedgerContract",
            "store_cache()",
            "neo_execution::native",
            "neo_storage",
        ] {
            assert!(
                !text.contains(forbidden),
                "{} must read chain state through P2PContext, not {forbidden}",
                source.display()
            );
        }
    }

    let adapter = read_source(workspace.join("neo-system/src/neo_system/context.rs"));
    for implemented in [
        "impl P2PContext for NeoSystemContext",
        "LedgerContract::new().contains_block(&self.store_cache(), hash)",
        "self.ledger.highest_header_index()",
        "self.header_cache.last().map(|header| header.index())",
    ] {
        assert!(
            adapter.contains(implemented),
            "the system context should implement the narrow chain capability: {implemented}"
        );
    }

    let manifest = read_source(workspace.join("neo-p2p/Cargo.toml"));
    assert!(
        !manifest.contains("neo-storage"),
        "neo-p2p must not depend on neo-storage once chain reads are port-narrowed"
    );
}
