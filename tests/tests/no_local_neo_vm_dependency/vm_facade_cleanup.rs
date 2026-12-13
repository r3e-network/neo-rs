#[allow(unused_imports)]
use super::common::*;

#[test]
fn bitwise_opcodes_reuse_neo_vm_rs_i64_semantics_with_bigint_fallback() {
    let workspace = workspace_root();
    let bitwise = read_source(workspace.join("neo-vm/src/jump_table/bitwisee.rs"));

    for helper in [
        "invert_value",
        "bitwise_and_values",
        "bitwise_or_values",
        "bitwise_xor_values",
    ] {
        assert!(
            bitwise.contains(&format!("arithmetic::{helper}")),
            "bitwise opcode handlers should reuse neo-vm-rs StackValue helper {helper}"
        );
    }
    assert!(
        bitwise.contains("let value = value_from_stack_item(ctx.pop()?)?;")
            && bitwise.contains("binary_op(engine, arithmetic::bitwise_and_values)")
            && bitwise.contains("binary_op(engine, arithmetic::bitwise_or_values)")
            && bitwise.contains("binary_op(engine, arithmetic::bitwise_xor_values)"),
        "bitwise opcode handlers should adapt local operands through the shared StackValue \
         adapters"
    );
    assert_shared_stack_value_bridge(&workspace);
    assert!(
        !bitwise.contains("StackItem::from_int(!x)")
            && !bitwise.contains("StackItem::from_int(bigint_op(a, b))"),
        "bitwise opcode handlers should not keep local BigInt fallbacks after neo-vm-rs \
         owns StackValue integer semantics"
    );

    assert_eq!(
        execute_unary_int(OpCode::INVERT, BigInt::from(0)),
        BigInt::from(-1)
    );
    assert_eq!(
        execute_binary_int(OpCode::AND, BigInt::from(-1), BigInt::from(0x55)),
        BigInt::from(0x55)
    );
    assert_eq!(
        execute_binary_int(OpCode::OR, BigInt::from(0x50), BigInt::from(0x05)),
        BigInt::from(0x55)
    );
    assert_eq!(
        execute_binary_int(OpCode::XOR, BigInt::from(0x5a), BigInt::from(0x0f)),
        BigInt::from(0x55)
    );

    let wide: BigInt = BigInt::from(1u128) << 100usize;
    assert_eq!(
        execute_unary_int(OpCode::INVERT, wide.clone()),
        !wide.clone()
    );
    assert_eq!(
        execute_binary_int(OpCode::AND, wide.clone(), BigInt::from(-1)),
        wide.clone()
    );
    assert_eq!(
        execute_binary_int(OpCode::OR, wide.clone(), BigInt::from(0x55)),
        wide.clone() | BigInt::from(0x55)
    );
    assert_eq!(
        execute_binary_int(OpCode::XOR, wide.clone(), BigInt::from(0x55)),
        wide ^ BigInt::from(0x55)
    );
}

#[test]
fn isnull_reuses_neo_vm_rs_null_predicate() {
    let workspace = workspace_root();
    let types = read_source(workspace.join("neo-vm/src/jump_table/types.rs"));

    assert!(
        types.contains("crate::semantics::comparison::is_null"),
        "ISNULL should reuse neo-vm-rs null predicate through a narrow local StackItem adapter"
    );
    assert!(
        types.contains("StackValue::Null"),
        "ISNULL should adapt local StackItem::Null to neo-vm-rs StackValue::Null"
    );
    assert!(
        !types.contains("let result = matches!(item, StackItem::Null)"),
        "ISNULL should not keep its local null predicate after adapting to neo-vm-rs"
    );
}

#[test]
fn istype_reuses_neo_vm_rs_type_semantics_with_shallow_adapter() {
    let workspace = workspace_root();
    let types = read_source(workspace.join("neo-vm/src/jump_table/types.rs"));

    assert!(
        types.contains("crate::semantics::conversion::is_type"),
        "ISTYPE should reuse neo-vm-rs type predicate semantics"
    );
    assert!(
        types.contains("fn stack_item_type_probe_value"),
        "ISTYPE should adapt local StackItem values through a shallow type probe, not a \
         full StackValue conversion"
    );
    assert!(
        types.contains("StackItemType::Integer => StackValue::Integer(0)"),
        "ISTYPE's type probe should classify all local integers as neo-vm-rs Integer, \
         including wide VmInteger values"
    );
    assert!(
        types.contains("StackItemType::Pointer => StackValue::Pointer(0)")
            && types.contains("StackItemType::InteropInterface => StackValue::Interop(0)"),
        "ISTYPE's type probe should preserve pointer and interop type tags without \
         requiring runtime identity"
    );
    assert!(
        !types.contains("let result = item.stack_item_type() == item_type;"),
        "ISTYPE should not keep a local type equality predicate"
    );
}

#[test]
fn convert_byte_sequence_targets_reuse_neo_vm_rs_conversion_semantics() {
    let workspace = workspace_root();
    let types = read_source(workspace.join("neo-vm/src/jump_table/types.rs"));
    let stack_item = read_source(workspace.join("neo-vm/src/stack_item/stack_item.rs"));

    assert!(
        stack_item.contains("crate::semantics::conversion::convert_value"),
        "CONVERT to ByteString/Buffer should reuse neo-vm-rs conversion semantics \
         through StackItem::convert_to after local null and same-type fast paths"
    );
    assert!(
        stack_item.contains("StackItemType::ByteString | StackItemType::Buffer"),
        "CONVERT should restrict neo-vm-rs conversion reuse to ByteString/Buffer targets"
    );
    assert!(
        types.contains("item.convert_to(target_type)?"),
        "CONVERT opcode should delegate primitive conversion branches to StackItem::convert_to"
    );
    assert!(
        !types.contains(
            "(item, StackItemType::ByteString) => StackItem::from_byte_string(item.into_bytes()?)"
        ),
        "CONVERT to ByteString should not keep a local byte conversion branch"
    );
    assert!(
        !types.contains(
            "(item, StackItemType::Buffer) => StackItem::from_buffer(item.into_bytes()?)"
        ),
        "CONVERT to Buffer should not keep a local byte conversion branch"
    );
}

#[test]
fn convert_opcode_primitive_targets_reuse_stack_item_conversion_boundary() {
    let workspace = workspace_root();
    let types = read_source(workspace.join("neo-vm/src/jump_table/types.rs"));

    assert!(
        types.contains(
            "target_type @ (StackItemType::Boolean\n                | StackItemType::Integer"
        ),
        "CONVERT opcode should group primitive target types instead of duplicating StackItem \
         conversion semantics"
    );
    assert!(
        !types.contains("(item, StackItemType::Boolean) => StackItem::from_bool(item.as_bool()?)"),
        "CONVERT opcode should not duplicate boolean conversion"
    );
    assert!(
        !types.contains("(item, StackItemType::Integer) => StackItem::from_int(item.into_int()?)"),
        "CONVERT opcode should not duplicate integer conversion"
    );
    assert!(
        !types.contains("fn convert_byte_sequence_target_with_neo_vm_rs"),
        "CONVERT opcode should not keep a second byte-target neo-vm-rs adapter now that \
         StackItem::convert_to owns that boundary"
    );
}

#[test]
fn memcpy_source_reuses_neo_vm_rs_byte_sequence_semantics() {
    let workspace = workspace_root();
    let splice = read_source(workspace.join("neo-vm/src/jump_table/splice.rs"));

    assert!(
        splice.contains("splice_rules::memcpy_bytes"),
        "MEMCPY source classification and bounds should reuse neo-vm-rs splice semantics"
    );
    assert!(
        !splice.contains("StackItem::ByteString(data) => std::borrow::Cow::Borrowed"),
        "MEMCPY should not keep a local ByteString/Buffer source-type table"
    );
}

#[test]
fn splice_byte_sequence_ops_reuse_neo_vm_rs_helpers() {
    let workspace = workspace_root();
    let splice = read_source(workspace.join("neo-vm/src/jump_table/splice.rs"));

    assert!(
        splice.contains("splice_rules::cat_values"),
        "CAT should reuse neo-vm-rs opcode-level splice concatenation"
    );
    assert!(
        splice.contains("splice_rules::substr_value")
            && splice.contains("splice_rules::left_value")
            && splice.contains("splice_rules::right_value"),
        "SUBSTR, LEFT, and RIGHT should reuse neo-vm-rs opcode-level splice slicing"
    );
    assert!(
        !splice.contains("result.extend_from_slice(&x1);")
            && !splice.contains("result.extend_from_slice(&x2);"),
        "CAT should not hand-roll byte concatenation after adapting operands to neo-vm-rs"
    );
    assert!(
        !splice.contains("data[offset..offset + count].to_vec()")
            && !splice.contains("data[..count].to_vec()")
            && !splice.contains("data[data.len() - count..].to_vec()"),
        "SUBSTR, LEFT, and RIGHT should not hand-roll byte slicing after adapting operands \
         to neo-vm-rs"
    );

    let mut cat = ScriptBuilder::new();
    cat.emit_push_int(128);
    cat.emit_push_bool(true);
    cat.emit_opcode(OpCode::CAT);
    cat.emit_opcode(OpCode::RET);
    assert_eq!(execute_bytes(cat), vec![0x80, 0x00, 0x01]);

    let mut substr = ScriptBuilder::new();
    substr.emit_push_byte_array(b"abcdef");
    substr.emit_push_int(2);
    substr.emit_push_int(3);
    substr.emit_opcode(OpCode::SUBSTR);
    substr.emit_opcode(OpCode::RET);
    assert_eq!(execute_bytes(substr), b"cde".to_vec());

    let mut left = ScriptBuilder::new();
    left.emit_push_byte_array(b"abcdef");
    left.emit_push_int(2);
    left.emit_opcode(OpCode::LEFT);
    left.emit_opcode(OpCode::RET);
    assert_eq!(execute_bytes(left), b"ab".to_vec());

    let mut right = ScriptBuilder::new();
    right.emit_push_byte_array(b"abcdef");
    right.emit_push_int(2);
    right.emit_opcode(OpCode::RIGHT);
    right.emit_opcode(OpCode::RET);
    assert_eq!(execute_bytes(right), b"ef".to_vec());
}

#[test]
fn compound_byte_sequence_reads_reuse_neo_vm_rs_collection_semantics() {
    let workspace = workspace_root();
    let compound = read_compound_module(&workspace);

    assert!(
        compound.contains("crate::semantics::collections::has_key"),
        "HASKEY for byte sequences should reuse neo-vm-rs collection semantics after \
         local index adaptation"
    );
    assert!(
        compound.contains("crate::semantics::collections::pick_item"),
        "PICKITEM for byte sequences should reuse neo-vm-rs collection semantics after \
         local index validation"
    );
    assert!(
        compound.contains("StackValue::ByteString(bytes.clone())")
            && compound.contains("StackValue::Buffer(buffer.data())"),
        "byte-sequence collection adapters should preserve local ByteString/Buffer data"
    );
    assert!(
        !compound.contains("index >= 0 && (index as usize) < data.len()"),
        "HASKEY byte-sequence branches should not keep local byte index checks"
    );

    let mut has_key = ScriptBuilder::new();
    has_key.emit_push_byte_array(b"abc");
    has_key.emit_push_int(1);
    has_key.emit_opcode(OpCode::HASKEY);
    has_key.emit_opcode(OpCode::RET);
    assert!(execute_bool(has_key));

    let mut pick_item = ScriptBuilder::new();
    pick_item.emit_push_byte_array(b"abc");
    pick_item.emit_push_int(1);
    pick_item.emit_opcode(OpCode::PICKITEM);
    pick_item.emit_opcode(OpCode::RET);
    assert_eq!(execute_int(pick_item), BigInt::from(b'b'));
}

#[test]
fn neo_rpc_uses_neo_vm_rs_opcode_directly() {
    let workspace = workspace_root();
    let rpc_manifest = fs::read_to_string(workspace.join("neo-rpc-server/Cargo.toml")).unwrap();
    assert!(
        rpc_manifest.contains("neo-vm = { workspace = true"),
        "neo-rpc-server should depend on the local neo-vm crate when it needs OpCode"
    );

    // Phase 2 S5: the RPC surface lives in two extracted crates; scan both.
    let mut offenders = Vec::new();
    for dir in ["neo-rpc-client/src", "neo-rpc-server/src"] {
        collect_rs_files(&workspace.join(dir), &mut offenders);
    }
    offenders.retain(|path| {
        fs::read_to_string(path)
            .is_ok_and(|source| source.contains("neo_core::neo_vm::op_code::OpCode"))
    });

    assert!(
        offenders.is_empty(),
        "RPC crates should import neo_vm::OpCode directly instead of routing \
         through neo-core's compatibility module: {offenders:?}"
    );
}

#[test]
fn workspace_tests_and_benches_do_not_import_local_vm_runtime() {
    let workspace = workspace_root();
    let mut offenders = Vec::new();
    for dir in ["benches-package/benches", "tests/tests"] {
        collect_rs_files(&workspace.join(dir), &mut offenders);
    }

    // Workspace tests and benches may consume the neo-vm crate (directly or
    // through the neo_core::neo_vm facade); they must not touch the deleted
    // local VM implementation tree.
    const DEAD_PATHS: [&str; 6] = [
        "neo_core::neo_vm::jump_table",
        "neo_core::neo_vm::stack_item::",
        "neo_core::neo_vm::execution_engine",
        "neo_core::neo_vm::op_code",
        "crate::neo_vm::jump_table",
        "crate::neo_vm::stack_item::",
    ];

    offenders.retain(|path| {
        if path
            .file_name()
            .is_some_and(|name| name == "no_local_neo_vm_dependency.rs")
            || path
                .parent()
                .and_then(|dir| dir.file_name())
                .is_some_and(|name| name == "no_local_neo_vm_dependency")
        {
            return false;
        }

        fs::read_to_string(path)
            .is_ok_and(|source| DEAD_PATHS.iter().any(|dead| source.contains(dead)))
    });

    assert!(
        offenders.is_empty(),
        "workspace-level tests and benchmarks must not import the deleted local VM \
         implementation tree: {offenders:?}"
    );
}

#[test]
fn manifest_modules_use_vm_runtime_stack_items() {
    let workspace = workspace_root();
    for relative in [
        "neo-smart-contract/src/manifest/contract_abi.rs",
        "neo-smart-contract/src/manifest/contract_event_descriptor.rs",
        "neo-smart-contract/src/manifest/contract_group.rs",
        "neo-smart-contract/src/manifest/contract_manifest.rs",
        "neo-smart-contract/src/manifest/contract_method_descriptor.rs",
        "neo-smart-contract/src/manifest/contract_parameter_definition.rs",
        "neo-smart-contract/src/manifest/contract_permission.rs",
        "neo-smart-contract/src/manifest/contract_permission_descriptor.rs",
        "neo-smart-contract/src/manifest/wild_card_container.rs",
    ] {
        let source = fs::read_to_string(workspace.join(relative)).unwrap();
        assert!(
            imports_stack_item_via_neo_vm(&source),
            "{relative} should import StackItem through neo_vm"
        );
    }
}

#[test]
fn native_event_and_data_modules_use_vm_runtime_stack_items() {
    let workspace = workspace_root();
    for relative in [
        "neo-smart-contract/src/contract_state.rs",
        "neo-native-contracts/src/native/oracle_contract/events.rs",
        "neo-native-contracts/src/native/token_management/events.rs",
        "neo-native-contracts/src/native/token_management/stack_value.rs",
        "neo-native-contracts/src/native/token_management/state.rs",
        "neo-native-contracts/src/native/trimmed_block.rs",
    ] {
        let source = fs::read_to_string(workspace.join(relative)).unwrap();
        assert!(
            imports_stack_item_via_neo_vm(&source),
            "{relative} should import StackItem through neo_vm"
        );
    }
}

#[test]
fn native_contract_modules_use_vm_runtime_stack_items() {
    let workspace = workspace_root();
    for relative in [
        "neo-native-contracts/src/native/contract_management/mod.rs",
        "neo-native-contracts/src/native/contract_management/tests.rs",
        "neo-native-contracts/src/native/fungible_token.rs",
        "neo-native-contracts/src/native/gas_token/mod.rs",
        "neo-native-contracts/src/native/interoperable_list.rs",
        "neo-native-contracts/src/native/ledger_contract/native_impl.rs",
        "neo-native-contracts/src/native/neo_token/mod.rs",
        "neo-native-contracts/src/native/notary/mod.rs",
        "neo-native-contracts/src/native/oracle_contract/response.rs",
        "neo-native-contracts/src/native/oracle_contract/storage.rs",
        "neo-native-contracts/src/native/policy_contract/mod.rs",
        "neo-native-contracts/src/native/policy_contract/tests.rs",
        "neo-native-contracts/src/native/role_management/mod.rs",
        "neo-native-contracts/src/native/std_lib/helpers.rs",
        "neo-native-contracts/src/native/std_lib/strings.rs",
    ] {
        let source = fs::read_to_string(workspace.join(relative)).unwrap();
        assert!(
            imports_stack_item_via_neo_vm(&source),
            "{relative} should import StackItem through neo_vm"
        );
    }
}

#[test]
fn fuzz_script_parser_uses_direct_script_validation() {
    let workspace = workspace_root();
    let target = read_source(workspace.join("fuzz/fuzz_targets/fuzz_script_parse.rs"));

    assert!(
        target.contains("use neo_vm::validate_script;")
            && target.contains("validate_script(data, false)")
            && target.contains("validate_script(data, true)")
            && target.contains("script.has_instruction_at(0)"),
        "script parsing fuzz target should exercise the direct neo-vm-rs-backed bytecode \
         validator"
    );
    assert!(
        !target.contains("neo_core::neo_vm::Script")
            && !target.contains("neo_core::script_validation")
            && !target.contains("Script::new")
            && !target.contains("Script::new_relaxed"),
        "script parsing fuzz target should not construct the local neo_vm::Script"
    );
}

#[test]
fn fuzz_manifest_and_source_use_direct_vm_authority() {
    let workspace = workspace_root();
    let manifest = read_source(workspace.join("fuzz/Cargo.toml"));
    let target = read_source(workspace.join("fuzz/fuzz_targets/fuzz_script_parse.rs"));
    // The dependency version follows the workspace release; only the local
    // path pin is an architectural invariant here.
    assert!(manifest.contains("neo-vm = { path = \"../neo-vm\""));
    assert!(manifest.contains("path = \"fuzz_targets/fuzz_script_parse.rs\""));
    assert!(target.contains("use neo_vm::validate_script;") && !target.contains("neo_core::"));
    let probe = read_source(workspace.join("neo-probe/Cargo.toml"));
    assert!(
        probe.contains("neo-vm = { workspace = true }")
            && probe.contains("neo-smart-contract = { workspace = true }")
            && !probe.contains("neo-core")
    );
}

#[test]
fn primitive_interop_validation_uses_stackvalue_directly() {
    let workspace = workspace_root();
    for relative in [
        "neo-smart-contract/src/validator_attribute.rs",
        "neo-smart-contract/src/max_length_attribute.rs",
        "neo-smart-contract/src/interop_parameter_descriptor.rs",
    ] {
        let source = fs::read_to_string(workspace.join(relative)).unwrap();
        assert!(
            source.contains("neo_vm::StackValue"),
            "{relative} should validate primitive interop payloads with \
             neo_vm::StackValue"
        );
        assert!(
            !source.contains("crate::neo_vm::StackItem"),
            "{relative} should not import local StackItem for primitive interop validation"
        );
    }

    let max_length = read_source(workspace.join("neo-smart-contract/src/max_length_attribute.rs"));
    assert!(
        max_length.contains("to_byte_string_bytes()"),
        "MaxLengthAttribute should use neo-vm-rs byte-string conversion rules for \
         primitive integer and boolean lengths"
    );

    let interop = fs::read_to_string(
        workspace.join("neo-smart-contract/src/interop_parameter_descriptor.rs"),
    )
    .unwrap();
    assert!(
        interop.contains("ConvertedValue::StackValue")
            && !interop.contains("ConvertedValue::StackItem"),
        "InteropParameterDescriptor should preserve generic values as \
         neo_vm::StackValue, not local StackItem"
    );
}

#[test]
fn local_vm_facade_does_not_keep_unused_exception_wrapper_modules() {
    let workspace = workspace_root();
    let vm_module = read_source(workspace.join("neo-vm/src/lib.rs"));

    for (module, symbol) in [
        ("bad_script_exception", "BadScriptException"),
        ("catchable_exception", "CatchableException"),
        ("vm_unhandled_exception", "VMUnhandledException"),
    ] {
        assert!(
            !workspace
                .join(format!("neo-core/src/neo_vm/{module}.rs"))
                .exists(),
            "unused local VM exception wrapper module {module}.rs should be deleted; \
             VmError is the runtime error boundary"
        );
        assert!(
            !vm_module.contains(&format!("pub mod {module}"))
                && !vm_module.contains(&format!("pub use {module}::{symbol}")),
            "neo_core::neo_vm should not expose unused exception wrapper {symbol}"
        );
    }
}

#[test]
fn local_vm_reference_counter_does_not_keep_unused_trait_shim() {
    let workspace = workspace_root();
    let vm_module = read_source(workspace.join("neo-vm/src/lib.rs"));
    let reference_counter = read_source(workspace.join("neo-vm/src/reference_counter.rs"));

    assert!(
        !workspace
            .join("neo-core/src/neo_vm/i_reference_counter.rs")
            .exists(),
        "IReferenceCounter should be deleted once ReferenceCounter directly owns the \
         reference-counting API"
    );
    assert!(
        !vm_module.contains("pub mod i_reference_counter")
            && !vm_module.contains("pub use i_reference_counter::IReferenceCounter"),
        "neo_core::neo_vm should not expose the unused IReferenceCounter shim"
    );
    assert!(
        !reference_counter.contains("use crate::neo_vm::i_reference_counter::IReferenceCounter")
            && !reference_counter.contains("impl IReferenceCounter for ReferenceCounter"),
        "ReferenceCounter should not implement an unused trait facade"
    );
}

#[test]
fn reference_graph_helpers_are_owned_by_neo_vm_rs() {
    let workspace = workspace_root();
    let vm_module = read_source(workspace.join("neo-vm/src/lib.rs"));
    let stack_item_module = read_source(workspace.join("neo-vm/src/stack_item/mod.rs"));
    let reference_counter = read_source(workspace.join("neo-vm/src/reference_counter.rs"));
    let graph_helpers = read_source(workspace.join("neo-vm/src/vm/graph.rs"));

    assert!(
        !workspace
            .join("neo-core/src/neo_vm/strongly_connected_components")
            .exists()
            && !vm_module.contains("pub mod strongly_connected_components"),
        "neo-core should not keep a local strongly_connected_components facade"
    );
    assert!(
        !workspace
            .join("neo-core/src/neo_vm/stack_item/stack_item_vertex.rs")
            .exists()
            && !stack_item_module.contains("pub mod stack_item_vertex")
            && !stack_item_module.contains("pub use stack_item_vertex"),
        "compound stack item id allocation should not keep a local stack_item_vertex facade"
    );
    assert!(
        !reference_counter.contains("Tarjan")
            && !reference_counter.contains("find_components")
            && !vm_module.contains("Tarjan"),
        "the unused Tarjan SCC helper stays deleted: ReferenceCounter counts references \
         directly, and neo-vm must neither revive nor re-export the graph helper"
    );
    assert!(
        graph_helpers.contains("pub fn next_stack_item_id")
            && !graph_helpers.contains("find_components"),
        "neo-vm/src/vm/graph.rs should hold compound stack item identity allocation only"
    );

    let relative = "neo-vm/src/stack_item/map.rs";
    let source = read_source(workspace.join(relative));
    assert!(
        source.contains("next_stack_item_id")
            && !source.contains("stack_item_vertex::next_stack_item_id"),
        "{relative} should allocate compound ids through the crate helper directly"
    );
}

#[test]
fn local_stack_item_view_shims_are_removed() {
    let workspace = workspace_root();
    let stack_item_module = read_source(workspace.join("neo-vm/src/stack_item/mod.rs"));
    let compound_jump_table = read_source(workspace.join("neo-vm/src/jump_table/compound.rs"));

    for relative in [
        "neo-core/src/neo_vm/stack_item/primitive_type.rs",
        "neo-core/src/neo_vm/stack_item/compound_type.rs",
    ] {
        assert!(
            !workspace.join(relative).exists(),
            "{relative} should be removed; VM value behavior belongs in StackItem or neo-vm-rs"
        );
    }

    for symbol in [
        "pub mod primitive_type",
        "pub mod compound_type",
        "PrimitiveTypeExt",
        "CompoundTypeExt",
        "PrimitiveType",
        "CompoundType",
    ] {
        assert!(
            !stack_item_module.contains(symbol),
            "stack_item facade should not re-export local C# view shim {symbol}"
        );
    }

    assert!(
        !compound_jump_table.contains("as_primitive()")
            && !compound_jump_table.contains("primitive_type::PrimitiveTypeExt"),
        "compound opcode handlers should use StackItem/neo-vm-rs conversion helpers directly"
    );
}

#[test]
fn unused_primitive_stack_item_wrappers_are_removed() {
    let workspace = workspace_root();
    let stack_item_module = read_source(workspace.join("neo-vm/src/stack_item/mod.rs"));
    let stack_item = read_source(workspace.join("neo-vm/src/stack_item/stack_item.rs"));

    for relative in [
        "neo-core/src/neo_vm/stack_item/boolean.rs",
        "neo-core/src/neo_vm/stack_item/integer.rs",
        "neo-core/src/neo_vm/stack_item/null.rs",
    ] {
        assert!(
            !workspace.join(relative).exists(),
            "{relative} should be removed; primitive values should use StackItem or \
             neo_vm::StackValue directly"
        );
    }

    for symbol in [
        "pub mod boolean",
        "pub mod integer",
        "pub mod null",
        "pub use boolean::Boolean",
        "pub use integer::Integer",
        "pub use null::Null",
    ] {
        assert!(
            !stack_item_module.contains(symbol),
            "stack_item facade should not expose unused primitive wrapper {symbol}"
        );
    }

    assert!(
        !stack_item.contains("stack_item::integer::Integer::MAX_SIZE"),
        "StackItem should keep the Neo integer byte limit locally instead of depending on \
         an unused Integer wrapper"
    );
}

#[test]
fn unused_interop_interface_stack_item_wrapper_is_removed() {
    let workspace = workspace_root();
    let stack_item_module = read_source(workspace.join("neo-vm/src/stack_item/mod.rs"));
    let stack_item = read_source(workspace.join("neo-vm/src/stack_item/stack_item.rs"));

    assert!(
        !workspace
            .join("neo-core/src/neo_vm/stack_item/interop_interface.rs")
            .exists()
            && !stack_item_module.contains("pub mod interop_interface"),
        "neo-core should not keep the unused InteropInterfaceItem wrapper module"
    );
    assert!(
        stack_item.contains("pub trait InteropInterface")
            && stack_item_module.contains("pub use stack_item::InteropInterface"),
        "the live host-runtime InteropInterface trait should remain in StackItem"
    );
}
