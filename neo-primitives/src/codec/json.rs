//! Strict, C# `Neo.Json`-compatible helpers directly over [`serde_json::Value`].
//!
//! Replaces the retired `neo-json` crate's duplicate `JToken`/`JObject`/`JArray`
//! DOM tree while preserving exact Neo N3 protocol invariants:
//! - comment stripping (`//` and `/* */`),
//! - explicit nesting-depth gate (`0` means C# default `64`, capped at `128`),
//! - duplicate object key rejection (preserving insertion order via `serde_json`'s
//!   `preserve_order` feature),
//! - bounded input bytes, string lengths, container widths, and total node count,
//! - C# `System.Text.Json.Utf8JsonWriter`-compatible string/number serialization.

use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;
use std::io::Write;
use std::string::FromUtf8Error;
use thiserror::Error;

/// Largest safe integer in JSON (`2^53 - 1`).
pub const MAX_SAFE_INTEGER: i64 = (1i64 << 53) - 1;

/// Smallest safe integer in JSON (`-(2^53 - 1)`).
pub const MIN_SAFE_INTEGER: i64 = -MAX_SAFE_INTEGER;

/// Errors returned by strict JSON parsing, formatting, and bounded output.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum JsonError {
    /// A duplicate key was encountered in a JSON object.
    #[error("duplicate key: {0}")]
    DuplicateKey(String),
    /// A general formatting or parsing error.
    #[error("format error: {0}")]
    Format(String),
    /// A configured parsing limit was exceeded.
    #[error("limit exceeded: {0}")]
    LimitExceeded(String),
    /// The serialized JSON output exceeded the caller's maximum byte budget.
    #[error("output too large: exceeded {0} bytes")]
    OutputTooLarge(usize),
    /// UTF-8 decoding failed.
    #[error(transparent)]
    Utf8(#[from] FromUtf8Error),
    /// An error from the underlying `serde_json` library.
    #[error(transparent)]
    Serde(#[from] serde_json::Error),
}

impl JsonError {
    /// Creates a [`Format`](Self::Format) error from a message.
    pub fn format(message: impl Into<String>) -> Self {
        Self::Format(message.into())
    }

    /// Creates a [`LimitExceeded`](Self::LimitExceeded) error from a message.
    pub fn limit_exceeded(message: impl Into<String>) -> Self {
        Self::LimitExceeded(message.into())
    }
}

/// Resource limits applied while parsing JSON with [`parse_strict_bytes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseLimits {
    /// Maximum accepted size of the input buffer in bytes.
    pub max_input_bytes: usize,
    /// Maximum length in bytes of a single JSON string value or object key.
    pub max_string_length: usize,
    /// Maximum number of members in one object, or elements in one array.
    pub max_members: usize,
    /// Maximum number of JSON nodes (scalars plus containers) in the document.
    pub max_total_nodes: usize,
}

impl ParseLimits {
    /// Creates an explicit set of limits.
    #[must_use]
    pub const fn new(
        max_input_bytes: usize,
        max_string_length: usize,
        max_members: usize,
        max_total_nodes: usize,
    ) -> Self {
        Self {
            max_input_bytes,
            max_string_length,
            max_members,
            max_total_nodes,
        }
    }
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self::new(16 * 1024 * 1024, 4 * 1024 * 1024, 1 << 20, 1 << 20)
    }
}

/// Parses a JSON string using [`ParseLimits::default`] and strict C# checks.
pub fn parse_strict_str(input: &str, max_nest: usize) -> Result<Value, JsonError> {
    parse_strict_bytes(input.as_bytes(), max_nest, ParseLimits::default())
}

/// Parses a JSON byte slice using [`ParseLimits::default`] and strict C# checks.
pub fn parse_strict_bytes_default(bytes: &[u8], max_nest: usize) -> Result<Value, JsonError> {
    parse_strict_bytes(bytes, max_nest, ParseLimits::default())
}

/// Parses a JSON byte slice into a [`serde_json::Value`] enforcing comment
/// stripping, nesting depth (`0` -> `64`, capped at `128`), duplicate-key
/// rejection, and [`ParseLimits`].
pub fn parse_strict_bytes(
    bytes: &[u8],
    max_nest: usize,
    limits: ParseLimits,
) -> Result<Value, JsonError> {
    if bytes.len() > limits.max_input_bytes {
        return Err(JsonError::LimitExceeded(format!(
            "input of {} bytes exceeds maximum of {} bytes",
            bytes.len(),
            limits.max_input_bytes
        )));
    }

    let clean_bytes = strip_json_comments(bytes)?;
    const MAX_SAFE_JSON_NEST: usize = 128;
    let effective_depth = if max_nest == 0 { 64 } else { max_nest }.min(MAX_SAFE_JSON_NEST);
    let mut deserializer = serde_json::Deserializer::from_slice(&clean_bytes);
    let nodes = Cell::new(0usize);
    let seed = ValueSeed {
        remaining_depth: effective_depth,
        limits,
        nodes: &nodes,
    };
    let value = seed.deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

/// Strips JSON line (`//`) and block (`/* */`) comments outside quoted strings,
/// rejecting comments between an object property name and `:` to match .NET 10
/// `Utf8JsonReader` with `CommentHandling = JsonCommentHandling.Skip`.
pub fn strip_json_comments(bytes: &[u8]) -> Result<Cow<'_, [u8]>, JsonError> {
    if !bytes.contains(&b'/') {
        return Ok(Cow::Borrowed(bytes));
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ContainerState {
        Array,
        ObjectExpectKeyOrEnd,
        ObjectExpectColon,
        ObjectExpectValue,
        ObjectExpectCommaOrEnd,
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut stack: Vec<ContainerState> = Vec::new();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
                if let Some(top) = stack.last_mut() {
                    match top {
                        ContainerState::ObjectExpectKeyOrEnd => {
                            *top = ContainerState::ObjectExpectColon;
                        }
                        ContainerState::ObjectExpectValue => {
                            *top = ContainerState::ObjectExpectCommaOrEnd;
                        }
                        _ => {}
                    }
                }
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'/' | b'*') {
            if stack.last() == Some(&ContainerState::ObjectExpectColon) {
                return Err(JsonError::Format(
                    "'/' is invalid after a property name. Expected a ':'.".to_string(),
                ));
            }
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    if bytes[i] == 0xE2
                        && i + 2 < bytes.len()
                        && bytes[i + 1] == 0x80
                        && matches!(bytes[i + 2], 0xA8 | 0xA9)
                    {
                        return Err(JsonError::Format(
                            "Invalid line or paragraph separator in JSON comment".to_string(),
                        ));
                    }
                    i += 1;
                }
                out.push(b' ');
                continue;
            }
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(JsonError::Format(
                    "Unterminated block comment in JSON".to_string(),
                ));
            }
            out.push(b' ');
            continue;
        }
        match b {
            b'{' => {
                if let Some(top) = stack.last_mut()
                    && *top == ContainerState::ObjectExpectValue
                {
                    *top = ContainerState::ObjectExpectCommaOrEnd;
                }
                stack.push(ContainerState::ObjectExpectKeyOrEnd);
            }
            b'[' => {
                if let Some(top) = stack.last_mut()
                    && *top == ContainerState::ObjectExpectValue
                {
                    *top = ContainerState::ObjectExpectCommaOrEnd;
                }
                stack.push(ContainerState::Array);
            }
            b'}' | b']' => {
                let _ = stack.pop();
            }
            b':' => {
                if let Some(top) = stack.last_mut()
                    && *top == ContainerState::ObjectExpectColon
                {
                    *top = ContainerState::ObjectExpectValue;
                }
            }
            b',' => {
                if let Some(top) = stack.last_mut()
                    && *top == ContainerState::ObjectExpectCommaOrEnd
                {
                    *top = ContainerState::ObjectExpectKeyOrEnd;
                }
            }
            b' ' | b'\t' | b'\r' | b'\n' => {}
            _ => {
                if let Some(top) = stack.last_mut()
                    && *top == ContainerState::ObjectExpectValue
                {
                    *top = ContainerState::ObjectExpectCommaOrEnd;
                }
            }
        }
        out.push(b);
        i += 1;
    }
    Ok(Cow::Owned(out))
}

#[derive(Clone, Copy)]
struct ValueSeed<'a> {
    remaining_depth: usize,
    limits: ParseLimits,
    nodes: &'a Cell<usize>,
}

impl<'de, 'a> DeserializeSeed<'de> for ValueSeed<'a> {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(ValueVisitor {
            remaining_depth: self.remaining_depth,
            limits: self.limits,
            nodes: self.nodes,
        })
    }
}

struct ValueVisitor<'a> {
    remaining_depth: usize,
    limits: ParseLimits,
    nodes: &'a Cell<usize>,
}

impl<'a> ValueVisitor<'a> {
    #[inline]
    fn charge_node<E: de::Error>(&self) -> Result<(), E> {
        let total = self.nodes.get().saturating_add(1);
        self.nodes.set(total);
        if total > self.limits.max_total_nodes {
            return Err(de::Error::custom(format!(
                "Exceeded maximum node count ({})",
                self.limits.max_total_nodes
            )));
        }
        Ok(())
    }

    #[inline]
    fn charge_string<E: de::Error>(&self, value: &str) -> Result<(), E> {
        if value.len() > self.limits.max_string_length {
            return Err(de::Error::custom(format!(
                "String length {} exceeds maximum of {}",
                value.len(),
                self.limits.max_string_length
            )));
        }
        Ok(())
    }

    #[inline]
    fn charge_member<E: de::Error>(&self, len: usize) -> Result<(), E> {
        if len > self.limits.max_members {
            return Err(de::Error::custom(format!(
                "Container member count {len} exceeds maximum of {}",
                self.limits.max_members
            )));
        }
        Ok(())
    }

    #[inline]
    fn child_seed(&self) -> ValueSeed<'a> {
        ValueSeed {
            remaining_depth: self.remaining_depth.saturating_sub(1),
            limits: self.limits,
            nodes: self.nodes,
        }
    }
}

impl<'de, 'a> Visitor<'de> for ValueVisitor<'a> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        self.charge_node()?;
        Ok(Value::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        self.charge_node()?;
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        self.charge_node()?;
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
        self.charge_node()?;
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| de::Error::custom("Non-finite floating point number is not valid JSON"))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        self.charge_string(value)?;
        self.charge_node()?;
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        self.charge_string(&value)?;
        self.charge_node()?;
        Ok(Value::String(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        self.charge_node()?;
        Ok(Value::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        self.charge_node()?;
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.child_seed().deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        if self.remaining_depth == 0 {
            return Err(de::Error::custom("Exceeded max depth"));
        }
        self.charge_node()?;
        let seed = self.child_seed();
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(seed)? {
            self.charge_member(items.len().saturating_add(1))?;
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        if self.remaining_depth == 0 {
            return Err(de::Error::custom("Exceeded max depth"));
        }
        self.charge_node()?;
        let seed = self.child_seed();
        let mut properties = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            self.charge_string(&key)?;
            self.charge_member(properties.len().saturating_add(1))?;
            let value = map.next_value_seed(seed)?;
            if properties.contains_key(&key) {
                return Err(de::Error::custom(format!("Duplicate property name: {key}")));
            }
            properties.insert(key, value);
        }
        Ok(Value::Object(properties))
    }
}

/// Returns the C# `JToken.AsString()` value (owned string for JSON strings).
#[must_use]
pub fn as_csharp_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// Converts an `f64` to a JSON number [`Value`], emitting an exact integer when
/// the value is finite and integral in `[i64::MIN, 2^63)` (matching C# `JNumber`).
#[must_use]
pub fn number_value(value: f64) -> Value {
    if value.is_finite()
        && value.fract() == 0.0
        && !(value == 0.0 && value.is_sign_negative())
        && value >= i64::MIN as f64
        && value < 9_223_372_036_854_775_808.0
    {
        return Value::Number(Number::from(value as i64));
    }
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

/// Returns the C# `JToken.AsBoolean()` truthiness of `value`.
#[must_use]
pub fn as_csharp_boolean(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Returns the C# `JToken.AsNumber()` conversion of `value`.
#[must_use]
pub fn as_csharp_number(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            if s.is_empty() {
                Some(0.0)
            } else {
                s.trim().parse::<f64>().ok().filter(|n| n.is_finite())
            }
        }
        _ => None,
    }
}

/// Serializes `value` as JSON matching C# `System.Text.Json.Utf8JsonWriter`.
pub fn to_csharp_json_string(value: &Value, indented: bool) -> Result<String, JsonError> {
    let mut buf = Vec::with_capacity(256);
    write_csharp_json_value_impl(value, &mut buf, indented)?;
    String::from_utf8(buf).map_err(JsonError::from)
}

/// Writes `value` iteratively in C# `Utf8JsonWriter` format.
pub fn write_csharp_json_value(
    value: &Value,
    writer: &mut dyn Write,
    indented: bool,
) -> Result<(), JsonError> {
    struct DynWriter<'a>(&'a mut dyn Write);
    impl Write for DynWriter<'_> {
        #[inline]
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write(buf)
        }
        #[inline]
        fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
            self.0.write_all(buf)
        }
        #[inline]
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }
    write_csharp_json_value_impl(value, &mut DynWriter(writer), indented)
}

fn write_csharp_json_value_impl<W: Write>(
    value: &Value,
    writer: &mut W,
    indented: bool,
) -> Result<(), JsonError> {
    let io_err = |err: std::io::Error| JsonError::Format(err.to_string());
    enum Step<'a> {
        Raw(&'static [u8]),
        Val(&'a Value, usize),
        Indent(usize),
        Key(&'a str),
    }

    let mut stack = Vec::with_capacity(32);
    stack.push(Step::Val(value, 0));
    while let Some(step) = stack.pop() {
        match step {
            Step::Raw(bytes) => writer.write_all(bytes).map_err(io_err)?,
            Step::Indent(depth) => {
                for _ in 0..depth {
                    writer.write_all(b"  ").map_err(io_err)?;
                }
            }
            Step::Key(key) => {
                write_csharp_json_str(writer, key).map_err(io_err)?;
                writer
                    .write_all(if indented { b": " } else { b":" })
                    .map_err(io_err)?;
            }
            Step::Val(Value::Null, _) => writer.write_all(b"null").map_err(io_err)?,
            Step::Val(Value::Bool(b), _) => writer
                .write_all(if *b { b"true" } else { b"false" })
                .map_err(io_err)?,
            Step::Val(Value::Number(n), _) => {
                let float = n
                    .as_f64()
                    .ok_or_else(|| JsonError::Format("Invalid JSON number".to_string()))?;
                write_csharp_json_number(writer, float)?;
            }
            Step::Val(Value::String(s), _) => write_csharp_json_str(writer, s).map_err(io_err)?,
            Step::Val(Value::Array(items), depth) => {
                writer.write_all(b"[").map_err(io_err)?;
                if items.is_empty() {
                    writer.write_all(b"]").map_err(io_err)?;
                } else {
                    stack.push(Step::Raw(b"]"));
                    if indented {
                        stack.push(Step::Indent(depth));
                        stack.push(Step::Raw(b"\n"));
                    }
                    for (idx, item) in items.iter().enumerate().rev() {
                        stack.push(Step::Val(item, depth + 1));
                        if indented {
                            stack.push(Step::Indent(depth + 1));
                            stack.push(Step::Raw(b"\n"));
                        }
                        if idx > 0 {
                            stack.push(Step::Raw(b","));
                        }
                    }
                }
            }
            Step::Val(Value::Object(map), depth) => {
                writer.write_all(b"{").map_err(io_err)?;
                if map.is_empty() {
                    writer.write_all(b"}").map_err(io_err)?;
                } else {
                    stack.push(Step::Raw(b"}"));
                    if indented {
                        stack.push(Step::Indent(depth));
                        stack.push(Step::Raw(b"\n"));
                    }
                    for (idx, (k, v)) in map.iter().enumerate().rev() {
                        stack.push(Step::Val(v, depth + 1));
                        stack.push(Step::Key(k.as_str()));
                        if indented {
                            stack.push(Step::Indent(depth + 1));
                            stack.push(Step::Raw(b"\n"));
                        }
                        if idx > 0 {
                            stack.push(Step::Raw(b","));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Serializes `values` as a compact JSON array in C# `Utf8JsonWriter` format,
/// aborting immediately with [`JsonError::OutputTooLarge`] if output exceeds `max_bytes`.
pub fn write_csharp_json_slice_bounded(
    values: &[&Value],
    max_bytes: usize,
) -> Result<Vec<u8>, JsonError> {
    struct BoundedWriter {
        buf: Vec<u8>,
        limit: usize,
        exceeded: bool,
    }
    impl Write for BoundedWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let fits = self
                .buf
                .len()
                .checked_add(data.len())
                .is_some_and(|next| next <= self.limit);
            if !fits {
                self.exceeded = true;
                return Err(std::io::Error::other("bounded JSON output limit exceeded"));
            }
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut writer = BoundedWriter {
        buf: Vec::with_capacity(max_bytes.min(4096)),
        limit: max_bytes,
        exceeded: false,
    };
    let result = (|| -> Result<(), JsonError> {
        writer
            .write_all(b"[")
            .map_err(|err| JsonError::Format(err.to_string()))?;
        for (idx, value) in values.iter().enumerate() {
            if idx > 0 {
                writer
                    .write_all(b",")
                    .map_err(|err| JsonError::Format(err.to_string()))?;
            }
            write_csharp_json_value_impl(value, &mut writer, false)?;
        }
        writer
            .write_all(b"]")
            .map_err(|err| JsonError::Format(err.to_string()))?;
        Ok(())
    })();
    if writer.exceeded {
        return Err(JsonError::OutputTooLarge(max_bytes));
    }
    result?;
    Ok(writer.buf)
}

/// 256-byte lookup table flagging bytes that require escaping or UTF-8 decoding
/// in C# `System.Text.Json.Utf8JsonWriter` default relaxed-HTML-safe encoder.
const CSHARP_JSON_ESCAPE_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        if i <= 0x1F
            || i == 0x7F
            || i >= 0x80
            || i == b'"' as usize
            || i == b'\\' as usize
            || i == b'&' as usize
            || i == b'\'' as usize
            || i == b'+' as usize
            || i == b'<' as usize
            || i == b'>' as usize
            || i == b'`' as usize
        {
            t[i] = 1;
        }
        i += 1;
    }
    t
};

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

#[inline]
fn write_u16_escape<W: Write>(writer: &mut W, code: u16) -> std::io::Result<()> {
    let esc = [
        b'\\',
        b'u',
        HEX_UPPER[((code >> 12) & 0x0F) as usize],
        HEX_UPPER[((code >> 8) & 0x0F) as usize],
        HEX_UPPER[((code >> 4) & 0x0F) as usize],
        HEX_UPPER[(code & 0x0F) as usize],
    ];
    writer.write_all(&esc)
}

fn write_csharp_json_str<W: Write>(writer: &mut W, value: &str) -> std::io::Result<()> {
    writer.write_all(b"\"")?;
    let bytes = value.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut run_start = 0usize;
    while i < len {
        let b = bytes[i];
        if CSHARP_JSON_ESCAPE_LUT[b as usize] == 0 {
            i += 1;
            continue;
        }
        if run_start < i {
            writer.write_all(&bytes[run_start..i])?;
        }
        if b < 0x80 {
            match b {
                0x08 => writer.write_all(b"\\b")?,
                b'\t' => writer.write_all(b"\\t")?,
                b'\n' => writer.write_all(b"\\n")?,
                0x0C => writer.write_all(b"\\f")?,
                b'\r' => writer.write_all(b"\\r")?,
                b'\\' => writer.write_all(b"\\\\")?,
                b'"' => writer.write_all(b"\\u0022")?,
                b'&' => writer.write_all(b"\\u0026")?,
                b'\'' => writer.write_all(b"\\u0027")?,
                b'+' => writer.write_all(b"\\u002B")?,
                b'<' => writer.write_all(b"\\u003C")?,
                b'>' => writer.write_all(b"\\u003E")?,
                b'`' => writer.write_all(b"\\u0060")?,
                _ => write_u16_escape(writer, u16::from(b))?,
            }
            i += 1;
        } else {
            let ch = value[i..].chars().next().expect("valid UTF-8 boundary");
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                write_u16_escape(writer, *unit)?;
            }
            i += ch.len_utf8();
        }
        run_start = i;
    }
    if run_start < len {
        writer.write_all(&bytes[run_start..len])?;
    }
    writer.write_all(b"\"")
}

struct StackFmtBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackFmtBuf<N> {
    #[inline]
    const fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).expect("ASCII formatted number")
    }
}

impl<const N: usize> fmt::Write for StackFmtBuf<N> {
    #[inline]
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let bytes = s.as_bytes();
        if self.len + bytes.len() > N {
            return Err(fmt::Error);
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

fn write_csharp_json_number<W: Write>(writer: &mut W, value: f64) -> Result<(), JsonError> {
    if !value.is_finite() {
        return Err(JsonError::Format(
            "Non-finite floating point number is not valid JSON".to_string(),
        ));
    }
    let io_err = |err: std::io::Error| JsonError::Format(err.to_string());
    if value == 0.0 {
        return writer
            .write_all(if value.is_sign_negative() {
                b"-0"
            } else {
                b"0"
            })
            .map_err(io_err);
    }
    if value.is_sign_negative() {
        writer.write_all(b"-").map_err(io_err)?;
    }
    let abs = value.abs();
    // Fast path for exact IEEE-754 safe integers (<= 2^53). Larger values must use
    // shortest round-trip formatting to match .NET 10 Utf8JsonWriter.
    if abs.fract() == 0.0 && abs <= 9_007_199_254_740_992.0 {
        let mut num_buf = StackFmtBuf::<24>::new();
        let _ = fmt::Write::write_fmt(&mut num_buf, format_args!("{}", abs as u64));
        return writer
            .write_all(&num_buf.buf[..num_buf.len])
            .map_err(io_err);
    }
    let mut sci_buf = StackFmtBuf::<32>::new();
    fmt::Write::write_fmt(&mut sci_buf, format_args!("{abs:e}"))
        .map_err(|_| JsonError::Format("Failed to format JSON number".to_string()))?;
    let (mantissa, exp_str) = sci_buf
        .as_str()
        .split_once('e')
        .ok_or_else(|| JsonError::Format("Failed to format JSON number".to_string()))?;
    let exp10: i32 = exp_str
        .parse()
        .map_err(|_| JsonError::Format("Failed to parse JSON exponent".to_string()))?;
    let mut digits = [0u8; 24];
    let mut digits_len = 0usize;
    for b in mantissa.bytes() {
        if b != b'.' && digits_len < digits.len() {
            digits[digits_len] = b;
            digits_len += 1;
        }
    }
    let digits = &digits[..digits_len];
    if (-4..=16).contains(&exp10) {
        if exp10 < 0 {
            writer.write_all(b"0.").map_err(io_err)?;
            const ZEROS: [u8; 4] = *b"0000";
            let pad = (-exp10 - 1) as usize;
            writer.write_all(&ZEROS[..pad]).map_err(io_err)?;
            writer.write_all(digits).map_err(io_err)?;
        } else {
            let int_digits = (exp10 + 1) as usize;
            if digits.len() <= int_digits {
                writer.write_all(digits).map_err(io_err)?;
                const ZEROS: [u8; 17] = *b"00000000000000000";
                let pad = int_digits - digits.len();
                writer.write_all(&ZEROS[..pad]).map_err(io_err)?;
            } else {
                writer.write_all(&digits[..int_digits]).map_err(io_err)?;
                writer.write_all(b".").map_err(io_err)?;
                writer.write_all(&digits[int_digits..]).map_err(io_err)?;
            }
        }
    } else {
        writer.write_all(&digits[..1]).map_err(io_err)?;
        if digits.len() > 1 {
            writer.write_all(b".").map_err(io_err)?;
            writer.write_all(&digits[1..]).map_err(io_err)?;
        }
        let exp_sign = if exp10 >= 0 { '+' } else { '-' };
        let mut exp_buf = StackFmtBuf::<8>::new();
        let _ = fmt::Write::write_fmt(
            &mut exp_buf,
            format_args!("E{exp_sign}{:02}", exp10.unsigned_abs()),
        );
        writer
            .write_all(&exp_buf.buf[..exp_buf.len])
            .map_err(io_err)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_strict_strips_comments_and_rejects_duplicate_keys() {
        let parsed = parse_strict_str("/* head */ {\"a\": 1, // tail\n \"b\": 2}", 64).unwrap();
        assert_eq!(parsed["a"], 1);
        assert_eq!(parsed["b"], 2);
        assert!(parse_strict_str("{\"a\":1,\"a\":2}", 64).is_err());
        assert!(parse_strict_str("/* unterminated", 64).is_err());
    }

    #[test]
    fn parse_strict_enforces_depth_and_limits() {
        let nested = format!("{}0{}", "[".repeat(5), "]".repeat(5));
        assert!(parse_strict_str(&nested, 4).is_err());
        assert!(parse_strict_str(&nested, 5).is_ok());
        assert!(parse_strict_bytes(b"[1,2,3]", 64, ParseLimits::new(16, 16, 2, 16)).is_err());
    }

    #[test]
    fn csharp_writer_matches_utf8_json_writer_escaping_and_bounds() {
        let value = serde_json::json!({"k": "<a&b+c'\"`>中", "n": 99.95, "z": -0.0});
        let encoded = to_csharp_json_string(&value, false).unwrap();
        assert_eq!(
            encoded,
            r#"{"k":"\u003Ca\u0026b\u002Bc\u0027\u0022\u0060\u003E\u4E2D","n":99.95,"z":-0}"#
        );
        let err = write_csharp_json_slice_bounded(&[&value], 16).unwrap_err();
        assert!(matches!(err, JsonError::OutputTooLarge(16)));
    }

    #[test]
    fn csharp_writer_formats_large_integers_like_dotnet10() {
        let cases = [
            (9_007_199_254_740_992.0_f64, "9007199254740992"),
            (18_014_398_509_481_984.0_f64, "18014398509481984"),
            (36_028_797_018_963_968.0_f64, "36028797018963970"),
            (50_000_000_000_000_008.0_f64, "50000000000000010"),
            (72_057_594_037_927_936.0_f64, "72057594037927940"),
            (99_999_999_999_999_984.0_f64, "99999999999999980"),
            (-36_028_797_018_963_968.0_f64, "-36028797018963970"),
            (1e17_f64, "1E+17"),
        ];
        for (input, expected) in cases {
            let mut out = Vec::new();
            write_csharp_json_number(&mut out, input).unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), expected, "input={input}");
        }
    }

    #[test]
    fn line_comment_rejects_u2028_u2029_block_comment_allows() {
        assert!(parse_strict_bytes(b"//\xe2\x80\xa8\n1", 16, ParseLimits::default()).is_err());
        assert!(parse_strict_bytes(b"1//\xe2\x80\xa9", 16, ParseLimits::default()).is_err());
        assert!(parse_strict_bytes(b"/*\xe2\x80\xa8*/1", 16, ParseLimits::default()).is_ok());
        assert!(parse_strict_bytes(b"/*\xe2\x80\xa9*/1", 16, ParseLimits::default()).is_ok());
    }

    #[test]
    fn rejects_comments_before_colon_allows_other_positions() {
        for bad in [
            r#"{"a"/*c*/:1}"#,
            "{\"a\"//c\n:1}",
            r#"[{"a" /*c*/ : 1}]"#,
            r#"{"a":{"b"/*c*/:1}}"#,
            r#"{"a":1,"b"/*c*/:2}"#,
        ] {
            assert!(parse_strict_str(bad, 64).is_err(), "should reject {bad}");
        }
        for ok in [
            r#"{/*c*/"a":1}"#,
            r#"{/*c*/}"#,
            r#"{"a":/*c*/1}"#,
            r#"{"a":1/*c*/}"#,
            r#"{"a":"x"/*c*/,"b":2}"#,
            r#"{"a":1,/*c*/"b":2}"#,
            r#"{"a":/*c*/{"b":1}/*c*/,"c":2}"#,
            r#"["a"/*c*/]"#,
            r#"[/*c*/1/*c*/,/*c*/2/*c*/]"#,
            r#"/*c*/{"a":1}/*c*/"#,
            r#"{"a":1}//eof"#,
        ] {
            assert!(parse_strict_str(ok, 64).is_ok(), "should allow {ok}");
        }
    }
}
