//! ApplicationEngine.Helper - matches C# Neo.SmartContract.ApplicationEngine helper methods exactly
use super::*;
use neo_cryptography::{ECCurve, ECPoint};
use neo_vm::{BinarySerializer, Interoperable};
use std::fmt::Write;
impl ApplicationEngine {
    /// Provides detailed stack information when the engine faults.
    pub fn get_engine_stack_info_on_fault(
        &self,
        exception_stack_trace: bool,
        exception_message: bool,
    ) -> String {
        if self.state() != VMState::FAULT {
            return String::new();
        }
        if self.fault_exception_string().is_none() {
            return String::new();
        }
        let mut output = String::new();
        if let Some(calling_hash) = self.get_calling_script_hash() {
            let _ = writeln!(
                output,
                "CallingScriptHash={calling_hash}{}",
                self.contract_display_name(&calling_hash)
                    .map(|name| format!("[{name}]"))
                    .unwrap_or_default()
            );
        }
        if let Some(current_hash) = self.current_script_hash() {
            let _ = writeln!(
                output,
                "CurrentScriptHash={current_hash}{}",
                self.contract_display_name(&current_hash)
                    .map(|name| format!("[{name}]"))
                    .unwrap_or_default()
            );
        }
        if let Some(entry_hash) = self.entry_script_hash() {
            let _ = writeln!(output, "EntryScriptHash={entry_hash}");
        }
        for context in self.invocation_stack().iter().rev() {
            let script_len = context.script().len();
            let ip = context.instruction_pointer();
            let opcode = context.current_instruction().map_or_else(
                |_| "<none>".to_string(),
                |instruction| format!("{:?}", instruction.opcode),
            );
            let script_hash =
                UInt160::from_bytes(&context.script_hash()).unwrap_or_else(|_| UInt160::zero());
            let contract_suffix = self
                .contract_display_name(&script_hash)
                .map(|name| format!("[{name}]"))
                .unwrap_or_default();
            let _ = writeln!(
                output,
                "\tInstructionPointer={ip}, OpCode {opcode}, Script Length={script_len} {script_hash}{contract_suffix}"
            );
        }
        output.push_str(&self.get_engine_exception_info(exception_stack_trace, exception_message));
        output
    }
    /// Provides formatted exception details matching the C# helper.
    pub fn get_engine_exception_info(
        &self,
        _exception_stack_trace: bool,
        exception_message: bool,
    ) -> String {
        if self.state() != VMState::FAULT {
            return String::new();
        }
        let Some(message) = self.fault_exception_string() else {
            return String::new();
        };
        let mut output = String::new();
        if exception_message && !message.is_empty() {
            let _ = writeln!(output, "{message}");
        }
        output
    }
    /// Helper to push a boolean to the stack
    pub fn push_boolean(&mut self, value: bool) -> Result<(), String> {
        self.push(StackItem::from_bool(value))
    }
    /// Helper to push an integer to the stack
    pub fn push_integer(&mut self, value: i64) -> Result<(), String> {
        self.push(StackItem::from_int(value))
    }
    /// Helper to push bytes to the stack
    pub fn push_bytes(&mut self, value: Vec<u8>) -> Result<(), String> {
        self.push(StackItem::from_byte_string(value))
    }
    /// Helper to push a string to the stack
    pub fn push_string(&mut self, value: String) -> Result<(), String> {
        self.push(StackItem::from_byte_string(value.into_bytes()))
    }
    /// Helper to push an array to the stack
    pub fn push_array(&mut self, value: Vec<StackItem>) -> Result<(), String> {
        self.push(StackItem::from_array(value))
    }
    /// Helper to push null to the stack
    pub fn push_null(&mut self) -> Result<(), String> {
        self.push(StackItem::null())
    }
    /// Helper to pop a boolean from the stack
    pub fn pop_boolean(&mut self) -> Result<bool, String> {
        let item = self.pop()?;
        item.as_bool().map_err(|e| e.to_string())
    }
    /// Helper to pop an integer from the stack
    pub fn pop_integer(&mut self) -> Result<i64, String> {
        let item = self.pop()?;
        let integer = item.into_int().map_err(|e| e.to_string())?;
        integer
            .to_i64()
            .ok_or_else(|| "Integer too large".to_string())
    }
    /// Helper to pop non-null bytes from the stack (matches C# non-nullable `byte[]` / `string` parameters).
    pub fn pop_bytes(&mut self) -> Result<Vec<u8>, String> {
        let item = self.pop()?;
        if item.is_null() {
            return Err("The argument can't be null.".to_string());
        }
        item.as_bytes().map_err(|e| e.to_string())
    }
    /// Helper to pop a non-null UTF-8 string from the stack.
    pub fn pop_string(&mut self) -> Result<String, String> {
        let bytes = self.pop_bytes()?;
        String::from_utf8(bytes).map_err(|_| "Invalid UTF-8".to_string())
    }
    /// Helper to pop an array from the stack
    pub fn pop_array(&mut self) -> Result<Vec<StackItem>, String> {
        let item = self.pop()?;
        match item {
            StackItem::Array(array) => Ok(array.items()),
            StackItem::Struct(struct_item) => Ok(struct_item.items()),
            _ => Err("Expected array".to_string()),
        }
    }
    /// Helper to check if top of stack is null
    pub fn peek_is_null(&self, index: usize) -> Result<bool, String> {
        let item = self.peek(index)?;
        Ok(item.is_null())
    }
    /// Helper to convert public key to script hash.
    ///
    /// C# `CheckWitness` decodes the point with `ECPoint.DecodePoint`, which
    /// rejects invalid curve points. Hashing arbitrary 33 bytes would silently
    /// return `false` instead of the C# FAULT.
    pub fn pubkey_to_hash(&self, pubkey: &[u8]) -> Result<UInt160, String> {
        ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, pubkey)
            .map_err(|error| format!("Invalid public key: {error}"))?;
        // Create signature redeem script
        let script = Helper::signature_redeem_script(pubkey);
        // Hash the script
        let hash_bytes = Crypto::hash160(&script);
        Ok(UInt160::from_bytes(&hash_bytes).expect("hash160 produces 20 bytes"))
    }
    /// Helper to get current block time
    pub fn get_current_block_time(&self) -> Result<u64, String> {
        self.current_block_timestamp()
    }
    /// Helper to emit log event
    pub fn emit_log_event(&mut self, event: LogEventArgs) {
        self.push_log(event);
    }
    /// Helper to emit notify event
    pub fn emit_notify_event(&mut self, event: NotifyEventArgs) {
        self.push_notification(event);
    }
    /// Ensures the notification payload size and structure stay within protocol limits.
    pub fn ensure_notification_size(&self, state: &[StackItem]) -> Result<(), String> {
        let limits = self.execution_limits();
        BinarySerializer::serialize_with_limits(
            &StackItem::from_array(state.to_vec()),
            MAX_NOTIFICATION_SIZE,
            limits.max_stack_size as usize,
        )
        .map(|_| ())
    }
    /// Sends a notification once all validation passes.
    /// The container can be None for system invocations (OnPersist/PostPersist).
    pub fn send_notification(
        &mut self,
        script_hash: UInt160,
        event_name: String,
        state: Vec<StackItem>,
    ) -> Result<(), String> {
        self.send_notification_counted(script_hash, event_name, state)
            .map(|_| ())
    }
    /// Sends a notification and returns the number of items visited while
    /// copying the arguments (C# v3.11.2 `SendNotification(..., out count)`).
    pub fn send_notification_counted(
        &mut self,
        script_hash: UInt160,
        event_name: String,
        state: Vec<StackItem>,
    ) -> Result<i64, String> {
        if self.is_hardfork_enabled(Hardfork::HfEchidna)
            && self.trigger_type() == TriggerType::Application
            && self.notifications().len() >= MAX_NOTIFICATION_COUNT
        {
            return Err(format!(
                "Maximum number of notifications `{MAX_NOTIFICATION_COUNT}` is reached."
            ));
        }
        // Get optional container (can be None for OnPersist/PostPersist triggers)
        let container = self.script_container().cloned();
        let (copied, count) = clone_notification_state_counted(&state)?;
        let notification = NotifyEventArgs::new_with_optional_container(
            container,
            script_hash,
            event_name,
            copied,
        );
        self.emit_notify_event(notification);
        if let Ok(state_arc) = self.current_execution_state() {
            let mut exec_state = state_arc.lock();
            exec_state.notification_count = exec_state.notification_count.saturating_add(1);
        }
        Ok(count)
    }
    /// Helper to get notifications
    pub fn get_notifications(&self, hash: Option<UInt160>) -> Result<Vec<StackItem>, String> {
        let limits = self.execution_limits();
        let mut result = Vec::new();
        for notification in self.notifications() {
            if hash.is_none_or(|expected| notification.script_hash == expected) {
                result.push(notification.to_stack_item().map_err(|e| e.to_string())?);
                if result.len() > limits.max_stack_size as usize {
                    return Err("Too many notifications".to_string());
                }
            }
        }
        Ok(result)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CompoundKey {
    Array(usize),
    Struct(usize),
    Map(usize),
}
/// Legacy 3-argument mirror of C# `SendNotification(hash, name, state)`; only
/// the tests exercise the copy without needing the visit count.
#[cfg(test)]
fn clone_notification_state(state: &[StackItem]) -> Result<Vec<StackItem>, String> {
    clone_notification_state_counted(state).map(|(copied, _)| copied)
}
/// C# v3.11.2 `StackItem.DeepCopy(asImmutable, out count)`: `count` is the
/// number of visited items, including the root array and repeated references.
fn clone_notification_state_counted(state: &[StackItem]) -> Result<(Vec<StackItem>, i64), String> {
    let mut seen = HashMap::new();
    // The root array passed to `DeepCopy` is the first visited item.
    let mut count = 1i64;
    let mut copied = Vec::with_capacity(state.len());
    for item in state {
        copied.push(clone_stack_item_as_immutable(item, &mut seen, &mut count)?);
    }
    Ok((copied, count))
}
fn clone_stack_item_as_immutable(
    item: &StackItem,
    seen: &mut HashMap<CompoundKey, StackItem>,
    count: &mut i64,
) -> Result<StackItem, String> {
    // C# counts every visited item, including repeated references.
    *count += 1;
    match item {
        StackItem::Null => Ok(StackItem::Null),
        StackItem::Boolean(value) => Ok(StackItem::Boolean(*value)),
        StackItem::Integer(value) => Ok(StackItem::Integer(value.clone())),
        StackItem::ByteString(bytes) => Ok(StackItem::ByteString(bytes.clone())),
        // C# Buffer.DeepCopy(asImmutable: true) stores a ByteString copy.
        StackItem::Buffer(buffer) => Ok(StackItem::ByteString(buffer.data())),
        StackItem::Pointer(pointer) => Ok(StackItem::Pointer(pointer.clone())),
        StackItem::InteropInterface(iface) => Ok(StackItem::InteropInterface(iface.clone())),
        StackItem::Array(items) => {
            let key = CompoundKey::Array(items.id());
            if let Some(existing) = seen.get(&key) {
                return Ok(existing.clone());
            }
            let mut cloned_items = Vec::with_capacity(items.len());
            for element in items {
                cloned_items.push(clone_stack_item_as_immutable(&element, seen, count)?);
            }
            let cloned_item = StackItem::from_array(cloned_items);
            if let StackItem::Array(arr) = &cloned_item {
                arr.set_read_only(true);
            }
            seen.insert(key, cloned_item.clone());
            Ok(cloned_item)
        }
        StackItem::Struct(items) => {
            let key = CompoundKey::Struct(items.id());
            if let Some(existing) = seen.get(&key) {
                return Ok(existing.clone());
            }
            let mut cloned_items = Vec::with_capacity(items.len());
            for element in items.iter() {
                cloned_items.push(clone_stack_item_as_immutable(&element, seen, count)?);
            }
            let cloned_item = StackItem::from_struct(cloned_items);
            if let StackItem::Struct(s) = &cloned_item {
                s.set_read_only(true);
            }
            seen.insert(key, cloned_item.clone());
            Ok(cloned_item)
        }
        StackItem::Map(entries) => {
            let key = CompoundKey::Map(entries.id());
            if let Some(existing) = seen.get(&key) {
                return Ok(existing.clone());
            }
            let mut cloned_entries = Vec::with_capacity(entries.len());
            for (entry_key, entry_value) in entries.iter() {
                // C# `Map.DeepCopy` copies primitive keys directly without incrementing `count`.
                let cloned_key = entry_key.clone();
                let cloned_value = clone_stack_item_as_immutable(&entry_value, seen, count)?;
                cloned_entries.push((cloned_key, cloned_value));
            }
            let cloned_item = StackItem::from_map(cloned_entries);
            if let StackItem::Map(map) = &cloned_item {
                map.set_read_only(true);
            }
            seen.insert(key, cloned_item.clone());
            Ok(cloned_item)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_notification_state_preserves_distinct_sibling_arrays_and_structs() {
        let first = StackItem::from_array(vec![StackItem::from_int(1)]);
        let second = StackItem::from_array(vec![StackItem::from_int(2)]);
        let outer = StackItem::from_array(vec![first, second]);

        let cloned = clone_notification_state(&[outer]).expect("clone notification state");
        let StackItem::Array(outer_arr) = &cloned[0] else {
            panic!("expected outer array");
        };
        assert_eq!(outer_arr.len(), 2);
        let items = outer_arr.items();
        let StackItem::Array(a0) = &items[0] else {
            panic!("expected first inner array");
        };
        let StackItem::Array(a1) = &items[1] else {
            panic!("expected second inner array");
        };
        assert_eq!(a0.items(), vec![StackItem::from_int(1)]);
        assert_eq!(a1.items(), vec![StackItem::from_int(2)]);
    }

    #[test]
    fn clone_notification_state_stores_buffer_as_byte_string() {
        let state = StackItem::from_array(vec![StackItem::from_buffer(vec![0x01, 0x07])]);
        let cloned = clone_notification_state(&[state]).expect("clone notification state");
        let StackItem::Array(items) = &cloned[0] else {
            panic!("expected array");
        };
        assert_eq!(
            items.items(),
            vec![StackItem::from_byte_string(vec![0x01, 0x07])]
        );
        assert!(
            items.is_read_only(),
            "cloned notification array must be read-only"
        );
    }

    #[test]
    fn clone_notification_state_marks_compounds_readonly_and_excludes_map_keys_from_count() {
        let map = StackItem::from_map(vec![
            (StackItem::from_byte_string(b"k1"), StackItem::from_int(1)),
            (StackItem::from_byte_string(b"k2"), StackItem::from_int(2)),
        ]);
        let (cloned, count) = clone_notification_state_counted(&[map]).expect("clone map");
        // Root state (1) + Map (1) + 2 values (2) = 4 (keys excluded, matching C# Map.DeepCopy).
        assert_eq!(count, 4);
        let StackItem::Map(cloned_map) = &cloned[0] else {
            panic!("expected map");
        };
        assert!(cloned_map.is_read_only());
    }
}
