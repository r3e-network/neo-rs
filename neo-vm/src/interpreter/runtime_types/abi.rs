use super::*;
use crate::tree_convert::{Compound, Step, TreeWalk, map_entries, rebuild_tree};

/// ABI counterpart of [`release_values`].
pub(crate) fn release_abi_values(values: Vec<AbiStackValue>) {
    let mut pending = values;
    while let Some(mut value) = pending.pop() {
        match &mut value {
            AbiStackValue::Array(items) | AbiStackValue::Struct(items) => pending.append(items),
            AbiStackValue::Map(items) => {
                pending.reserve(items.len().saturating_mul(2));
                for (key, value) in items.drain(..) {
                    pending.push(key);
                    pending.push(value);
                }
            }
            AbiStackValue::Buffer(_)
            | AbiStackValue::Integer(_)
            | AbiStackValue::BigInteger(_)
            | AbiStackValue::ByteString(_)
            | AbiStackValue::Boolean(_)
            | AbiStackValue::Pointer(_)
            | AbiStackValue::Interop(_)
            | AbiStackValue::Iterator(_)
            | AbiStackValue::Null => {}
        }
    }
}

/// Disposes of ABI values that were lent to a host call and not imported back.
#[inline]
pub(crate) fn discard_abi_values(values: Vec<AbiStackValue>) {
    if cfg!(target_arch = "riscv32") {
        // The PolkaVM/riscv32 guest leaks these to avoid talc free-list
        // corruption after a failed host call. Its allocator is reset per
        // execution, so nothing accumulates.
        core::mem::forget(values);
    } else {
        // The host only borrowed the values, so they are still owned here and
        // nothing else frees them.
        release_abi_values(values);
    }
}
/// ABI counterpart of [`nesting_exceeds`].
pub(crate) fn abi_nesting_exceeds(value: &AbiStackValue, limit: usize) -> bool {
    let mut pending: Vec<(&AbiStackValue, usize)> = vec![(value, limit)];
    while let Some((value, limit)) = pending.pop() {
        match value {
            AbiStackValue::Array(items) | AbiStackValue::Struct(items) => {
                let Some(inner) = limit.checked_sub(1) else {
                    return true;
                };
                pending.extend(items.iter().map(|item| (item, inner)));
            }
            AbiStackValue::Map(entries) => {
                let Some(inner) = limit.checked_sub(1) else {
                    return true;
                };
                for (key, value) in entries {
                    pending.push((key, inner));
                    pending.push((value, inner));
                }
            }
            AbiStackValue::Buffer(_)
            | AbiStackValue::Integer(_)
            | AbiStackValue::BigInteger(_)
            | AbiStackValue::ByteString(_)
            | AbiStackValue::Boolean(_)
            | AbiStackValue::Pointer(_)
            | AbiStackValue::Interop(_)
            | AbiStackValue::Iterator(_)
            | AbiStackValue::Null => {}
        }
    }
    false
}
/// Rejects values supplied from outside the interpreter that nest deeper than
/// it allows, before any of them is imported.
pub(crate) fn ensure_abi_nesting(values: &[AbiStackValue]) -> Result<(), String> {
    if values
        .iter()
        .any(|value| abi_nesting_exceeds(value, MAX_COMPOUND_NESTING_DEPTH))
    {
        return Err(NESTING_DEPTH_ERROR.to_string());
    }
    Ok(())
}
#[inline]
pub(crate) fn to_abi_stack(stack: &[StackValue]) -> Vec<AbiStackValue> {
    let mut abi = Vec::with_capacity(stack.len().max(8));
    for item in stack {
        abi.push(to_abi_value(item));
    }
    abi
}

/// Builds the ABI compound of kind `kind` from its converted `children`.
fn abi_close(kind: Compound, children: Vec<AbiStackValue>) -> AbiStackValue {
    match kind {
        Compound::Array => AbiStackValue::Array(children),
        Compound::Struct => AbiStackValue::Struct(children),
        Compound::Map => AbiStackValue::Map(map_entries(children)),
    }
}

/// Lends a value to the host: its bytes are copied, since the interpreter keeps
/// the value itself.
struct Lending;

impl<'a> TreeWalk<&'a StackValue, AbiStackValue, Compound> for Lending {
    type Error = std::convert::Infallible;

    fn enter(
        &mut self,
        value: &'a StackValue,
    ) -> Result<Step<&'a StackValue, AbiStackValue, Compound>, std::convert::Infallible> {
        Ok(match value {
            StackValue::Integer(value) => Step::Leaf(AbiStackValue::Integer(*value)),
            StackValue::BigInteger(bytes) => {
                Step::Leaf(AbiStackValue::BigInteger(clone_bytes(bytes)))
            }
            StackValue::ByteString(bytes) => {
                Step::Leaf(AbiStackValue::ByteString(clone_bytes(bytes)))
            }
            StackValue::Boolean(value) => Step::Leaf(AbiStackValue::Boolean(*value)),
            StackValue::Pointer(value) => Step::Leaf(AbiStackValue::Pointer(*value as i64)),
            StackValue::Buffer(_, bytes) => Step::Leaf(AbiStackValue::Buffer(clone_bytes(bytes))),
            StackValue::Interop(handle) => Step::Leaf(AbiStackValue::Interop(*handle)),
            StackValue::Iterator(handle) => Step::Leaf(AbiStackValue::Iterator(*handle)),
            StackValue::Null => Step::Leaf(AbiStackValue::Null),
            StackValue::Array(_, items) => Step::Compound(Compound::Array, items.iter().collect()),
            StackValue::Struct(_, items) => {
                Step::Compound(Compound::Struct, items.iter().collect())
            }
            StackValue::Map(_, entries) => Step::Compound(
                Compound::Map,
                entries
                    .iter()
                    .flat_map(|(key, value)| [key, value])
                    .collect(),
            ),
        })
    }

    fn close(&mut self, kind: Compound, children: Vec<AbiStackValue>) -> AbiStackValue {
        abi_close(kind, children)
    }
}

pub(crate) fn to_abi_value(value: &StackValue) -> AbiStackValue {
    rebuild_tree(value, &mut Lending)
}

/// Hands a value over to the host, moving its bytes out of the interpreter.
struct HandingOver;

impl TreeWalk<StackValue, AbiStackValue, Compound> for HandingOver {
    type Error = std::convert::Infallible;

    fn enter(
        &mut self,
        mut value: StackValue,
    ) -> Result<Step<StackValue, AbiStackValue, Compound>, std::convert::Infallible> {
        Ok(match &mut value {
            StackValue::Integer(inner) => Step::Leaf(AbiStackValue::Integer(*inner)),
            StackValue::BigInteger(bytes) => {
                Step::Leaf(AbiStackValue::BigInteger(core::mem::take(bytes)))
            }
            StackValue::ByteString(bytes) => {
                Step::Leaf(AbiStackValue::ByteString(core::mem::take(bytes)))
            }
            StackValue::Boolean(inner) => Step::Leaf(AbiStackValue::Boolean(*inner)),
            StackValue::Pointer(inner) => Step::Leaf(AbiStackValue::Pointer(*inner as i64)),
            StackValue::Buffer(_, bytes) => {
                Step::Leaf(AbiStackValue::Buffer(core::mem::take(bytes)))
            }
            StackValue::Interop(handle) => Step::Leaf(AbiStackValue::Interop(*handle)),
            StackValue::Iterator(handle) => Step::Leaf(AbiStackValue::Iterator(*handle)),
            StackValue::Null => Step::Leaf(AbiStackValue::Null),
            StackValue::Array(_, items) => Step::Compound(Compound::Array, core::mem::take(items)),
            StackValue::Struct(_, items) => {
                Step::Compound(Compound::Struct, core::mem::take(items))
            }
            StackValue::Map(_, entries) => Step::Compound(
                Compound::Map,
                core::mem::take(entries)
                    .into_iter()
                    .flat_map(|(key, value)| [key, value])
                    .collect(),
            ),
        })
    }

    fn close(&mut self, kind: Compound, children: Vec<AbiStackValue>) -> AbiStackValue {
        abi_close(kind, children)
    }
}

#[inline]
pub(crate) fn into_abi_value(value: StackValue) -> AbiStackValue {
    rebuild_tree(value, &mut HandingOver)
}

#[inline]
fn clone_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(bytes);
    out
}
