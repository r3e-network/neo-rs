#![allow(clippy::mutable_key_type)]

//! JsonSerializer - mirrors `Neo.SmartContract.JsonSerializer`.

// Old wrapper types removed - StackValue compounds are flat Vecs now
use crate::StackItem;
use crate::StackItemType;
use num_bigint::BigInt;
use num_traits::{FromPrimitive, ToPrimitive};
use rustc_hash::FxHashSet;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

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
            Key(String),
            Literal(&'static [u8]),
        }

        let mut tasks = vec![WriteTask::Item(item.clone())];
        while let Some(task) = tasks.pop() {
            match task {
                WriteTask::Literal(bytes) => out.extend_from_slice(bytes),
                WriteTask::Key(key) => Self::write_json_string(&key, &mut out),
                WriteTask::Leave(identity) => {
                    seen.remove(&identity);
                }
                WriteTask::Item(current) => match current {
                    StackItem::Null => out.extend_from_slice(b"null"),
                    StackItem::Boolean(true) => out.extend_from_slice(b"true"),
                    StackItem::Boolean(false) => out.extend_from_slice(b"false"),
                    StackItem::Integer(integer) => {
                        let int_value = integer
                            .to_bigint()
                            .to_i64()
                            .ok_or_else(|| "Integer out of safe JSON range".to_string())?;
                        if !(Self::MIN_SAFE_INTEGER..=Self::MAX_SAFE_INTEGER).contains(&int_value) {
                            return Err("Integer out of safe JSON range".to_string());
                        }
                        let _ = std::io::Write::write_fmt(&mut out, format_args!("{int_value}"));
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
                        let identity = (array.id(), StackItemType::Array);
                        if !seen.insert(identity) {
                            return Err("Cyclic compound references cannot be serialized to JSON."
                                .to_string());
                        }
                        out.push(b'[');
                        tasks.push(WriteTask::Leave(identity));
                        tasks.push(WriteTask::Literal(b"]"));
                        let items = array.items();
                        if !items.is_empty() && out.len().saturating_add(items.len()) > max_len {
                            return Err("JSON output too large".to_string());
                        }
                        for (index, elem) in items.into_iter().enumerate().rev() {
                            tasks.push(WriteTask::Item(elem));
                            if index > 0 {
                                tasks.push(WriteTask::Literal(b","));
                            }
                        }
                    }
                    StackItem::Struct(structure) => {
                        let identity = (structure.id(), StackItemType::Struct);
                        if !seen.insert(identity) {
                            return Err("Cyclic compound references cannot be serialized to JSON."
                                .to_string());
                        }
                        out.push(b'[');
                        tasks.push(WriteTask::Leave(identity));
                        tasks.push(WriteTask::Literal(b"]"));
                        let items = structure.items();
                        if !items.is_empty() && out.len().saturating_add(items.len()) > max_len {
                            return Err("JSON output too large".to_string());
                        }
                        for (index, elem) in items.into_iter().enumerate().rev() {
                            tasks.push(WriteTask::Item(elem));
                            if index > 0 {
                                tasks.push(WriteTask::Literal(b","));
                            }
                        }
                    }
                    StackItem::Map(map) => {
                        let identity = (map.id(), StackItemType::Map);
                        if !seen.insert(identity) {
                            return Err("Cyclic compound references cannot be serialized to JSON."
                                .to_string());
                        }
                        out.push(b'{');
                        tasks.push(WriteTask::Leave(identity));
                        tasks.push(WriteTask::Literal(b"}"));
                        let entries = map.iter();
                        if entries.len() > 0
                            && out.len().saturating_add(entries.len().saturating_mul(3)) > max_len
                        {
                            return Err("JSON output too large".to_string());
                        }
                        let mut encoded_entries = Vec::with_capacity(entries.len());
                        for (k, v) in entries {
                            let StackItem::ByteString(key_bytes) = k else {
                                return Err("Map key must be a byte string".to_string());
                            };
                            let key_str = String::from_utf8(key_bytes.into_vec())
                                .map_err(|_| "Invalid UTF-8 in map key".to_string())?;
                            encoded_entries.push((key_str, v));
                        }
                        for (index, (k, v)) in encoded_entries.into_iter().enumerate().rev() {
                            tasks.push(WriteTask::Item(v));
                            tasks.push(WriteTask::Literal(b":"));
                            tasks.push(WriteTask::Key(k));
                            if index > 0 {
                                tasks.push(WriteTask::Literal(b","));
                            }
                        }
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
        out.push(b'"');
        for c in s.chars() {
            match c {
                '"' => out.extend_from_slice(b"\\u0022"),
                '\\' => out.extend_from_slice(b"\\\\"),
                '\u{0008}' => out.extend_from_slice(b"\\b"),
                '\u{000C}' => out.extend_from_slice(b"\\f"),
                '\n' => out.extend_from_slice(b"\\n"),
                '\r' => out.extend_from_slice(b"\\r"),
                '\t' => out.extend_from_slice(b"\\t"),
                c if (c as u32) < 0x20
                    || (c as u32) == 0x7F
                    || (c as u32) > 0x7F
                    || matches!(c, '<' | '>' | '&' | '\'' | '+' | '`') =>
                {
                    let cp = c as u32;
                    if cp <= 0xFFFF {
                        let _ = std::io::Write::write_fmt(out, format_args!("\\u{cp:04X}"));
                    } else {
                        // Encode supplementary chars as UTF-16 surrogate pair.
                        let v = cp - 0x10000;
                        let hi = 0xD800 + (v >> 10);
                        let lo = 0xDC00 + (v & 0x3FF);
                        let _ =
                            std::io::Write::write_fmt(out, format_args!("\\u{hi:04X}\\u{lo:04X}"));
                    }
                }
                c => {
                    // ASCII-safe printable char.
                    out.push(c as u8);
                }
            }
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
                        .to_bigint()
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
