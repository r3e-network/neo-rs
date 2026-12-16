use super::{JToken, ParseLimits};
use crate::JsonError;
use crate::j_array::JArray;
use crate::j_object::JObject;
use crate::j_path_token::JPathToken;
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use std::fmt;
use std::io::Write;

impl Serialize for JToken {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Boolean(value) => serializer.serialize_bool(*value),
            Self::Number(value) => {
                if value.is_finite()
                    && value.fract() == 0.0
                    && *value >= i64::MIN as f64
                    && *value < 9_223_372_036_854_775_808.0
                {
                    serializer.serialize_i64(*value as i64)
                } else {
                    serializer.serialize_f64(*value)
                }
            }
            Self::String(value) => serializer.serialize_str(value),
            Self::Array(value) => {
                let mut seq = serializer.serialize_seq(Some(value.len()))?;
                for element in value.children() {
                    match element {
                        Some(token) => seq.serialize_element(token)?,
                        None => seq.serialize_element(&serde_json::Value::Null)?,
                    }
                }
                seq.end()
            }
            Self::Object(value) => {
                let mut map = serializer.serialize_map(Some(value.len()))?;
                for (key, element) in value.iter() {
                    match element {
                        Some(token) => map.serialize_entry(key, token)?,
                        None => map.serialize_entry(key, &serde_json::Value::Null)?,
                    }
                }
                map.end()
            }
        }
    }
}

impl JToken {
    /// Serializes this token to a UTF-8 byte vector, optionally with indentation.
    pub fn to_byte_array(&self, indented: bool) -> Result<Vec<u8>, JsonError> {
        let mut buffer = Vec::new();
        self.write(&mut buffer, indented)?;
        Ok(buffer)
    }

    /// Serializes this token to a JSON string, optionally with indentation.
    pub fn to_string_formatted(&self, indented: bool) -> Result<String, JsonError> {
        let bytes = self.to_byte_array(indented)?;
        String::from_utf8(bytes).map_err(JsonError::from)
    }

    /// Writes this token as JSON matching C# `System.Text.Json.Utf8JsonWriter`.
    pub fn write(&self, writer: &mut dyn Write, indented: bool) -> Result<(), JsonError> {
        write_csharp_json_token(self, writer, indented, 0)
    }

    /// Evaluates a JSONPath expression against this token and serializes the
    /// matching tokens directly as a JSON array into a byte buffer bounded by
    /// `max_bytes`, avoiding intermediate deep clones.
    pub fn json_path_to_bytes_bounded(
        &self,
        expr: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, JsonError> {
        let owned_tokens;
        let results: Vec<Option<&JToken>> = if expr.is_empty() {
            vec![Some(self)]
        } else {
            owned_tokens = JPathToken::parse(expr)?;
            JPathToken::evaluate(&owned_tokens, self)?
        };
        serialize_token_slice_bounded(&results, max_bytes)
    }

    /// Evaluates a JSONPath expression against this token and returns matching elements.
    pub fn json_path(&self, expr: &str) -> Result<JArray, JsonError> {
        if expr.is_empty() {
            ensure_materialized_budget(&[Some(self)], ParseLimits::default())?;
            return Ok(JArray::from_vec(vec![Some(self.clone())]));
        }

        let tokens = JPathToken::parse(expr)?;
        let results = JPathToken::evaluate(&tokens, self)?;
        ensure_materialized_budget(&results, ParseLimits::default())?;
        let collected = results.into_iter().map(|token| token.cloned()).collect();
        Ok(JArray::from_vec(collected))
    }
}

struct BoundedJsonWriter {
    buf: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl BoundedJsonWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(limit.min(4096)),
            limit,
            exceeded: false,
        }
    }
}

impl Write for BoundedJsonWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let within_limit = self
            .buf
            .len()
            .checked_add(data.len())
            .is_some_and(|next| next <= self.limit);
        if !within_limit {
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

fn serialize_token_slice_bounded(
    tokens: &[Option<&JToken>],
    max_bytes: usize,
) -> Result<Vec<u8>, JsonError> {
    let mut writer = BoundedJsonWriter::new(max_bytes);
    let serialize_result = (|| -> Result<(), JsonError> {
        writer
            .write_all(b"[")
            .map_err(|err| JsonError::Format(err.to_string()))?;
        for (idx, opt_token) in tokens.iter().enumerate() {
            if idx > 0 {
                writer
                    .write_all(b",")
                    .map_err(|err| JsonError::Format(err.to_string()))?;
            }
            if let Some(token) = opt_token {
                write_csharp_json_token(token, &mut writer, false, 0)?;
            } else {
                writer
                    .write_all(b"null")
                    .map_err(|err| JsonError::Format(err.to_string()))?;
            }
        }
        writer
            .write_all(b"]")
            .map_err(|err| JsonError::Format(err.to_string()))?;
        Ok(())
    })();

    if writer.exceeded {
        return Err(JsonError::OutputTooLarge(max_bytes));
    }
    serialize_result?;
    Ok(writer.buf)
}

fn ensure_materialized_budget(
    tokens: &[Option<&JToken>],
    limits: ParseLimits,
) -> Result<(), JsonError> {
    let mut total_nodes: usize = 0;
    let mut total_bytes: usize = 0;
    let mut stack: Vec<&JToken> = tokens.iter().rev().filter_map(|opt| *opt).collect();

    while let Some(token) = stack.pop() {
        total_nodes = total_nodes.saturating_add(1);
        if total_nodes > limits.max_total_nodes {
            return Err(JsonError::LimitExceeded(format!(
                "JSONPath materialized result exceeded maximum node count ({})",
                limits.max_total_nodes
            )));
        }
        let item_bytes = match token {
            JToken::Null | JToken::Boolean(_) | JToken::Number(_) => 16,
            JToken::String(s) => 24usize.saturating_add(s.len()),
            JToken::Array(arr) => {
                for child in arr.children().iter().rev().flatten() {
                    stack.push(child);
                }
                24
            }
            JToken::Object(obj) => {
                let mut key_bytes: usize = 24;
                for (key, value) in obj.iter() {
                    key_bytes = key_bytes.saturating_add(key.len()).saturating_add(16);
                    if let Some(child) = value {
                        stack.push(child);
                    }
                }
                key_bytes
            }
        };
        total_bytes = total_bytes.saturating_add(item_bytes);
        if total_bytes > limits.max_input_bytes {
            return Err(JsonError::LimitExceeded(format!(
                "JSONPath materialized result exceeded maximum byte budget ({})",
                limits.max_input_bytes
            )));
        }
    }

    Ok(())
}

impl fmt::Display for JToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Self::Number(n) = self
            && !n.is_finite()
        {
            return f.write_str(if n.is_nan() {
                "NaN"
            } else if n.is_sign_negative() {
                "-Infinity"
            } else {
                "Infinity"
            });
        }
        let text = self.to_string_formatted(false).map_err(|_| fmt::Error)?;
        f.write_str(&text)
    }
}

fn write_csharp_json_string(writer: &mut dyn Write, value: &str) -> std::io::Result<()> {
    writer.write_all(b"\"")?;
    for ch in value.chars() {
        match ch {
            '\u{08}' => writer.write_all(b"\\b")?,
            '\t' => writer.write_all(b"\\t")?,
            '\n' => writer.write_all(b"\\n")?,
            '\u{0C}' => writer.write_all(b"\\f")?,
            '\r' => writer.write_all(b"\\r")?,
            '\\' => writer.write_all(b"\\\\")?,
            '"' => writer.write_all(b"\\u0022")?,
            '&' => writer.write_all(b"\\u0026")?,
            '\'' => writer.write_all(b"\\u0027")?,
            '+' => writer.write_all(b"\\u002B")?,
            '<' => writer.write_all(b"\\u003C")?,
            '>' => writer.write_all(b"\\u003E")?,
            '`' => writer.write_all(b"\\u0060")?,
            c if (c as u32) <= 0x1F || (c as u32) == 0x7F => {
                write!(writer, "\\u{:04X}", c as u32)?;
            }
            c if c.is_ascii() => {
                writer.write_all(&[c as u8])?;
            }
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    write!(writer, "\\u{:04X}", unit)?;
                }
            }
        }
    }
    writer.write_all(b"\"")
}

fn write_csharp_json_number(writer: &mut dyn Write, value: f64) -> Result<(), JsonError> {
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
    let sci = format!("{:e}", value.abs());
    let (mantissa, exp_str) = sci
        .split_once('e')
        .ok_or_else(|| JsonError::Format("Failed to format JSON number".to_string()))?;
    let exp10: i32 = exp_str
        .parse()
        .map_err(|_| JsonError::Format("Failed to parse JSON exponent".to_string()))?;
    let digits: Vec<u8> = mantissa.bytes().filter(|&b| b != b'.').collect();
    if (-4..=16).contains(&exp10) {
        if exp10 < 0 {
            writer.write_all(b"0.").map_err(io_err)?;
            let zeros = (-exp10 - 1) as usize;
            for _ in 0..zeros {
                writer.write_all(b"0").map_err(io_err)?;
            }
            writer.write_all(&digits).map_err(io_err)?;
        } else {
            let int_digits = (exp10 + 1) as usize;
            if digits.len() <= int_digits {
                writer.write_all(&digits).map_err(io_err)?;
                for _ in 0..(int_digits - digits.len()) {
                    writer.write_all(b"0").map_err(io_err)?;
                }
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
        write!(writer, "E{exp_sign}{:02}", exp10.unsigned_abs()).map_err(io_err)?;
    }
    Ok(())
}

fn write_indent(writer: &mut dyn Write, depth: usize) -> std::io::Result<()> {
    for _ in 0..depth {
        writer.write_all(b"  ")?;
    }
    Ok(())
}

fn write_csharp_json_token(
    token: &JToken,
    writer: &mut dyn Write,
    indented: bool,
    depth: usize,
) -> Result<(), JsonError> {
    write_steps_iteratively(WriteStep::Token(Some(token), depth), writer, indented)
}

pub(crate) fn write_csharp_json_array(
    array: &JArray,
    writer: &mut dyn Write,
    indented: bool,
    depth: usize,
) -> Result<(), JsonError> {
    write_steps_iteratively(WriteStep::Array(array, depth), writer, indented)
}

pub(crate) fn write_csharp_json_object(
    object: &JObject,
    writer: &mut dyn Write,
    indented: bool,
    depth: usize,
) -> Result<(), JsonError> {
    write_steps_iteratively(WriteStep::Object(object, depth), writer, indented)
}

enum WriteStep<'a> {
    Raw(&'static [u8]),
    Token(Option<&'a JToken>, usize),
    Array(&'a JArray, usize),
    Object(&'a JObject, usize),
    Indent(usize),
    ObjectKey(&'a str),
}

fn write_steps_iteratively<'a>(
    initial: WriteStep<'a>,
    writer: &mut dyn Write,
    indented: bool,
) -> Result<(), JsonError> {
    let io_err = |err: std::io::Error| JsonError::Format(err.to_string());
    let mut stack = vec![initial];

    while let Some(step) = stack.pop() {
        match step {
            WriteStep::Raw(bytes) => writer.write_all(bytes).map_err(io_err)?,
            WriteStep::Indent(depth) => write_indent(writer, depth).map_err(io_err)?,
            WriteStep::ObjectKey(key) => {
                write_csharp_json_string(writer, key).map_err(io_err)?;
                writer
                    .write_all(if indented { b": " } else { b":" })
                    .map_err(io_err)?;
            }
            WriteStep::Token(None, _) | WriteStep::Token(Some(JToken::Null), _) => {
                writer.write_all(b"null").map_err(io_err)?;
            }
            WriteStep::Token(Some(JToken::Boolean(value)), _) => {
                writer
                    .write_all(if *value { b"true" } else { b"false" })
                    .map_err(io_err)?;
            }
            WriteStep::Token(Some(JToken::Number(value)), _) => {
                write_csharp_json_number(writer, *value)?;
            }
            WriteStep::Token(Some(JToken::String(value)), _) => {
                write_csharp_json_string(writer, value).map_err(io_err)?;
            }
            WriteStep::Token(Some(JToken::Array(array)), depth)
            | WriteStep::Array(array, depth) => {
                let items = array.children();
                writer.write_all(b"[").map_err(io_err)?;
                if items.is_empty() {
                    writer.write_all(b"]").map_err(io_err)?;
                } else {
                    stack.push(WriteStep::Raw(b"]"));
                    if indented {
                        stack.push(WriteStep::Indent(depth));
                        stack.push(WriteStep::Raw(b"\n"));
                    }
                    for (idx, item) in items.iter().enumerate().rev() {
                        stack.push(WriteStep::Token(item.as_ref(), depth + 1));
                        if indented {
                            stack.push(WriteStep::Indent(depth + 1));
                            stack.push(WriteStep::Raw(b"\n"));
                        }
                        if idx > 0 {
                            stack.push(WriteStep::Raw(b","));
                        }
                    }
                }
            }
            WriteStep::Token(Some(JToken::Object(object)), depth)
            | WriteStep::Object(object, depth) => {
                writer.write_all(b"{").map_err(io_err)?;
                if object.is_empty() {
                    writer.write_all(b"}").map_err(io_err)?;
                } else {
                    stack.push(WriteStep::Raw(b"}"));
                    if indented {
                        stack.push(WriteStep::Indent(depth));
                        stack.push(WriteStep::Raw(b"\n"));
                    }
                    let entries: Vec<_> = object.iter().enumerate().collect();
                    for (idx, (key, value)) in entries.into_iter().rev() {
                        stack.push(WriteStep::Token(value.as_ref(), depth + 1));
                        stack.push(WriteStep::ObjectKey(key.as_str()));
                        if indented {
                            stack.push(WriteStep::Indent(depth + 1));
                            stack.push(WriteStep::Raw(b"\n"));
                        }
                        if idx > 0 {
                            stack.push(WriteStep::Raw(b","));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
