use super::{JToken, JsonValue, ParseLimits};
use crate::JsonError;
use crate::j_array::JArray;
use crate::j_object::JObject;
use crate::ordered_dictionary::OrderedDictionary;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{self};
use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

impl JToken {
    /// Parses a JSON string into a `JToken` with a maximum nesting depth.
    ///
    /// Applies [`ParseLimits::default`] to bound input bytes, string lengths,
    /// container widths and total node count.
    pub fn parse(value: &str, max_nest: usize) -> Result<Self, JsonError> {
        Self::parse_with_limits(value, max_nest, ParseLimits::default())
    }

    /// Parses a JSON string into a `JToken` with explicit limits.
    pub fn parse_with_limits(
        value: &str,
        max_nest: usize,
        limits: ParseLimits,
    ) -> Result<Self, JsonError> {
        Self::parse_bytes_with_limits(value.as_bytes(), max_nest, limits)
    }

    /// Parses a JSON byte slice into a `JToken` with a maximum nesting depth.
    ///
    /// Applies [`ParseLimits::default`] to bound input bytes, string lengths,
    /// container widths and total node count.
    pub fn parse_bytes(bytes: &[u8], max_nest: usize) -> Result<Self, JsonError> {
        Self::parse_bytes_with_limits(bytes, max_nest, ParseLimits::default())
    }

    /// Parses a JSON byte slice into a `JToken` with explicit limits.
    ///
    /// The input length is rejected up front, before any deserializer work, so an
    /// oversized body never reaches the allocation-heavy paths.
    pub fn parse_bytes_with_limits(
        bytes: &[u8],
        max_nest: usize,
        limits: ParseLimits,
    ) -> Result<Self, JsonError> {
        if bytes.len() > limits.max_input_bytes {
            return Err(JsonError::LimitExceeded(format!(
                "input of {} bytes exceeds maximum of {} bytes",
                bytes.len(),
                limits.max_input_bytes
            )));
        }

        let clean_bytes = strip_json_comments(bytes)?;
        // C# Utf8JsonReader treats MaxDepth == 0 as its default of 64.
        let effective_depth = if max_nest == 0 { 64 } else { max_nest };
        let mut deserializer = serde_json::Deserializer::from_slice(&clean_bytes);
        // Disable serde_json's hardcoded 128-level limit so `effective_depth`
        // (`max_nest`) is the sole nesting gate, matching C# `MaxDepth`.
        deserializer.disable_recursion_limit();
        let seed = TokenSeed {
            remaining_depth: effective_depth,
            max_depth: effective_depth,
            limits,
            nodes: Arc::new(AtomicUsize::new(0)),
        };
        let token = seed.deserialize(&mut deserializer)?;
        deserializer.end()?;
        Ok(token.unwrap_or(Self::Null))
    }
}

fn strip_json_comments(bytes: &[u8]) -> Result<Cow<'_, [u8]>, JsonError> {
    if !bytes.contains(&b'/') {
        return Ok(Cow::Borrowed(bytes));
    }
    let mut out = Vec::with_capacity(bytes.len());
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
        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
                out.push(b' ');
                continue;
            }
            if bytes[i + 1] == b'*' {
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
        }
        out.push(b);
        i += 1;
    }
    Ok(Cow::Owned(out))
}

impl<'de> serde::Deserialize<'de> for JToken {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Parsing a `serde_json::Value` back into a `JToken` operates on data the
        // caller already materialised and validated, so no extra budget is
        // applied here; use `parse_with_limits` for untrusted byte input.
        let seed = TokenSeed {
            remaining_depth: usize::MAX,
            max_depth: usize::MAX,
            limits: ParseLimits::unbounded(),
            nodes: Arc::new(AtomicUsize::new(0)),
        };
        seed.deserialize(deserializer)
            .map(|value| value.unwrap_or(Self::Null))
    }
}

#[derive(Clone)]
struct TokenSeed {
    remaining_depth: usize,
    max_depth: usize,
    limits: ParseLimits,
    nodes: Arc<AtomicUsize>,
}

impl<'de> DeserializeSeed<'de> for TokenSeed {
    type Value = JsonValue;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        let visitor = TokenVisitor {
            remaining_depth: self.remaining_depth,
            max_depth: self.max_depth,
            limits: self.limits,
            nodes: self.nodes,
        };
        deserializer.deserialize_any(visitor)
    }
}

struct TokenVisitor {
    remaining_depth: usize,
    max_depth: usize,
    limits: ParseLimits,
    nodes: Arc<AtomicUsize>,
}

impl TokenVisitor {
    /// Charges one JSON node against the document-wide node budget.
    fn charge_node<E>(&self) -> Result<(), E>
    where
        E: de::Error,
    {
        let total = self.nodes.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        if total > self.limits.max_total_nodes {
            return Err(de::Error::custom(format!(
                "Exceeded maximum node count ({})",
                self.limits.max_total_nodes
            )));
        }
        Ok(())
    }

    /// Rejects strings (and object keys) longer than the string budget.
    fn charge_string<E>(&self, value: &str) -> Result<(), E>
    where
        E: de::Error,
    {
        if value.len() > self.limits.max_string_length {
            return Err(de::Error::custom(format!(
                "String length {} exceeds maximum of {}",
                value.len(),
                self.limits.max_string_length
            )));
        }
        Ok(())
    }

    /// Rejects containers wider than the member budget.
    fn charge_member<E>(&self, len: usize) -> Result<(), E>
    where
        E: de::Error,
    {
        if len > self.limits.max_members {
            return Err(de::Error::custom(format!(
                "Container member count {len} exceeds maximum of {}",
                self.limits.max_members
            )));
        }
        Ok(())
    }

    fn child_seed(&self) -> TokenSeed {
        TokenSeed {
            remaining_depth: self.remaining_depth.saturating_sub(1),
            max_depth: self.max_depth,
            limits: self.limits,
            nodes: Arc::clone(&self.nodes),
        }
    }
}

impl<'de> Visitor<'de> for TokenVisitor {
    type Value = JsonValue;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.charge_node()?;
        Ok(Some(JToken::Boolean(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.charge_node()?;
        Ok(Some(JToken::Number(value as f64)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.charge_node()?;
        Ok(Some(JToken::Number(value as f64)))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.charge_node()?;
        Ok(Some(JToken::Number(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.charge_string(value)?;
        self.charge_node()?;
        Ok(Some(JToken::String(value.to_string())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.charge_string(&value)?;
        self.charge_node()?;
        Ok(Some(JToken::String(value)))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.charge_node()?;
        Ok(Some(JToken::Null))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(None)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        let seed = self.child_seed();
        seed.deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        if self.remaining_depth == 0 {
            return Err(de::Error::custom("Exceeded max depth"));
        }
        self.charge_node()?;

        let seed = self.child_seed();
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(seed.clone())? {
            self.charge_member(items.len().saturating_add(1))?;
            items.push(item);
        }

        Ok(Some(JToken::Array(JArray::from_vec(items))))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        if self.remaining_depth == 0 {
            return Err(de::Error::custom("Exceeded max depth"));
        }
        self.charge_node()?;

        let seed = self.child_seed();
        let mut properties = OrderedDictionary::new();
        while let Some(key) = map.next_key::<String>()? {
            self.charge_string(&key)?;
            self.charge_member(properties.len().saturating_add(1))?;
            let value = map.next_value_seed(seed.clone())?;
            if let Err((key, _)) = properties.try_insert(key, value) {
                return Err(de::Error::custom(format!("Duplicate property name: {key}")));
            }
        }

        Ok(Some(JToken::Object(JObject::from_properties(properties))))
    }
}
