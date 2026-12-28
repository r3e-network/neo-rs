#[allow(unused_imports)]
use super::common::*;

#[test]
fn script_builder_uses_authoritative_vm_errors_without_a_core_adapter() {
    let workspace = workspace_root();
    let script_builder = read_source(workspace.join("neo-vm/src/script_builder.rs"));
    assert!(!workspace.join("neo-core/src/script_builder.rs").exists());
    assert!(script_builder.contains("use crate::error::{VmError, VmResult};"));
    assert!(
        !script_builder.contains("crate::neo_vm::error") && !script_builder.contains("neo_core")
    );
    let mut builder = ScriptBuilder::new();
    let result: neo_vm::VmResult<&mut ScriptBuilder> =
        builder.emit_push_stack_value(&StackValue::Null);
    result.unwrap();
}

#[test]
fn contract_management_uses_direct_script_validation_for_nef_abi_checks() {
    let workspace = workspace_root();
    for relative in [
        "neo-execution/src/native/contract_management/deploy.rs",
        "neo-execution/src/native/contract_management/update.rs",
        "neo-execution/src/native/contract_management/validation.rs",
    ] {
        let source = fs::read_to_string(workspace.join(relative)).unwrap();
        assert!(
            source.contains("script_validation"),
            "{relative} should validate NEF scripts and ABI offsets through the direct \
             neo-vm-rs script validator"
        );
        assert!(
            !source.contains("use crate::neo_vm::Script")
                && !source.contains("Script::new(")
                && !source.contains("script: &Script"),
            "{relative} should not depend on local neo_vm::Script for deploy/update \
             bytecode validation"
        );
    }
}

#[test]
fn neo_vm_module_docs_do_not_claim_local_canonical_opcode_semantics() {
    let workspace = workspace_root();
    let module_docs = read_source(workspace.join("neo-vm/src/lib.rs"));

    for forbidden in [
        "Complete Opcode Support",
        "Opcode implementations and dispatch",
        "contains implementations for all VM opcodes",
    ] {
        assert!(
            !module_docs.contains(forbidden),
            "neo-core::neo_vm docs must not imply local canonical NeoVM semantics: {forbidden}"
        );
    }

    assert!(
        module_docs.contains("self-contained") && module_docs.contains("opcode metadata"),
        "the neo-vm crate docs should state that it is the self-contained canonical \
         home of opcode metadata and ABI-level semantics"
    );
}

#[test]
fn newbuffer_reuses_neo_vm_rs_collection_semantics() {
    let workspace = workspace_root();
    let splice = read_source(workspace.join("neo-vm/src/jump_table/splice.rs"));

    assert!(
        splice.contains("max_item_size")
            && splice.contains("NEWBUFFER: buffer size exceeds limit")
            && splice.contains("engine.collect_op_length(length)"),
        "NEWBUFFER should enforce max_item_size bounds and v3.11.2+ length accounting directly on StackItem"
    );
    assert!(
        !splice.contains("StackValue::Buffer"),
        "NEWBUFFER should construct StackItem::Buffer directly without an intermediate StackValue allocation"
    );
}

#[test]
fn array_and_struct_constructors_reuse_neo_vm_rs_collection_semantics() {
    let workspace = workspace_root();
    let compound = read_compound_module(&workspace);

    assert!(
        compound.contains("crate::semantics::collections::new_array("),
        "NEWARRAY should reuse neo-vm-rs collection semantics instead of rebuilding \
         null-filled Array values locally"
    );
    assert!(
        compound.contains("crate::semantics::collections::new_array_t"),
        "NEWARRAY_T should reuse neo-vm-rs typed-array default semantics"
    );
    assert!(
        compound.contains("crate::semantics::collections::new_struct"),
        "NEWSTRUCT should reuse neo-vm-rs collection semantics instead of rebuilding \
         null-filled Struct values locally"
    );
    assert!(
        !compound.contains("new_array_default_value_for_type_tag"),
        "NEWARRAY_T should not duplicate neo-vm-rs default-value selection locally"
    );
    assert!(
        !compound.contains("items.push(StackItem::Null)"),
        "array and struct constructors should not hand-roll null-fill loops"
    );
}

#[test]
fn newmap_reuses_neo_vm_rs_map_semantics() {
    let workspace = workspace_root();
    let compound = read_compound_module(&workspace);

    assert!(
        compound.contains("crate::semantics::collections::pack_map(Vec::new())"),
        "NEWMAP should reuse neo-vm-rs empty-map semantics instead of constructing the \
         map directly in the opcode handler"
    );
    assert!(
        !compound.contains(
            "let map = Map::new(BTreeMap::new(), Some(context.reference_counter().clone()))?;"
        ),
        "NEWMAP should not hand-roll empty map construction"
    );
}

#[test]
fn stack_item_byte_conversion_reuses_neo_vm_rs_stack_value_rules() {
    let workspace = workspace_root();
    let stack_item = read_source(workspace.join("neo-vm/src/stack_item/item.rs"));

    assert!(
        stack_item.contains("to_byte_string_bytes()"),
        "StackItem byte conversion should reuse neo-vm-rs StackValue byte-string rules"
    );
    assert!(
        !stack_item.contains("fn normalize_bigint_bytes"),
        "StackItem should not keep a local BigInt byte normalization helper"
    );
    assert!(
        !stack_item.contains("Self::Boolean(b) => Ok(vec![u8::from(*b)])"),
        "StackItem::as_bytes should not duplicate primitive byte conversion locally"
    );
    assert!(
        !stack_item.contains("Self::Boolean(b) => Ok(vec![u8::from(b)])"),
        "StackItem::into_bytes should not duplicate primitive byte conversion locally"
    );
}

#[test]
fn stack_item_primitive_truthiness_reuses_neo_vm_rs_rules() {
    let workspace = workspace_root();
    let stack_item = read_source(workspace.join("neo-vm/src/stack_item/item.rs"));
    let as_bool_start = stack_item
        .find("pub fn as_bool(&self)")
        .expect("StackItem::as_bool should exist");
    let as_bool_tail = &stack_item[as_bool_start..];
    let as_bool_end = as_bool_tail
        .find("pub fn as_int(&self)")
        .expect("StackItem::as_int should follow StackItem::as_bool");
    let as_bool_fn = &as_bool_tail[..as_bool_end];

    assert!(
        as_bool_fn.contains("crate::semantics::comparison::boolean_i128_value"),
        "StackItem small integer truthiness should reuse shared neo-vm comparison semantics without allocating"
    );
    assert!(
        as_bool_fn.contains("crate::semantics::comparison::boolean_bigint_value"),
        "StackItem large integer truthiness should reuse shared neo-vm comparison semantics without allocating"
    );
    assert!(
        as_bool_fn.contains("crate::semantics::comparison::boolean_bytes_value"),
        "StackItem ByteString truthiness should reuse shared neo-vm comparison semantics without allocating"
    );
    assert!(
        !as_bool_fn.contains("StackValue::ByteString"),
        "StackItem::as_bool should not clone ByteString into a temporary StackValue on the hot path"
    );
    assert!(
        !as_bool_fn.contains("Self::Integer(i) => Ok(!i.is_zero())"),
        "StackItem::as_bool should not keep local integer truthiness"
    );
    assert!(
        !as_bool_fn.contains("Ok(b.iter().any(|&byte| byte != 0))"),
        "StackItem::as_bool should not keep local ByteString truthiness after the max-size guard"
    );
}

#[test]
fn stack_item_convert_to_byte_targets_reuses_neo_vm_rs_conversion_semantics() {
    let workspace = workspace_root();
    let stack_item = read_source(workspace.join("neo-vm/src/stack_item/item.rs"));

    assert!(
        stack_item.contains("crate::semantics::conversion::boolean_to_byte"),
        "StackItem::convert_to should reuse neo-vm-rs conversion semantics for primitive \
         ByteString/Buffer targets without allocating intermediate StackValues"
    );
    assert!(
        stack_item.contains("target_type @ (StackItemType::ByteString | StackItemType::Buffer)"),
        "StackItem::convert_to should restrict neo-vm-rs byte-target conversion reuse to \
         ByteString/Buffer targets"
    );
    assert!(
        !stack_item.contains("StackItemType::ByteString => Ok(Self::ByteString(self.as_bytes()?))"),
        "StackItem::convert_to should not keep a broad local ByteString conversion branch"
    );
    assert!(
        !stack_item.contains(
            "StackItemType::Buffer => Ok(Self::Buffer(BufferItem::new(self.as_bytes()?)))"
        ),
        "StackItem::convert_to should not keep a broad local Buffer conversion branch"
    );
}

#[test]
fn stack_item_convert_to_boolean_reuses_neo_vm_rs_for_safe_sources_only() {
    let workspace = workspace_root();
    let stack_item = read_source(workspace.join("neo-vm/src/stack_item/item.rs"));

    assert!(
        stack_item.contains("target_type @ StackItemType::Boolean"),
        "StackItem::convert_to should route safe Boolean conversions through neo-vm-rs \
         conversion semantics"
    );
    assert!(
        stack_item.contains("Cannot convert ByteString to Boolean"),
        "StackItem::convert_to(Boolean) must keep the local over-sized ByteString guard \
         before delegating to neo-vm-rs"
    );
    assert!(
        stack_item.contains("StackItemType::Boolean => Ok(Self::Boolean(self.as_bool()?))"),
        "StackItem::convert_to(Boolean) must keep the local fallback for Buffer and \
         compound truthiness, whose semantics differ from neo-vm-rs"
    );
}

#[test]
fn size_primitive_lengths_reuse_neo_vm_rs_byte_string_rules() {
    let workspace = workspace_root();
    let compound = read_compound_module(&workspace);

    assert!(
        compound.contains("crate::semantics::collections::primitive_integer_byte_len")
            && compound.contains("crate::semantics::collections::primitive_boolean_byte_len"),
        "SIZE for primitive Integer/Boolean values should reuse neo-vm-rs collection \
         semantics without allocating intermediate StackValues"
    );
    assert!(
        !compound.contains("minimal two's-complement encoded byte count"),
        "SIZE should not keep a local integer byte-count implementation"
    );
    assert!(
        !compound.contains("bi.to_signed_bytes_le()"),
        "SIZE should not duplicate BigInt byte encoding locally"
    );
}

#[test]
fn boolean_numeric_opcodes_reuse_neo_vm_rs_comparison_semantics() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    assert!(
        numeric.contains("comparison::not_value(&value)"),
        "NOT should reuse neo-vm-rs strict boolean comparison semantics through StackValue"
    );
    assert!(
        numeric.contains("comparison::bool_and(left, right)"),
        "BOOLAND should reuse neo-vm-rs boolean comparison semantics after local truthiness conversion"
    );
    assert!(
        numeric.contains("comparison::bool_or(left, right)"),
        "BOOLOR should reuse neo-vm-rs boolean comparison semantics after local truthiness conversion"
    );
    assert!(
        !numeric.contains("StackItem::from_bool(!x)"),
        "NOT should not keep a local boolean negation rule"
    );
    assert!(
        !numeric.contains("StackItem::from_bool(a && b)"),
        "BOOLAND should not keep a local boolean conjunction rule"
    );
    assert!(
        !numeric.contains("StackItem::from_bool(a || b)"),
        "BOOLOR should not keep a local boolean disjunction rule"
    );
}

#[test]
fn nz_reuses_neo_vm_rs_truthiness_semantics() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    assert!(
        numeric.contains("comparison::nz_value(&value)"),
        "NZ should reuse neo-vm-rs numeric nonzero semantics through StackValue"
    );
    assert!(
        numeric.contains("let value = value_from_stack_item(item)?;"),
        "NZ should adapt the local stack item into a neo-vm-rs StackValue before evaluation"
    );
    assert!(
        !numeric.contains("StackItem::from_bool(!value.is_zero())"),
        "NZ should not keep a local nonzero predicate"
    );
}

#[test]
fn sign_reuses_neo_vm_rs_i64_semantics_with_bigint_fallback() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    assert!(
        numeric.contains("arithmetic::sign_value"),
        "SIGN should reuse neo-vm-rs StackValue arithmetic sign semantics"
    );
    assert!(
        numeric.contains("fn unary_numeric("),
        "SIGN should adapt local VM values in the shared StackValue unary adapter"
    );
    assert_shared_stack_value_bridge(&workspace);
    assert!(
        !numeric.contains("value.sign()"),
        "SIGN should not keep a local BigInt sign fallback after neo-vm-rs owns BigInt \
         StackValue semantics"
    );

    assert_eq!(execute_sign(BigInt::from(i64::MIN)), BigInt::from(-1));
    assert_eq!(execute_sign(BigInt::from(0)), BigInt::from(0));
    assert_eq!(execute_sign(BigInt::from(i64::MAX)), BigInt::from(1));
    let wide_positive: BigInt = BigInt::from(1u128) << 100usize;
    let wide_negative = -wide_positive.clone();
    assert_eq!(execute_sign(wide_positive), BigInt::from(1));
    assert_eq!(execute_sign(wide_negative), BigInt::from(-1));
}

#[test]
fn sqrt_reuses_neo_vm_rs_i64_semantics_with_bigint_fallback() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    assert!(
        numeric.contains("unary_numeric(engine, arithmetic::sqrt_value)"),
        "SQRT should reuse neo-vm-rs StackValue arithmetic sqrt semantics"
    );
    assert!(
        numeric.contains("fn unary_numeric("),
        "SQRT should adapt local VM values in the shared StackValue unary adapter"
    );
    assert_shared_stack_value_bridge(&workspace);
    assert!(
        !numeric.contains("value.is_negative()"),
        "SQRT should not keep a local negative-value guard after neo-vm-rs owns the rule"
    );
    assert!(
        !numeric.contains("integer_sqrt(&value)"),
        "SQRT should not keep a local BigInt fallback after neo-vm-rs owns BigInt \
         StackValue semantics"
    );

    assert_eq!(
        execute_unary_int(OpCode::SQRT, BigInt::from(144)),
        BigInt::from(12)
    );

    let wide_root: BigInt = BigInt::from(1u128) << 100usize;
    let wide_square = &wide_root * &wide_root;
    assert_eq!(execute_unary_int(OpCode::SQRT, wide_square), wide_root);
}

#[test]
fn checked_unary_arithmetic_reuses_neo_vm_rs_i64_semantics_with_bigint_fallback() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    for helper in ["inc_value", "dec_value", "negate_value", "abs_value"] {
        assert!(
            numeric.contains("inline_unary_i128(")
                && numeric.contains(&format!("arithmetic::{helper}")),
            "checked unary arithmetic should reuse neo-vm-rs StackValue helper {helper}"
        );
    }
    assert!(
        numeric.contains("let result = fallback_op(value)"),
        "checked unary arithmetic must delegate i128 overflow to neo-vm-rs arithmetic helpers"
    );
    assert!(
        !numeric.contains("check_bigint_size(&result)?"),
        "checked unary arithmetic should not keep local BigInt fallback sizing after \
         neo-vm-rs owns StackValue integer result sizing"
    );

    assert_eq!(
        execute_unary_int(OpCode::INC, BigInt::from(41)),
        BigInt::from(42)
    );
    assert_eq!(
        execute_unary_int(OpCode::DEC, BigInt::from(41)),
        BigInt::from(40)
    );
    assert_eq!(
        execute_unary_int(OpCode::NEGATE, BigInt::from(41)),
        BigInt::from(-41)
    );
    assert_eq!(
        execute_unary_int(OpCode::ABS, BigInt::from(-41)),
        BigInt::from(41)
    );

    assert_eq!(
        execute_unary_int(OpCode::INC, BigInt::from(i64::MAX)),
        BigInt::from(i64::MAX) + 1
    );
    assert_eq!(
        execute_unary_int(OpCode::DEC, BigInt::from(i64::MIN)),
        BigInt::from(i64::MIN) - 1
    );
    assert_eq!(
        execute_unary_int(OpCode::NEGATE, BigInt::from(i64::MIN)),
        -(BigInt::from(i64::MIN))
    );
    assert_eq!(
        execute_unary_int(OpCode::ABS, BigInt::from(i64::MIN)),
        -(BigInt::from(i64::MIN))
    );

    let wide: BigInt = BigInt::from(1u128) << 100usize;
    assert_eq!(
        execute_unary_int(OpCode::INC, wide.clone()),
        wide.clone() + 1
    );
    assert_eq!(
        execute_unary_int(OpCode::DEC, wide.clone()),
        wide.clone() - 1
    );
    assert_eq!(
        execute_unary_int(OpCode::NEGATE, wide.clone()),
        -wide.clone()
    );
    assert_eq!(execute_unary_int(OpCode::ABS, -wide.clone()), wide);
}

#[test]
fn checked_binary_arithmetic_reuses_neo_vm_rs_i64_semantics_with_bigint_fallback() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    for helper in [
        "add_values",
        "sub_values",
        "mul_values",
        "div_values",
        "modulo_values",
    ] {
        assert!(
            numeric.contains("inline_binary_i128(")
                && numeric.contains(&format!("arithmetic::{helper}")),
            "checked binary arithmetic should reuse neo-vm-rs StackValue helper {helper}"
        );
    }
    assert!(
        numeric.contains("let result = fallback_op(left, right)"),
        "checked binary arithmetic must delegate i128 overflow to neo-vm-rs arithmetic helpers"
    );
    assert!(
        !numeric.contains("check_bigint_size(&result)?"),
        "checked binary arithmetic should not keep local BigInt fallback sizing after \
         neo-vm-rs owns StackValue integer result sizing"
    );

    assert_eq!(
        execute_binary_int(OpCode::ADD, BigInt::from(20), BigInt::from(22)),
        BigInt::from(42)
    );
    assert_eq!(
        execute_binary_int(OpCode::SUB, BigInt::from(44), BigInt::from(2)),
        BigInt::from(42)
    );
    assert_eq!(
        execute_binary_int(OpCode::MUL, BigInt::from(6), BigInt::from(7)),
        BigInt::from(42)
    );
    assert_eq!(
        execute_binary_int(OpCode::DIV, BigInt::from(84), BigInt::from(2)),
        BigInt::from(42)
    );
    assert_eq!(
        execute_binary_int(OpCode::MOD, BigInt::from(85), BigInt::from(43)),
        BigInt::from(42)
    );

    assert_eq!(
        execute_binary_int(OpCode::ADD, BigInt::from(i64::MAX), BigInt::from(1)),
        BigInt::from(i64::MAX) + 1
    );
    assert_eq!(
        execute_binary_int(OpCode::SUB, BigInt::from(i64::MIN), BigInt::from(1)),
        BigInt::from(i64::MIN) - 1
    );
    assert_eq!(
        execute_binary_int(OpCode::MUL, BigInt::from(i64::MAX), BigInt::from(2)),
        BigInt::from(i64::MAX) * 2
    );
    assert_eq!(
        execute_binary_int(OpCode::DIV, BigInt::from(i64::MIN), BigInt::from(-1)),
        -(BigInt::from(i64::MIN))
    );
    assert_eq!(
        execute_binary_int(OpCode::MOD, BigInt::from(i64::MIN), BigInt::from(-1)),
        BigInt::from(0)
    );

    let wide: BigInt = BigInt::from(1u128) << 100usize;
    assert_eq!(
        execute_binary_int(OpCode::ADD, wide.clone(), BigInt::from(7)),
        wide.clone() + 7
    );
    assert_eq!(
        execute_binary_int(OpCode::SUB, wide.clone(), BigInt::from(7)),
        wide.clone() - 7
    );
    assert_eq!(
        execute_binary_int(OpCode::MUL, wide.clone(), BigInt::from(7)),
        wide.clone() * 7
    );
    assert_eq!(
        execute_binary_int(OpCode::DIV, wide.clone(), BigInt::from(7)),
        wide.clone() / 7
    );
    assert_eq!(
        execute_binary_int(OpCode::MOD, wide.clone(), BigInt::from(7)),
        wide % 7
    );
}

#[test]
fn pow_and_modmul_reuse_neo_vm_rs_i64_semantics_with_bigint_fallback() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    for helper in ["pow_values", "modmul_values"] {
        assert!(
            numeric.contains(&format!("arithmetic::{helper}")),
            "POW/MODMUL should reuse neo-vm-rs StackValue helper {helper}"
        );
    }
    assert!(
        numeric.contains(".assert_shift(exponent_i32)"),
        "POW must keep the local execution-limit guard before delegating to neo-vm-rs"
    );
    assert!(
        !numeric.contains("a.pow(exponent_i32 as u32)") && !numeric.contains("(a * b) % modulus"),
        "POW/MODMUL should not keep local BigInt fallbacks after neo-vm-rs owns \
         StackValue integer semantics"
    );

    assert_eq!(
        execute_binary_int(OpCode::POW, BigInt::from(6), BigInt::from(2)),
        BigInt::from(36)
    );
    assert_eq!(
        execute_binary_int(OpCode::POW, BigInt::from(i64::MAX), BigInt::from(2)),
        BigInt::from(i64::MAX).pow(2)
    );

    assert_eq!(
        execute_ternary_int(
            OpCode::MODMUL,
            BigInt::from(6),
            BigInt::from(7),
            BigInt::from(100)
        ),
        BigInt::from(42)
    );

    let wide: BigInt = BigInt::from(1u128) << 100usize;
    assert_eq!(
        execute_binary_int(OpCode::POW, wide.clone(), BigInt::from(2)),
        wide.clone().pow(2)
    );
    assert_eq!(
        execute_ternary_int(
            OpCode::MODMUL,
            wide.clone(),
            BigInt::from(7),
            BigInt::from(97)
        ),
        (wide * 7) % 97
    );
}

#[test]
fn modpow_reuses_neo_vm_rs_i64_semantics_with_bigint_and_inverse_fallback() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    assert!(
        numeric.contains("ternary_numeric(engine, arithmetic::modpow_values)"),
        "MODPOW should reuse neo-vm-rs StackValue modular exponentiation semantics"
    );
    assert!(
        numeric.contains("fn ternary_numeric("),
        "MODPOW should delegate through the shared StackValue ternary adapter"
    );
    assert!(
        !numeric.contains("modulus.is_positive()"),
        "MODPOW should not keep local modulus sign handling after neo-vm-rs owns the rule"
    );
    assert!(
        !numeric.contains("mod_inverse(&base, &modulus)?") && !numeric.contains("base.modpow"),
        "MODPOW should not keep local modular-inverse or BigInt fallback logic"
    );

    assert_eq!(
        execute_ternary_int(
            OpCode::MODPOW,
            BigInt::from(4),
            BigInt::from(13),
            BigInt::from(497)
        ),
        BigInt::from(445)
    );

    let wide: BigInt = BigInt::from(1u128) << 100usize;
    assert_eq!(
        execute_ternary_int(
            OpCode::MODPOW,
            wide.clone(),
            BigInt::from(3),
            BigInt::from(97)
        ),
        wide.modpow(&BigInt::from(3), &BigInt::from(97))
    );

    assert_eq!(
        execute_ternary_int(
            OpCode::MODPOW,
            BigInt::from(3),
            BigInt::from(-1),
            BigInt::from(11)
        ),
        BigInt::from(4)
    );
}

#[test]
fn shift_opcodes_reuse_neo_vm_rs_i64_semantics_with_bigint_fallback() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    for helper in ["shl_value", "shr_value"] {
        // Both hardfork semantics route through the shared arithmetic
        // helpers: Gorgon (`shl_value`/`shr_value`) and pre-Gorgon
        // (`*_pre_gorgon`) selected per `zero_shift_converts_to_integer`.
        assert!(
            numeric.contains(&format!("arithmetic::{helper}"))
                && numeric.contains(&format!("arithmetic::{helper}_pre_gorgon")),
            "SHL/SHR should reuse the neo-vm-rs StackValue helpers for {helper} \
             across both hardfork semantics"
        );
    }
    assert!(
        numeric.contains(".assert_shift(shift_i32)"),
        "SHL/SHR should keep local execution-limit validation before delegating"
    );
    assert!(
        !numeric.contains("shift_i32 < 64"),
        "SHL/SHR should not keep the old i64-helper-specific shift range branch"
    );
    assert!(
        !numeric.contains("a << (shift_i32 as u32)")
            && !numeric.contains("a >> (shift_i32 as u32)"),
        "SHL/SHR should not keep local BigInt fallbacks after neo-vm-rs owns \
         StackValue integer semantics"
    );

    assert_eq!(
        execute_binary_int(OpCode::SHL, BigInt::from(21), BigInt::from(1)),
        BigInt::from(42)
    );
    assert_eq!(
        execute_binary_int(OpCode::SHR, BigInt::from(84), BigInt::from(1)),
        BigInt::from(42)
    );
    assert_eq!(
        execute_binary_int(OpCode::SHL, BigInt::from(i64::MAX), BigInt::from(1)),
        BigInt::from(i64::MAX) << 1u32
    );
    assert_eq!(
        execute_binary_int(OpCode::SHR, BigInt::from(-84), BigInt::from(1)),
        BigInt::from(-42)
    );

    let wide: BigInt = BigInt::from(1u128) << 100usize;
    assert_eq!(
        execute_binary_int(OpCode::SHL, wide.clone(), BigInt::from(1)),
        wide.clone() << 1u32
    );
    assert_eq!(
        execute_binary_int(OpCode::SHR, wide.clone(), BigInt::from(1)),
        wide >> 1u32
    );
}

#[test]
fn min_max_reuse_neo_vm_rs_i64_semantics_with_bigint_fallback() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    assert!(
        numeric
            .contains("inline_binary_i128(engine, |a, b| Some(a.min(b)), arithmetic::min_values)")
            && numeric.contains(
                "inline_binary_i128(engine, |a, b| Some(a.max(b)), arithmetic::max_values)"
            ),
        "MIN/MAX should delegate through the shared inline binary adapter"
    );
    assert_shared_stack_value_bridge(&workspace);
    assert!(
        !numeric.contains("if a < b { a } else { b }")
            && !numeric.contains("if a > b { a } else { b }"),
        "MIN/MAX should not keep local BigInt fallbacks after neo-vm-rs owns \
         StackValue integer semantics"
    );

    assert_eq!(
        execute_binary_int(OpCode::MIN, BigInt::from(i64::MIN), BigInt::from(7)),
        BigInt::from(i64::MIN)
    );
    assert_eq!(
        execute_binary_int(OpCode::MAX, BigInt::from(i64::MIN), BigInt::from(7)),
        BigInt::from(7)
    );

    let wide_positive: BigInt = BigInt::from(1u128) << 100usize;
    let wide_negative = -wide_positive.clone();
    assert_eq!(
        execute_binary_int(OpCode::MIN, wide_positive.clone(), BigInt::from(7)),
        BigInt::from(7)
    );
    assert_eq!(
        execute_binary_int(OpCode::MAX, wide_positive.clone(), BigInt::from(7)),
        wide_positive
    );
    assert_eq!(
        execute_binary_int(OpCode::MIN, wide_negative.clone(), BigInt::from(-7)),
        wide_negative
    );
    assert_eq!(
        execute_binary_int(
            OpCode::MAX,
            -(BigInt::from(1u128) << 100usize),
            BigInt::from(-7)
        ),
        BigInt::from(-7)
    );
}

#[test]
fn within_reuses_neo_vm_rs_i64_semantics_with_bigint_fallback() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    assert!(
        numeric.contains("arithmetic::within_values(value, lower, upper)"),
        "WITHIN should reuse neo-vm-rs StackValue range semantics"
    );
    assert!(
        numeric.contains("let value = value_from_stack_item(value_item)?;"),
        "WITHIN should adapt local VM values at the StackValue boundary"
    );
    assert!(
        !numeric.contains("a <= x && x < b"),
        "WITHIN should not keep a local BigInt fallback after neo-vm-rs owns \
         StackValue integer semantics"
    );

    assert!(execute_within(
        BigInt::from(5),
        BigInt::from(1),
        BigInt::from(10)
    ));
    assert!(!execute_within(
        BigInt::from(10),
        BigInt::from(1),
        BigInt::from(10)
    ));

    let wide_lower: BigInt = BigInt::from(1u128) << 100usize;
    let wide_value = wide_lower.clone() + BigInt::from(7);
    let wide_upper = wide_lower.clone() + BigInt::from(10);
    assert!(execute_within(
        wide_value.clone(),
        wide_lower.clone(),
        wide_upper.clone()
    ));
    assert!(!execute_within(wide_upper, wide_lower, wide_value));
}

#[test]
fn numeric_comparisons_reuse_neo_vm_rs_i64_semantics_with_bigint_fallback() {
    let workspace = workspace_root();
    let numeric = read_source(workspace.join("neo-vm/src/jump_table/numeric.rs"));

    for helper in [
        "less_than_values",
        "less_or_equal_values",
        "greater_than_values",
        "greater_or_equal_values",
        "num_equal_values",
        "num_not_equal_values",
    ] {
        assert!(
            numeric.contains(&format!("comparison::{helper}")),
            "numeric comparisons should reuse neo-vm-rs StackValue helper {helper}"
        );
    }
    assert!(
        numeric.contains("fn compare_with_null(")
            && numeric.contains("fn numeric_equality(")
            && numeric.contains("let left = value_from_stack_item(left)?;"),
        "numeric comparisons should preserve local null policy and otherwise adapt through \
         StackValue"
    );
    assert!(
        !numeric.contains("cmp(&a_int, &b_int)")
            && !numeric.contains("a_int == b_int")
            && !numeric.contains("a_int != b_int"),
        "numeric comparisons should not keep local BigInt fallback comparisons after \
         neo-vm-rs owns StackValue integer semantics"
    );

    assert!(execute_binary_bool(
        OpCode::LT,
        BigInt::from(41),
        BigInt::from(42)
    ));
    assert!(execute_binary_bool(
        OpCode::LE,
        BigInt::from(42),
        BigInt::from(42)
    ));
    assert!(execute_binary_bool(
        OpCode::GT,
        BigInt::from(43),
        BigInt::from(42)
    ));
    assert!(execute_binary_bool(
        OpCode::GE,
        BigInt::from(42),
        BigInt::from(42)
    ));
    assert!(execute_binary_bool(
        OpCode::NUMEQUAL,
        BigInt::from(42),
        BigInt::from(42)
    ));
    assert!(execute_binary_bool(
        OpCode::NUMNOTEQUAL,
        BigInt::from(41),
        BigInt::from(42)
    ));

    let wide: BigInt = BigInt::from(1u128) << 100usize;
    assert!(execute_binary_bool(
        OpCode::LT,
        wide.clone(),
        wide.clone() + 1
    ));
    assert!(execute_binary_bool(OpCode::LE, wide.clone(), wide.clone()));
    assert!(execute_binary_bool(
        OpCode::GT,
        wide.clone() + 1,
        wide.clone()
    ));
    assert!(execute_binary_bool(OpCode::GE, wide.clone(), wide.clone()));
    assert!(execute_binary_bool(
        OpCode::NUMEQUAL,
        wide.clone(),
        wide.clone()
    ));
    assert!(execute_binary_bool(
        OpCode::NUMNOTEQUAL,
        wide.clone(),
        wide + 1
    ));
}
