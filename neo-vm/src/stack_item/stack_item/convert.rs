use super::*;
use crate::tree_convert::{Compound, Step, TreeWalk, convert_tree, map_entries};

impl TryFrom<StackValue> for StackItem {
    type Error = VmError;

    fn try_from(value: StackValue) -> VmResult<Self> {
        convert_tree(value, &mut FromRuntimeValue)
    }
}

/// The conversion of a runtime value into a stack item.
struct FromRuntimeValue;

impl TreeWalk<StackValue, StackItem, Compound> for FromRuntimeValue {
    type Error = VmError;

    fn enter(&mut self, value: StackValue) -> VmResult<Step<StackValue, StackItem, Compound>> {
        Ok(match value {
            StackValue::Integer(value) => Step::Leaf(StackItem::from_i64(value)),
            StackValue::BigInteger(bytes) => {
                Step::Leaf(StackItem::from_int(BigInt::from_signed_bytes_le(&bytes)))
            }
            StackValue::ByteString(bytes) => Step::Leaf(StackItem::from_byte_string(bytes)),
            StackValue::Buffer(bytes) => Step::Leaf(StackItem::from_buffer(bytes)),
            StackValue::Boolean(value) => Step::Leaf(StackItem::from_bool(value)),
            StackValue::Null => Step::Leaf(StackItem::Null),
            StackValue::Pointer(_) | StackValue::Interop(_) | StackValue::Iterator(_) => {
                return Err(VmError::invalid_operation_msg(format!(
                    "Cannot convert {value:?} into neo-vm StackItem without host runtime identity"
                )));
            }
            StackValue::Array(items) => Step::Compound(Compound::Array, items),
            StackValue::Struct(items) => Step::Compound(Compound::Struct, items),
            StackValue::Map(entries) => Step::Compound(
                Compound::Map,
                entries
                    .into_iter()
                    .flat_map(|(key, value)| [key, value])
                    .collect(),
            ),
        })
    }

    fn close(&mut self, kind: Compound, items: Vec<StackItem>) -> StackItem {
        match kind {
            Compound::Array => StackItem::from_array(items),
            Compound::Struct => StackItem::from_struct(items),
            Compound::Map => {
                let entries = map_entries(items);
                let mut map = VmOrderedDictionary::with_capacity(entries.len());
                for (key, value) in entries {
                    let _ = map.insert(key, value);
                }
                StackItem::from_map(map)
            }
        }
    }
}

impl TryFrom<StackItem> for StackValue {
    type Error = VmError;

    fn try_from(value: StackItem) -> VmResult<Self> {
        convert_tree(value, &mut IntoRuntimeValue { visited_nodes: 0 })
    }
}

/// Hard node-visit ceiling for [`IntoRuntimeValue`] so cyclic or exponentially
/// shared compound graphs fail cleanly instead of exhausting memory.
const MAX_CONVERT_NODES: usize = 65_536;

/// The conversion of a stack item into a runtime value.
struct IntoRuntimeValue {
    visited_nodes: usize,
}

impl TreeWalk<StackItem, StackValue, Compound> for IntoRuntimeValue {
    type Error = VmError;

    fn enter(&mut self, value: StackItem) -> VmResult<Step<StackItem, StackValue, Compound>> {
        self.visited_nodes += 1;
        if self.visited_nodes > MAX_CONVERT_NODES {
            return Err(VmError::invalid_operation_msg(
                "Compound item exceeds conversion node limit",
            ));
        }
        Ok(match value {
            StackItem::Null => Step::Leaf(StackValue::Null),
            StackItem::Boolean(value) => Step::Leaf(StackValue::Boolean(value)),
            StackItem::Integer(value) => Step::Leaf(match value.to_i64() {
                Some(value) => StackValue::Integer(value),
                None => StackValue::BigInteger(value.to_signed_bytes_le()),
            }),
            StackItem::ByteString(bytes) => Step::Leaf(StackValue::ByteString(bytes)),
            StackItem::Buffer(buffer) => Step::Leaf(StackValue::Buffer(buffer.data())),
            StackItem::Pointer(pointer) => {
                let position = i64::try_from(pointer.position()).map_err(|_| {
                    VmError::overflow("StackItem pointer position does not fit neo-vm-rs i64")
                })?;
                Step::Leaf(StackValue::Pointer(position))
            }
            StackItem::InteropInterface(_) => {
                return Err(VmError::invalid_operation_msg(
                    "Cannot convert InteropInterface into neo-vm-rs StackValue without a host handle",
                ));
            }
            StackItem::Array(array) => Step::Compound(Compound::Array, array.items()),
            StackItem::Struct(structure) => Step::Compound(Compound::Struct, structure.items()),
            StackItem::Map(map) => Step::Compound(
                Compound::Map,
                map.iter().flat_map(|(key, entry)| [key, entry]).collect(),
            ),
        })
    }

    fn close(&mut self, kind: Compound, items: Vec<StackValue>) -> StackValue {
        match kind {
            Compound::Array => StackValue::Array(items),
            Compound::Struct => StackValue::Struct(items),
            Compound::Map => StackValue::Map(map_entries(items)),
        }
    }
}
