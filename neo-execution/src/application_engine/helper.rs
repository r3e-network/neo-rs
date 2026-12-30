//! ApplicationEngine.Helper - matches C# Neo.SmartContract.ApplicationEngine helper methods exactly
use super::*;
use neo_cryptography::{ECCurve, ECPoint};
use neo_vm::BinarySerializer;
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
                    .map_or_default(|name| format!("[{name}]"))
            );
        }
        if let Some(current_hash) = self.current_script_hash() {
            let _ = writeln!(
                output,
                "CurrentScriptHash={current_hash}{}",
                self.contract_display_name(&current_hash)
                    .map_or_default(|name| format!("[{name}]"))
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
                .map_or_default(|name| format!("[{name}]"));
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
}

pub(super) fn vm_push(engine: &mut ExecutionEngine, item: StackItem) -> Result<(), String> {
    engine.push(item).map_err(|err| err.to_string())
}
pub(super) fn vm_pop(engine: &mut ExecutionEngine) -> Result<StackItem, String> {
    engine.pop().map_err(|err| err.to_string())
}
pub(super) fn vm_push_boolean(engine: &mut ExecutionEngine, value: bool) -> Result<(), String> {
    vm_push(engine, StackItem::from_bool(value))
}
pub(super) fn vm_push_integer(engine: &mut ExecutionEngine, value: i64) -> Result<(), String> {
    vm_push(engine, StackItem::from_int(value))
}
pub(super) fn vm_push_bytes(engine: &mut ExecutionEngine, value: &[u8]) -> Result<(), String> {
    vm_push(engine, StackItem::from_byte_string(value))
}
pub(super) fn vm_push_string(engine: &mut ExecutionEngine, value: String) -> Result<(), String> {
    vm_push(engine, StackItem::from_byte_string(value.into_bytes()))
}
pub(super) fn vm_push_array(
    engine: &mut ExecutionEngine,
    value: Vec<StackItem>,
) -> Result<(), String> {
    vm_push(engine, StackItem::from_array(value))
}
pub(super) fn vm_push_null(engine: &mut ExecutionEngine) -> Result<(), String> {
    vm_push(engine, StackItem::null())
}
pub(super) fn vm_pop_integer(engine: &mut ExecutionEngine) -> Result<i64, String> {
    let item = vm_pop(engine)?;
    let integer = item.into_int().map_err(|e| e.to_string())?;
    integer
        .to_i64()
        .ok_or_else(|| "Integer too large".to_string())
}
pub(super) fn vm_pop_bytes(engine: &mut ExecutionEngine) -> Result<Vec<u8>, String> {
    let item = vm_pop(engine)?;
    if item.is_null() {
        return Err("The argument can't be null.".to_string());
    }
    item.as_bytes().map_err(|e| e.to_string())
}
pub(super) fn vm_pop_array_with_kind_and_id(
    engine: &mut ExecutionEngine,
) -> Result<(Vec<StackItem>, bool, (usize, neo_vm::StackItemType)), String> {
    let item = vm_pop(engine)?;
    match item {
        StackItem::Array(array) => {
            let id = (array.id(), neo_vm::StackItemType::Array);
            Ok((array.into_items(), false, id))
        }
        StackItem::Struct(struct_item) => {
            let id = (struct_item.id(), neo_vm::StackItemType::Struct);
            Ok((struct_item.into_items(), true, id))
        }
        _ => Err("Expected array".to_string()),
    }
}
pub(super) fn vm_pop_array_with_kind(
    engine: &mut ExecutionEngine,
) -> Result<(Vec<StackItem>, bool), String> {
    vm_pop_array_with_kind_and_id(engine).map(|(items, is_struct, _)| (items, is_struct))
}
pub(super) fn vm_pop_array(engine: &mut ExecutionEngine) -> Result<Vec<StackItem>, String> {
    vm_pop_array_with_kind(engine).map(|(items, _)| items)
}
pub(super) fn vm_peek_is_null(engine: &ExecutionEngine, index: usize) -> Result<bool, String> {
    let item = engine.peek(index).map_err(|err| err.to_string())?;
    Ok(item.is_null())
}
impl ApplicationEngine {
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
        self.ensure_notification_size_with_root(state, None)
    }
    /// Ensures notification size and cycle limits while tracking the root compound identity.
    pub fn ensure_notification_size_with_root(
        &self,
        state: &[StackItem],
        root_identity: Option<(usize, neo_vm::StackItemType)>,
    ) -> Result<(), String> {
        let limits = self.execution_limits();
        BinarySerializer::check_array_serialized_size_with_root(
            state,
            root_identity,
            MAX_NOTIFICATION_SIZE,
            limits.max_stack_size as usize,
        )
        .map_err(|err| {
            // C# `BinarySerializer.Serialize` throws `NotSupportedException` for cyclic
            // graphs and unsupported stack item types.
            if err.starts_with("Circular reference detected while serializing")
                || err == "Unsupported stack item type"
            {
                "Specified method is not supported.".to_string()
            } else {
                err
            }
        })
    }
    /// Sends a notification once all validation passes.
    /// The container can be None for system invocations (OnPersist/PostPersist).
    pub fn send_notification(
        &mut self,
        script_hash: UInt160,
        event_name: impl Into<std::borrow::Cow<'static, str>>,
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
        event_name: impl Into<std::borrow::Cow<'static, str>>,
        state: Vec<StackItem>,
    ) -> Result<i64, String> {
        self.send_notification_counted_with_kind(script_hash, event_name, state, false)
    }
    /// Sends a notification preserving whether `state` was a `Struct`.
    pub fn send_notification_counted_with_kind(
        &mut self,
        script_hash: UInt160,
        event_name: impl Into<std::borrow::Cow<'static, str>>,
        state: Vec<StackItem>,
        is_struct: bool,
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
        let (copied, count) = into_notification_state_counted(state)?;
        let notification = NotifyEventArgs::new_with_container_kind(
            container,
            script_hash,
            event_name,
            copied,
            is_struct,
        );
        self.emit_notify_event(notification);
        if let Some(state_arc) = self.active_context_state.as_ref() {
            let mut exec_state = state_arc.lock();
            exec_state.notification_count = exec_state.notification_count.saturating_add(1);
        }
        Ok(count)
    }
    /// Helper to get notifications (matches C# `NotifyEventArgs.ToStackItem(engine)`
    /// across `HF_Domovoi`: deep-copy immutable state post-Domovoi, shared read-only `State`
    /// array pre-Domovoi).
    pub fn get_notifications(&self, hash: Option<UInt160>) -> Result<Vec<StackItem>, String> {
        let count = self.count_matching_notifications(hash);
        if count > self.execution_limits().max_stack_size as usize {
            return Err("Too many notifications".to_string());
        }
        self.build_notifications_array(hash, count)
    }

    pub(crate) fn count_matching_notifications(&self, hash: Option<UInt160>) -> usize {
        self.notifications()
            .iter()
            .filter(|notification| hash.is_none_or(|expected| notification.script_hash == expected))
            .count()
    }

    pub(crate) fn build_notifications_array(
        &self,
        hash: Option<UInt160>,
        capacity: usize,
    ) -> Result<Vec<StackItem>, String> {
        let mut result = Vec::with_capacity(capacity);
        for notification in self.notifications() {
            if hash.is_none_or(|expected| notification.script_hash == expected) {
                result.push(notification_to_stack_item_for_engine(notification)?);
            }
        }
        Ok(result)
    }
}

fn notification_to_stack_item_for_engine(
    notification: &NotifyEventArgs,
) -> Result<StackItem, String> {
    // Neo v3.11.6 (`NotifyEventArgs.cs:66-74`, PR #4883): unconditionally deep-copy
    // into a fresh immutable `Array` on every call.
    let all_immutable_primitives = notification.state.iter().all(|item| {
        matches!(
            item,
            StackItem::Null
                | StackItem::Boolean(_)
                | StackItem::Integer(_)
                | StackItem::ByteString(_)
                | StackItem::Pointer(_)
                | StackItem::InteropInterface(_)
        )
    });
    let copied = if all_immutable_primitives {
        notification.state.clone()
    } else {
        clone_notification_state_counted(&notification.state)?.0
    };
    let state_item = if notification.is_struct {
        let item = StackItem::from_struct(copied);
        if let StackItem::Struct(st) = &item {
            st.set_read_only(true);
        }
        item
    } else {
        let item = StackItem::from_array(copied);
        if let StackItem::Array(arr) = &item {
            arr.set_read_only(true);
        }
        item
    };

    Ok(StackItem::from_array(vec![
        StackItem::from_byte_string(notification.script_hash.as_byte_slice().as_slice()),
        StackItem::from_byte_string(notification.event_name.as_bytes()),
        state_item,
    ]))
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
/// C# v3.11.2 `StackItem.DeepCopy(asImmutable, out count)` over owned state:
/// primitive-only state is already immutable (buffers become byte strings), so
/// the caller's items can be kept without copying their payloads.
fn into_notification_state_counted(
    mut state: Vec<StackItem>,
) -> Result<(Vec<StackItem>, i64), String> {
    let mut all_primitive = true;
    let mut has_buffer = false;
    for item in &state {
        match item {
            StackItem::Null
            | StackItem::Boolean(_)
            | StackItem::Integer(_)
            | StackItem::ByteString(_)
            | StackItem::Pointer(_)
            | StackItem::InteropInterface(_) => {}
            StackItem::Buffer(_) => has_buffer = true,
            _ => {
                all_primitive = false;
                break;
            }
        }
    }
    if all_primitive {
        let count = 1i64 + state.len() as i64;
        if has_buffer {
            for item in &mut state {
                if let StackItem::Buffer(_) = item {
                    let owned = std::mem::replace(item, StackItem::Null);
                    if let StackItem::Buffer(buffer) = owned {
                        *item = StackItem::from_byte_string(buffer.data());
                    }
                }
            }
        }
        return Ok((state, count));
    }
    clone_notification_state_counted(&state)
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
    root: &StackItem,
    seen: &mut HashMap<CompoundKey, StackItem>,
    count: &mut i64,
) -> Result<StackItem, String> {
    enum Sink {
        Array(neo_vm::stack_item::Array),
        Struct(neo_vm::stack_item::Struct),
        Map {
            map: neo_vm::stack_item::Map,
            keys: std::vec::IntoIter<StackItem>,
            values: std::vec::IntoIter<StackItem>,
            pending_key: Option<StackItem>,
        },
    }

    struct Frame {
        sink: Sink,
        target: StackItem,
        source: std::vec::IntoIter<StackItem>,
    }

    fn clone_leaf(item: &StackItem) -> Option<StackItem> {
        match item {
            StackItem::Null => Some(StackItem::Null),
            StackItem::Boolean(value) => Some(StackItem::Boolean(*value)),
            StackItem::Integer(value) => Some(StackItem::Integer(value.clone())),
            StackItem::ByteString(bytes) => Some(StackItem::ByteString(bytes.clone())),
            // C# Buffer.DeepCopy(asImmutable: true) stores a ByteString copy.
            StackItem::Buffer(buffer) => Some(StackItem::from_byte_string(buffer.data())),
            StackItem::Pointer(pointer) => Some(StackItem::Pointer(pointer.clone())),
            StackItem::InteropInterface(iface) => Some(StackItem::InteropInterface(iface.clone())),
            _ => None,
        }
    }

    fn open_frame(
        item: &StackItem,
        seen: &mut HashMap<CompoundKey, StackItem>,
    ) -> Option<Result<Frame, StackItem>> {
        match item {
            StackItem::Array(items) => {
                let key = CompoundKey::Array(items.id());
                if let Some(existing) = seen.get(&key) {
                    return Some(Err(existing.clone()));
                }
                let copy = neo_vm::stack_item::Array::new(Vec::new());
                let target = StackItem::Array(copy.clone());
                seen.insert(key, target.clone());
                Some(Ok(Frame {
                    sink: Sink::Array(copy),
                    target,
                    source: items.items().into_iter(),
                }))
            }
            StackItem::Struct(items) => {
                let key = CompoundKey::Struct(items.id());
                if let Some(existing) = seen.get(&key) {
                    return Some(Err(existing.clone()));
                }
                let copy = neo_vm::stack_item::Struct::new(Vec::new());
                let target = StackItem::Struct(copy.clone());
                seen.insert(key, target.clone());
                Some(Ok(Frame {
                    sink: Sink::Struct(copy),
                    target,
                    source: items.items().into_iter(),
                }))
            }
            StackItem::Map(entries) => {
                let key = CompoundKey::Map(entries.id());
                if let Some(existing) = seen.get(&key) {
                    return Some(Err(existing.clone()));
                }
                let copy = neo_vm::stack_item::Map::new(Vec::new());
                let target = StackItem::Map(copy.clone());
                seen.insert(key, target.clone());
                let mut keys = Vec::with_capacity(entries.len());
                let mut values = Vec::with_capacity(entries.len());
                for (entry_key, entry_value) in entries {
                    // C# `Map.DeepCopy` copies primitive keys directly without incrementing `count`.
                    keys.push(entry_key);
                    values.push(entry_value);
                }
                Some(Ok(Frame {
                    sink: Sink::Map {
                        map: copy,
                        keys: keys.into_iter(),
                        values: values.into_iter(),
                        pending_key: None,
                    },
                    target,
                    source: Vec::new().into_iter(),
                }))
            }
            _ => None,
        }
    }

    fn next_child(frame: &mut Frame) -> Option<StackItem> {
        match &mut frame.sink {
            Sink::Array(_) | Sink::Struct(_) => frame.source.next(),
            Sink::Map {
                keys,
                values,
                pending_key,
                ..
            } => {
                let key = keys.next()?;
                let value = values.next()?;
                *pending_key = Some(key);
                Some(value)
            }
        }
    }

    fn accept_child(frame: &mut Frame, value: StackItem) -> Result<(), String> {
        match &mut frame.sink {
            Sink::Array(arr) => {
                let _ = arr.push(value);
                Ok(())
            }
            Sink::Struct(s) => {
                let _ = s.push(value);
                Ok(())
            }
            Sink::Map {
                map, pending_key, ..
            } => {
                if let Some(key) = pending_key.take() {
                    map.set(key, value).map_err(|e| e.to_string())?;
                }
                Ok(())
            }
        }
    }

    fn finish_frame(frame: Frame) -> StackItem {
        match &frame.target {
            StackItem::Array(arr) => arr.set_read_only(true),
            StackItem::Struct(s) => s.set_read_only(true),
            StackItem::Map(map) => map.set_read_only(true),
            _ => {}
        }
        frame.target
    }

    let mut frames: Vec<Frame> = Vec::new();
    let mut pending = Some(root.clone());
    let mut cloned = StackItem::Null;

    loop {
        if let Some(item) = pending.take() {
            // C# counts every visited item, including repeated references.
            *count += 1;
            if let Some(leaf) = clone_leaf(&item) {
                cloned = leaf;
            } else {
                match open_frame(&item, seen) {
                    Some(Ok(mut frame)) => match next_child(&mut frame) {
                        Some(child) => {
                            frames.push(frame);
                            pending = Some(child);
                            continue;
                        }
                        None => {
                            cloned = finish_frame(frame);
                        }
                    },
                    Some(Err(existing)) => {
                        cloned = existing;
                    }
                    None => unreachable!("all StackItem variants handled"),
                }
            }
        }

        let Some(top) = frames.last_mut() else {
            return Ok(cloned);
        };
        let value = std::mem::replace(&mut cloned, StackItem::Null);
        accept_child(top, value)?;

        if let Some(next) = next_child(top) {
            pending = Some(next);
        } else {
            let frame = frames.pop().expect("open frame");
            cloned = finish_frame(frame);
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
    fn into_notification_state_counted_keeps_primitive_state_without_copying() {
        let state = vec![
            StackItem::from_byte_string(vec![1u8, 2, 3]),
            StackItem::null(),
            StackItem::from_i64(42),
            StackItem::from_buffer(vec![4u8, 5]),
        ];
        let (converted, count) = into_notification_state_counted(state).expect("convert state");
        assert_eq!(count, 5);
        assert_eq!(
            converted,
            vec![
                StackItem::from_byte_string(vec![1u8, 2, 3]),
                StackItem::Null,
                StackItem::from_i64(42),
                StackItem::from_byte_string(vec![4u8, 5]),
            ]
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

    #[test]
    fn clone_notification_state_handles_deep_nesting_and_cycles_without_stack_overflow() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut deep = StackItem::from_array(Vec::<StackItem>::new());
                for _ in 0..50_000 {
                    deep = StackItem::from_array(vec![deep]);
                }
                let (cloned, count) =
                    clone_notification_state_counted(&[deep]).expect("clone deep");
                assert_eq!(count, 50_002);
                assert_eq!(cloned.len(), 1);

                let cyc_arr = neo_vm::stack_item::Array::new(Vec::new());
                cyc_arr.push(StackItem::Array(cyc_arr.clone())).unwrap();
                let (cloned_cyc, cyc_count) =
                    clone_notification_state_counted(&[StackItem::Array(cyc_arr.clone())])
                        .expect("clone cycle");
                assert!(cyc_count >= 2);
                let StackItem::Array(cloned_root) = &cloned_cyc[0] else {
                    panic!("expected cloned cyclic array");
                };
                assert!(cloned_root.is_read_only());
                cyc_arr.clear().unwrap();
            })
            .expect("spawn small-stack test thread")
            .join()
            .expect("deep notification clone should not overflow stack");
    }

    #[test]
    fn notification_to_stack_item_always_deep_copies_state() {
        let inner = StackItem::from_array(vec![StackItem::from_int(7)]);
        let (copied, _) = clone_notification_state_counted(&[inner]).expect("initial deep copy");
        let notification = NotifyEventArgs::new_with_optional_container(
            None,
            UInt160::zero(),
            "Evt".to_string(),
            copied,
        );

        // Neo v3.11.6 (PR #4883): NotifyEventArgs.ToStackItem unconditionally
        // deep-copies `State` and nested compounds as fresh read-only instances.
        let post_a = notification_to_stack_item_for_engine(&notification).expect("copy A");
        let post_b = notification_to_stack_item_for_engine(&notification).expect("copy B");
        let (StackItem::Array(post_a_outer), StackItem::Array(post_b_outer)) = (&post_a, &post_b)
        else {
            panic!("expected outer notification arrays");
        };
        let (StackItem::Array(post_state_a), StackItem::Array(post_state_b)) = (
            &post_a_outer.get(2).expect("state A"),
            &post_b_outer.get(2).expect("state B"),
        ) else {
            panic!("expected State arrays");
        };
        assert!(post_state_a.is_read_only());
        assert!(post_state_b.is_read_only());
        assert_ne!(
            post_state_a.id(),
            post_state_b.id(),
            "GetNotifications must allocate a fresh State array per call"
        );
        let (StackItem::Array(post_inner_a), StackItem::Array(post_inner_b)) = (
            &post_state_a.get(0).expect("inner A"),
            &post_state_b.get(0).expect("inner B"),
        ) else {
            panic!("expected inner nested arrays");
        };
        assert!(post_inner_a.is_read_only());
        assert!(post_inner_b.is_read_only());
        assert_ne!(
            post_inner_a.id(),
            post_inner_b.id(),
            "GetNotifications must deep-copy nested compounds"
        );
    }

    #[test]
    fn test_notify_preserves_struct_type() {
        let notif = NotifyEventArgs::new_with_container_kind(
            None,
            UInt160::zero(),
            "StructEvt".to_string(),
            vec![StackItem::from_int(9)],
            true,
        );
        assert!(matches!(notif.shared_state_array(), StackItem::Struct(_)));
        let item = notification_to_stack_item_for_engine(&notif).expect("stack item");
        let StackItem::Array(outer) = item else {
            panic!("expected outer notification array");
        };
        let StackItem::Struct(state) = outer.get(2).expect("state") else {
            panic!("expected Struct state container");
        };
        assert!(state.is_read_only());
        assert_eq!(state.len(), 1);
    }

    #[test]
    fn cyclic_root_notify_reports_unsupported() {
        let engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::new(neo_storage::persistence::PersistenceDataCache::new(false)),
            None,
            ProtocolSettings::default(),
            10_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");
        let arr =
            neo_vm::stack_item::Array::new(vec![StackItem::from_byte_string(vec![0xAA; 508])]);
        arr.push(StackItem::Array(arr.clone())).unwrap();
        let items = vec![
            StackItem::from_byte_string(vec![0xAA; 508]),
            StackItem::Array(arr.clone()),
        ];
        let err = engine
            .ensure_notification_size_with_root(
                &items,
                Some((arr.id(), neo_vm::StackItemType::Array)),
            )
            .unwrap_err();
        assert_eq!(err, "Specified method is not supported.");
    }

    #[test]
    fn contract_id_cache_cleared_on_reset_and_cache_update() {
        let block = Arc::new(neo_protocol::payloads::Block::new());
        let mut engine = ApplicationEngine::new(
            TriggerType::OnPersist,
            None,
            Arc::new(neo_storage::persistence::PersistenceDataCache::new(false)),
            Some(neo_protocol::payloads::Block::new()),
            ProtocolSettings::default(),
            10_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");
        let hash = UInt160::from([0x42; 20]);
        engine.current_contract_id_cache.set(Some((hash, 7)));
        engine.remove_contract_cache(&hash);
        assert_eq!(engine.current_contract_id_cache.get(), None);

        engine.current_contract_id_cache.set(Some((hash, 9)));
        let snapshot = Arc::new(neo_storage::persistence::PersistenceDataCache::new(false));
        assert!(engine.try_reset_for_next_on_persist(snapshot, block));
        assert_eq!(engine.current_contract_id_cache.get(), None);
    }
}
