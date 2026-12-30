#![allow(clippy::mutable_key_type, unsafe_code)]

//! BinarySerializer - aligns with `Neo.SmartContract.BinarySerializer`.

use crate::ExecutionEngineLimits;
use crate::MAX_ITEM_SIZE;
use crate::StackItem;
use crate::StackItemType;
use crate::StackValue;
use crate::reference_counter::ReferenceCounter;
use crate::stack_item::{VmBytes, VmInteger};
use neo_primitives::codec::var_int;
use neo_primitives::codec::{IoError, MemoryReader};
use num_bigint::BigInt;
use rustc_hash::FxHashSet;

#[inline(always)]
fn encode_signed_i128_le(value: i128) -> ([u8; 16], usize) {
    if value == 0 {
        return ([0u8; 16], 0);
    }
    // Exact minimal two's-complement byte length using a single `leading_zeros`:
    // positive values need `(128 - lz) + 1` bits (sign bit 0); negative values
    // need `(128 - (!v).leading_zeros()) + 1` bits (sign bit 1).
    let bits = if value > 0 {
        129 - (value as u128).leading_zeros()
    } else {
        129 - (!(value as u128)).leading_zeros()
    };
    let len = ((bits + 7) >> 3) as usize;
    (value.to_le_bytes(), len)
}

#[inline(always)]
fn decode_signed_int_le(bytes: &[u8]) -> VmInteger {
    let len = bytes.len();
    if len == 0 {
        return VmInteger::small(0);
    }
    if len <= 16 {
        // SAFETY: `1 <= len <= 16`, so `bytes.get_unchecked(len - 1)` is in-bounds
        // and copying `len` bytes into a 16-byte stack buffer cannot overflow.
        unsafe {
            let fill = if (*bytes.get_unchecked(len - 1) & 0x80) != 0 {
                0xFFu8
            } else {
                0x00u8
            };
            let mut buf = [fill; 16];
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.as_mut_ptr(), len);
            return VmInteger::from_i128(i128::from_le_bytes(buf));
        }
    }
    VmInteger::from_bigint(BigInt::from_signed_bytes_le(bytes))
}

/// Binary serializer helpers for VM stack items.
#[derive(Debug, Clone, Copy)]
pub struct BinarySerializer;

#[derive(Debug, Clone, Copy)]
struct ContainerDescriptor {
    item_type: StackItemType,
    element_count: usize,
}

#[derive(Debug)]
enum PendingItem {
    Value(StackItem),
    Container(ContainerDescriptor),
}

#[derive(Debug, Clone, Copy)]
enum StackValueContainerKind {
    Array,
    Struct,
    Map,
}

#[derive(Debug, Clone, Copy)]
struct StackValueContainerDescriptor {
    kind: StackValueContainerKind,
    element_count: usize,
}

#[derive(Debug)]
enum PendingStackValue {
    Value(StackValue),
    Container(StackValueContainerDescriptor),
}

impl BinarySerializer {
    const MAX_INTEGER_SIZE: usize = 32;
    /// Mirrors `ExecutionEngineLimits.MaxItemSize` (`ushort.MaxValue * 2`) so the
    /// default path agrees with the VM's configured limits.
    const DEFAULT_MAX_ITEM_SIZE: usize = MAX_ITEM_SIZE;

    /// Deserialize a [`StackItem`] from the provided buffer using VM limits.
    pub fn deserialize(
        data: &[u8],
        limits: &ExecutionEngineLimits,
        reference_counter: Option<ReferenceCounter>,
    ) -> Result<StackItem, String> {
        Self::deserialize_with_bytes_read(data, limits, reference_counter).map(|(item, _)| item)
    }

    /// Serialize a mutable stack item directly into a [`VmBytes`], using a
    /// stack-allocated fast path and lock-free `with_items_fast` for flat
    /// primitive arrays/structs before falling back to [`Self::serialize_to_vm_bytes`].
    #[inline]
    pub fn serialize_to_vm_bytes_mut(
        item: &mut StackItem,
        limits: &ExecutionEngineLimits,
    ) -> Result<VmBytes, String> {
        let max_size = limits.max_item_size as usize;
        let max_items = limits.max_stack_size as usize;
        if let Some(res) = Self::try_serialize_flat_stack_buf(item, max_size, max_items) {
            return res;
        }
        Self::serialize_to_vm_bytes(item, limits)
    }

    #[inline]
    fn write_primitive_to_slice(item: &StackItem, buf: &mut [u8], pos: &mut usize) -> Option<()> {
        match item {
            StackItem::Null => {
                if *pos >= buf.len() {
                    return None;
                }
                buf[*pos] = StackItemType::Any.to_byte();
                *pos += 1;
                Some(())
            }
            StackItem::Boolean(v) => {
                if *pos + 2 > buf.len() {
                    return None;
                }
                buf[*pos] = StackItemType::Boolean.to_byte();
                buf[*pos + 1] = u8::from(*v);
                *pos += 2;
                Some(())
            }
            StackItem::Integer(integer) => {
                let v = integer.to_i128()?;
                let (encoded, n) = encode_signed_i128_le(v);
                if *pos + 2 + n > buf.len() {
                    return None;
                }
                buf[*pos] = StackItemType::Integer.to_byte();
                buf[*pos + 1] = n as u8;
                if n > 0 {
                    buf[*pos + 2..*pos + 2 + n].copy_from_slice(&encoded[..n]);
                }
                *pos += 2 + n;
                Some(())
            }
            StackItem::ByteString(bytes) => {
                let n = bytes.len();
                if n >= var_int::VAR_INT_U16_MARKER as usize || *pos + 2 + n > buf.len() {
                    return None;
                }
                buf[*pos] = StackItemType::ByteString.to_byte();
                buf[*pos + 1] = n as u8;
                if n > 0 {
                    buf[*pos + 2..*pos + 2 + n].copy_from_slice(bytes);
                }
                *pos += 2 + n;
                Some(())
            }
            _ => None,
        }
    }

    #[inline]
    fn try_serialize_flat_stack_buf(
        item: &mut StackItem,
        max_size: usize,
        max_items: usize,
    ) -> Option<Result<VmBytes, String>> {
        if max_items == 0 {
            return Some(Err("Too many items".to_string()));
        }
        let mut buf = [0u8; 256];
        let mut pos = 0usize;
        match item {
            StackItem::Array(arr) => {
                let tag = StackItemType::Array.to_byte();
                arr.with_items_fast(|elements| {
                    let count = elements.len();
                    if count >= var_int::VAR_INT_U16_MARKER as usize {
                        return None;
                    }
                    if count >= max_items {
                        return Some(Err("Too many items".to_string()));
                    }
                    buf[0] = tag;
                    buf[1] = count as u8;
                    pos = 2;
                    for elem in elements.iter() {
                        Self::write_primitive_to_slice(elem, &mut buf, &mut pos)?;
                    }
                    if pos > max_size {
                        return Some(Err("Serialized data exceeds limit".to_string()));
                    }
                    Some(Ok(VmBytes::from_slice(&buf[..pos])))
                })
            }
            StackItem::Struct(st) => {
                let tag = StackItemType::Struct.to_byte();
                st.with_items_fast(|elements| {
                    let count = elements.len();
                    if count >= var_int::VAR_INT_U16_MARKER as usize {
                        return None;
                    }
                    if count >= max_items {
                        return Some(Err("Too many items".to_string()));
                    }
                    buf[0] = tag;
                    buf[1] = count as u8;
                    pos = 2;
                    for elem in elements.iter() {
                        Self::write_primitive_to_slice(elem, &mut buf, &mut pos)?;
                    }
                    if pos > max_size {
                        return Some(Err("Serialized data exceeds limit".to_string()));
                    }
                    Some(Ok(VmBytes::from_slice(&buf[..pos])))
                })
            }
            _ => {
                Self::write_primitive_to_slice(item, &mut buf, &mut pos)?;
                if pos > max_size {
                    return Some(Err("Serialized data exceeds limit".to_string()));
                }
                Some(Ok(VmBytes::from_slice(&buf[..pos])))
            }
        }
    }

    /// Deserialize a [`StackItem`] and return the stream `bytes_read` count
    /// matching C# `BinarySerializer.Deserialize(..., out int bytesRead)`.
    pub fn deserialize_with_bytes_read(
        data: &[u8],
        limits: &ExecutionEngineLimits,
        reference_counter: Option<ReferenceCounter>,
    ) -> Result<(StackItem, i64), String> {
        let mut reader = MemoryReader::new(data);
        Self::deserialize_with_limits_and_bytes_read(
            &mut reader,
            limits.max_item_size,
            limits.max_stack_size,
            reference_counter,
        )
    }

    /// Deserialize using explicit limits (mirrors the C# overload).
    ///
    /// The `reference_counter` argument is accepted for signature compatibility
    /// with the caller-supplied entry point but is not consumed during decode.
    pub fn deserialize_with_limits(
        reader: &mut MemoryReader<'_>,
        max_size: u32,
        max_items: u32,
        reference_counter: Option<ReferenceCounter>,
    ) -> Result<StackItem, String> {
        Self::deserialize_with_limits_and_bytes_read(reader, max_size, max_items, reference_counter)
            .map(|(item, _)| item)
    }

    /// Deserialize using explicit limits and return `(item, bytes_read)`.
    pub fn deserialize_with_limits_and_bytes_read(
        reader: &mut MemoryReader<'_>,
        max_size: u32,
        max_items: u32,
        _reference_counter: Option<ReferenceCounter>,
    ) -> Result<(StackItem, i64), String> {
        // Fast single-pass bounded-recursion decoder (depth <= 32): avoids
        // allocating both `pending: Vec<PendingItem>` and `constructed: Vec<StackItem>`
        // heap buffers while enforcing the exact C# `max_items`, `max_size`, and
        // `bytes_read` rules. Deeply nested payloads (> 32) fall back seamlessly
        // to the iterative decoder below from `start_pos`.
        const MAX_DIRECT_DEPTH: usize = 32;
        enum DirectOutcome {
            Ok(StackItem),
            TooDeep,
            Err(String),
        }
        struct DirectCursor<'a> {
            base: *const u8,
            cur: *const u8,
            end: *const u8,
            _marker: core::marker::PhantomData<&'a [u8]>,
        }
        impl<'a> DirectCursor<'a> {
            #[inline(always)]
            fn new(slice: &'a [u8], pos: usize) -> Self {
                let base = slice.as_ptr();
                // SAFETY: `pos <= slice.len()` is guaranteed by `MemoryReader::position()`.
                let cur = unsafe { base.add(pos) };
                // SAFETY: `slice.len()` is within the allocation of `slice`.
                let end = unsafe { base.add(slice.len()) };
                Self {
                    base,
                    cur,
                    end,
                    _marker: core::marker::PhantomData,
                }
            }
            #[inline(always)]
            fn position(&self) -> usize {
                // SAFETY: `self.base <= self.cur` within the same slice allocation.
                unsafe { self.cur.offset_from(self.base) as usize }
            }
            #[inline(always)]
            fn remaining(&self) -> usize {
                // SAFETY: `self.cur <= self.end` within the same slice allocation.
                unsafe { self.end.offset_from(self.cur) as usize }
            }
            #[inline(always)]
            fn read_byte(&mut self) -> Result<u8, String> {
                if self.cur >= self.end {
                    return Err("format error".to_string());
                }
                // SAFETY: `self.cur < self.end` was just verified.
                unsafe {
                    let b = *self.cur;
                    self.cur = self.cur.add(1);
                    Ok(b)
                }
            }
            #[inline(always)]
            fn read_boolean(&mut self) -> Result<bool, String> {
                match self.read_byte()? {
                    0 => Ok(false),
                    1 => Ok(true),
                    _ => Err("format error".to_string()),
                }
            }
            #[inline(always)]
            fn read_var_int(&mut self, max: u64) -> Result<u64, String> {
                let first = self.read_byte()?;
                let val = if first < var_int::VAR_INT_U16_MARKER {
                    u64::from(first)
                } else if first == var_int::VAR_INT_U16_MARKER {
                    if self.remaining() < 2 {
                        return Err("format error".to_string());
                    }
                    // SAFETY: `remaining() >= 2`.
                    let raw = unsafe {
                        let v = core::ptr::read_unaligned(self.cur.cast::<u16>());
                        self.cur = self.cur.add(2);
                        v
                    };
                    u64::from(u16::from_le(raw))
                } else if first == var_int::VAR_INT_U32_MARKER {
                    if self.remaining() < 4 {
                        return Err("format error".to_string());
                    }
                    // SAFETY: `remaining() >= 4`.
                    let raw = unsafe {
                        let v = core::ptr::read_unaligned(self.cur.cast::<u32>());
                        self.cur = self.cur.add(4);
                        v
                    };
                    u64::from(u32::from_le(raw))
                } else {
                    if self.remaining() < 8 {
                        return Err("format error".to_string());
                    }
                    // SAFETY: `remaining() >= 8`.
                    let raw = unsafe {
                        let v = core::ptr::read_unaligned(self.cur.cast::<u64>());
                        self.cur = self.cur.add(8);
                        v
                    };
                    u64::from_le(raw)
                };
                if val > max {
                    return Err("format error".to_string());
                }
                Ok(val)
            }
            #[inline(always)]
            fn read_slice(&mut self, len: usize) -> Result<&'a [u8], String> {
                if self.remaining() < len {
                    return Err("format error".to_string());
                }
                // SAFETY: `self.remaining() >= len` guarantees `self.cur..self.cur + len`
                // lies within the live slice `'a`.
                unsafe {
                    let slice = core::slice::from_raw_parts(self.cur, len);
                    self.cur = self.cur.add(len);
                    Ok(slice)
                }
            }
        }
        fn decode_direct(
            cursor: &mut DirectCursor<'_>,
            max_size: u32,
            max_items: usize,
            items_read: &mut usize,
            bytes_read: &mut usize,
            depth: usize,
        ) -> DirectOutcome {
            if depth >= MAX_DIRECT_DEPTH {
                return DirectOutcome::TooDeep;
            }
            let item_type_byte = match cursor.read_byte() {
                Ok(b) => b,
                Err(e) => return DirectOutcome::Err(e),
            };
            let Some(item_type) = StackItemType::from_byte(item_type_byte) else {
                return DirectOutcome::Err(format!(
                    "Unknown stack item type: 0x{item_type_byte:02x}"
                ));
            };
            *items_read += 1;
            if *items_read > max_items {
                return DirectOutcome::Err("Too many items".to_string());
            }
            match item_type {
                StackItemType::Any => DirectOutcome::Ok(StackItem::null()),
                StackItemType::Boolean => match cursor.read_boolean() {
                    Ok(v) => DirectOutcome::Ok(StackItem::from_bool(v)),
                    Err(e) => DirectOutcome::Err(e),
                },
                StackItemType::Integer => {
                    let len = match cursor.read_var_int(BinarySerializer::MAX_INTEGER_SIZE as u64) {
                        Ok(n) => n as usize,
                        Err(e) => return DirectOutcome::Err(e),
                    };
                    match cursor.read_slice(len) {
                        Ok(bytes) => {
                            DirectOutcome::Ok(StackItem::Integer(decode_signed_int_le(bytes)))
                        }
                        Err(e) => DirectOutcome::Err(e),
                    }
                }
                StackItemType::ByteString => {
                    let len = match cursor.read_var_int(u64::from(max_size)) {
                        Ok(n) => n as usize,
                        Err(e) => return DirectOutcome::Err(e),
                    };
                    match cursor.read_slice(len) {
                        Ok(bytes) => {
                            *bytes_read = bytes_read.saturating_add(bytes.len());
                            DirectOutcome::Ok(StackItem::ByteString(VmBytes::from_slice(bytes)))
                        }
                        Err(e) => DirectOutcome::Err(e),
                    }
                }
                StackItemType::Buffer => {
                    let len = match cursor.read_var_int(u64::from(max_size)) {
                        Ok(n) => n as usize,
                        Err(e) => return DirectOutcome::Err(e),
                    };
                    match cursor.read_slice(len) {
                        Ok(bytes) => {
                            *bytes_read = bytes_read.saturating_add(bytes.len());
                            DirectOutcome::Ok(StackItem::from_buffer(bytes.to_vec()))
                        }
                        Err(e) => DirectOutcome::Err(e),
                    }
                }
                StackItemType::Array | StackItemType::Struct => {
                    let count = match cursor.read_var_int(max_items as u64) {
                        Ok(n) => n as usize,
                        Err(e) => return DirectOutcome::Err(e),
                    };
                    let cap = count.min(cursor.remaining());
                    let fill = |elements: &mut Vec<StackItem>| -> Result<(), DirectOutcome> {
                        for _ in 0..count {
                            match decode_direct(
                                cursor,
                                max_size,
                                max_items,
                                items_read,
                                bytes_read,
                                depth + 1,
                            ) {
                                DirectOutcome::Ok(child) => elements.push(child),
                                other => return Err(other),
                            }
                        }
                        Ok(())
                    };
                    if item_type == StackItemType::Array {
                        match crate::stack_item::Array::try_new_from_builder(cap, fill) {
                            Ok(arr) => DirectOutcome::Ok(StackItem::Array(arr)),
                            Err(other) => other,
                        }
                    } else {
                        match crate::stack_item::Struct::try_new_from_builder(cap, fill) {
                            Ok(st) => DirectOutcome::Ok(StackItem::Struct(st)),
                            Err(other) => other,
                        }
                    }
                }
                StackItemType::Map => {
                    let count = match cursor.read_var_int(max_items as u64) {
                        Ok(n) => n as usize,
                        Err(e) => return DirectOutcome::Err(e),
                    };
                    if count.checked_mul(2).is_none() {
                        return DirectOutcome::Err("Too many items".to_string());
                    }
                    let map = crate::stack_item::Map::new(Vec::<(StackItem, StackItem)>::new());
                    for _ in 0..count {
                        let key = match decode_direct(
                            cursor,
                            max_size,
                            max_items,
                            items_read,
                            bytes_read,
                            depth + 1,
                        ) {
                            DirectOutcome::Ok(k) => k,
                            other => return other,
                        };
                        let value = match decode_direct(
                            cursor,
                            max_size,
                            max_items,
                            items_read,
                            bytes_read,
                            depth + 1,
                        ) {
                            DirectOutcome::Ok(v) => v,
                            other => return other,
                        };
                        if let Err(e) = map.set(key, value) {
                            return DirectOutcome::Err(e.to_string());
                        }
                    }
                    DirectOutcome::Ok(StackItem::Map(map))
                }
                _ => DirectOutcome::Err("Unsupported stack item type".to_string()),
            }
        }

        let start_pos = reader.position();
        let mut cursor = DirectCursor::new(reader.as_slice(), start_pos);
        let mut fast_items = 0usize;
        let mut fast_bytes = 0usize;
        match decode_direct(
            &mut cursor,
            max_size,
            max_items as usize,
            &mut fast_items,
            &mut fast_bytes,
            0,
        ) {
            DirectOutcome::Ok(item) => {
                reader
                    .set_position(cursor.position())
                    .map_err(Self::io_error_to_string)?;
                return Ok((item, fast_bytes as i64));
            }
            DirectOutcome::Err(err) => {
                let _ = reader.set_position(cursor.position());
                return Err(err);
            }
            DirectOutcome::TooDeep => {
                reader
                    .set_position(start_pos)
                    .map_err(Self::io_error_to_string)?;
            }
        }

        let mut pending: Vec<PendingItem> = Vec::new();
        let mut remaining = 1usize;
        let mut bytes_read = 0usize;

        while remaining > 0 {
            remaining -= 1;
            let item_type_byte = reader.read_byte().map_err(Self::io_error_to_string)?;
            let item_type = StackItemType::from_byte(item_type_byte)
                .ok_or_else(|| format!("Unknown stack item type: 0x{item_type_byte:02x}"))?;

            match item_type {
                StackItemType::Any => {
                    pending.push(PendingItem::Value(StackItem::null()));
                }
                StackItemType::Boolean => {
                    let value = reader.read_boolean().map_err(Self::io_error_to_string)?;
                    pending.push(PendingItem::Value(StackItem::from_bool(value)));
                }
                StackItemType::Integer => {
                    let len = reader
                        .read_var_int(Self::MAX_INTEGER_SIZE as u64)
                        .map_err(Self::io_error_to_string)? as usize;
                    let bytes = reader
                        .read_bytes_ref(len)
                        .map_err(Self::io_error_to_string)?;
                    pending.push(PendingItem::Value(StackItem::Integer(
                        decode_signed_int_le(bytes),
                    )));
                }
                StackItemType::ByteString => {
                    let len = reader
                        .read_var_int(max_size as u64)
                        .map_err(Self::io_error_to_string)? as usize;
                    let bytes = reader
                        .read_bytes_ref(len)
                        .map_err(Self::io_error_to_string)?;
                    bytes_read = bytes_read.saturating_add(bytes.len());
                    pending.push(PendingItem::Value(StackItem::ByteString(
                        VmBytes::from_slice(bytes),
                    )));
                }
                StackItemType::Buffer => {
                    let len = reader
                        .read_var_int(max_size as u64)
                        .map_err(Self::io_error_to_string)? as usize;
                    let bytes = reader
                        .read_bytes_ref(len)
                        .map_err(Self::io_error_to_string)?;
                    bytes_read = bytes_read.saturating_add(bytes.len());
                    pending.push(PendingItem::Value(StackItem::from_buffer(bytes.to_vec())));
                }
                StackItemType::Array | StackItemType::Struct => {
                    let count = reader
                        .read_var_int(max_items as u64)
                        .map_err(Self::io_error_to_string)?
                        as usize;
                    pending.push(PendingItem::Container(ContainerDescriptor {
                        item_type,
                        element_count: count,
                    }));
                    remaining = remaining
                        .checked_add(count)
                        .ok_or_else(|| "Too many items".to_string())?;
                }
                StackItemType::Map => {
                    let count = reader
                        .read_var_int(max_items as u64)
                        .map_err(Self::io_error_to_string)?
                        as usize;
                    let child_count = count
                        .checked_mul(2)
                        .ok_or_else(|| "Too many items".to_string())?;
                    pending.push(PendingItem::Container(ContainerDescriptor {
                        item_type,
                        element_count: count,
                    }));
                    remaining = remaining
                        .checked_add(child_count)
                        .ok_or_else(|| "Too many items".to_string())?;
                }
                _ => return Err("Unsupported stack item type".to_string()),
            }

            // C# checks deserialized.Count, i.e. only the pending stack depth.
            // Container children must not also be counted before they are read.
            if pending.len() > max_items as usize {
                return Err("Too many items".to_string());
            }
        }

        let mut constructed: Vec<StackItem> = Vec::new();
        while let Some(item) = pending.pop() {
            match item {
                PendingItem::Value(stack_item) => constructed.push(stack_item),
                PendingItem::Container(container) => {
                    let result =
                        match container.item_type {
                            StackItemType::Array => {
                                let mut elements = Vec::with_capacity(container.element_count);
                                for _ in 0..container.element_count {
                                    elements.push(constructed.pop().ok_or_else(|| {
                                        "Invalid serialized array data".to_string()
                                    })?);
                                }
                                StackItem::from_array(elements)
                            }
                            StackItemType::Struct => {
                                let mut elements = Vec::with_capacity(container.element_count);
                                for _ in 0..container.element_count {
                                    elements.push(constructed.pop().ok_or_else(|| {
                                        "Invalid serialized struct data".to_string()
                                    })?);
                                }
                                StackItem::from_struct(elements)
                            }
                            StackItemType::Map => {
                                let map = crate::stack_item::Map::new(
                                    Vec::<(StackItem, StackItem)>::new(),
                                );
                                for _ in 0..container.element_count {
                                    let key = constructed
                                        .pop()
                                        .ok_or_else(|| "Invalid serialized map key".to_string())?;
                                    let value = constructed.pop().ok_or_else(|| {
                                        "Invalid serialized map value".to_string()
                                    })?;
                                    map.set(key, value).map_err(|e| e.to_string())?;
                                }
                                StackItem::Map(map)
                            }
                            _ => return Err("Invalid container descriptor".to_string()),
                        };
                    constructed.push(result);
                }
            }
        }

        let item = constructed
            .pop()
            .ok_or_else(|| "Empty serialization payload".to_string())?;
        Ok((item, bytes_read as i64))
    }

    /// Deserialize a binary-serialized stack item into the shared `neo-vm-rs` value type.
    ///
    /// This is intended for callers that need to inspect persisted stack payloads
    /// but do not need local VM object identity or reference counting.
    pub fn deserialize_stack_value(data: &[u8]) -> Result<StackValue, String> {
        Self::deserialize_stack_value_with_limits(
            data,
            Self::DEFAULT_MAX_ITEM_SIZE,
            crate::DEFAULT_MAX_STACK_DEPTH,
        )
    }

    /// Deserialize a binary-serialized stack item into `crate::StackValue` with explicit limits.
    pub fn deserialize_stack_value_with_limits(
        data: &[u8],
        max_size: usize,
        max_items: usize,
    ) -> Result<StackValue, String> {
        let mut reader = MemoryReader::new(data);
        let mut pending: Vec<PendingStackValue> = Vec::new();
        let mut open_remaining: Vec<usize> = vec![1];
        let mut remaining = 1usize;

        while remaining > 0 {
            remaining -= 1;
            if let Some(top) = open_remaining.last_mut() {
                *top = top.saturating_sub(1);
            }
            let item_type = reader.read_byte().map_err(Self::io_error_to_string)?;
            let mut pushed_children = 0usize;
            match item_type {
                crate::NEOVM_STACK_ITEM_TYPE_ANY => {
                    pending.push(PendingStackValue::Value(StackValue::Null));
                }
                crate::NEOVM_STACK_ITEM_TYPE_BOOLEAN => {
                    let value = reader.read_boolean().map_err(Self::io_error_to_string)?;
                    pending.push(PendingStackValue::Value(StackValue::Boolean(value)));
                }
                crate::NEOVM_STACK_ITEM_TYPE_INTEGER => {
                    let bytes = reader
                        .read_var_bytes(Self::MAX_INTEGER_SIZE)
                        .map_err(Self::io_error_to_string)?;
                    pending.push(PendingStackValue::Value(StackValue::BigInteger(bytes)));
                }
                crate::NEOVM_STACK_ITEM_TYPE_BYTESTRING => {
                    let bytes = reader
                        .read_var_bytes(max_size)
                        .map_err(Self::io_error_to_string)?;
                    pending.push(PendingStackValue::Value(StackValue::ByteString(bytes)));
                }
                crate::NEOVM_STACK_ITEM_TYPE_BUFFER => {
                    let bytes = reader
                        .read_var_bytes(max_size)
                        .map_err(Self::io_error_to_string)?;
                    pending.push(PendingStackValue::Value(StackValue::Buffer(bytes)));
                }
                crate::NEOVM_STACK_ITEM_TYPE_ARRAY | crate::NEOVM_STACK_ITEM_TYPE_STRUCT => {
                    let count = reader
                        .read_var_int(max_items as u64)
                        .map_err(Self::io_error_to_string)?
                        as usize;
                    let kind = if item_type == crate::NEOVM_STACK_ITEM_TYPE_ARRAY {
                        StackValueContainerKind::Array
                    } else {
                        StackValueContainerKind::Struct
                    };
                    pending.push(PendingStackValue::Container(
                        StackValueContainerDescriptor {
                            kind,
                            element_count: count,
                        },
                    ));
                    remaining = remaining
                        .checked_add(count)
                        .ok_or_else(|| "Too many items".to_string())?;
                    pushed_children = count;
                }
                crate::NEOVM_STACK_ITEM_TYPE_MAP => {
                    let count = reader
                        .read_var_int(max_items as u64)
                        .map_err(Self::io_error_to_string)?
                        as usize;
                    let child_count = count
                        .checked_mul(2)
                        .ok_or_else(|| "Too many items".to_string())?;
                    pending.push(PendingStackValue::Container(
                        StackValueContainerDescriptor {
                            kind: StackValueContainerKind::Map,
                            element_count: count,
                        },
                    ));
                    remaining = remaining
                        .checked_add(child_count)
                        .ok_or_else(|| "Too many items".to_string())?;
                    pushed_children = child_count;
                }
                _ => return Err("Unsupported stack item type".to_string()),
            }

            if pending.len() > max_items {
                return Err("Too many items".to_string());
            }

            if pushed_children > 0 {
                if open_remaining.len() > max_items {
                    return Err("Too many items".to_string());
                }
                open_remaining.push(pushed_children);
            } else {
                while matches!(open_remaining.last(), Some(0)) {
                    open_remaining.pop();
                }
            }
        }

        let mut constructed: Vec<StackValue> = Vec::new();
        while let Some(item) = pending.pop() {
            match item {
                PendingStackValue::Value(value) => constructed.push(value),
                PendingStackValue::Container(container) => match container.kind {
                    StackValueContainerKind::Array | StackValueContainerKind::Struct => {
                        let mut elements = Vec::with_capacity(container.element_count);
                        for _ in 0..container.element_count {
                            elements.push(
                                constructed
                                    .pop()
                                    .ok_or_else(|| "Invalid serialized array data".to_string())?,
                            );
                        }
                        if matches!(container.kind, StackValueContainerKind::Array) {
                            constructed.push(StackValue::Array(elements));
                        } else {
                            constructed.push(StackValue::Struct(elements));
                        }
                    }
                    StackValueContainerKind::Map => {
                        let mut entries = Vec::with_capacity(container.element_count);
                        for _ in 0..container.element_count {
                            let key = constructed
                                .pop()
                                .ok_or_else(|| "Invalid serialized map key".to_string())?;
                            let value = constructed
                                .pop()
                                .ok_or_else(|| "Invalid serialized map value".to_string())?;
                            entries.push((key, value));
                        }
                        constructed.push(StackValue::Map(entries));
                    }
                },
            }
        }

        constructed
            .pop()
            .ok_or_else(|| "Empty serialization payload".to_string())
    }

    /// Serialize a stack item with VM limits.
    pub fn serialize(item: &StackItem, limits: &ExecutionEngineLimits) -> Result<Vec<u8>, String> {
        Self::serialize_with_limits(
            item,
            limits.max_item_size as usize,
            limits.max_stack_size as usize,
        )
    }

    /// Serialize a stack item directly into a [`VmBytes`] using a thread-local
    /// scratch buffer, avoiding the intermediate `Vec<u8>` heap allocation when
    /// converting into `StackItem::ByteString` inside `StdLib.serialize`.
    pub fn serialize_to_vm_bytes(
        item: &StackItem,
        limits: &ExecutionEngineLimits,
    ) -> Result<VmBytes, String> {
        thread_local! {
            static SCRATCH: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(Vec::with_capacity(256));
        }
        let max_size = limits.max_item_size as usize;
        let max_items = limits.max_stack_size as usize;
        SCRATCH.with(|cell| {
            let Ok(mut buf) = cell.try_borrow_mut() else {
                return Self::serialize_with_limits(item, max_size, max_items)
                    .map(VmBytes::from_vec);
            };
            buf.clear();
            let res = Self::serialize_into(item, &mut buf, max_size, max_items)
                .map(|()| VmBytes::from_slice(&buf));
            if buf.capacity() > 4096 {
                buf.clear();
                buf.shrink_to(256);
            }
            res
        })
    }

    /// Serialize a shared `neo-vm-rs` stack value with VM limits.
    ///
    /// This keeps callers that only need ABI/storage value projection from
    /// depending on local VM stack item constructors.
    pub fn serialize_stack_value(
        value: &StackValue,
        limits: &ExecutionEngineLimits,
    ) -> Result<Vec<u8>, String> {
        let item = StackItem::try_from(value.clone()).map_err(|err| err.to_string())?;
        Self::serialize(&item, limits)
    }

    /// Serialize a stack item using explicit limits.
    pub fn serialize_with_limits(
        item: &StackItem,
        max_size: usize,
        max_items: usize,
    ) -> Result<Vec<u8>, String> {
        let mut writer = Vec::with_capacity(64.min(max_size));
        Self::serialize_into(item, &mut writer, max_size, max_items)?;
        Ok(writer)
    }

    #[inline(always)]
    fn write_tagged_var_bytes(tag: u8, bytes: &[u8], writer: &mut Vec<u8>) {
        let payload_len = bytes.len();
        let prefix_len = var_int::encoded_len(payload_len as u64);
        let total = 1 + prefix_len + payload_len;
        writer.reserve(total);
        let len = writer.len();
        // SAFETY: `writer.reserve(total)` guarantees `total` writable spare bytes at `len`,
        // and `bytes` does not alias `writer`'s spare capacity.
        unsafe {
            let mut p = writer.as_mut_ptr().add(len);
            p.write(tag);
            p = p.add(1);
            let v = payload_len as u64;
            if v < var_int::VAR_INT_U16_MARKER as u64 {
                p.write(v as u8);
                p = p.add(1);
            } else if v <= 0xFFFF {
                p.write(var_int::VAR_INT_U16_MARKER);
                core::ptr::write_unaligned(p.add(1).cast::<u16>(), (v as u16).to_le());
                p = p.add(3);
            } else if v <= 0xFFFF_FFFF {
                p.write(var_int::VAR_INT_U32_MARKER);
                core::ptr::write_unaligned(p.add(1).cast::<u32>(), (v as u32).to_le());
                p = p.add(5);
            } else {
                p.write(var_int::VAR_INT_U64_MARKER);
                core::ptr::write_unaligned(p.add(1).cast::<u64>(), v.to_le());
                p = p.add(9);
            }
            if payload_len > 0 {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), p, payload_len);
            }
            writer.set_len(len + total);
        }
    }

    #[inline(always)]
    fn write_primitive_into(item: &StackItem, writer: &mut Vec<u8>) -> bool {
        match item {
            StackItem::Null => {
                writer.push(StackItemType::Any.to_byte());
                true
            }
            StackItem::Boolean(value) => {
                writer.reserve(2);
                let len = writer.len();
                // SAFETY: `writer.reserve(2)` guarantees 2 spare writable bytes at `len`.
                unsafe {
                    let p = writer.as_mut_ptr().add(len);
                    p.write(StackItemType::Boolean.to_byte());
                    p.add(1).write(u8::from(*value));
                    writer.set_len(len + 2);
                }
                true
            }
            StackItem::Integer(integer) => {
                if let Some(v) = integer.to_i128() {
                    let (buf, n) = encode_signed_i128_le(v);
                    // `n <= 16 < 0xFD`, so length prefix is always 1 byte.
                    let total = 2 + n;
                    writer.reserve(total);
                    let len = writer.len();
                    // SAFETY: `writer.reserve(total)` guarantees `total` spare writable bytes
                    // at `len`, and `n <= 16 == buf.len()`.
                    unsafe {
                        let p = writer.as_mut_ptr().add(len);
                        p.write(StackItemType::Integer.to_byte());
                        p.add(1).write(n as u8);
                        if n > 0 {
                            core::ptr::copy_nonoverlapping(buf.as_ptr(), p.add(2), n);
                        }
                        writer.set_len(len + total);
                    }
                } else {
                    let bytes = integer.to_signed_bytes_le();
                    Self::write_tagged_var_bytes(StackItemType::Integer.to_byte(), &bytes, writer);
                }
                true
            }
            StackItem::ByteString(bytes) => {
                Self::write_tagged_var_bytes(StackItemType::ByteString.to_byte(), bytes, writer);
                true
            }
            StackItem::Buffer(buffer) => {
                buffer.with_data(|data| {
                    Self::write_tagged_var_bytes(StackItemType::Buffer.to_byte(), data, writer);
                });
                true
            }
            _ => false,
        }
    }

    /// Computes whether serializing `StackItem::Array(items)` stays within
    /// `max_size` bytes and `max_items` items without allocating output bytes
    /// or wrapping `items` in an `Array` container.
    pub fn check_array_serialized_size(
        items: &[StackItem],
        max_size: usize,
        max_items: usize,
    ) -> Result<(), String> {
        Self::check_array_serialized_size_with_root(items, None, max_size, max_items)
    }

    /// Same as [`Self::check_array_serialized_size`], optionally seeding the
    /// cycle-detection set with the outer compound's identity so self-cyclic
    /// root arrays fail with a circular-reference error before exceeding size.
    pub fn check_array_serialized_size_with_root(
        items: &[StackItem],
        root_identity: Option<(usize, StackItemType)>,
        max_size: usize,
        max_items: usize,
    ) -> Result<(), String> {
        if max_items == 0 {
            return Err("Too many items".to_string());
        }
        let mut total = 1usize + var_int::encoded_len(items.len() as u64);
        if total > max_size {
            return Err("Serialized data exceeds limit".to_string());
        }
        let mut remaining = (max_items as isize) - 1;
        let is_plain = |e: &StackItem| {
            matches!(
                e,
                StackItem::Null
                    | StackItem::Boolean(_)
                    | StackItem::Integer(_)
                    | StackItem::ByteString(_)
                    | StackItem::Buffer(_)
            )
        };
        let add_plain = |item: &StackItem, total: &mut usize| -> Result<(), String> {
            let delta = match item {
                StackItem::Null => 1,
                StackItem::Boolean(_) => 2,
                StackItem::Integer(integer) => {
                    let n = if let Some(v) = integer.to_i128() {
                        encode_signed_i128_le(v).1
                    } else {
                        integer.to_signed_bytes_le().len()
                    };
                    1 + var_int::encoded_len(n as u64) + n
                }
                StackItem::ByteString(bytes) => {
                    let n = bytes.len();
                    1 + var_int::encoded_len(n as u64) + n
                }
                StackItem::Buffer(buffer) => {
                    let n = buffer.len();
                    1 + var_int::encoded_len(n as u64) + n
                }
                _ => return Err("Unsupported stack item type".to_string()),
            };
            *total = total.saturating_add(delta);
            if *total > max_size {
                return Err("Serialized data exceeds limit".to_string());
            }
            Ok(())
        };
        if items.iter().all(is_plain) {
            if items.len() > remaining.max(0) as usize {
                return Err("Too many items".to_string());
            }
            for elem in items {
                add_plain(elem, &mut total)?;
            }
            return Ok(());
        }

        let mut seen_inline: [(usize, StackItemType); 8] = [(0, StackItemType::Any); 8];
        let mut seen_inline_len = 0usize;
        let mut seen_overflow: Option<FxHashSet<(usize, StackItemType)>> = None;
        let mut mark_seen = |identity: (usize, StackItemType)| -> bool {
            if let Some(ref mut set) = seen_overflow {
                return set.insert(identity);
            }
            for entry in &seen_inline[..seen_inline_len] {
                if *entry == identity {
                    return false;
                }
            }
            if seen_inline_len < seen_inline.len() {
                seen_inline[seen_inline_len] = identity;
                seen_inline_len += 1;
                true
            } else {
                let mut set = FxHashSet::with_capacity_and_hasher(16, Default::default());
                for &entry in &seen_inline[..seen_inline_len] {
                    set.insert(entry);
                }
                let inserted = set.insert(identity);
                seen_overflow = Some(set);
                inserted
            }
        };

        if let Some(root_id) = root_identity {
            mark_seen(root_id);
        }

        let mut stack: Vec<StackItem> = Vec::with_capacity(items.len());
        for elem in items.iter().rev() {
            stack.push(elem.clone());
        }
        while let Some(current) = stack.pop() {
            remaining -= 1;
            if remaining < 0 {
                return Err("Too many items".to_string());
            }
            match &current {
                StackItem::Null
                | StackItem::Boolean(_)
                | StackItem::Integer(_)
                | StackItem::ByteString(_)
                | StackItem::Buffer(_) => {
                    add_plain(&current, &mut total)?;
                }
                StackItem::Array(array) => {
                    if !mark_seen((array.id(), StackItemType::Array)) {
                        return Err(
                            "Circular reference detected while serializing array".to_string()
                        );
                    }
                    array.with_items(|children| {
                        total =
                            total.saturating_add(1 + var_int::encoded_len(children.len() as u64));
                        stack.reserve(children.len());
                        for element in children.iter().rev() {
                            stack.push(element.clone());
                        }
                    });
                    if total > max_size {
                        return Err("Serialized data exceeds limit".to_string());
                    }
                }
                StackItem::Struct(struct_item) => {
                    if !mark_seen((struct_item.id(), StackItemType::Struct)) {
                        return Err(
                            "Circular reference detected while serializing struct".to_string()
                        );
                    }
                    struct_item.with_items(|children| {
                        total =
                            total.saturating_add(1 + var_int::encoded_len(children.len() as u64));
                        stack.reserve(children.len());
                        for element in children.iter().rev() {
                            stack.push(element.clone());
                        }
                    });
                    if total > max_size {
                        return Err("Serialized data exceeds limit".to_string());
                    }
                }
                StackItem::Map(map) => {
                    if !mark_seen((map.id(), StackItemType::Map)) {
                        return Err("Circular reference detected while serializing map".to_string());
                    }
                    map.with_items(|children| {
                        total =
                            total.saturating_add(1 + var_int::encoded_len(children.len() as u64));
                        stack.reserve(children.len().saturating_mul(2));
                        for (key, value) in children.iter().rev() {
                            stack.push(value.clone());
                            stack.push(key.clone());
                        }
                    });
                    if total > max_size {
                        return Err("Serialized data exceeds limit".to_string());
                    }
                }
                _ => return Err("Unsupported stack item type".to_string()),
            }
        }
        Ok(())
    }

    /// Serialize into the provided writer buffer.
    pub fn serialize_into(
        item: &StackItem,
        writer: &mut Vec<u8>,
        max_size: usize,
        max_items: usize,
    ) -> Result<(), String> {
        if max_items == 0 {
            return Err("Too many items".to_string());
        }
        // Zero-allocation fast path for standalone primitives and flat arrays/structs
        // containing only primitives (avoids `Vec<StackItem>` stack, `StackItem::clone`,
        // and `FxHashSet` allocation on the dominant contract serialization shape).
        if Self::write_primitive_into(item, writer) {
            if writer.len() > max_size {
                return Err("Serialized data exceeds limit".to_string());
            }
            return Ok(());
        }
        let initial_len = writer.len();
        let flat_result: Option<Result<(), String>> = match item {
            StackItem::Array(arr) => arr.with_items(|elements| {
                if elements.iter().all(|e| {
                    matches!(
                        e,
                        StackItem::Null
                            | StackItem::Boolean(_)
                            | StackItem::Integer(_)
                            | StackItem::ByteString(_)
                            | StackItem::Buffer(_)
                    )
                }) {
                    if elements.len() >= max_items {
                        return Some(Err("Too many items".to_string()));
                    }
                    writer.push(StackItemType::Array.to_byte());
                    var_int::write_var_int(elements.len() as u64, writer);
                    if writer.len() > max_size {
                        return Some(Err("Serialized data exceeds limit".to_string()));
                    }
                    for elem in elements {
                        Self::write_primitive_into(elem, writer);
                        if writer.len() > max_size {
                            return Some(Err("Serialized data exceeds limit".to_string()));
                        }
                    }
                    Some(Ok(()))
                } else {
                    None
                }
            }),
            StackItem::Struct(st) => st.with_items(|elements| {
                if elements.iter().all(|e| {
                    matches!(
                        e,
                        StackItem::Null
                            | StackItem::Boolean(_)
                            | StackItem::Integer(_)
                            | StackItem::ByteString(_)
                            | StackItem::Buffer(_)
                    )
                }) {
                    if elements.len() >= max_items {
                        return Some(Err("Too many items".to_string()));
                    }
                    writer.push(StackItemType::Struct.to_byte());
                    var_int::write_var_int(elements.len() as u64, writer);
                    if writer.len() > max_size {
                        return Some(Err("Serialized data exceeds limit".to_string()));
                    }
                    for elem in elements {
                        Self::write_primitive_into(elem, writer);
                        if writer.len() > max_size {
                            return Some(Err("Serialized data exceeds limit".to_string()));
                        }
                    }
                    Some(Ok(()))
                } else {
                    None
                }
            }),
            _ => None,
        };
        if let Some(res) = flat_result {
            if res.is_err() {
                writer.truncate(initial_len);
            }
            return res;
        }

        // Inline small cycle-detection table (8 containers) before spilling to `FxHashSet`.
        let mut seen_inline: [(usize, StackItemType); 8] = [(0, StackItemType::Any); 8];
        let mut seen_inline_len: usize = 0;
        let mut seen_overflow: Option<FxHashSet<(usize, StackItemType)>> = None;
        let mut mark_seen = |identity: (usize, StackItemType)| -> bool {
            if let Some(ref mut set) = seen_overflow {
                return set.insert(identity);
            }
            for entry in &seen_inline[..seen_inline_len] {
                if *entry == identity {
                    return false;
                }
            }
            if seen_inline_len < seen_inline.len() {
                seen_inline[seen_inline_len] = identity;
                seen_inline_len += 1;
                true
            } else {
                let mut set = FxHashSet::with_capacity_and_hasher(16, Default::default());
                for &entry in &seen_inline[..seen_inline_len] {
                    set.insert(entry);
                }
                let inserted = set.insert(identity);
                seen_overflow = Some(set);
                inserted
            }
        };

        let mut stack: Vec<StackItem> = Vec::with_capacity(16);
        stack.push(item.clone());
        let mut remaining = max_items as isize;

        while let Some(current) = stack.pop() {
            remaining -= 1;
            if remaining < 0 {
                return Err("Too many items".to_string());
            }

            match &current {
                StackItem::Null => {
                    writer.push(StackItemType::Any.to_byte());
                }
                StackItem::Boolean(value) => {
                    writer.push(StackItemType::Boolean.to_byte());
                    writer.push(u8::from(*value));
                }
                StackItem::Integer(integer) => {
                    writer.push(StackItemType::Integer.to_byte());
                    if let Some(v) = integer.to_i128() {
                        let (buf, len) = encode_signed_i128_le(v);
                        var_int::write_var_bytes(&buf[..len], writer);
                    } else {
                        let bytes = integer.to_signed_bytes_le();
                        var_int::write_var_bytes(&bytes, writer);
                    }
                }
                StackItem::ByteString(bytes) => {
                    writer.push(StackItemType::ByteString.to_byte());
                    var_int::write_var_bytes(bytes, writer);
                }
                StackItem::Buffer(buffer) => {
                    writer.push(StackItemType::Buffer.to_byte());
                    buffer.with_data(|data| var_int::write_var_bytes(data, writer));
                }
                StackItem::Array(array) => {
                    writer.push(StackItemType::Array.to_byte());
                    let identity = (array.id(), StackItemType::Array);
                    if !mark_seen(identity) {
                        return Err(
                            "Circular reference detected while serializing array".to_string()
                        );
                    }
                    array.with_items(|items| {
                        var_int::write_var_int(items.len() as u64, writer);
                        stack.reserve(items.len());
                        for element in items.iter().rev() {
                            stack.push(element.clone());
                        }
                    });
                }
                StackItem::Struct(struct_item) => {
                    writer.push(StackItemType::Struct.to_byte());
                    let identity = (struct_item.id(), StackItemType::Struct);
                    if !mark_seen(identity) {
                        return Err(
                            "Circular reference detected while serializing struct".to_string()
                        );
                    }
                    struct_item.with_items(|items| {
                        var_int::write_var_int(items.len() as u64, writer);
                        stack.reserve(items.len());
                        for element in items.iter().rev() {
                            stack.push(element.clone());
                        }
                    });
                }
                StackItem::Map(map) => {
                    writer.push(StackItemType::Map.to_byte());
                    let identity = (map.id(), StackItemType::Map);
                    if !mark_seen(identity) {
                        return Err("Circular reference detected while serializing map".to_string());
                    }
                    map.with_items(|items| {
                        var_int::write_var_int(items.len() as u64, writer);
                        stack.reserve(items.len().saturating_mul(2));
                        for (key, value) in items.iter().rev() {
                            stack.push(value.clone());
                            stack.push(key.clone());
                        }
                    });
                }
                _ => return Err("Unsupported stack item type".to_string()),
            }

            if writer.len() > max_size {
                return Err("Serialized data exceeds limit".to_string());
            }
        }

        Ok(())
    }

    fn io_error_to_string(error: IoError) -> String {
        match error {
            IoError::Format => "format error".to_string(),
            IoError::InvalidUtf8 => "invalid utf-8 data".to_string(),
            IoError::InvalidData { context, value } => format!("{context}: {value}"),
            IoError::Io(inner) => inner.to_string(),
            _ => "io error".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExecutionEngineLimits;
    use neo_cryptography::Hex;

    #[test]
    fn deserialize_preserves_map_entry_order_for_roundtrip_bytes() {
        let limits = ExecutionEngineLimits::default();

        // Serialize a map with specific insertion order: (3,30), (1,10), (2,20)
        let mut map_items = crate::VmOrderedDictionary::new();
        map_items.insert(StackItem::Integer(3.into()), StackItem::Integer(30.into()));
        map_items.insert(StackItem::Integer(1.into()), StackItem::Integer(10.into()));
        map_items.insert(StackItem::Integer(2.into()), StackItem::Integer(20.into()));

        let map = StackItem::from_map(map_items);
        let serialized = BinarySerializer::serialize(&map, &limits).unwrap();

        // Deserialize and verify order is preserved
        let deserialized = BinarySerializer::deserialize(&serialized, &limits, None).unwrap();

        if let StackItem::Map(result_map) = deserialized {
            let items = result_map.items();
            assert_eq!(items.len(), 3);

            // Verify insertion order: (3,30), (1,10), (2,20)
            let items_vec: Vec<_> = items.iter().collect();
            assert_eq!(items_vec[0].0, &StackItem::Integer(3.into()));
            assert_eq!(items_vec[0].1, &StackItem::Integer(30.into()));
            assert_eq!(items_vec[1].0, &StackItem::Integer(1.into()));
            assert_eq!(items_vec[1].1, &StackItem::Integer(10.into()));
            assert_eq!(items_vec[2].0, &StackItem::Integer(2.into()));
            assert_eq!(items_vec[2].1, &StackItem::Integer(20.into()));
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn deserialize_large_map_does_not_double_count_children() {
        // Mainnet block 2,655,903 serializes a 673-entry GhostMarket map.
        // Counting its 1,346 children both at the container and at each child
        // incorrectly exceeded the default 2,048 pending-item limit.
        let limits = ExecutionEngineLimits::default();
        let entries = (0u16..673)
            .map(|index| {
                let bytes = index.to_le_bytes().to_vec();
                (
                    StackItem::from_byte_string(bytes.clone()),
                    StackItem::from_byte_string(bytes),
                )
            })
            .collect::<Vec<_>>();
        let serialized =
            BinarySerializer::serialize(&StackItem::from_map(entries.clone()), &limits)
                .expect("serialize large map");

        let deserialized = BinarySerializer::deserialize(&serialized, &limits, None)
            .expect("deserialize large map");
        let StackItem::Map(map) = deserialized else {
            panic!("Expected Map");
        };
        assert_eq!(map.len(), 673);

        let value = BinarySerializer::deserialize_stack_value(&serialized)
            .expect("deserialize large map as stack value");
        let StackValue::Map(entries) = value else {
            panic!("Expected Map stack value");
        };
        assert_eq!(entries.len(), 673);
    }

    #[test]
    fn serialize_zero_integer_uses_empty_payload() {
        let limits = ExecutionEngineLimits::default();
        let serialized = BinarySerializer::serialize(&StackItem::from_int(0), &limits).unwrap();
        assert_eq!(serialized, vec![StackItemType::Integer.to_byte(), 0]);
    }

    #[test]
    fn deserialize_stack_value_reads_storage_payload_without_local_stack_item() {
        let limits = ExecutionEngineLimits::default();
        let item = StackItem::from_struct(vec![
            StackItem::from_int(42i64),
            StackItem::from_byte_string(vec![1, 2, 3]),
            StackItem::from_bool(true),
        ]);
        let serialized = BinarySerializer::serialize(&item, &limits).expect("serialize");

        let value = BinarySerializer::deserialize_stack_value(&serialized).expect("deserialize");

        assert_eq!(
            value,
            StackValue::Struct(vec![
                StackValue::BigInteger(vec![42]),
                StackValue::ByteString(vec![1, 2, 3]),
                StackValue::Boolean(true),
            ])
        );
    }

    #[test]
    fn deserialize_stack_value_enforces_item_limits() {
        let payload = vec![crate::NEOVM_STACK_ITEM_TYPE_ARRAY, 3, 0, 0, 0];

        let err =
            BinarySerializer::deserialize_stack_value_with_limits(&payload, u16::MAX as usize, 3)
                .expect_err("limit error");

        assert_eq!(err, "Too many items");
    }

    #[test]
    fn nep17_data_array_roundtrips_losslessly() {
        // Reproduces the `data` payload pushed by tx
        // 0x4e2d76756fe4253ed19ae68a99b3557b2dedfa3e8e204fddf61163c9334a7e17
        // (mainnet block 676,050) where N3Trader's onNEP17Payment diverges.
        // data = [Integer(0), [BS(""), BS("")], [GAS, GAS], [Int(100M), Int(100M)],
        //        [Integer(0), Integer(1)], Integer(-1)]
        let limits = ExecutionEngineLimits::default();
        let gas_hash =
            Hex::try_decode("cf76e28bd0062c4a478ee35561011319f3cfa4d2").expect("gas hash");

        let inner_hashes = StackItem::from_array(vec![
            StackItem::from_byte_string(gas_hash.clone()),
            StackItem::from_byte_string(gas_hash.clone()),
        ]);
        let inner_amounts = StackItem::from_array(vec![
            StackItem::from_int(100_000_000i64),
            StackItem::from_int(100_000_000i64),
        ]);
        let inner_empty = StackItem::from_array(vec![
            StackItem::from_byte_string(Vec::new()),
            StackItem::from_byte_string(Vec::new()),
        ]);
        let inner_zero_one =
            StackItem::from_array(vec![StackItem::from_int(0i64), StackItem::from_int(1i64)]);

        let data = StackItem::from_array(vec![
            StackItem::from_int(0i64),
            inner_empty.clone(),
            inner_hashes.clone(),
            inner_amounts.clone(),
            inner_zero_one.clone(),
            StackItem::from_int(-1i64),
        ]);

        let serialized = BinarySerializer::serialize(&data, &limits).expect("serialize");
        let deserialized =
            BinarySerializer::deserialize(&serialized, &limits, None).expect("deserialize");

        assert_eq!(
            deserialized.stack_item_type(),
            StackItemType::Array,
            "Top-level type must roundtrip as Array"
        );
        let arr = match &deserialized {
            StackItem::Array(a) => a.clone(),
            _ => panic!("Expected Array"),
        };
        assert_eq!(arr.len(), 6, "Array must have 6 elements");
        assert_eq!(arr.get(0).unwrap(), StackItem::from_int(0i64));
        assert_eq!(arr.get(5).unwrap(), StackItem::from_int(-1i64));

        // Re-serialize the deserialized form and confirm bytes match.
        let reserialized =
            BinarySerializer::serialize(&deserialized, &limits).expect("reserialize");
        assert_eq!(
            serialized, reserialized,
            "Roundtrip must produce identical bytes"
        );
    }

    #[test]
    fn deserialize_rejects_non_primitive_and_oversized_map_keys() {
        // Map(1 entry): key = Null (0x00), value = Integer(1) -> [0x48, 0x01, 0x00, 0x21, 0x01, 0x01]
        let non_primitive_key = [0x48, 0x01, 0x00, 0x21, 0x01, 0x01];
        assert!(
            BinarySerializer::deserialize(
                &non_primitive_key,
                &ExecutionEngineLimits::default(),
                None
            )
            .is_err()
        );

        // Map(1 entry): key = ByteString(65 bytes), value = Integer(1)
        let mut oversized_key = vec![0x48, 0x01, 0x28, 65];
        oversized_key.extend_from_slice(&[b'k'; 65]);
        oversized_key.extend_from_slice(&[0x21, 0x01, 0x01]);
        assert!(
            BinarySerializer::deserialize(&oversized_key, &ExecutionEngineLimits::default(), None)
                .is_err()
        );
    }

    #[test]
    fn deserialize_with_bytes_read_counts_duplicate_map_key_stream_bytes() {
        // Map(2 entries):
        //   key "a" (1B) -> ByteString([0x01; 1000])
        //   key "a" (1B) -> ByteString([0x02; 1])
        let mut payload = vec![StackItemType::Map.to_byte(), 2];
        payload.extend_from_slice(&[StackItemType::ByteString.to_byte(), 1, b'a']);
        payload.push(StackItemType::ByteString.to_byte());
        payload.extend_from_slice(&[0xFD, 0xE8, 0x03]); // varint 1000
        payload.extend(std::iter::repeat_n(0x01u8, 1000));
        payload.extend_from_slice(&[StackItemType::ByteString.to_byte(), 1, b'a']);
        payload.extend_from_slice(&[StackItemType::ByteString.to_byte(), 1, 0x02]);

        let (item, bytes_read) = BinarySerializer::deserialize_with_bytes_read(
            &payload,
            &ExecutionEngineLimits::default(),
            None,
        )
        .expect("deserialize");
        assert_eq!(bytes_read, 1 + 1000 + 1 + 1);
        assert_eq!(item.as_map().unwrap().len(), 1);
    }

    #[test]
    fn deserialize_stack_value_accepts_depth_above_128_within_max_items() {
        let depth = 200usize;
        let mut payload = Vec::with_capacity(depth * 2 + 2);
        for _ in 0..depth {
            payload.push(StackItemType::Array.to_byte());
            payload.push(1);
        }
        payload.push(StackItemType::Integer.to_byte());
        payload.push(1);
        payload.push(42);

        let decoded = BinarySerializer::deserialize_stack_value_with_limits(&payload, 1024, 2048)
            .expect("depth 200 within max_items=2048");
        let mut cur = &decoded;
        for _ in 0..depth {
            let StackValue::Array(items) = cur else {
                panic!("expected Array");
            };
            cur = &items[0];
        }
        assert!(matches!(cur, StackValue::BigInteger(b) if b == &[42]));
    }

    #[test]
    fn signed_i128_codec_matches_bigint_across_boundaries() {
        let boundaries: [i128; 16] = [
            0,
            1,
            -1,
            127,
            128,
            -128,
            -129,
            255,
            256,
            -256,
            i64::MIN as i128,
            i64::MAX as i128,
            (i64::MIN as i128) - 1,
            (i64::MAX as i128) + 1,
            i128::MIN,
            i128::MAX,
        ];
        let limits = ExecutionEngineLimits::default();
        for v in boundaries {
            let (buf, len) = encode_signed_i128_le(v);
            let expected = if v == 0 {
                Vec::new()
            } else {
                BigInt::from(v).to_signed_bytes_le()
            };
            assert_eq!(&buf[..len], expected.as_slice(), "encode mismatch for {v}");
            assert_eq!(decode_signed_int_le(&expected).to_i128(), Some(v));

            let item = StackItem::Integer(VmInteger::from_i128(v));
            let serialized = BinarySerializer::serialize(&item, &limits).expect("serialize");
            let decoded =
                BinarySerializer::deserialize(&serialized, &limits, None).expect("deserialize");
            assert_eq!(decoded, item, "roundtrip mismatch for {v}");
        }
    }

    #[test]
    fn check_array_serialized_size_matches_serialize() {
        let mut map = crate::VmOrderedDictionary::new();
        map.insert(
            StackItem::from_byte_string(b"k".to_vec()),
            StackItem::from_int(42),
        );
        let nested = StackItem::from_array(vec![
            StackItem::Null,
            StackItem::Boolean(true),
            StackItem::from_int(-123456),
            StackItem::from_byte_string(b"hello".to_vec()),
            StackItem::from_map(map),
        ]);
        let items = vec![StackItem::from_int(7), nested];
        let encoded = BinarySerializer::serialize_with_limits(
            &StackItem::from_array(items.clone()),
            1024,
            64,
        )
        .unwrap();
        assert!(BinarySerializer::check_array_serialized_size(&items, encoded.len(), 64).is_ok());
        assert!(
            BinarySerializer::check_array_serialized_size(&items, encoded.len() - 1, 64).is_err()
        );
        assert!(BinarySerializer::check_array_serialized_size(&items, 1024, 2).is_err());

        let cyclic = StackItem::from_array(vec![]);
        if let StackItem::Array(ref arr) = cyclic {
            arr.push(cyclic.clone()).unwrap();
        }
        assert!(
            BinarySerializer::check_array_serialized_size(&[cyclic], 1024, 64)
                .unwrap_err()
                .starts_with("Circular reference detected while serializing")
        );
    }
}
