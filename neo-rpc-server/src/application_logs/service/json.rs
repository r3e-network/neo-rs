use super::*;
pub(super) fn trigger_to_string(trigger: TriggerType) -> &'static str {
    if trigger == TriggerType::ON_PERSIST {
        "OnPersist"
    } else if trigger == TriggerType::POST_PERSIST {
        "PostPersist"
    } else if trigger == TriggerType::VERIFICATION {
        "Verification"
    } else if trigger == TriggerType::APPLICATION {
        "Application"
    } else if trigger == TriggerType::SYSTEM {
        "System"
    } else if trigger == TriggerType::ALL {
        "All"
    } else {
        "Unknown"
    }
}

/// Application-log exception text aligned with C# `ExecutionLogState`.
///
/// C# stores `Exception.InnerException.Message`, or `Exception.Message` when
/// there is no inner exception. `ApplicationEngine.AddFee` throws
/// `InvalidOperationException("Insufficient GAS.")`. Rust records the same
/// condition with its own wording, and `ExecutionEngine::on_fault` appends
/// ` [ip=N opcode=NAME eval_depth=N]`. That suffix is diagnostic only.
pub(super) fn vm_state_to_string(state: VMState) -> &'static str {
    match state {
        VMState::NONE => "NONE",
        VMState::HALT => "HALT",
        VMState::FAULT => "FAULT",
        VMState::BREAK => "BREAK",
    }
}

pub(super) fn notification_to_json(event: &NotifyEventArgs, max_stack_size: usize) -> Value {
    let mut notification = Map::new();
    notification.insert(
        "contract".to_string(),
        Value::String(event.script_hash.to_string()),
    );
    notification.insert(
        "eventname".to_string(),
        Value::String(event.event_name.clone().into_owned()),
    );

    let state_values = event
        .state
        .iter()
        .map(|item| {
            stack_item_rpc_json(item, Some(max_stack_size))
                .unwrap_or_else(|err| Value::String(format!("error: {err}")))
        })
        .collect::<Vec<_>>();

    let mut state_obj = Map::new();
    state_obj.insert("type".to_string(), Value::String("Array".to_string()));
    state_obj.insert("value".to_string(), Value::Array(state_values));
    notification.insert("state".to_string(), Value::Object(state_obj));

    Value::Object(notification)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::UInt160;
    use neo_vm::StackItem;

    #[test]
    fn notification_to_json_caps_oversized_dag_payload() {
        let mut node = StackItem::from_array(vec![StackItem::from_int(0), StackItem::from_int(0)]);
        for _ in 0..30 {
            node = StackItem::from_array(vec![node.clone(), node]);
        }
        let event = NotifyEventArgs::new_with_optional_container(
            None,
            UInt160::zero(),
            "DagBomb".to_string(),
            vec![node],
        );

        let rendered = notification_to_json(&event, 65536);
        let value = rendered["state"]["value"][0]
            .as_str()
            .expect("per-item error string inside state array");
        assert!(value.starts_with("error: "), "got: {value}");
    }

    #[test]
    fn notification_to_json_emits_array_for_struct_event() {
        let mut event = NotifyEventArgs::new_with_optional_container(
            None,
            UInt160::zero(),
            "Transfer".to_string(),
            vec![StackItem::from_int(1)],
        );
        event.is_struct = true;
        let rendered = notification_to_json(&event, 65536);
        assert_eq!(rendered["state"]["type"], "Array");
    }
}
