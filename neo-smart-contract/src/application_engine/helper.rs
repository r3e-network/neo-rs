//! ApplicationEngine.Helper - matches C# Neo.SmartContract.ApplicationEngine helper methods exactly
use super::*;
use neo_cryptography::{ECCurve, ECPoint};
use neo_vm::{BinarySerializer, Interoperable};
use std::collections::HashSet;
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
    /// Helper to pop bytes from the stack
    pub fn pop_bytes(&mut self) -> Result<Vec<u8>, String> {
        let item = self.pop()?;
        item.as_bytes().map_err(|e| e.to_string())
    }
    /// Helper to pop a string from the stack
    pub fn pop_string(&mut self) -> Result<String, String> {
        let item = self.pop()?;
        let bytes = item.as_bytes().map_err(|e| e.to_string())?;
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
    /// Reserves a notification slot, enforcing hardfork limits.
    pub fn reserve_notification_slot(&mut self) -> Result<(), String> {
        let state_arc = self.current_execution_state().map_err(|e| e.to_string())?;
        let mut state = state_arc.lock();
        if self.is_hardfork_enabled(Hardfork::HfEchidna)
            && self.trigger_type() == TriggerType::Application
            && state.notification_count >= MAX_NOTIFICATION_COUNT
        {
            return Err(format!(
                "Maximum number of notifications `{MAX_NOTIFICATION_COUNT}` is reached."
            ));
        }
        state.notification_count = state.notification_count.saturating_add(1);
        Ok(())
    }
    /// Helper to emit log event
    pub fn emit_log_event(&mut self, event: LogEventArgs) {
        self.push_log(event);
    }
    /// Helper to emit notify event
    pub fn emit_notify_event(&mut self, event: NotifyEventArgs) {
        self.push_notification(event);
    }
    /// Ensures the notification payload size stays within protocol limits.
    pub fn ensure_notification_size(&self, state: &[StackItem]) -> Result<(), String> {
        detect_circular_reference(state)?;
        let limits = self.execution_limits();
        let serialized =
            BinarySerializer::serialize(&StackItem::from_array(state.to_vec()), limits)
                .map_err(|e| e.clone())?;
        if serialized.len() > MAX_NOTIFICATION_SIZE {
            return Err(format!(
                "Notification size {} exceeds maximum allowed size of {MAX_NOTIFICATION_SIZE} bytes",
                serialized.len()
            ));
        }
        Ok(())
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
fn detect_circular_reference(state: &[StackItem]) -> Result<(), String> {
    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();
    for item in state {
        detect_stack_item_cycle(item, &mut visiting, &mut visited)?;
    }
    Ok(())
}
fn detect_stack_item_cycle(
    item: &StackItem,
    visiting: &mut HashSet<CompoundKey>,
    visited: &mut HashSet<CompoundKey>,
) -> Result<(), String> {
    match item {
        StackItem::Array(items) => {
            let key = CompoundKey::Array(items.id());
            detect_compound_cycle(
                key,
                visiting,
                visited,
                items.items(),
                "Circular reference detected while serializing compound",
            )
        }
        StackItem::Struct(items) => {
            let key = CompoundKey::Struct(items.id());
            detect_compound_cycle(
                key,
                visiting,
                visited,
                items.items(),
                "Circular reference detected while serializing compound",
            )
        }
        StackItem::Map(entries) => {
            let key = CompoundKey::Map(entries.id());
            if visited.contains(&key) {
                return Ok(());
            }
            if !visiting.insert(key) {
                return Err("Circular reference detected while serializing map".to_string());
            }
            for (entry_key, entry_value) in entries.iter() {
                detect_stack_item_cycle(&entry_key, visiting, visited)?;
                detect_stack_item_cycle(&entry_value, visiting, visited)?;
            }
            visiting.remove(&key);
            visited.insert(key);
            Ok(())
        }
        _ => Ok(()),
    }
}
fn detect_compound_cycle(
    key: CompoundKey,
    visiting: &mut HashSet<CompoundKey>,
    visited: &mut HashSet<CompoundKey>,
    items: Vec<StackItem>,
    cycle_message: &str,
) -> Result<(), String> {
    if visited.contains(&key) {
        return Ok(());
    }
    if !visiting.insert(key) {
        return Err(cycle_message.to_string());
    }
    for item in items {
        detect_stack_item_cycle(&item, visiting, visited)?;
    }
    visiting.remove(&key);
    visited.insert(key);
    Ok(())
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
                let cloned_key = clone_stack_item_as_immutable(&entry_key, seen, count)?;
                let cloned_value = clone_stack_item_as_immutable(&entry_value, seen, count)?;
                cloned_entries.push((cloned_key, cloned_value));
            }
            let cloned_item = StackItem::from_map(cloned_entries);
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
    }
}
