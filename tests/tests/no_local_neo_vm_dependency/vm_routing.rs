#[allow(unused_imports)]
use super::common::*;

#[test]
fn workspace_vendors_neo_vm_as_the_canonical_local_crate() {
    let workspace = workspace_root();
    let root_manifest = fs::read_to_string(workspace.join("Cargo.toml")).unwrap();

    // The final architecture vendors the VM as a self-contained local crate;
    // it is a workspace member and the shared `neo-vm` workspace dependency.
    assert!(
        root_manifest.contains("\"neo-vm\""),
        "root workspace must keep the local neo-vm crate as a member"
    );
    assert!(
        root_manifest.contains("neo-vm = { path = \"neo-vm\""),
        "root workspace dependencies must expose the local neo-vm crate"
    );

    for manifest in cargo_manifests(&workspace) {
        // The neo-vm crate's own manifest legitimately declares its name.
        if manifest
            .parent()
            .is_some_and(|dir| dir == workspace.join("neo-vm"))
        {
            continue;
        }
        let manifest_text = fs::read_to_string(&manifest).unwrap();
        assert!(
            !manifest_text.contains("name = \"neo-vm\"")
                && !manifest_text.contains("name = 'neo-vm'"),
            "{} must not re-declare a second local neo-vm crate",
            manifest.display()
        );
    }
}

#[test]
fn application_engine_executes_syscall_free_scripts_through_neo_vm_rs() {
    let workspace = workspace_root();
    let load_execute = read_source(
        workspace.join("neo-smart-contract/src/application_engine/load_execute_storage.rs"),
    );
    let external_vm =
        read_source(workspace.join("neo-smart-contract/src/application_engine/external_vm.rs"));

    assert!(
        load_execute.contains("try_execute_with_external_vm()"),
        "ApplicationEngine::execute_allow_fault should try the neo-vm-rs execution boundary"
    );
    assert!(
        external_vm.contains("interpret_with_stack_and_syscalls_at")
            && external_vm.contains("impl SyscallProvider for ExternalVmHost"),
        "the external execution boundary should use neo-vm-rs interpreter APIs directly"
    );
    assert!(
        external_vm.contains("parse_script_instructions")
            && !external_vm.contains("let mut position = 0"),
        "the external execution boundary should use neo-vm-rs script parsing for \
         eligibility scans instead of local instruction-walking loops"
    );

    let mut builder = ScriptBuilder::new();
    builder.emit_push_int(2);
    builder.emit_push_int(5);
    builder.emit_opcode(OpCode::ADD);
    builder.emit_opcode(OpCode::RET);

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("application engine");
    engine
        .load_script(builder.to_array(), CallFlags::NONE, None)
        .expect("load script");

    assert_eq!(engine.execute_allow_fault(), VMState::HALT);
    assert_eq!(
        engine.result_stack().peek(0).unwrap().as_int().unwrap(),
        BigInt::from(7)
    );
}

#[test]
fn application_engine_routes_simple_runtime_syscalls_through_neo_vm_rs() {
    let workspace = workspace_root();
    let external_vm =
        read_source(workspace.join("neo-smart-contract/src/application_engine/external_vm.rs"));

    assert!(
        external_vm.contains("handle_runtime_syscall"),
        "the external VM host should bridge supported runtime syscalls directly"
    );
    assert!(
        external_vm.contains("System.Runtime.GetTrigger")
            && external_vm.contains("System.Runtime.GetNetwork")
            && external_vm.contains("System.Runtime.GetAddressVersion")
            && external_vm.contains("System.Runtime.GetInvocationCounter")
            && external_vm.contains("System.Runtime.GetExecutingScriptHash")
            && external_vm.contains("System.Runtime.GetEntryScriptHash")
            && external_vm.contains("System.Runtime.GetCallingScriptHash")
            && external_vm.contains("System.Runtime.BurnGas")
            && external_vm.contains("System.Runtime.CheckWitness")
            && external_vm.contains("System.Runtime.GetRandom")
            && external_vm.contains("System.Runtime.CurrentSigners"),
        "simple no-argument runtime syscalls should be admitted into the neo-vm-rs path"
    );
    assert!(
        external_vm.contains("stack_value_as_i64") && external_vm.contains("runtime_burn_gas"),
        "stack-consuming runtime syscalls should decode arguments from neo-vm-rs StackValue \
         and delegate host accounting to ApplicationEngine"
    );
    assert!(
        external_vm.contains("pop_vm_bytes") && external_vm.contains("check_witness_hash"),
        "CheckWitness should decode a byte argument from neo-vm-rs StackValue and delegate \
         witness evaluation to ApplicationEngine"
    );

    let settings = ProtocolSettings::default();
    let mut builder = ScriptBuilder::new();
    builder.emit_push_int(2);
    builder
        .emit_syscall("System.Runtime.BurnGas")
        .expect("burn gas syscall");
    builder.emit_push(&[0u8; 20]);
    builder
        .emit_syscall("System.Runtime.CheckWitness")
        .expect("check witness syscall");
    builder
        .emit_syscall("System.Runtime.GetRandom")
        .expect("get random syscall");
    builder
        .emit_syscall("System.Runtime.CurrentSigners")
        .expect("current signers syscall");
    builder
        .emit_syscall("System.Runtime.GetTrigger")
        .expect("get trigger syscall");
    builder
        .emit_syscall("System.Runtime.GetNetwork")
        .expect("get network syscall");
    builder
        .emit_syscall("System.Runtime.GetAddressVersion")
        .expect("get address version syscall");
    builder
        .emit_syscall("System.Runtime.GetInvocationCounter")
        .expect("get invocation counter syscall");
    builder
        .emit_syscall("System.Runtime.GetExecutingScriptHash")
        .expect("get executing script hash syscall");
    builder
        .emit_syscall("System.Runtime.GetEntryScriptHash")
        .expect("get entry script hash syscall");
    builder
        .emit_syscall("System.Runtime.GetCallingScriptHash")
        .expect("get calling script hash syscall");
    builder.emit_opcode(OpCode::RET);
    let script = builder.to_array();
    let expected_script_hash = UInt160::from_script(&script).to_bytes();

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        settings.clone(),
        TEST_MODE_GAS,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("application engine");
    engine
        .load_script(script, CallFlags::NONE, None)
        .expect("load script");

    assert_eq!(engine.execute_allow_fault(), VMState::HALT);
    assert_eq!(engine.result_stack().len(), 10);
    assert!(engine.result_stack().peek(0).unwrap().is_null());
    assert_eq!(
        engine.result_stack().peek(1).unwrap().as_bytes().unwrap(),
        expected_script_hash
    );
    assert_eq!(
        engine.result_stack().peek(2).unwrap().as_bytes().unwrap(),
        expected_script_hash
    );
    assert_eq!(
        engine.result_stack().peek(3).unwrap().as_int().unwrap(),
        BigInt::from(1)
    );
    assert_eq!(
        engine.result_stack().peek(4).unwrap().as_int().unwrap(),
        BigInt::from(i64::from(settings.address_version))
    );
    assert_eq!(
        engine.result_stack().peek(5).unwrap().as_int().unwrap(),
        BigInt::from(settings.network as i64)
    );
    assert_eq!(
        engine.result_stack().peek(6).unwrap().as_int().unwrap(),
        BigInt::from(i64::from(TriggerType::Application.bits()))
    );
    assert!(engine.result_stack().peek(7).unwrap().is_null());
    assert!(engine.result_stack().peek(8).unwrap().as_int().is_ok());
    assert!(!engine.result_stack().peek(9).unwrap().as_bool().unwrap());
}

#[test]
fn application_engine_routes_script_container_through_neo_vm_rs() {
    let workspace = workspace_root();
    let external_vm =
        read_source(workspace.join("neo-smart-contract/src/application_engine/external_vm.rs"));
    assert!(
        external_vm.contains("System.Runtime.GetScriptContainer")
            && external_vm.contains("map(signer_to_stack_value)")
            && external_vm.contains("transaction_to_stack_value(transaction)"),
        "script container projection should flow through the protocol_projection \
         StackValue adapters"
    );

    let mut transaction = Transaction::new();
    transaction.set_script(vec![OpCode::PUSH1.byte()]);
    let account = UInt160::from_bytes(&[1u8; 20]).expect("account");
    transaction.add_signer(Signer::new(account, WitnessScope::NONE));
    let expected_hash = transaction.hash().to_bytes();

    let mut builder = ScriptBuilder::new();
    builder
        .emit_syscall("System.Runtime.GetScriptContainer")
        .expect("script container syscall");
    builder.emit_opcode(OpCode::RET);

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(transaction)),
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("application engine");
    engine
        .load_script(builder.to_array(), CallFlags::NONE, None)
        .expect("load script");

    assert_eq!(engine.execute_allow_fault(), VMState::HALT);
    let result = engine.result_stack().peek(0).expect("result item");
    let StackItem::Array(array) = result else {
        panic!("expected transaction stack array");
    };
    assert_eq!(array.len(), 8);
    assert_eq!(array.items()[0].as_bytes().unwrap(), expected_hash);
}

#[test]
fn application_engine_routes_runtime_log_through_neo_vm_rs() {
    let workspace = workspace_root();
    let external_vm =
        read_source(workspace.join("neo-smart-contract/src/application_engine/external_vm.rs"));
    assert!(
        external_vm.contains("System.Runtime.Log") && external_vm.contains("emit_log_event"),
        "Runtime.Log should be handled directly by the neo-vm-rs syscall host"
    );
    assert!(
        external_vm.contains("required_call_flags") && external_vm.contains("has_call_flags"),
        "the direct neo-vm-rs syscall host should enforce registered syscall call flags"
    );

    let mut transaction = Transaction::new();
    transaction.set_script(vec![OpCode::PUSH1.byte()]);

    let mut builder = ScriptBuilder::new();
    builder.emit_push_string("hello");
    builder
        .emit_syscall("System.Runtime.Log")
        .expect("runtime log syscall");
    builder.emit_opcode(OpCode::RET);

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(transaction)),
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("application engine");
    engine
        .load_script(builder.to_array(), CallFlags::ALLOW_NOTIFY, None)
        .expect("load script");

    assert_eq!(engine.execute_allow_fault(), VMState::HALT);
    assert_eq!(engine.logs().len(), 1);
    assert_eq!(engine.logs()[0].message, "hello");
}

#[test]
fn execution_engine_limits_facade_is_removed() {
    let workspace = workspace_root();
    let limits_path = workspace.join("neo-core/src/neo_vm/execution_engine_limits.rs");
    let vm_module = read_source(workspace.join("neo-vm/src/lib.rs"));
    let engine_module = read_source(workspace.join("neo-vm/src/execution_engine/mod.rs"));
    let limits = ExecutionEngineLimits::default();

    assert!(
        !limits_path.exists()
            && !vm_module.contains("pub mod execution_engine_limits")
            && !vm_module.contains("pub use execution_engine_limits::ExecutionEngineLimits"),
        "neo-core should not keep a local ExecutionEngineLimits facade"
    );
    assert!(
        engine_module.contains("use crate::{ExecutionEngineLimits, VmState as VMState};"),
        "local execution engine internals should import ExecutionEngineLimits directly \
         from the neo-vm crate root"
    );
    assert_eq!(
        limits.max_stack_size,
        neo_vm::DEFAULT_MAX_STACK_DEPTH as u32,
        "ExecutionEngineLimits should use neo-vm-rs for the default stack depth"
    );
    assert_eq!(
        limits.max_invocation_stack_size,
        neo_vm::DEFAULT_MAX_INVOCATION_DEPTH as u32,
        "ExecutionEngineLimits should use neo-vm-rs for the default invocation depth"
    );
    // C# neo-vm v3.9.0 ExecutionEngineLimits: MaxItemSize = ushort.MaxValue * 2.
    assert_eq!(
        limits.max_item_size,
        u16::MAX as u32 * 2,
        "ExecutionEngineLimits must keep the 131070-byte item-size limit"
    );
    // C#: MaxComparableSize = 65536, i.e. u16::MAX + 1.
    assert_eq!(limits.max_comparable_size, u16::MAX as u32 + 1);
    assert_eq!(limits.max_shift, 256);
    assert_eq!(limits.max_try_nesting_depth, 16);
    assert!(limits.catch_engine_exceptions);
}

#[test]
fn exception_handling_facades_are_removed() {
    let workspace = workspace_root();
    let context_path = workspace.join("neo-core/src/neo_vm/exception_handling_context.rs");
    let state_path = workspace.join("neo-core/src/neo_vm/exception_handling_state.rs");
    let vm_module = read_source(workspace.join("neo-vm/src/lib.rs"));
    let execution_context = read_source(workspace.join("neo-vm/src/execution_context/context.rs"));
    // context.rs was split into sibling modules (its inline tests now live in
    // context/tests.rs); the ExceptionHandlingState import is function-local
    // inside test_try_stack, so it is asserted against the tests file.
    let execution_context_tests =
        read_source(workspace.join("neo-vm/src/execution_context/context/tests.rs"));
    let exception_runtime = read_source(workspace.join("neo-vm/src/execution_engine/exception.rs"));
    let mut context = ExceptionHandlingContext::new(-1, 42);

    assert!(
        !context_path.exists()
            && !state_path.exists()
            && !vm_module.contains("pub mod exception_handling_context")
            && !vm_module.contains("pub mod exception_handling_state"),
        "neo-rs should not keep local exception handling facade modules; the \
         ExceptionHandlingContext/State types are owned by the neo-vm crate"
    );
    assert!(
        execution_context.contains("use crate::ExceptionHandlingContext;")
            && execution_context_tests.contains("use crate::ExceptionHandlingState;")
            && exception_runtime.contains("use crate::ExceptionHandlingContext;")
            && exception_runtime.contains("use crate::ExceptionHandlingState;"),
        "local runtime should import exception frame types directly from the \
         neo-vm crate root"
    );

    assert_eq!(context.catch_pointer(), -1);
    assert_eq!(context.finally_pointer(), 42);
    assert_eq!(context.state(), ExceptionHandlingState::Try);
    context.set_state(ExceptionHandlingState::Finally);
    assert!(context.is_in_exception());
}

#[test]
fn neo_core_does_not_reexport_opcode_through_vm_facade() {
    let workspace = workspace_root();
    let vm_module = read_source(workspace.join("neo-vm/src/lib.rs"));

    assert!(
        !vm_module.contains("pub use neo_vm::OpCode;"),
        "neo_core::neo_vm should not keep an OpCode facade; callers should import \
         neo_vm::OpCode directly"
    );
    assert!(
        !vm_module.contains("pub use op_code::OpCode;"),
        "neo_core::neo_vm should not route OpCode through a compatibility module"
    );
    assert!(
        !vm_module.contains("pub mod op_code;"),
        "neo_core::neo_vm should not expose a compatibility op_code module"
    );
    assert!(
        !workspace.join("neo-core/src/neo_vm/op_code").exists(),
        "neo-core/src/neo_vm/op_code should be deleted once OpCode comes from neo-vm-rs"
    );
}

#[test]
fn native_contract_static_syscall_hash_uses_neo_vm_rs_directly() {
    let workspace = workspace_root();
    let native_contract =
        read_source(workspace.join("neo-smart-contract/src/application_engine/native_contract.rs"));

    assert!(
        native_contract.contains("neo_vm::interop_hash(\"System.Contract.CallNative\")"),
        "static native contract syscall hashing should call neo_vm::interop_hash directly"
    );
    assert!(
        !native_contract.contains("ScriptBuilder::hash_syscall(\"System.Contract.CallNative\")"),
        "static native contract syscall hashing should not route through ScriptBuilder validation"
    );
}

#[test]
fn interop_service_hashes_syscalls_with_neo_vm_rs_directly() {
    let workspace = workspace_root();
    let interop_service = read_source(workspace.join("neo-vm/src/interop_service.rs"));

    assert!(
        interop_service.contains("crate::interop_hash(")
            || interop_service.contains("neo_vm::interop_hash"),
        "InteropService should compute syscall hashes with the crate's interop_hash directly"
    );
    assert!(
        !interop_service.contains("use crate::script_builder::ScriptBuilder")
            && !interop_service.contains("ScriptBuilder::hash_syscall"),
        "InteropService should not depend on script construction just to hash syscalls"
    );
}

#[test]
fn smart_contract_helper_hashes_syscalls_with_neo_vm_rs_directly() {
    let workspace = workspace_root();
    let helper = read_source(workspace.join("neo-smart-contract/src/helper.rs"));

    assert!(
        helper.contains("neo_vm::interop_hash(name).to_le_bytes()"),
        "smart_contract::Helper should use neo-vm-rs interop_hash for syscall IDs"
    );
    assert!(
        !helper.contains("Crypto::sha256(name.as_bytes())"),
        "smart_contract::Helper should not duplicate syscall hash derivation locally"
    );
}

#[test]
fn interop_descriptor_hashes_syscalls_with_neo_vm_rs_directly() {
    let workspace = workspace_root();
    let descriptor = read_source(workspace.join("neo-smart-contract/src/interop_descriptor.rs"));

    assert!(
        descriptor.contains("neo_vm::interop_hash(&self.name)"),
        "InteropDescriptor should use neo-vm-rs interop_hash for service hashes"
    );
    assert!(
        !descriptor.contains("Crypto::sha256(self.name.as_bytes())"),
        "InteropDescriptor should not duplicate syscall hash derivation locally"
    );
}

#[test]
fn script_builder_reuses_neo_vm_rs_integer_encoding_for_i64_pushes() {
    let workspace = workspace_root();
    // The real ScriptBuilder implementation lives in the neo-vm crate;
    // The core root exports the authoritative module without a forwarding file.
    let script_builder = read_source(workspace.join("neo-vm/src/script_builder.rs"));

    assert!(
        script_builder.matches("crate::encode_integer").count() >= 2,
        "ScriptBuilder should reuse the crate's integer encoding for direct i64 pushes \
         and for i64-sized BigInt pushes"
    );
    assert!(
        !script_builder.contains("let buf = value.to_le_bytes();"),
        "ScriptBuilder::emit_push_int should not duplicate neo-vm-rs integer encoding"
    );
    assert!(
        !script_builder.contains("let mut bytes = value.to_signed_bytes_le();"),
        "ScriptBuilder::emit_push_bigint should not duplicate integer encoding for \
         values that fit in i64"
    );
}

#[test]
fn script_builder_emits_opcode_bytes_via_neo_vm_rs_opcode_metadata() {
    let workspace = workspace_root();
    let script_builder = read_source(workspace.join("neo-vm/src/script_builder.rs"));

    assert!(
        script_builder.contains("op.byte()"),
        "ScriptBuilder's central opcode emitter should use OpCode::byte()"
    );
    assert!(
        !script_builder.contains("self.script.push(op as u8)"),
        "ScriptBuilder should not hand-cast OpCode in its central emitter"
    );
}

#[test]
fn script_builder_derives_opcode_bytes_from_neo_vm_rs_metadata() {
    let workspace = workspace_root();
    let script_builder = read_source(workspace.join("neo-vm/src/script_builder.rs"));

    assert!(
        script_builder.contains("OpCode::PUSH0.byte()"),
        "ScriptBuilder should derive small-integer PUSH opcodes from \
         OpCode::byte() metadata"
    );
    for cast in [
        "OpCode::PUSH0 as u8",
        "OpCode::JMP as u8",
        "OpCode::JMPLE_L as u8",
        "let opcode_value = opcode as u8",
    ] {
        assert!(
            !script_builder.contains(cast),
            "ScriptBuilder should use OpCode byte metadata instead of {cast}"
        );
    }
}

#[test]
fn vm_dispatch_uses_neo_vm_rs_opcode_byte_metadata() {
    let workspace = workspace_root();
    let jump_table = read_source(workspace.join("neo-vm/src/jump_table/mod.rs"));
    let execution = read_source(workspace.join("neo-vm/src/execution_engine/execution.rs"));

    assert!(
        jump_table.contains("usize::from(opcode.byte())"),
        "JumpTable should index handlers through neo-vm-rs OpCode::byte() metadata"
    );
    assert!(
        !jump_table.contains("opcode as usize"),
        "JumpTable should not rely on local enum representation casts for handler indexing"
    );
    assert!(
        execution.contains("opcode.byte()") && !execution.contains("opcode as u8"),
        "ExecutionEngine dispatch should pass the neo-vm-rs opcode byte directly"
    );
}

#[test]
fn script_builder_emit_syscall_hashes_with_neo_vm_rs_directly() {
    let workspace = workspace_root();
    let script_builder = read_source(workspace.join("neo-vm/src/script_builder.rs"));

    assert!(
        script_builder.contains("crate::interop_hash(api)")
            || script_builder.contains("neo_vm::interop_hash(api)"),
        "ScriptBuilder::emit_syscall should hash with the crate's interop_hash directly"
    );
    assert!(
        !script_builder.contains("pub fn hash_syscall")
            && !script_builder.contains("Self::hash_syscall")
            && !script_builder.contains("ScriptBuilder::hash_syscall"),
        "ScriptBuilder should not expose a redundant syscall-hash wrapper; callers can \
         use neo_vm::interop_hash directly"
    );
}

#[test]
fn witness_rules_project_through_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    // The witness-rule stack projection is owned by neo-vm: it sits above neo-codec
    // (which owns `WitnessCondition` / `WitnessRule`) and owns `StackValue` /
    // `StackItem`, so the projection stays globally unique there and neo-codec stays
    // free of a VM dependency. neo-smart-contract keeps only a re-export shim;
    // guard both sides so the projection stays StackValue-first and single-owner.
    let canonical = read_source(workspace.join("neo-vm/src/stack_projection.rs"));
    let shim =
        read_source(workspace.join("neo-smart-contract/src/protocol_projection/witness_rule.rs"));

    assert!(
        canonical.contains("use crate::{StackItem, StackValue};")
            || canonical.contains("use crate::{StackValue, StackItem};"),
        "the canonical projection should reach StackValue from its own crate root"
    );
    assert!(
        canonical.contains("fn to_stack_value(&self) -> StackValue"),
        "WitnessCondition and WitnessRule should both expose direct StackValue projections"
    );
    assert!(
        canonical.contains("stack_value_to_item(self.to_stack_value())")
            || canonical.contains("StackItem::try_from(self.to_stack_value())"),
        "the stack-item adapters should project through StackValue first"
    );
    for required in [
        "pub fn witness_condition_to_stack_value(condition: &WitnessCondition) -> StackValue",
        "pub fn witness_rule_to_stack_value(rule: &WitnessRule) -> StackValue",
        "condition.condition_type().to_byte()",
        "items.push(StackValue::Boolean(*value))",
        "items.push(witness_condition_to_stack_value(condition))",
        ".map(witness_condition_to_stack_value)",
        "StackValue::ByteString(hash.to_bytes())",
        "StackValue::ByteString(group.clone())",
        "StackValue::Integer(i64::from(rule.action.to_byte()))",
        "witness_condition_to_stack_value(&rule.condition)",
    ] {
        assert!(
            canonical.contains(required),
            "missing recursive rule projection in neo-vm: {required}"
        );
    }
    for local_builder in [
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_bool",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !canonical.contains(local_builder),
            "witness rules should not hand-build stack-item shapes with {local_builder}; \
             build neo_vm::StackValue first"
        );
    }

    // The smart-contract side must stay a pure re-export: a second copy of the
    // projection is exactly the cross-crate duplication this guard forbids.
    assert!(
        shim.contains("pub use neo_vm::{"),
        "neo-smart-contract should re-export the neo-vm projections"
    );
    for duplicated in [
        "fn to_stack_value(&self) -> StackValue",
        "fn witness_condition_to_stack_value(",
        "fn witness_rule_to_stack_value(",
        "StackValue::Boolean(",
        "StackValue::ByteString(",
    ] {
        assert!(
            !shim.contains(duplicated),
            "neo-smart-contract must not re-implement the projection ({duplicated}); it \
             only re-exports the neo-vm owner"
        );
    }

    // The protocol model itself is owned by `neo-primitives`; `neo-codec` keeps only
    // the binary codec. Guard the split so the model is not duplicated back into
    // the I/O crate.
    let model = read_source(workspace.join("neo-primitives/src/witness_rule.rs"));
    let codec = read_source(workspace.join("neo-codec/src/witness_rule/mod.rs"));
    for required in [
        "pub enum WitnessCondition",
        "pub struct WitnessRule",
        "pub const MAX_SUBITEMS: usize = 16;",
        "pub const MAX_NESTING_DEPTH: usize = 3;",
        "pub fn is_valid(&self, max_depth: usize) -> bool",
        "pub fn from_json_with_depth(json: &Value, max_depth: usize) -> Result<Self, String>",
    ] {
        assert!(
            model.contains(required),
            "neo-primitives should own the witness-rule protocol model: {required}"
        );
    }
    for forbidden in [
        "pub enum WitnessCondition",
        "pub struct WitnessRule ",
        "pub fn from_json",
    ] {
        assert!(
            !codec.contains(forbidden),
            "neo-codec must keep only the witness-rule codec, not the model ({forbidden})"
        );
    }
    assert!(
        codec.contains(
            "pub use neo_primitives::{WitnessCondition, WitnessRule, WitnessRuleAction};"
        ) || codec
            .contains("pub use neo_primitives::witness_rule::{WitnessCondition, WitnessRule}"),
        "neo-codec should re-export the neo-primitives witness-rule model"
    );
}

#[test]
fn contract_parameter_definition_projection_uses_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let parameter_definition = fs::read_to_string(
        workspace.join("neo-smart-contract/src/manifest/contract_parameter_definition.rs"),
    )
    .unwrap();

    assert!(
        parameter_definition.contains("use neo_vm::StackValue;"),
        "ContractParameterDefinition should import neo_vm::StackValue directly for \
         its manifest data projection"
    );
    assert!(
        parameter_definition.contains("pub fn to_stack_value(&self) -> StackValue"),
        "ContractParameterDefinition should expose a direct StackValue projection"
    );
    assert!(
        parameter_definition.contains(
            "pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<(), CoreError>"
        ),
        "ContractParameterDefinition should parse direct StackValue inputs before adapting \
         local StackItem"
    );
    assert!(
        parameter_definition.contains("impl_interoperable!("),
        "ContractParameterDefinition should bridge Interoperable through the shared \
         impl_interoperable! adapter instead of hand-writing the StackValue hop"
    );
    assert_shared_interoperable_adapter(&workspace);
    for local_builder in [
        "StackItem::from_struct",
        "StackItem::from_int",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !parameter_definition.contains(local_builder),
            "ContractParameterDefinition should not hand-build stack-item shapes with \
             {local_builder}; build neo_vm::StackValue first"
        );
    }
}

#[test]
fn wild_card_container_projection_uses_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let wild_card_container = fs::read_to_string(
        workspace.join("neo-smart-contract/src/manifest/wild_card_container.rs"),
    )
    .unwrap();

    assert!(
        wild_card_container.contains("use neo_vm::StackValue;"),
        "WildCardContainer should import neo_vm::StackValue directly for \
         its manifest data projection"
    );
    assert!(
        wild_card_container.contains("pub fn to_stack_value(&self) -> StackValue"),
        "WildCardContainer<String> should expose a direct StackValue projection"
    );
    assert!(
        wild_card_container
            .contains("pub fn from_stack_value(stack_value: StackValue) -> Result<Self, String>"),
        "WildCardContainer<String> should parse direct StackValue inputs before adapting \
         local StackItem"
    );
    assert!(
        wild_card_container.contains("StackItem::try_from(self.to_stack_value())"),
        "WildCardContainer<String>::to_stack_item should adapt from the direct \
         neo-vm-rs StackValue projection"
    );
    assert!(
        wild_card_container.contains("StackValue::try_from(item.clone())"),
        "WildCardContainer<String>::from_stack_item should adapt into neo-vm-rs \
         StackValue before parsing"
    );
    for local_builder in ["StackItem::from_array", "StackItem::from_byte_string"] {
        assert!(
            !wild_card_container.contains(local_builder),
            "WildCardContainer<String> should not hand-build stack-item shapes with \
             {local_builder}; build neo_vm::StackValue first"
        );
    }
}

#[test]
fn manifest_event_and_method_descriptors_project_through_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let event_descriptor = fs::read_to_string(
        workspace.join("neo-smart-contract/src/manifest/contract_event_descriptor.rs"),
    )
    .unwrap();
    let method_descriptor = fs::read_to_string(
        workspace.join("neo-smart-contract/src/manifest/contract_method_descriptor.rs"),
    )
    .unwrap();

    for (name, source) in [
        ("ContractEventDescriptor", event_descriptor.as_str()),
        ("ContractMethodDescriptor", method_descriptor.as_str()),
    ] {
        assert!(
            source.contains("use neo_vm::StackValue;"),
            "{name} should import neo_vm::StackValue directly for manifest projection"
        );
        assert!(
            source.contains("pub fn to_stack_value(&self) -> StackValue"),
            "{name} should expose a direct StackValue projection"
        );
        assert!(
            source
                .contains("pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<(), CoreError>"),
            "{name} should parse direct StackValue inputs before adapting local StackItem"
        );
        assert!(
            source.contains("impl_interoperable!("),
            "{name} should bridge Interoperable through the shared impl_interoperable! \
             adapter instead of hand-writing the StackValue hop"
        );
        for local_builder in [
            "StackItem::from_struct",
            "StackItem::from_array",
            "StackItem::from_int",
            "StackItem::from_bool",
            "StackItem::from_byte_string",
        ] {
            assert!(
                !source.contains(local_builder),
                "{name} should not hand-build stack-item shapes with {local_builder}; build \
                 neo_vm::StackValue first"
            );
        }
    }
    assert_shared_interoperable_adapter(&workspace);
}

#[test]
fn manifest_permissions_project_through_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let permission_descriptor = fs::read_to_string(
        workspace.join("neo-smart-contract/src/manifest/contract_permission_descriptor.rs"),
    )
    .unwrap();
    let permission = fs::read_to_string(
        workspace.join("neo-smart-contract/src/manifest/contract_permission.rs"),
    )
    .unwrap();

    assert!(
        permission_descriptor.contains("use neo_vm::StackValue;"),
        "ContractPermissionDescriptor should import neo_vm::StackValue directly for \
         manifest projection"
    );
    assert!(
        permission_descriptor.contains("pub fn to_stack_value(&self) -> StackValue"),
        "ContractPermissionDescriptor should expose a direct StackValue projection"
    );
    assert!(
        permission_descriptor
            .contains("pub fn from_stack_value(stack_value: StackValue) -> Result<Self, String>"),
        "ContractPermissionDescriptor should parse direct StackValue inputs before adapting \
         local StackItem"
    );
    assert!(
        permission_descriptor.contains("StackItem::try_from(self.to_stack_value())"),
        "ContractPermissionDescriptor::to_stack_item should adapt from direct StackValue"
    );
    assert!(
        permission_descriptor.contains("StackValue::try_from(item.clone())"),
        "ContractPermissionDescriptor::from_stack_item should adapt into StackValue first"
    );
    for local_builder in ["StackItem::null", "StackItem::from_byte_string"] {
        assert!(
            !permission_descriptor.contains(local_builder),
            "ContractPermissionDescriptor should not hand-build stack-item shapes with \
             {local_builder}; build neo_vm::StackValue first"
        );
    }

    assert!(
        permission.contains("use neo_vm::StackValue;"),
        "ContractPermission should import neo_vm::StackValue directly for manifest projection"
    );
    assert!(
        permission.contains("pub fn to_stack_value(&self) -> StackValue"),
        "ContractPermission should expose a direct StackValue projection"
    );
    assert!(
        permission.contains(
            "pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<(), CoreError>"
        ),
        "ContractPermission should parse direct StackValue inputs before adapting local StackItem"
    );
    assert!(
        permission.contains("impl_interoperable!("),
        "ContractPermission should bridge Interoperable through the shared \
         impl_interoperable! adapter instead of hand-writing the StackValue hop"
    );
    assert!(
        !permission.contains("StackItem::from_struct"),
        "ContractPermission should not hand-build StackItem structs; build neo_vm::StackValue first"
    );
    assert_shared_interoperable_adapter(&workspace);
}
