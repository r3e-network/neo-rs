#![allow(clippy::mutable_key_type)]

//! JsonSerializer - mirrors `Neo.SmartContract.JsonSerializer`.

// Old wrapper types removed - StackValue compounds are flat Vecs now
use crate::StackItem;
use crate::StackItemType;
use crate::stack_item::VmBytes;
use num_bigint::BigInt;
use num_traits::FromPrimitive;
use rustc_hash::FxHashSet;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// Lookup table marking ASCII bytes that `.NET JavaScriptEncoder.Default` emits verbatim (`1`)
/// versus bytes that require escaping or UTF-8 decoding (`0`).
const CSHARP_JSON_SAFE_ASCII: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut b = 0x20usize;
    while b <= 0x7E {
        table[b] = 1;
        b += 1;
    }
    table[b'"' as usize] = 0;
    table[b'\\' as usize] = 0;
    table[b'<' as usize] = 0;
    table[b'>' as usize] = 0;
    table[b'&' as usize] = 0;
    table[b'\'' as usize] = 0;
    table[b'+' as usize] = 0;
    table[b'`' as usize] = 0;
    table
};

#[inline]
fn write_u16_hex_escape(code_unit: u16, out: &mut Vec<u8>) {
    let buf = [
        b'\\',
        b'u',
        HEX_UPPER[((code_unit >> 12) & 0xF) as usize],
        HEX_UPPER[((code_unit >> 8) & 0xF) as usize],
        HEX_UPPER[((code_unit >> 4) & 0xF) as usize],
        HEX_UPPER[(code_unit & 0xF) as usize],
    ];
    out.extend_from_slice(&buf);
}

#[inline]
fn write_i64_decimal(value: i64, out: &mut Vec<u8>) {
    let mut buf = [0u8; 24];
    let mut pos = buf.len();
    let mut n = value.unsigned_abs();
    if n == 0 {
        out.push(b'0');
        return;
    }
    while n > 0 {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    if value < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    out.extend_from_slice(&buf[pos..]);
}

mod deserialize;
/// JSON serialization utilities for VM stack items.
#[derive(Debug, Clone, Copy)]
pub struct JsonSerializer;

impl JsonSerializer {
    /// Maximum safe integer representable without loss in JSON.
    pub const MAX_SAFE_INTEGER: i64 = 9007199254740991;
    /// Minimum safe integer representable without loss in JSON.
    pub const MIN_SAFE_INTEGER: i64 = -9007199254740991;

    /// Serializes a [`StackItem`] to a UTF-8 JSON byte vector.
    ///
    /// String escape behavior matches C# Neo's `StdLib.jsonSerialize`, which uses
    /// .NET's `System.Text.Json.JsonSerializer` with default `JavaScriptEncoder.Default`.
    /// The default encoder escapes `"`, `\`, control chars, all non-ASCII, plus
    /// `<`, `>`, `&`, `'`, `+`, `` ` ``. This differs from serde_json's minimal escape
    /// set, so we bypass serde_json's string output and write our own JSON encoder.
    pub fn serialize_to_byte_array(item: &StackItem, max_size: u32) -> Result<Vec<u8>, String> {
        let max_len = max_size as usize;
        let mut out = Vec::new();
        let mut seen = FxHashSet::default();

        enum WriteTask {
            Item(StackItem),
            Leave((usize, StackItemType)),
            Key(VmBytes),
            Literal(&'static [u8]),
        }

        const MAX_JSON_SERIALIZE_DEPTH: usize = 1000;
        let mut tasks = Vec::with_capacity(16);
        let mut depth: usize = 0;
        tasks.push(WriteTask::Item(item.clone()));
        while let Some(task) = tasks.pop() {
            match task {
                WriteTask::Literal(bytes) => out.extend_from_slice(bytes),
                WriteTask::Key(key) => {
                    let text = std::str::from_utf8(key.as_slice())
                        .map_err(|_| "Invalid UTF-8 in map key".to_string())?;
                    Self::write_json_string(text, &mut out);
                }
                WriteTask::Leave(identity) => {
                    seen.remove(&identity);
                    depth = depth.saturating_sub(1);
                }
                WriteTask::Item(current) => match current {
                    StackItem::Null => out.extend_from_slice(b"null"),
                    StackItem::Boolean(true) => out.extend_from_slice(b"true"),
                    StackItem::Boolean(false) => out.extend_from_slice(b"false"),
                    StackItem::Integer(integer) => {
                        let int_value = integer
                            .to_i64()
                            .ok_or_else(|| "Integer out of safe JSON range".to_string())?;
                        if !(Self::MIN_SAFE_INTEGER..=Self::MAX_SAFE_INTEGER).contains(&int_value) {
                            return Err("Integer out of safe JSON range".to_string());
                        }
                        write_i64_decimal(int_value, &mut out);
                    }
                    StackItem::ByteString(bytes) => {
                        let text = std::str::from_utf8(&bytes)
                            .map_err(|_| "Invalid UTF-8 string".to_string())?;
                        Self::write_json_string(text, &mut out);
                    }
                    StackItem::Buffer(buffer) => {
                        buffer.with_data(|data| -> Result<(), String> {
                            let text = std::str::from_utf8(data)
                                .map_err(|_| "Invalid UTF-8 string".to_string())?;
                            Self::write_json_string(text, &mut out);
                            Ok(())
                        })?;
                    }
                    StackItem::Pointer(_) => {
                        return Err("Cannot serialize Pointer to JSON".to_string());
                    }
                    StackItem::InteropInterface(_) => {
                        return Err("Cannot serialize InteropInterface to JSON".to_string());
                    }
                    StackItem::Array(array) => {
                        if depth >= MAX_JSON_SERIALIZE_DEPTH {
                            return Err("JSON nesting depth exceeds maximum of 1000".to_string());
                        }
                        let identity = (array.id(), StackItemType::Array);
                        if !seen.insert(identity) {
                            return Err("Cyclic compound references cannot be serialized to JSON."
                                .to_string());
                        }
                        depth += 1;
                        out.push(b'[');
                        tasks.push(WriteTask::Leave(identity));
                        tasks.push(WriteTask::Literal(b"]"));
                        let too_large = array.with_items(|items| {
                            if !items.is_empty() && out.len().saturating_add(items.len()) > max_len
                            {
                                return true;
                            }
                            tasks.reserve(items.len().saturating_mul(2));
                            for (index, elem) in items.iter().enumerate().rev() {
                                tasks.push(WriteTask::Item(elem.clone()));
                                if index > 0 {
                                    tasks.push(WriteTask::Literal(b","));
                                }
                            }
                            false
                        });
                        if too_large {
                            return Err("JSON output too large".to_string());
                        }
                    }
                    StackItem::Struct(structure) => {
                        if depth >= MAX_JSON_SERIALIZE_DEPTH {
                            return Err("JSON nesting depth exceeds maximum of 1000".to_string());
                        }
                        let identity = (structure.id(), StackItemType::Struct);
                        if !seen.insert(identity) {
                            return Err("Cyclic compound references cannot be serialized to JSON."
                                .to_string());
                        }
                        depth += 1;
                        out.push(b'[');
                        tasks.push(WriteTask::Leave(identity));
                        tasks.push(WriteTask::Literal(b"]"));
                        let too_large = structure.with_items(|items| {
                            if !items.is_empty() && out.len().saturating_add(items.len()) > max_len
                            {
                                return true;
                            }
                            tasks.reserve(items.len().saturating_mul(2));
                            for (index, elem) in items.iter().enumerate().rev() {
                                tasks.push(WriteTask::Item(elem.clone()));
                                if index > 0 {
                                    tasks.push(WriteTask::Literal(b","));
                                }
                            }
                            false
                        });
                        if too_large {
                            return Err("JSON output too large".to_string());
                        }
                    }
                    StackItem::Map(map) => {
                        if depth >= MAX_JSON_SERIALIZE_DEPTH {
                            return Err("JSON nesting depth exceeds maximum of 1000".to_string());
                        }
                        let identity = (map.id(), StackItemType::Map);
                        if !seen.insert(identity) {
                            return Err("Cyclic compound references cannot be serialized to JSON."
                                .to_string());
                        }
                        depth += 1;
                        out.push(b'{');
                        tasks.push(WriteTask::Leave(identity));
                        tasks.push(WriteTask::Literal(b"}"));
                        map.with_items(|entries| -> Result<(), String> {
                            if !entries.is_empty()
                                && out.len().saturating_add(entries.len().saturating_mul(3))
                                    > max_len
                            {
                                return Err("JSON output too large".to_string());
                            }
                            for (k, _) in entries.iter() {
                                let StackItem::ByteString(key_bytes) = k else {
                                    return Err("Map key must be a byte string".to_string());
                                };
                                if std::str::from_utf8(key_bytes.as_slice()).is_err() {
                                    return Err("Invalid UTF-8 in map key".to_string());
                                }
                            }
                            tasks.reserve(entries.len().saturating_mul(4));
                            for (index, (k, v)) in entries.iter().enumerate().rev() {
                                let StackItem::ByteString(key_bytes) = k else {
                                    unreachable!("validated above");
                                };
                                tasks.push(WriteTask::Item(v.clone()));
                                tasks.push(WriteTask::Literal(b":"));
                                tasks.push(WriteTask::Key(key_bytes.clone()));
                                if index > 0 {
                                    tasks.push(WriteTask::Literal(b","));
                                }
                            }
                            Ok(())
                        })?;
                    }
                },
            }
            if out.len() > max_len {
                return Err("JSON output too large".to_string());
            }
        }
        Ok(out)
    }

    /// Encodes a `serde_json::Value` to UTF-8 JSON bytes using .NET
    /// `System.Text.Json.JsonSerializer` default semantics — i.e. with
    /// `JavaScriptEncoder.Default` escaping. Use this anywhere a contract
    /// manifest, native ABI member, or other persisted JSON payload must
    /// be byte-identical with C# Neo v3.x.
    pub fn encode_value_csharp_compatible(value: &JsonValue) -> Vec<u8> {
        let mut out = Vec::new();
        Self::write_json_value(value, &mut out);
        out
    }

    /// Writes a [`JsonValue`] using C#-compatible escape semantics.
    ///
    /// The value tree is walked on an explicit task stack, so a payload as deep
    /// as the stack item tree it came from is written without consuming native
    /// stack.
    fn write_json_value(value: &JsonValue, out: &mut Vec<u8>) {
        enum Task<'a> {
            /// Write this value.
            Value(&'a JsonValue),
            /// Write this object key, quoted and escaped.
            Key(&'a str),
            /// Write this literal byte run.
            Literal(&'static [u8]),
        }

        let mut tasks = vec![Task::Value(value)];
        while let Some(task) = tasks.pop() {
            match task {
                Task::Literal(bytes) => out.extend_from_slice(bytes),
                Task::Key(key) => Self::write_json_string(key, out),
                Task::Value(value) => match value {
                    JsonValue::Null => out.extend_from_slice(b"null"),
                    JsonValue::Bool(true) => out.extend_from_slice(b"true"),
                    JsonValue::Bool(false) => out.extend_from_slice(b"false"),
                    JsonValue::Number(number) => {
                        out.extend_from_slice(number.to_string().as_bytes());
                    }
                    JsonValue::String(text) => Self::write_json_string(text, out),
                    JsonValue::Array(items) => {
                        out.push(b'[');
                        tasks.push(Task::Literal(b"]"));
                        for (index, item) in items.iter().enumerate().rev() {
                            tasks.push(Task::Value(item));
                            if index > 0 {
                                tasks.push(Task::Literal(b","));
                            }
                        }
                    }
                    JsonValue::Object(entries) => {
                        out.push(b'{');
                        tasks.push(Task::Literal(b"}"));
                        for (index, (key, item)) in entries.iter().enumerate().rev() {
                            tasks.push(Task::Value(item));
                            tasks.push(Task::Literal(b":"));
                            tasks.push(Task::Key(key));
                            if index > 0 {
                                tasks.push(Task::Literal(b","));
                            }
                        }
                    }
                },
            }
        }
    }

    /// Writes a JSON string with .NET `JavaScriptEncoder.Default`-compatible escaping.
    /// Escapes: `"`, `\`, control chars (<0x20), DEL (0x7F), all non-ASCII (≥0x80),
    /// plus `<` `>` `&` `'` `+` `` ` `` (the JS-safe additional set).
    fn write_json_string(s: &str, out: &mut Vec<u8>) {
        let bytes = s.as_bytes();
        out.reserve(bytes.len() + 2);
        out.push(b'"');
        let mut i = 0usize;
        let mut run_start = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if CSHARP_JSON_SAFE_ASCII[b as usize] != 0 {
                i += 1;
                continue;
            }
            if i > run_start {
                out.extend_from_slice(&bytes[run_start..i]);
            }
            if b < 0x80 {
                match b {
                    b'"' => out.extend_from_slice(b"\\u0022"),
                    b'\\' => out.extend_from_slice(b"\\\\"),
                    0x08 => out.extend_from_slice(b"\\b"),
                    0x0C => out.extend_from_slice(b"\\f"),
                    b'\n' => out.extend_from_slice(b"\\n"),
                    b'\r' => out.extend_from_slice(b"\\r"),
                    b'\t' => out.extend_from_slice(b"\\t"),
                    _ => write_u16_hex_escape(u16::from(b), out),
                }
                i += 1;
            } else {
                let c = s[i..].chars().next().expect("valid UTF-8 char boundary");
                let cp = c as u32;
                if cp <= 0xFFFF {
                    write_u16_hex_escape(cp as u16, out);
                } else {
                    let v = cp - 0x10000;
                    write_u16_hex_escape((0xD800 + (v >> 10)) as u16, out);
                    write_u16_hex_escape((0xDC00 + (v & 0x3FF)) as u16, out);
                }
                i += c.len_utf8();
            }
            run_start = i;
        }
        if run_start < bytes.len() {
            out.extend_from_slice(&bytes[run_start..]);
        }
        out.push(b'"');
    }

    /// Serializes a stack item to a [`JsonValue`].
    pub fn serialize_to_json(item: &StackItem) -> Result<JsonValue, String> {
        let mut seen = FxHashSet::default();
        Self::serialize_internal(item, &mut seen)
    }

    /// Walks the item on an explicit frame stack.
    ///
    /// `seen` holds the compounds on the current path, exactly as the previous
    /// recursive form did, so a chain nested as deep as `MaxStackSize`
    /// serializes without consuming native stack.
    fn serialize_internal(
        item: &StackItem,
        seen: &mut FxHashSet<(usize, StackItemType)>,
    ) -> Result<JsonValue, String> {
        /// A compound whose elements are being serialized.
        enum Frame {
            /// An `Array` or `Struct` under construction.
            List {
                identity: (usize, StackItemType),
                source: std::vec::IntoIter<StackItem>,
                values: Vec<JsonValue>,
            },
            /// A `Map` under construction. Only the values are serialized; the
            /// key of each entry is validated and turned into a string first.
            Map {
                identity: (usize, StackItemType),
                source: std::vec::IntoIter<(StackItem, StackItem)>,
                entries: JsonMap<String, JsonValue>,
                pending_key: Option<String>,
            },
        }

        /// Serializes an item that has no children of its own; `None` means the
        /// item is a compound and needs a frame.
        fn leaf(item: &StackItem) -> Result<Option<JsonValue>, String> {
            match item {
                StackItem::Null => Ok(Some(JsonValue::Null)),
                StackItem::Boolean(value) => Ok(Some(JsonValue::Bool(*value))),
                StackItem::Integer(integer) => {
                    let int_value = integer
                        .to_i64()
                        .ok_or_else(|| "Integer out of safe JSON range".to_string())?;
                    if !(JsonSerializer::MIN_SAFE_INTEGER..=JsonSerializer::MAX_SAFE_INTEGER)
                        .contains(&int_value)
                    {
                        return Err("Integer out of safe JSON range".to_string());
                    }
                    Ok(Some(JsonValue::Number(JsonNumber::from(int_value))))
                }
                StackItem::ByteString(bytes) => {
                    let text = std::str::from_utf8(bytes)
                        .map_err(|_| "Invalid UTF-8 string".to_string())?;
                    Ok(Some(JsonValue::String(text.to_string())))
                }
                StackItem::Buffer(buffer) => buffer.with_data(|data| {
                    let text = std::str::from_utf8(data)
                        .map_err(|_| "Invalid UTF-8 string".to_string())?;
                    Ok(Some(JsonValue::String(text.to_string())))
                }),
                StackItem::Pointer(_) => Err("Cannot serialize Pointer to JSON".to_string()),
                StackItem::InteropInterface(_) => {
                    Err("Cannot serialize InteropInterface to JSON".to_string())
                }
                _ => Ok(None),
            }
        }

        /// Opens the frame of a compound, marking it as being serialized.
        fn open(
            item: &StackItem,
            seen: &mut FxHashSet<(usize, StackItemType)>,
        ) -> Result<Frame, String> {
            match item {
                StackItem::Array(array) => {
                    let identity = (array.id(), StackItemType::Array);
                    if !seen.insert(identity) {
                        return Err(
                            "Cyclic compound references cannot be serialized to JSON.".to_string()
                        );
                    }
                    Ok(Frame::List {
                        identity,
                        source: array.items().into_iter(),
                        values: Vec::with_capacity(array.len()),
                    })
                }
                StackItem::Struct(structure) => {
                    let identity = (structure.id(), StackItemType::Struct);
                    if !seen.insert(identity) {
                        return Err(
                            "Cyclic compound references cannot be serialized to JSON.".to_string()
                        );
                    }
                    Ok(Frame::List {
                        identity,
                        source: structure.items().into_iter(),
                        values: Vec::with_capacity(structure.len()),
                    })
                }
                StackItem::Map(map) => {
                    let identity = (map.id(), StackItemType::Map);
                    if !seen.insert(identity) {
                        return Err(
                            "Cyclic compound references cannot be serialized to JSON.".to_string()
                        );
                    }
                    Ok(Frame::Map {
                        identity,
                        source: map.iter(),
                        entries: JsonMap::new(),
                        pending_key: None,
                    })
                }
                _ => unreachable!("only compound items are opened"),
            }
        }

        fn next_child(frame: &mut Frame) -> Result<Option<StackItem>, String> {
            match frame {
                Frame::List { source, .. } => Ok(source.next()),
                Frame::Map {
                    source,
                    pending_key,
                    ..
                } => {
                    let Some((key, value)) = source.next() else {
                        return Ok(None);
                    };
                    let StackItem::ByteString(key_bytes) = key else {
                        return Err("Map key must be a byte string".to_string());
                    };
                    *pending_key = Some(
                        String::from_utf8(key_bytes.into_vec())
                            .map_err(|_| "Invalid UTF-8 in map key".to_string())?,
                    );
                    Ok(Some(value))
                }
            }
        }

        fn accept(frame: &mut Frame, value: JsonValue) {
            match frame {
                Frame::List { values, .. } => values.push(value),
                Frame::Map {
                    entries,
                    pending_key,
                    ..
                } => {
                    if let Some(key) = pending_key.take() {
                        entries.insert(key, value);
                    }
                }
            }
        }

        fn close(frame: Frame, seen: &mut FxHashSet<(usize, StackItemType)>) -> JsonValue {
            match frame {
                Frame::List {
                    identity, values, ..
                } => {
                    seen.remove(&identity);
                    JsonValue::Array(values)
                }
                Frame::Map {
                    identity, entries, ..
                } => {
                    seen.remove(&identity);
                    JsonValue::Object(entries)
                }
            }
        }

        const MAX_JSON_SERIALIZE_NODES: usize = 65_536;
        const MAX_JSON_SERIALIZE_BYTES: usize = 16 * 1024 * 1024;
        let mut frames: Vec<Frame> = Vec::new();
        let mut pending = Some(item.clone());
        let mut converted = JsonValue::Null;
        let mut visited_nodes = 0usize;
        let mut total_bytes = 0usize;

        loop {
            if let Some(item) = pending.take() {
                visited_nodes += 1;
                if visited_nodes > MAX_JSON_SERIALIZE_NODES {
                    return Err("JSON output too large".to_string());
                }
                let est_bytes = match &item {
                    StackItem::ByteString(bytes) => (bytes.len() * 4).div_ceil(3).saturating_add(4),
                    StackItem::Buffer(buffer) => (buffer.len() * 4).div_ceil(3).saturating_add(4),
                    _ => 16,
                };
                total_bytes = total_bytes.saturating_add(est_bytes);
                if total_bytes > MAX_JSON_SERIALIZE_BYTES {
                    return Err("JSON output too large".to_string());
                }
                if let Some(leaf) = leaf(&item)? {
                    converted = leaf;
                } else {
                    let mut frame = open(&item, seen)?;
                    let first = next_child(&mut frame)?;
                    frames.push(frame);
                    match first {
                        Some(child) => pending = Some(child),
                        None => {
                            let frame = frames.pop().expect("open frame");
                            converted = close(frame, seen);
                        }
                    }
                    continue;
                }
            }

            if frames.is_empty() {
                return Ok(converted);
            }
            let value = std::mem::replace(&mut converted, JsonValue::Null);
            accept(frames.last_mut().expect("open frame"), value);

            let child = match frames.last_mut() {
                Some(frame) => next_child(frame)?,
                None => None,
            };
            match child {
                Some(child) => pending = Some(child),
                None => {
                    let frame = frames.pop().expect("open frame");
                    converted = close(frame, seen);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
