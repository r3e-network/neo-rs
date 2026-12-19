use super::super::utility::required_string;
use neo_vm::VmState;
use serde_json::{Map, Value};

pub(super) fn vm_state_to_string(state: VmState) -> String {
    state
        .final_name()
        .map_or_else(|| format!("{state:?}").to_ascii_uppercase(), str::to_string)
}

pub(super) fn vm_state_from_str(value: &str) -> Option<VmState> {
    let normalized = value.trim().to_ascii_uppercase();
    match normalized.as_str() {
        "HALT" => Some(VmState::Halt),
        "FAULT" => Some(VmState::Fault),
        _ => None,
    }
}

pub(super) fn parse_vm_state_field(
    json: &Map<String, Value>,
    field: &str,
) -> Result<VmState, String> {
    let value = required_string(json, field)?;
    vm_state_from_str(&value).ok_or_else(|| format!("Invalid VM state: {value}"))
}

pub(super) fn insert_vm_state_field(json: &mut Map<String, Value>, field: &str, state: VmState) {
    json.insert(field.to_string(), Value::String(vm_state_to_string(state)));
}

/// Reads `gasconsumed` as the exact wire text: a C# node reports a decimal
/// such as `"0.0984060"` and the Rust node reports integer units.
pub(super) fn parse_gas_consumed_field(json: &Map<String, Value>) -> Result<String, String> {
    match json.get("gasconsumed") {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Number(number)) => Ok(number.to_string()),
        _ => Err("Missing or invalid 'gasconsumed' field".to_string()),
    }
}

pub(super) fn insert_gas_consumed_field(json: &mut Map<String, Value>, gas_consumed: &str) {
    json.insert(
        "gasconsumed".to_string(),
        Value::String(gas_consumed.to_string()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_final_vm_state_case_insensitive() {
        assert_eq!(vm_state_from_str("halt"), Some(VmState::Halt));
        assert_eq!(vm_state_from_str("FAULT"), Some(VmState::Fault));
        assert!(vm_state_from_str("running").is_none());
        assert!(vm_state_from_str("paused").is_none());
        assert!(vm_state_from_str("unknown").is_none());
    }

    #[test]
    fn vm_state_to_string_roundtrip() {
        for state in [VmState::Halt, VmState::Fault] {
            let text = vm_state_to_string(state);
            assert_eq!(vm_state_from_str(&text), Some(state));
        }
    }

    #[test]
    fn vm_state_field_helpers_preserve_rpc_errors_and_output() {
        let mut json = Map::new();
        json.insert("state".to_string(), Value::String("halt".to_string()));

        assert_eq!(parse_vm_state_field(&json, "state"), Ok(VmState::Halt));

        let mut output = Map::new();
        insert_vm_state_field(&mut output, "vmstate", VmState::Fault);
        assert_eq!(
            output
                .get("vmstate")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .as_deref(),
            Some("FAULT")
        );

        json.insert("state".to_string(), Value::String("running".to_string()));
        assert_eq!(
            parse_vm_state_field(&json, "state").expect_err("invalid VM state"),
            "Invalid VM state: running"
        );

        let missing = Map::new();
        assert_eq!(
            parse_vm_state_field(&missing, "state").expect_err("missing VM state"),
            "Missing or invalid 'state' field"
        );
    }

    #[test]
    fn gas_consumed_field_helpers_preserve_rpc_errors_and_output() {
        let mut json = Map::new();
        json.insert("gasconsumed".to_string(), Value::String("-7".to_string()));

        assert_eq!(parse_gas_consumed_field(&json), Ok("-7".to_string()));

        let mut output = Map::new();
        insert_gas_consumed_field(&mut output, "42");
        assert_eq!(
            output
                .get("gasconsumed")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .as_deref(),
            Some("42")
        );

        // A decimal report is kept as text instead of being refused.
        json.insert(
            "gasconsumed".to_string(),
            Value::String("0.0984060".to_string()),
        );
        assert_eq!(parse_gas_consumed_field(&json), Ok("0.0984060".to_string()));

        json.insert("gasconsumed".to_string(), Value::Bool(true));
        assert_eq!(
            parse_gas_consumed_field(&json).expect_err("invalid gas consumed"),
            "Missing or invalid 'gasconsumed' field"
        );

        let missing = Map::new();
        assert_eq!(
            parse_gas_consumed_field(&missing).expect_err("missing gas consumed"),
            "Missing or invalid 'gasconsumed' field"
        );
    }
}
