//! Decode literal N3 council calls without executing script or consulting
//! proposal metadata. Chain-dependent limits and activation still belong to VM preflight.
use neo_cryptography::{ECCurve, ECPoint};
use neo_execution::native::{PolicyContract, Role};
use neo_primitives::{CallFlags, TransactionAttributeType, UInt160};
use neo_vm::{Instruction, OpCode, interop_hash};
use num_bigint::{BigInt, Sign};
use num_traits::ToPrimitive;
use serde_json::{Value, json};

const POLICY: &str = "0xcc5e4edd9f5f8dba8bb65734541df7a1c081c67b";
const ROLES: &str = "0x49cf4e5378ffcd4dec034fd98a174c5491e395e2";
const ORACLE: &str = "0xfe924b7cfe89ddd271abaf7210a80a7e11178758";
const NEO: &str = "0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5";
const MANAGEMENT: &str = "0xfffdc93764dbaddd97c48f252a53ea4643faa3fd";
const NOTARY: &str = "0xc1e14f19c3e60d0b9244d06dd7ba9b113135ec3b";

const MAX_SCRIPT: usize = 16 * 1024;
const MAX_CALLS: usize = 16;
const MAX_NODES: usize = 32;
const INVALID: &str = "Expected a bounded sequence of literal Neo N3 council calls";
const UNSUPPORTED: &str = "Unsupported council contract, method or arguments";

enum Item {
    Integer(BigInt),
    Bytes(Vec<u8>),
    Array(Vec<Item>),
}

fn designation(role: &BigInt, nodes: &[Item]) -> Option<Value> {
    let role = role.to_u8()?;
    Role::from_byte(role)?;
    let mut keys = Vec::with_capacity(nodes.len());
    for item in nodes {
        let Item::Bytes(bytes) = item else {
            return None;
        };
        if !matches!(bytes.len(), 33 | 65) {
            return None;
        }
        let point = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, bytes).ok()?;
        let key = hex::encode(point.encode_point(true).ok()?);
        if keys.contains(&key) {
            return None;
        }
        keys.push(key);
    }
    Some(json!([role.to_string(), keys]))
}

// Check only fixed bounds here. Earlier calls in the same script may change
// the validity, traceability or notary limits seen by the VM.
fn bounded_setting(contract: &str, method: &str, n: &BigInt) -> Option<String> {
    let valid = match (contract, method) {
        (POLICY, "setMaxValidUntilBlockIncrement") => {
            (1..=PolicyContract::MAX_MAX_VALID_UNTIL_BLOCK_INCREMENT).contains(&n.to_u32()?)
        }
        (POLICY, "setMaxTraceableBlocks") => {
            (1..=PolicyContract::MAX_MAX_TRACEABLE_BLOCKS).contains(&n.to_u32()?)
        }
        (POLICY, "setTemporaryStorageMaxTTL") => {
            n.to_u64()? <= PolicyContract::MAX_TEMPORARY_STORAGE_MAX_TTL
        }
        (NOTARY, "setMaxNotValidBeforeDelta") => n.to_u32()? > 0,
        // The native setter accepts BigInteger, but deployment reads an i64.
        (MANAGEMENT, "setMinimumDeploymentFee") => n.to_i64()? >= 0,
        _ => return None,
    };
    valid.then(|| n.to_string())
}

fn call(stack: &[Item]) -> Option<Value> {
    use Item::{Array, Bytes, Integer};

    let [Array(args), Integer(flags), Bytes(method), Bytes(target)] = stack else {
        return None;
    };
    let contract = UInt160::from_bytes(target).ok()?.to_string();
    let method = std::str::from_utf8(method).ok()?;
    let flags = CallFlags::from_bits(flags.to_u8()?)?;
    if !flags.contains(CallFlags::STATES) {
        return None;
    }

    // Bind each supported method to its native target and exact ABI. The
    // account methods gained ALLOW_NOTIFY at different forks, so preserve
    // their actual flags for height-aware preflight rather than guessing here.
    let arguments = match (contract.as_str(), method, args.as_slice()) {
        (POLICY, "setFeePerByte" | "setExecFeeFactor" | "setStoragePrice", [Integer(n)])
        | (NEO, "setGasPerBlock" | "setRegisterPrice", [Integer(n)])
        | (ORACLE, "setPrice", [Integer(n)])
            if n.sign() != Sign::Minus =>
        {
            json!([n.to_string()])
        }
        (POLICY, "setMillisecondsPerBlock", [Integer(n)])
            if flags.contains(CallFlags::ALLOW_NOTIFY) && n.sign() != Sign::Minus =>
        {
            json!([n.to_string()])
        }
        (POLICY, "setAttributeFee", [Integer(kind), Integer(fee)]) => {
            let kind = TransactionAttributeType::from_byte(kind.to_u8()?)?;
            if fee.to_u32()? > PolicyContract::MAX_ATTRIBUTE_FEE {
                return None;
            }
            json!([kind.to_byte().to_string(), fee.to_string()])
        }
        (target, name, [Integer(n)]) => json!([bounded_setting(target, name, n)?]),
        (POLICY, "blockAccount" | "unblockAccount", [Bytes(hash)]) => {
            json!([UInt160::from_bytes(hash).ok()?.to_string()])
        }
        (ROLES, "designateAsRole", [Integer(role), Array(nodes)])
            if flags.contains(CallFlags::ALLOW_NOTIFY) =>
        {
            designation(role, nodes)?
        }
        _ => return None,
    };
    Some(
        json!({"contract": contract, "method": method, "arguments": arguments, "flags": flags.bits()}),
    )
}

pub(super) fn review(script: &[u8]) -> Result<Vec<Value>, String> {
    if script.is_empty() || script.len() > MAX_SCRIPT {
        return Err(INVALID.into());
    }
    let mut calls = Vec::new();
    let mut stack = Vec::new();
    let mut offset = 0;
    let mut packs = 0;
    let syscall = interop_hash("System.Contract.Call").to_le_bytes();
    while offset < script.len() {
        let instruction = Instruction::parse(script, offset).map_err(|_| INVALID)?;
        offset += instruction.size();
        let data = instruction.operand();
        match instruction.opcode() {
            OpCode::PUSHINT8
            | OpCode::PUSHINT16
            | OpCode::PUSHINT32
            | OpCode::PUSHINT64
            | OpCode::PUSHINT128
            | OpCode::PUSHINT256 => stack.push(Item::Integer(BigInt::from_signed_bytes_le(data))),
            op if (OpCode::PUSH0.byte()..=OpCode::PUSH16.byte()).contains(&op.byte()) => stack
                .push(Item::Integer(BigInt::from(
                    op.byte() - OpCode::PUSH0.byte(),
                ))),
            OpCode::PUSHDATA1 | OpCode::PUSHDATA2 | OpCode::PUSHDATA4 if data.len() <= 65 => {
                stack.push(Item::Bytes(data.to_vec()));
            }
            // One argument array plus, at most, one inner list of designated nodes.
            OpCode::PACK if packs < 2 => {
                let Some(Item::Integer(count)) = stack.pop() else {
                    return Err(INVALID.into());
                };
                let count = count
                    .to_usize()
                    .filter(|n| (1..=MAX_NODES).contains(n))
                    .ok_or(INVALID)?;
                let mut items = stack.split_off(stack.len().checked_sub(count).ok_or(INVALID)?);
                items.reverse(); // PACK pops the first argument from the top.
                stack.push(Item::Array(items));
                packs += 1;
            }
            OpCode::SYSCALL if data == syscall && calls.len() < MAX_CALLS => {
                calls.push(call(&stack).ok_or(UNSUPPORTED)?);
                // A subsequent invocation may only consume its own literals,
                // never a value returned by the previous contract.
                stack.clear();
                packs = 0;
            }
            _ => return Err(INVALID.into()),
        }
        if stack.len() > MAX_NODES + 1 {
            return Err(INVALID.into());
        }
    }
    if calls.is_empty() || !stack.is_empty() {
        return Err(INVALID.into());
    }
    Ok(calls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_vm::ScriptBuilder;

    // Script bytes only, from the executed Neo3Scan MainNet proposal 12.
    const EXECUTED_SCRIPT: &str = concat!(
        "01b80b11c01b0c177365744d696c6c697365636f6e6473506572426c6f636b",
        "0c147bc681c0a1f71d543457b68bba8d5f9fdd4e5ecc41627d5b52",
        "0200e1f50511c0130c0e736574476173506572426c6f636b",
        "0c14f563ea40bc283d4d0e05c48ea305b3f2a07340ef41627d5b52"
    );

    fn finish(mut builder: ScriptBuilder, hash: &str, method: &str) -> Vec<u8> {
        crate::rpc_helpers::emit_contract_invocation(
            &mut builder,
            &UInt160::parse(hash).unwrap(),
            method,
            CallFlags::ALL,
        )
        .unwrap();
        builder.to_array()
    }

    fn integer(target: &str, method: &str, n: i64) -> Vec<u8> {
        let mut builder = ScriptBuilder::new();
        builder.emit_push_int(n).emit_push_int(1).emit_pack();
        finish(builder, target, method)
    }

    fn states(target: &str, method: &str, args: &[i128]) -> Vec<u8> {
        let mut builder = ScriptBuilder::new();
        for n in args.iter().rev() {
            builder.emit_push_bigint(BigInt::from(*n)).unwrap();
        }
        builder
            .emit_push_int(i64::try_from(args.len()).unwrap())
            .emit_pack();
        crate::rpc_helpers::emit_contract_invocation(
            &mut builder,
            &UInt160::parse(target).unwrap(),
            method,
            CallFlags::STATES,
        )
        .unwrap();
        builder.to_array()
    }

    #[test]
    fn native_settings_enforce_targets_integer_types_and_static_limits() {
        use neo_execution::native::{ContractManagement, NativeContract, Notary};
        let management = ContractManagement::contract_hash().to_string();
        let notary = Notary::new().hash().to_string();
        // The decoder checks the Notary ABI. Its narrower live bounds depend
        // on the validator count and the policy at this point in the script.
        for (contract, method, first, last) in [
            (POLICY, "setMaxValidUntilBlockIncrement", 1, 86_400),
            (POLICY, "setMaxTraceableBlocks", 1, 2_102_400),
            (POLICY, "setTemporaryStorageMaxTTL", 0, 31_536_000_000),
            (
                &management,
                "setMinimumDeploymentFee",
                0,
                i128::from(i64::MAX),
            ),
            (
                &notary,
                "setMaxNotValidBeforeDelta",
                1,
                i128::from(u32::MAX),
            ),
        ] {
            for n in [first, last] {
                assert_eq!(
                    review(&states(contract, method, &[n])).unwrap(),
                    vec![
                        json!({"contract":contract,"method":method,"flags":3,"arguments":[n.to_string()]})
                    ]
                );
            }
            for args in [vec![first - 1], vec![last + 1], vec![1, 2]] {
                assert!(
                    review(&states(contract, method, &args)).is_err(),
                    "{method} {args:?}"
                );
            }
            assert!(review(&states(NEO, method, &[1])).is_err());
            let mut bytes = ScriptBuilder::new();
            bytes.emit_push(&[1]).emit_push_int(1).emit_pack();
            assert!(review(&finish(bytes, contract, method)).is_err());
        }
    }

    #[test]
    fn attribute_fee_preserves_type_then_unit_fee_and_rejects_undefined_types() {
        let method = "setAttributeFee";
        for kind in [1, 17, 32, 33, 34] {
            for fee in [0, 1_000_000_000] {
                assert_eq!(
                    review(&states(POLICY, method, &[kind, fee])).unwrap()[0]["arguments"],
                    json!([kind.to_string(), fee.to_string()])
                );
            }
        }
        for args in [
            [0, 0],
            [2, 0],
            [35, 0],
            [257, 1],
            [-1, 0],
            [1, -1],
            [1, 1_000_000_001],
        ] {
            assert!(review(&states(POLICY, method, &args)).is_err());
        }
        assert!(review(&states(POLICY, method, &[1])).is_err());
        assert!(review(&states(NEO, method, &[1, 10])).is_err());
    }

    #[test]
    fn reads_executed_neo3scan_proposal_12_from_the_script_alone() {
        let script = hex::decode(EXECUTED_SCRIPT).unwrap();
        assert_eq!(script.len(), 109);
        assert_eq!(
            review(&script).unwrap(),
            vec![
                json!({"contract":POLICY, "method":"setMillisecondsPerBlock", "arguments":["3000"], "flags":11}),
                json!({"contract":NEO, "method":"setGasPerBlock", "arguments":["100000000"], "flags":3}),
            ]
        );
        let mut repriced = script.clone();
        repriced[59] = 1;
        assert_eq!(
            review(&repriced).unwrap()[1]["arguments"],
            json!(["100000001"])
        );
        for index in [5, 6, 8, 33, 54, 57, 58, 63, 108] {
            let mut altered = script.clone();
            altered[index] = 0xff;
            assert!(review(&altered).is_err(), "offset {index}");
        }
    }

    #[test]
    fn enforces_contract_abi_and_preserves_integer_precision_and_hash_order() {
        for (contract, method) in [
            (POLICY, "setFeePerByte"),
            (POLICY, "setExecFeeFactor"),
            (POLICY, "setStoragePrice"),
            (ORACLE, "setPrice"),
            (NEO, "setRegisterPrice"),
        ] {
            let script = integer(contract, method, 9_007_199_254_740_993);
            assert_eq!(
                review(&script).unwrap()[0]["arguments"],
                json!(["9007199254740993"])
            );
        }
        for method in ["blockAccount", "unblockAccount"] {
            let mut builder = ScriptBuilder::new();
            builder
                .emit_push(&UInt160::parse(ORACLE).unwrap().to_bytes())
                .emit_push_int(1)
                .emit_pack();
            assert_eq!(
                review(&finish(builder, POLICY, method)).unwrap()[0]["arguments"],
                json!([ORACLE])
            );
        }
        for (hash, method) in [
            (POLICY, "setPrice"),
            (NEO, "transfer"),
            (NEO, "setFeePerByte"),
            (POLICY, "blockAccount"),
            (ROLES, "designateAsRole"),
        ] {
            assert!(review(&integer(hash, method, 3)).is_err());
        }
    }

    #[test]
    fn role_array_uses_vm_order_and_rejects_bad_roles_or_duplicates() {
        // Public committee examples from neo-protocol's network configuration.
        const FIRST: &str = "03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c";
        const SECOND: &str = "02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093";
        let build = |role, second| {
            let mut builder = ScriptBuilder::new();
            builder
                .emit_push(&hex::decode(second).unwrap())
                .emit_push(&hex::decode(FIRST).unwrap())
                .emit_push_int(2)
                .emit_pack()
                .emit_push_int(role)
                .emit_push_int(2)
                .emit_pack();
            finish(builder, ROLES, "designateAsRole")
        };
        assert_eq!(
            review(&build(8, SECOND)).unwrap()[0]["arguments"],
            json!(["8", [FIRST, SECOND]])
        );
        assert!(review(&build(8, FIRST)).is_err());
        assert!(review(&build(7, SECOND)).is_err());
        assert!(review(&build(8, "01")).is_err());
    }

    #[test]
    fn rejects_partial_or_dynamic_programs_and_bounds_expansion() {
        let valid = integer(NEO, "setGasPerBlock", 1);
        assert_eq!(review(&valid.repeat(MAX_CALLS)).unwrap().len(), MAX_CALLS);
        assert!(review(&valid.repeat(MAX_CALLS + 1)).is_err());
        assert!(review(&[]).is_err());
        assert!(review(&vec![0; MAX_SCRIPT + 1]).is_err());
        for suffix in [
            &[0x22, 0x02][..],
            &[0x45],
            &[0x11],
            &[0x11, 0xc0],
            &[0x0e, 0xff],
        ] {
            assert!(review(&[valid.as_slice(), suffix].concat()).is_err());
        }
        let mut flags = valid.clone();
        flags[3] = OpCode::PUSH16.byte();
        assert!(review(&flags).is_err());
        let mut extra = ScriptBuilder::new();
        extra
            .emit_push_int(2)
            .emit_push_int(1)
            .emit_push_int(2)
            .emit_pack();
        assert!(review(&finish(extra, NEO, "setGasPerBlock")).is_err());
        assert!(review(&[0x11, 0x11, 0xc0, 0x11, 0xc0, 0x11, 0xc0]).is_err());
    }
}
