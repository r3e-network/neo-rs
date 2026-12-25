use serde_json::Value;
use uuid::Uuid;

use crate::rpc_error::RpcError;
use crate::rpc_helpers::{invalid_read_value, read_integer, required_read_param};
use crate::rpc_server::RpcServer;

use super::helpers::{DEFAULT_RESPONSE_BUDGET_BYTES, invalid_params, stack_item_to_json};

// The .NET X format uses three hex fields and eight hex bytes, ignoring whitespace.
// Parse without allocating a second copy of the input or truncating a field.
fn parse_hex_guid(text: &str) -> Option<Uuid> {
    fn hex(field: &str) -> Option<u32> {
        let mut digits = field.chars().filter(|c| !c.is_whitespace());
        if digits.next() != Some('0') || !matches!(digits.next(), Some('x' | 'X')) {
            return None;
        }
        let first = digits.next()?.to_digit(16)?;
        digits.try_fold(first, |n, ch| {
            n.checked_mul(16)?.checked_add(ch.to_digit(16)?)
        })
    }

    let mut fields = text.strip_prefix('{')?.strip_suffix('}')?.splitn(4, ',');
    let a = hex(fields.next()?)?;
    let b = hex(fields.next()?)?.try_into().ok()?;
    let c = hex(fields.next()?)?.try_into().ok()?;
    let mut tail = fields
        .next()?
        .trim()
        .strip_prefix('{')?
        .strip_suffix('}')?
        .split(',');
    let mut bytes = [0; 8];
    for byte in &mut bytes {
        *byte = hex(tail.next()?)?.try_into().ok()?;
    }
    tail.next()
        .is_none()
        .then(|| Uuid::from_fields(a, b, c, &bytes))
}

fn guid(value: &Value) -> Result<Uuid, RpcError> {
    value
        .as_str()
        .and_then(|raw| {
            let text = raw.trim();
            // Guid.TryParse accepts D/N/B/P/X, but not a UUID URN.
            match text.len() {
                38 if text.starts_with('(') => {
                    Uuid::try_parse(text.strip_prefix('(')?.strip_suffix(')')?).ok()
                }
                32 | 36 | 38 => Uuid::try_parse(text).ok(),
                _ => parse_hex_guid(text),
            }
        })
        .ok_or_else(|| invalid_read_value("Invalid Guid", value))
}

fn iterator_count(value: &Value) -> Result<i32, RpcError> {
    read_integer(value, f64::from(i32::MIN)..=f64::from(i32::MAX))
        .map(|n| n as i32)
        .ok_or_else(|| invalid_read_value("Invalid System.Int32 value", value))
}

pub(super) fn traverse_iterator(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
    // The C# dispatcher binds all required arguments before invoking the method.
    let session_id = guid(required_read_param(params, 0, "sessionId")?)?;
    let iterator_id = guid(required_read_param(params, 1, "iteratorId")?)?;
    let count = iterator_count(required_read_param(params, 2, "count")?)?;
    if !server.session_enabled() {
        return Err(RpcError::sessions_disabled());
    }
    // Non-positive counts still validate the session and iterator, but never advance them.
    let count = usize::try_from(count).unwrap_or_default();
    if count > server.settings().max_iterator_result_items {
        return Err(invalid_params("Invalid iterator items count count"));
    }
    // `with_session_mut` lazily rejects expired sessions; periodic background
    // cleanup handles idle eviction without full-map scans on every request.
    let result = server
        .with_session_mut(&session_id, |session| {
            let items = session.traverse_iterator(&iterator_id, count)?;
            // R-7(c): only a traversal that actually yields items counts
            // as activity; empty scans must not extend the idle TTL.
            if !items.is_empty() {
                session.touch_idle();
            }
            let mut budget = DEFAULT_RESPONSE_BUDGET_BYTES;
            let mut session_ref = Some(session);
            let mut values = Vec::new();
            for item in items {
                values.push(stack_item_to_json(
                    &item,
                    session_ref.as_deref_mut(),
                    &mut budget,
                )?);
            }
            Ok(Value::Array(values))
        })
        .ok_or_else(RpcError::unknown_session)??;

    Ok(result)
}

pub(super) fn terminate_session(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
    let session_id = guid(required_read_param(params, 0, "sessionId")?)?;
    if !server.session_enabled() {
        return Err(RpcError::sessions_disabled());
    }
    Ok(Value::Bool(server.terminate_session(&session_id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_iterator_values_share_the_read_error_limit() {
        for value in [
            Value::String("x".repeat(129)),
            Value::Array(vec![Value::Null; 1024]),
        ] {
            assert_eq!(guid(&value).unwrap_err().data(), Some("Invalid Guid"));
            assert_eq!(
                iterator_count(&value).unwrap_err().data(),
                Some("Invalid System.Int32 value")
            );
        }
        assert_eq!(iterator_count(&Value::from(3)).unwrap(), 3);
    }

    #[test]
    fn hex_guid_preserves_field_order_and_requires_eight_bytes() {
        let text = "{0x 013579bd,0X2468,0xacde,{0x1,0x000023,0x45,0x67,0x89,0xab,0xcd,0xef}}";
        assert_eq!(
            parse_hex_guid(text),
            Some(Uuid::from_u128(0x0135_79bd_2468_acde_0123_4567_89ab_cdef))
        );
        for tail in ["", ",0x100", ",0xef,0x0"] {
            assert_eq!(parse_hex_guid(&text.replace(",0xef", tail)), None);
        }
    }
}
