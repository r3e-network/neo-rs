//! JSON-RPC envelope rendering for host VM stack items.
//!
//! The RPC envelope (`{"type": ..., "value": ...}`) is an RPC-protocol
//! concern, so the renderer lives on the RPC side of the boundary while the
//! `StackItem` model itself stays in `neo-vm`.

use neo_cryptography::Base64;
use neo_vm::{StackItem, StackItemType, VmError};
use serde_json::{Map, Number as JsonNumber, Value};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SizeCheck {
    Immediate,
    Deferred,
}

/// Maximum JSON nesting depth matching C# `Neo.Extensions.VM.StackItemExtensions.MaxToJsonDepth`.
pub const MAX_TO_JSON_DEPTH: usize = 64;

struct RenderBudget {
    remaining: isize,
    size_check: SizeCheck,
}

pub(crate) struct RenderedStackItem {
    pub(crate) value: Value,
    pub(crate) bytes: usize,
}

const STACK_SIZE_ERROR: &str = "Max size reached";
const STACK_CYCLE_ERROR: &str = "Circular reference in stack item";
const STACK_DEPTH_ERROR: &str = "Stack item JSON nesting exceeds the supported depth.";

/// Renders a single stack item as the Neo JSON-RPC stack envelope.
pub fn stack_item_rpc_json(item: &StackItem, max_size: Option<usize>) -> Result<Value, VmError> {
    render_stack_item_with_size_check(item, max_size, SizeCheck::Immediate)
        .map(|rendered| rendered.value)
}

/// Renders with the legacy RPC budget timing.
///
/// The RPC server historically checked the remaining budget after each item was
/// fully rendered, so a circular reference discovered during traversal takes
/// precedence over an already-exhausted size budget.
pub fn stack_item_rpc_json_deferred_size_check(
    item: &StackItem,
    max_size: Option<usize>,
) -> Result<Value, VmError> {
    render_stack_item_with_size_check(item, max_size, SizeCheck::Deferred)
        .map(|rendered| rendered.value)
}

/// Retain the exact size charged by the C#-compatible traversal for invoke results.
pub(crate) fn render_invoke_stack_item(
    item: &StackItem,
    max_size: usize,
) -> Result<RenderedStackItem, String> {
    render_stack_item_with_size_check(item, Some(max_size), SizeCheck::Deferred).map_err(|err| {
        // Expose only the three matching C# serialization failures without
        // the Rust VM's operation/reason wrapper. Preserve other diagnostics.
        if let VmError::InvalidOperation { operation, reason } = &err
            && operation == reason
        {
            match reason.as_str() {
                STACK_SIZE_ERROR => return "Max size reached.".into(),
                STACK_CYCLE_ERROR => return "Circular reference.".into(),
                STACK_DEPTH_ERROR => return reason.clone(),
                _ => {}
            }
        }
        err.to_string()
    })
}

/// Renders top-level stack items with an independent size budget for each item.
pub fn stack_items_rpc_json_per_item(
    items: &[StackItem],
    max_size: usize,
) -> Result<Vec<Value>, VmError> {
    items
        .iter()
        .map(|item| stack_item_rpc_json(item, Some(max_size)))
        .collect()
}

fn render_stack_item_with_size_check(
    item: &StackItem,
    max_size: Option<usize>,
    size_check: SizeCheck,
) -> Result<RenderedStackItem, VmError> {
    let limit = max_size
        .and_then(|value| isize::try_from(value).ok())
        .unwrap_or(isize::MAX);
    let mut budget = RenderBudget {
        remaining: limit,
        size_check,
    };
    let value = match item {
        StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_) => {
            render_stack_item(item, &mut HashSet::new(), &mut budget)?
        }
        _ => render_scalar_stack_item(item, &mut budget)?,
    };
    Ok(RenderedStackItem {
        value,
        bytes: (limit - budget.remaining) as usize,
    })
}

fn render_scalar_stack_item(item: &StackItem, budget: &mut RenderBudget) -> Result<Value, VmError> {
    let type_name = stack_item_type_name(item);
    let mut obj = Map::new();
    obj.insert("type".to_string(), Value::String(type_name.to_string()));
    budget.subtract(11 + type_name.len() as isize)?;

    let value = match item {
        StackItem::Null | StackItem::InteropInterface(_) => None,
        StackItem::Boolean(flag) => {
            budget.subtract(if *flag { 4 } else { 5 })?;
            Some(Value::Bool(*flag))
        }
        StackItem::Integer(integer) => {
            let text = integer.to_string();
            budget.subtract(2 + text.len() as isize)?;
            Some(Value::String(text))
        }
        StackItem::ByteString(bytes) => Some(budget.binary(bytes.as_slice())?),
        StackItem::Buffer(buffer) => Some(buffer.with_data(|data| budget.binary(data))?),
        StackItem::Pointer(pointer) => {
            let pos = pointer.position();
            budget.subtract(pos.to_string().len() as isize)?;
            Some(Value::Number(JsonNumber::from(pos as u64)))
        }
        StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_) => {
            unreachable!("compound stack items use render_stack_item")
        }
    };

    if let Some(value) = value {
        budget.subtract(9)?;
        obj.insert("value".to_string(), value);
    }

    budget.check()?;
    Ok(Value::Object(obj))
}

/// Renders one stack item iteratively so that a chain nested as deep as the
/// engine's `MaxStackSize` limit fits into a small thread stack.
///
/// The traversal order, the cycle set and every budget subtraction are
/// unchanged with respect to the former recursive implementation: the type
/// header subtracts first, a compound subtracts `2 + len - 1` after it inserted
/// its identity and before descending, each map entry subtracts 17 before its
/// key is rendered, and finalisation subtracts 9 before the size check.
fn render_stack_item(
    item: &StackItem,
    context: &mut HashSet<(usize, StackItemType)>,
    budget: &mut RenderBudget,
) -> Result<Value, VmError> {
    /// Per-map-entry progress; a frame that carries a stage is always waiting
    /// for exactly one completed child value.
    enum Stage {
        /// The key was rendered, the entry value is pending.
        AwaitingKey(Value),
        /// The value item still has to be rendered.
        AwaitingValue(StackItem),
    }

    enum Frame {
        List {
            identity: (usize, StackItemType),
            child_depth: usize,
            obj: Map<String, Value>,
            source: std::vec::IntoIter<StackItem>,
            values: Vec<Value>,
        },
        Map {
            identity: (usize, StackItemType),
            child_depth: usize,
            obj: Map<String, Value>,
            source: std::vec::IntoIter<(StackItem, StackItem)>,
            values: Vec<Value>,
            stage: Stage,
        },
    }

    enum Work {
        Render(StackItem, usize),
        Resume(Frame),
    }

    fn finish(
        identity: (usize, StackItemType),
        mut obj: Map<String, Value>,
        values: Vec<Value>,
        context: &mut HashSet<(usize, StackItemType)>,
        budget: &mut RenderBudget,
        rendered: &mut Vec<Value>,
    ) -> Result<(), VmError> {
        context.remove(&identity);
        budget.subtract(9)?;
        obj.insert("value".to_string(), Value::Array(values));
        budget.check()?;
        rendered.push(Value::Object(obj));
        Ok(())
    }

    /// Opens an Array or a Struct: its first element is rendered next, and the
    /// frame resumes the rest once that is done.
    fn open_list(
        identity: (usize, StackItemType),
        child_depth: usize,
        obj: Map<String, Value>,
        len: usize,
        mut source: std::vec::IntoIter<StackItem>,
        work: &mut Vec<Work>,
        context: &mut HashSet<(usize, StackItemType)>,
        budget: &mut RenderBudget,
        rendered: &mut Vec<Value>,
    ) -> Result<(), VmError> {
        if !context.insert(identity) {
            return Err(VmError::invalid_operation_msg(STACK_CYCLE_ERROR));
        }
        budget.subtract(2 + len.saturating_sub(1) as isize)?;
        match source.next() {
            None => finish(identity, obj, Vec::new(), context, budget, rendered)?,
            Some(first) => {
                work.push(Work::Resume(Frame::List {
                    identity,
                    child_depth,
                    obj,
                    source,
                    values: Vec::new(),
                }));
                work.push(Work::Render(first, child_depth));
            }
        }
        Ok(())
    }

    fn pop_child(rendered: &mut Vec<Value>) -> Result<Value, VmError> {
        rendered
            .pop()
            .ok_or_else(|| VmError::invalid_operation_msg("Stack item rendering lost a value"))
    }

    let mut work = vec![Work::Render(item.clone(), 1)];
    let mut rendered: Vec<Value> = Vec::new();

    while let Some(task) = work.pop() {
        match task {
            Work::Render(item, json_depth) => {
                if json_depth > MAX_TO_JSON_DEPTH
                    || (matches!(
                        item,
                        StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
                    ) && json_depth == MAX_TO_JSON_DEPTH)
                {
                    return Err(VmError::invalid_operation_msg(STACK_DEPTH_ERROR));
                }
                let type_name = stack_item_type_name(&item);
                let mut obj = Map::new();
                obj.insert("type".to_string(), Value::String(type_name.to_string()));
                budget.subtract(11 + type_name.len() as isize)?;

                let mut value = None;
                match item {
                    StackItem::Null | StackItem::InteropInterface(_) => {}
                    StackItem::Boolean(flag) => {
                        budget.subtract(if flag { 4 } else { 5 })?;
                        value = Some(Value::Bool(flag));
                    }
                    StackItem::Integer(integer) => {
                        let text = integer.to_string();
                        budget.subtract(2 + text.len() as isize)?;
                        value = Some(Value::String(text));
                    }
                    StackItem::ByteString(bytes) => {
                        value = Some(budget.binary(bytes.as_slice())?);
                    }
                    StackItem::Buffer(buffer) => {
                        value = Some(buffer.with_data(|data| budget.binary(data))?);
                    }
                    StackItem::Pointer(pointer) => {
                        let pos = pointer.position();
                        budget.subtract(pos.to_string().len() as isize)?;
                        value = Some(Value::Number(JsonNumber::from(pos as u64)));
                    }
                    StackItem::Array(array) => {
                        open_list(
                            (array.id(), StackItemType::Array),
                            json_depth + 2,
                            obj,
                            array.len(),
                            array.iter(),
                            &mut work,
                            context,
                            budget,
                            &mut rendered,
                        )?;
                        continue;
                    }
                    StackItem::Struct(structure) => {
                        open_list(
                            (structure.id(), StackItemType::Struct),
                            json_depth + 2,
                            obj,
                            structure.len(),
                            structure.iter(),
                            &mut work,
                            context,
                            budget,
                            &mut rendered,
                        )?;
                        continue;
                    }
                    StackItem::Map(map) => {
                        let identity = (map.id(), StackItemType::Map);
                        if !context.insert(identity) {
                            return Err(VmError::invalid_operation_msg(STACK_CYCLE_ERROR));
                        }
                        budget.subtract(2 + map.len().saturating_sub(1) as isize)?;
                        let child_depth = json_depth + 3;
                        let mut source = map.iter();
                        match source.next() {
                            None => {
                                finish(identity, obj, Vec::new(), context, budget, &mut rendered)?;
                            }
                            Some((key, entry_value)) => {
                                budget.subtract(17)?;
                                work.push(Work::Resume(Frame::Map {
                                    identity,
                                    child_depth,
                                    obj,
                                    source,
                                    values: Vec::new(),
                                    stage: Stage::AwaitingValue(entry_value),
                                }));
                                work.push(Work::Render(key, child_depth));
                            }
                        }
                        continue;
                    }
                }

                if let Some(value) = value {
                    budget.subtract(9)?;
                    obj.insert("value".to_string(), value);
                }

                budget.check()?;
                rendered.push(Value::Object(obj));
            }
            Work::Resume(frame) => match frame {
                Frame::List {
                    identity,
                    child_depth,
                    obj,
                    mut source,
                    mut values,
                } => {
                    // Reserve only after the first child rendered successfully.
                    // Tiny arrays otherwise retain four slots per notification.
                    if values.is_empty() && source.len() < 3 {
                        values.reserve_exact(1 + source.len());
                    }
                    values.push(pop_child(&mut rendered)?);
                    match source.next() {
                        None => {
                            finish(identity, obj, values, context, budget, &mut rendered)?;
                        }
                        Some(child) => {
                            work.push(Work::Resume(Frame::List {
                                identity,
                                child_depth,
                                obj,
                                source,
                                values,
                            }));
                            work.push(Work::Render(child, child_depth));
                        }
                    }
                }
                Frame::Map {
                    identity,
                    child_depth,
                    obj,
                    mut source,
                    mut values,
                    stage,
                } => match stage {
                    Stage::AwaitingValue(entry_value) => {
                        let key = pop_child(&mut rendered)?;
                        work.push(Work::Resume(Frame::Map {
                            identity,
                            child_depth,
                            obj,
                            source,
                            values,
                            stage: Stage::AwaitingKey(key),
                        }));
                        work.push(Work::Render(entry_value, child_depth));
                    }
                    Stage::AwaitingKey(key) => {
                        let entry_value = pop_child(&mut rendered)?;
                        let mut entry = Map::new();
                        entry.insert("key".to_string(), key);
                        entry.insert("value".to_string(), entry_value);
                        values.push(Value::Object(entry));
                        match source.next() {
                            None => {
                                finish(identity, obj, values, context, budget, &mut rendered)?;
                            }
                            Some((next_key, next_value)) => {
                                budget.subtract(17)?;
                                work.push(Work::Resume(Frame::Map {
                                    identity,
                                    child_depth,
                                    obj,
                                    source,
                                    values,
                                    stage: Stage::AwaitingValue(next_value),
                                }));
                                work.push(Work::Render(next_key, child_depth));
                            }
                        }
                    }
                },
            },
        }
    }

    pop_child(&mut rendered)
}

const fn stack_item_type_name(item: &StackItem) -> &'static str {
    match item {
        StackItem::Null => "Any",
        StackItem::Boolean(_) => "Boolean",
        StackItem::Integer(_) => "Integer",
        StackItem::ByteString(_) => "ByteString",
        StackItem::Buffer(_) => "Buffer",
        StackItem::Array(_) => "Array",
        StackItem::Struct(_) => "Struct",
        StackItem::Map(_) => "Map",
        StackItem::Pointer(_) => "Pointer",
        StackItem::InteropInterface(_) => "InteropInterface",
    }
}

impl RenderBudget {
    fn binary(&mut self, data: &[u8]) -> Result<Value, VmError> {
        // Each group emits four padded Base64 bytes. The quotes and the
        // trailing value field cost 2 + 9 more. A leaf has no children
        // whose errors could take precedence over the deferred size check.
        let groups = data.len().div_ceil(3);
        if self.remaining < 11 || groups > (self.remaining - 11) as usize / 4 {
            return Err(VmError::invalid_operation_msg(STACK_SIZE_ERROR));
        }
        self.remaining -= 2 + (4 * groups) as isize;
        Ok(Value::String(Base64::encode(data)))
    }

    fn subtract(&mut self, amount: isize) -> Result<(), VmError> {
        self.remaining = self.remaining.checked_sub(amount).unwrap_or(-1);
        if self.size_check == SizeCheck::Immediate {
            self.check()?;
        }
        Ok(())
    }

    fn check(&self) -> Result<(), VmError> {
        if self.remaining < 0 {
            return Err(VmError::invalid_operation_msg(STACK_SIZE_ERROR));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        stack_item_rpc_json, stack_item_rpc_json_deferred_size_check, stack_items_rpc_json_per_item,
    };
    use neo_vm::{Script, StackItem, VmOrderedDictionary};
    use serde_json::json;

    fn interop_stack_item() -> StackItem {
        #[derive(Debug)]
        struct DummyInterop;
        impl neo_vm::stack_item::InteropInterface for DummyInterop {
            fn interface_type(&self) -> &str {
                "dummy"
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        StackItem::from_interface(DummyInterop)
    }

    #[test]
    fn renders_rpc_stack_item_type_matrix() {
        let mut map = VmOrderedDictionary::new();
        map.insert(
            StackItem::from_byte_string(b"k".to_vec()),
            StackItem::from_i64(9),
        );

        let cases = vec![
            (StackItem::Null, json!({"type": "Any"})),
            (
                StackItem::Boolean(true),
                json!({"type": "Boolean", "value": true}),
            ),
            (
                StackItem::from_i64(42),
                json!({"type": "Integer", "value": "42"}),
            ),
            (
                StackItem::from_byte_string(vec![1, 2]),
                json!({"type": "ByteString", "value": "AQI="}),
            ),
            (
                StackItem::from_buffer(vec![3, 4]),
                json!({"type": "Buffer", "value": "AwQ="}),
            ),
            (
                StackItem::from_pointer(Script::new_from_bytes(Vec::new()).into(), 7),
                json!({"type": "Pointer", "value": 7}),
            ),
            (
                StackItem::from_array(vec![StackItem::Boolean(false)]),
                json!({"type": "Array", "value": [
                    {"type": "Boolean", "value": false}
                ]}),
            ),
            (
                StackItem::from_struct(vec![StackItem::from_i64(1)]),
                json!({"type": "Struct", "value": [
                    {"type": "Integer", "value": "1"}
                ]}),
            ),
            (
                StackItem::from_map(map),
                json!({"type": "Map", "value": [{
                    "key": {"type": "ByteString", "value": "aw=="},
                    "value": {"type": "Integer", "value": "9"}
                }]}),
            ),
            (interop_stack_item(), json!({"type": "InteropInterface"})),
        ];

        for (item, expected) in cases {
            assert_eq!(stack_item_rpc_json(&item, None).unwrap(), expected);
            let size = serde_json::to_vec(&expected).unwrap().len();
            let rendered = super::render_invoke_stack_item(&item, size).unwrap();
            assert_eq!(rendered.bytes, size);
            assert_eq!(rendered.value, expected);
        }
    }

    #[test]
    fn applies_size_budget_per_top_level_item() {
        let items = vec![StackItem::Null, StackItem::Null];
        let values = stack_items_rpc_json_per_item(&items, 14).unwrap();

        assert_eq!(values, vec![json!({"type": "Any"}), json!({"type": "Any"})]);
    }

    #[test]
    fn binary_envelopes_check_padded_lengths_in_both_modes() {
        for n in [0, 1, 2, 3, 4, 49125, 49126, 49128, 49129] {
            for binary in [
                StackItem::from_byte_string(vec![0x81; n]),
                StackItem::from_buffer(vec![0x81; n]),
            ] {
                for item in [binary.clone(), StackItem::from_array(vec![binary])] {
                    let expected = stack_item_rpc_json(&item, None).unwrap();
                    let bytes = serde_json::to_vec(&expected).unwrap().len();
                    for render in [stack_item_rpc_json, stack_item_rpc_json_deferred_size_check] {
                        assert!(render(&item, Some(bytes - 1)).is_err());
                        assert_eq!(render(&item, Some(bytes)).unwrap(), expected);
                        assert_eq!(render(&item, Some(bytes + 1)).unwrap(), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn deferred_binary_checks_preserve_error_order() {
        let array = neo_vm::stack_item::Array::new(vec![StackItem::Null]);
        let cycle = StackItem::Array(array.clone());
        array.set(0, cycle.clone()).unwrap();
        let data = StackItem::from_buffer(vec![1; 512]);
        let first_cycle = StackItem::from_array(vec![cycle.clone(), data.clone()]);
        let first_binary = StackItem::from_array(vec![data, cycle]);
        assert!(
            stack_item_rpc_json(&first_cycle, Some(1))
                .unwrap_err()
                .to_string()
                .contains("Max size reached")
        );
        assert_eq!(
            super::render_invoke_stack_item(&first_cycle, 1)
                .err()
                .as_deref(),
            Some("Circular reference.")
        );
        assert_eq!(
            super::render_invoke_stack_item(&first_binary, 1)
                .err()
                .as_deref(),
            Some("Max size reached.")
        );
        array.set(0, StackItem::Null).unwrap();
    }

    #[test]
    fn reports_max_size_reached() {
        let err = stack_item_rpc_json(&StackItem::Null, Some(13)).unwrap_err();

        assert!(err.to_string().contains("Max size reached"));
    }

    #[test]
    fn reports_circular_reference() {
        let array = neo_vm::stack_item::Array::new(vec![StackItem::Null]);
        let item = StackItem::Array(array.clone());
        array.set(0, item.clone()).unwrap();

        let err = stack_item_rpc_json(&item, None).unwrap_err();

        assert!(err.to_string().contains("Circular reference"));
    }

    #[test]
    fn deferred_size_check_preserves_rpc_circular_reference_precedence() {
        let array = neo_vm::stack_item::Array::new(vec![StackItem::Null]);
        let item = StackItem::Array(array.clone());
        array.set(0, item.clone()).unwrap();

        let err = stack_item_rpc_json_deferred_size_check(&item, Some(1)).unwrap_err();

        assert!(err.to_string().contains("Circular reference"));
    }

    #[test]
    fn deferred_size_check_still_reports_max_size() {
        let err = stack_item_rpc_json_deferred_size_check(&StackItem::Null, Some(13)).unwrap_err();

        assert!(err.to_string().contains("Max size reached"));
    }

    #[test]
    fn enforces_csharp_to_json_depth_limit_64() {
        use neo_vm::VmOrderedDictionary;
        // C# UT_Helper.TestToJsonDepthLimit: 32 nested arrays succeed when deepest
        // is empty (jsonDepth reaches 1 + 31*2 = 63), then adding one array item
        // (depth 65) fails; 31 nested arrays + leaf fits (depth 63 <= 64).
        let root = neo_vm::stack_item::Array::new(Vec::new());
        let mut current = root.clone();
        for _ in 1..32 {
            let child = neo_vm::stack_item::Array::new(Vec::new());
            current.push(StackItem::Array(child.clone())).unwrap();
            current = child;
        }
        assert!(stack_item_rpc_json(&StackItem::Array(root.clone()), None).is_ok());
        current.push(StackItem::from_i64(1)).unwrap();
        let item = StackItem::Array(root);
        let err = stack_item_rpc_json(&item, None).unwrap_err();
        assert_eq!(
            super::render_invoke_stack_item(&item, 65535)
                .err()
                .as_deref(),
            Some("Stack item JSON nesting exceeds the supported depth.")
        );
        assert!(err.to_string().contains("depth"), "got: {err}");

        let shallower = neo_vm::stack_item::Array::new(Vec::new());
        let mut cur_shallow = shallower.clone();
        for _ in 1..31 {
            let child = neo_vm::stack_item::Array::new(Vec::new());
            cur_shallow.push(StackItem::Array(child.clone())).unwrap();
            cur_shallow = child;
        }
        cur_shallow.push(StackItem::from_i64(1)).unwrap();
        assert!(stack_item_rpc_json(&StackItem::Array(shallower), None).is_ok());

        // Map increases depth by 3 per level: 21 nested maps + leaf reaches depth 64
        // for the leaf; replacing leaf with another map at depth 64 fails.
        let map_root = neo_vm::stack_item::Map::new(VmOrderedDictionary::new());
        let mut cur_map = map_root.clone();
        for _ in 1..21 {
            let child = neo_vm::stack_item::Map::new(VmOrderedDictionary::new());
            cur_map
                .set(StackItem::from_i64(1), StackItem::Map(child.clone()))
                .unwrap();
            cur_map = child;
        }
        cur_map
            .set(StackItem::from_i64(1), StackItem::from_i64(1))
            .unwrap();
        assert!(stack_item_rpc_json(&StackItem::Map(map_root.clone()), None).is_ok());
        cur_map
            .set(
                StackItem::from_i64(1),
                StackItem::Map(neo_vm::stack_item::Map::new(VmOrderedDictionary::new())),
            )
            .unwrap();
        let map_err = stack_item_rpc_json(&StackItem::Map(map_root), None).unwrap_err();
        assert!(map_err.to_string().contains("depth"), "got: {map_err}");
    }
}
