use crate::client::RpcError;
use neo_primitives::CallFlags;
use neo_primitives::UInt160;
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use num_bigint::BigInt;

pub(crate) fn build_dynamic_call_script(
    script_hash: &UInt160,
    method: &str,
    args: &[serde_json::Value],
    call_flags: CallFlags,
) -> Result<Vec<u8>, RpcError> {
    let mut sb = ScriptBuilder::new();

    emit_json_args_array(&mut sb, args)?;
    emit_contract_call(&mut sb, script_hash, method, call_flags)?;

    Ok(sb.to_array())
}

pub(crate) fn emit_json_args_array(
    sb: &mut ScriptBuilder,
    args: &[serde_json::Value],
) -> Result<(), RpcError> {
    if args.is_empty() {
        sb.emit_opcode(OpCode::NEWARRAY0);
    } else {
        for arg in args.iter().rev() {
            emit_json_argument(sb, arg)?;
        }
        sb.emit_push_int(args.len() as i64);
        sb.emit_pack();
    }

    Ok(())
}

const MAX_JSON_ARG_DEPTH: usize = 64;

pub(crate) fn emit_json_argument(
    sb: &mut ScriptBuilder,
    arg: &serde_json::Value,
) -> Result<(), RpcError> {
    emit_json_argument_with_depth(sb, arg, 0)
}

fn emit_json_argument_with_depth(
    sb: &mut ScriptBuilder,
    arg: &serde_json::Value,
    depth: usize,
) -> Result<(), RpcError> {
    if depth >= MAX_JSON_ARG_DEPTH {
        return Err(RpcError::invalid_params(format!(
            "Script argument nesting exceeds maximum depth of {MAX_JSON_ARG_DEPTH}"
        )));
    }
    match arg {
        serde_json::Value::Null => {
            sb.emit_opcode(OpCode::PUSHNULL);
            Ok(())
        }
        serde_json::Value::Bool(value) => {
            sb.emit_push_bool(*value);
            Ok(())
        }
        serde_json::Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                sb.emit_push_int(value);
                Ok(())
            } else if let Some(value) = value.as_u64() {
                sb.emit_push_bigint(BigInt::from(value))
                    .map_err(|err| RpcError::invalid_params(err.to_string()))?;
                Ok(())
            } else {
                Err("Invalid number format".into())
            }
        }
        serde_json::Value::String(value) => {
            sb.emit_push(value.as_bytes());
            Ok(())
        }
        serde_json::Value::Array(values) => {
            for value in values.iter().rev() {
                emit_json_argument_with_depth(sb, value, depth + 1)?;
            }
            sb.emit_push_int(values.len() as i64);
            sb.emit_pack();
            Ok(())
        }
        _ => Err("Unsupported argument type".into()),
    }
}

pub(crate) fn build_hash160_call_script(
    script_hash: &UInt160,
    method: &str,
    account: &UInt160,
    call_flags: CallFlags,
) -> Result<Vec<u8>, RpcError> {
    let mut sb = ScriptBuilder::new();
    sb.emit_push(&account.to_array());
    sb.emit_push_int(1);
    sb.emit_pack();
    emit_contract_call(&mut sb, script_hash, method, call_flags)?;
    Ok(sb.to_array())
}

pub(crate) fn emit_contract_call(
    sb: &mut ScriptBuilder,
    script_hash: &UInt160,
    method: &str,
    call_flags: CallFlags,
) -> Result<(), RpcError> {
    sb.emit_push_int(i64::from(call_flags.bits()));
    sb.emit_push(method.as_bytes());
    sb.emit_push(&script_hash.to_array());
    sb.emit_syscall("System.Contract.Call")
        .map_err(|err| RpcError::invalid_params(err.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emit_json_argument_pushes_u64_above_i64_max_as_positive_bigint() {
        let large = (i64::MAX as u64) + 1;
        let mut sb = ScriptBuilder::new();
        emit_json_argument(&mut sb, &serde_json::json!(large)).expect("emit large u64");
        let script = sb.to_array();
        assert_eq!(script[0], OpCode::PUSHINT128.byte());
        assert_eq!(
            BigInt::from_signed_bytes_le(&script[1..17]),
            BigInt::from(large),
            "u64 > i64::MAX must preserve positive value instead of wrapping to negative i64"
        );
    }
}
