//! JSON deserialization helpers for `JsonSerializer`.

use super::*;

impl JsonSerializer {
    /// Deserializes a JSON payload into a [`StackItem`].
    pub fn deserialize(json: &[u8], max_depth: usize) -> Result<StackItem, String> {
        Self::deserialize_with_max_items(json, max_depth, usize::MAX)
    }

    /// Deserializes a JSON payload into a [`StackItem`] while enforcing a hard
    /// cap on total deserialized items (matching C# `limits.MaxStackSize`).
    pub fn deserialize_with_max_items(
        json: &[u8],
        max_depth: usize,
        max_items: usize,
    ) -> Result<StackItem, String> {
        Self::deserialize_with_max_items_for_hardfork(json, max_depth, max_items, false)
    }

    /// Deserializes a JSON payload with `HF_Basilisk` decimal-string `BigInteger.Parse`
    /// semantics and C# `JsonCommentHandling.Skip` support.
    pub fn deserialize_with_max_items_for_hardfork(
        json: &[u8],
        max_depth: usize,
        max_items: usize,
        is_basilisk_enabled: bool,
    ) -> Result<StackItem, String> {
        let stripped = Self::strip_json_comments(json)?;
        let mut remaining_items = max_items;
        let mut de = serde_json::Deserializer::from_slice(&stripped);
        let seed = StrictStackItemSeed {
            depth: 0,
            max_depth,
            remaining_items: &mut remaining_items,
            is_basilisk_enabled,
        };
        let item =
            serde::de::DeserializeSeed::deserialize(seed, &mut de).map_err(|e| e.to_string())?;
        de.end().map_err(|e| e.to_string())?;
        Ok(item)
    }

    /// Strips JSON `//` and `/* */` comments outside string literals, matching
    /// C# `Utf8JsonReader` with `CommentHandling = JsonCommentHandling.Skip`.
    pub fn strip_json_comments(input: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(input.len());
        let mut i = 0;
        let mut in_string = false;
        let mut escaped = false;
        while i < input.len() {
            let b = input[i];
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
            } else if b == b'/' && i + 1 < input.len() && input[i + 1] == b'/' {
                i += 2;
                while i < input.len() && input[i] != b'\n' && input[i] != b'\r' {
                    if input[i] == 0xE2
                        && i + 2 < input.len()
                        && input[i + 1] == 0x80
                        && matches!(input[i + 2], 0xA8 | 0xA9)
                    {
                        return Err(
                            "Invalid line or paragraph separator in JSON comment".to_string()
                        );
                    }
                    i += 1;
                }
                out.push(b' ');
            } else if b == b'/' && i + 1 < input.len() && input[i + 1] == b'*' {
                i += 2;
                let mut closed = false;
                while i + 1 < input.len() {
                    if input[i] == b'*' && input[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err("Unterminated JSON block comment".to_string());
                }
                out.push(b' ');
            } else {
                out.push(b);
                i += 1;
            }
        }
        Ok(out)
    }

    fn bigint_from_json_f64(f: f64) -> Result<BigInt, String> {
        Self::bigint_from_json_f64_with_hardfork(f, false)
    }

    fn bigint_from_json_f64_with_hardfork(
        f: f64,
        is_basilisk_enabled: bool,
    ) -> Result<BigInt, String> {
        if !f.is_finite() || f % 1.0 != 0.0 {
            return Err("Decimal value is not allowed".to_string());
        }
        let bigint = if is_basilisk_enabled {
            if f == 0.0 {
                BigInt::from(0)
            } else {
                let formatted = format!("{:e}", f.abs());
                let (mantissa, exp_str) = formatted
                    .split_once('e')
                    .ok_or_else(|| "Unsupported JSON number".to_string())?;
                let exp10: i32 = exp_str
                    .parse()
                    .map_err(|_| "Unsupported JSON number".to_string())?;
                let digits: String = mantissa.chars().filter(|&c| c != '.').collect();
                let trailing_zeros = (exp10 + 1) - (digits.len() as i32);
                let mut decimal = digits;
                if trailing_zeros > 0 {
                    decimal.extend(std::iter::repeat_n('0', trailing_zeros as usize));
                }
                let mut value: BigInt = decimal
                    .parse()
                    .map_err(|_| "Unsupported JSON number".to_string())?;
                if f.is_sign_negative() {
                    value = -value;
                }
                value
            }
        } else {
            BigInt::from_f64(f).ok_or_else(|| "Unsupported JSON number".to_string())?
        };
        if bigint.to_signed_bytes_le().len() > crate::semantics::numeric::MAX_INTEGER_SIZE {
            return Err("JSON integer exceeds maximum VM integer size".to_string());
        }
        Ok(bigint)
    }

    /// Deserializes a [`JsonValue`] into a stack item.
    pub fn deserialize_from_json(value: &JsonValue, max_depth: usize) -> Result<StackItem, String> {
        let mut remaining_items = crate::ExecutionEngineLimits::DEFAULT.max_stack_size as usize;
        Self::deserialize_internal(value, 0, max_depth, &mut remaining_items)
    }

    fn deserialize_internal(
        value: &JsonValue,
        depth: usize,
        max_depth: usize,
        remaining_items: &mut usize,
    ) -> Result<StackItem, String> {
        if *remaining_items == 0 {
            return Err("Too many items".to_string());
        }
        *remaining_items -= 1;

        match value {
            JsonValue::Null => Ok(StackItem::null()),
            JsonValue::Bool(b) => Ok(StackItem::from_bool(*b)),
            JsonValue::Number(n) => {
                // C# parity: Utf8JsonReader.GetDouble() -> JNumber -> (BigInteger)val.
                let f = if let Some(i) = n.as_i64() {
                    i as f64
                } else if let Some(u) = n.as_u64() {
                    u as f64
                } else {
                    n.as_f64()
                        .ok_or_else(|| "Unsupported JSON number".to_string())?
                };
                Self::bigint_from_json_f64(f).map(StackItem::from_int)
            }
            JsonValue::String(s) => Ok(StackItem::from_byte_string(s.as_bytes())),
            JsonValue::Array(arr) => {
                if depth >= max_depth {
                    return Err("Maximum JSON depth exceeded".to_string());
                }
                let mut items = Vec::with_capacity(arr.len().min(*remaining_items));
                for element in arr {
                    items.push(Self::deserialize_internal(
                        element,
                        depth + 1,
                        max_depth,
                        remaining_items,
                    )?);
                }
                Ok(StackItem::from_array(items))
            }
            JsonValue::Object(obj) => {
                if depth >= max_depth {
                    return Err("Maximum JSON depth exceeded".to_string());
                }
                // C# parity: JSON object → StackItem::Map preserves insertion order and
                // enforces `Map::MAX_KEY_SIZE` via `Map::set`.
                let map_item = crate::stack_item::Map::new(Vec::<(StackItem, StackItem)>::new());
                for (key, element) in obj {
                    if *remaining_items == 0 {
                        return Err("Too many items".to_string());
                    }
                    *remaining_items -= 1;
                    let key_item = StackItem::from_byte_string(key.as_bytes());
                    let value_item =
                        Self::deserialize_internal(element, depth + 1, max_depth, remaining_items)?;
                    map_item
                        .set(key_item, value_item)
                        .map_err(|e| e.to_string())?;
                }
                Ok(StackItem::Map(map_item))
            }
        }
    }
}

struct StrictStackItemSeed<'a> {
    depth: usize,
    max_depth: usize,
    remaining_items: &'a mut usize,
    is_basilisk_enabled: bool,
}

impl<'de> serde::de::DeserializeSeed<'de> for StrictStackItemSeed<'_> {
    type Value = StackItem;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(StrictStackItemVisitor {
            depth: self.depth,
            max_depth: self.max_depth,
            remaining_items: self.remaining_items,
            is_basilisk_enabled: self.is_basilisk_enabled,
        })
    }
}

struct StrictStackItemVisitor<'a> {
    depth: usize,
    max_depth: usize,
    remaining_items: &'a mut usize,
    is_basilisk_enabled: bool,
}

fn consume_deserialized_item<E: serde::de::Error>(remaining: &mut usize) -> Result<(), E> {
    if *remaining == 0 {
        return Err(serde::de::Error::custom(
            "Maximum stack size exceeded during JSON deserialization",
        ));
    }
    *remaining -= 1;
    Ok(())
}

impl<'de> serde::de::Visitor<'de> for StrictStackItemVisitor<'_> {
    type Value = StackItem;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a valid JSON value")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        consume_deserialized_item(self.remaining_items)?;
        Ok(StackItem::null())
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
        consume_deserialized_item(self.remaining_items)?;
        Ok(StackItem::from_bool(v))
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
        consume_deserialized_item(self.remaining_items)?;
        JsonSerializer::bigint_from_json_f64_with_hardfork(v as f64, self.is_basilisk_enabled)
            .map(StackItem::from_int)
            .map_err(serde::de::Error::custom)
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
        consume_deserialized_item(self.remaining_items)?;
        JsonSerializer::bigint_from_json_f64_with_hardfork(v as f64, self.is_basilisk_enabled)
            .map(StackItem::from_int)
            .map_err(serde::de::Error::custom)
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
        consume_deserialized_item(self.remaining_items)?;
        JsonSerializer::bigint_from_json_f64_with_hardfork(v, self.is_basilisk_enabled)
            .map(StackItem::from_int)
            .map_err(serde::de::Error::custom)
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        consume_deserialized_item(self.remaining_items)?;
        Ok(StackItem::from_byte_string(v.as_bytes()))
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
        consume_deserialized_item(self.remaining_items)?;
        Ok(StackItem::from_byte_string(v.into_bytes()))
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        if self.depth >= self.max_depth {
            return Err(serde::de::Error::custom("Maximum JSON depth exceeded"));
        }
        consume_deserialized_item(self.remaining_items)?;
        let mut items = Vec::with_capacity(
            seq.size_hint()
                .unwrap_or(0)
                .min((*self.remaining_items).min(1024)),
        );
        while let Some(elem) = seq.next_element_seed(StrictStackItemSeed {
            depth: self.depth + 1,
            max_depth: self.max_depth,
            remaining_items: self.remaining_items,
            is_basilisk_enabled: self.is_basilisk_enabled,
        })? {
            items.push(elem);
        }
        Ok(StackItem::from_array(items))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        if self.depth >= self.max_depth {
            return Err(serde::de::Error::custom("Maximum JSON depth exceeded"));
        }
        consume_deserialized_item(self.remaining_items)?;
        let mut entries = Vec::with_capacity(
            map.size_hint()
                .unwrap_or(0)
                .min((*self.remaining_items).min(1024)),
        );
        let mut seen_keys = std::collections::HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            consume_deserialized_item(self.remaining_items)?;
            if key.len() > 64 {
                return Err(serde::de::Error::custom(format!(
                    "Key size exceeds limit: {} > 64",
                    key.len()
                )));
            }
            if !seen_keys.insert(key.clone()) {
                return Err(serde::de::Error::custom(format!(
                    "Duplicate property name: {key}"
                )));
            }
            let value = map.next_value_seed(StrictStackItemSeed {
                depth: self.depth + 1,
                max_depth: self.max_depth,
                remaining_items: self.remaining_items,
                is_basilisk_enabled: self.is_basilisk_enabled,
            })?;
            entries.push((StackItem::from_byte_string(key.into_bytes()), value));
        }
        Ok(StackItem::Map(crate::stack_item::Map::new(entries)))
    }
}
