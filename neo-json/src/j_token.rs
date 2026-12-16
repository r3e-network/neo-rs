mod conversions;
mod deserialize;
mod serialize;
#[cfg(test)]
mod tests;

pub(crate) use serialize::{write_csharp_json_array, write_csharp_json_object};

use crate::JsonError;
use crate::j_array::JArray;
use crate::j_object::JObject;
use crate::ordered_dictionary::OrderedDictionary;

/// Largest safe integer in JSON (2^53 - 1).
pub const MAX_SAFE_INTEGER: i64 = (1i64 << 53) - 1;

/// Smallest safe integer in JSON (-(2^53 - 1)).
pub const MIN_SAFE_INTEGER: i64 = -MAX_SAFE_INTEGER;

/// An optional JSON token, representing a value that may be absent.
pub type JsonValue = Option<JToken>;

/// Resource limits applied while parsing JSON into a [`JToken`].
///
/// Nesting depth is passed separately (`max_nest`) because it is part of the
/// historical `JToken::parse(value, max_nest)` contract. Everything else that
/// lets a small input amplify into a large allocation is bounded here: the raw
/// input size, individual string lengths, the width of a single container and
/// the total number of nodes in the document.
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

    /// Limits that disable every bound.
    ///
    /// Only appropriate when the input is already trusted *and* already
    /// materialised in memory (for example the blanket `Deserialize` impl, which
    /// receives values that `serde_json` has parsed and validated itself).
    #[must_use]
    pub const fn unbounded() -> Self {
        Self::new(usize::MAX, usize::MAX, usize::MAX, usize::MAX)
    }
}

impl Default for ParseLimits {
    fn default() -> Self {
        // Conservative defaults sized for RPC payloads: larger than any sane
        // request body, small enough that amplification attacks cannot allocate
        // gigabytes before failing.
        Self::new(16 * 1024 * 1024, 4 * 1024 * 1024, 1 << 20, 1 << 20)
    }
}

/// Core JSON token enum (matches C# `Neo.Json.JToken`).
#[derive(Clone, Debug, PartialEq)]
pub enum JToken {
    /// A JSON `null` value.
    Null,
    /// A JSON boolean value.
    Boolean(bool),
    /// A JSON numeric value stored as `f64`.
    Number(f64),
    /// A JSON string value.
    String(String),
    /// A JSON array (matches C# `JArray`).
    Array(JArray),
    /// A JSON object (matches C# `JObject`).
    Object(JObject),
}

impl JToken {
    /// Helper constructor for JSON objects from ordered dictionaries.
    #[must_use]
    pub fn from_object(properties: OrderedDictionary<String, Option<Self>>) -> Self {
        Self::Object(JObject::from(properties))
    }

    /// Helper constructor for JSON arrays from optional token vectors.
    #[must_use]
    pub fn from_array(items: Vec<Option<Self>>) -> Self {
        Self::Array(JArray::from(items))
    }

    /// Helper constructor for JSON arrays from token vectors.
    #[must_use]
    pub fn from_array_tokens(items: Vec<Self>) -> Self {
        Self::Array(JArray::from(items))
    }

    /// Returns the element at the given index if this token is an array.
    pub fn get_index(&self, index: usize) -> Result<Option<&Self>, JsonError> {
        match self {
            Self::Array(array) => array.get_checked(index),
            _ => Err(JsonError::NotSupported("Indexing not supported for token")),
        }
    }

    /// Sets the element at the given index if this token is an array.
    pub fn set_index(&mut self, index: usize, value: Option<Self>) -> Result<(), JsonError> {
        match self {
            Self::Array(array) => array.set(index, value),
            _ => Err(JsonError::NotSupported("Indexing not supported for token")),
        }
    }

    /// Returns the value of the given property key if this token is an object.
    pub fn get_property(&self, key: &str) -> Result<Option<&Self>, JsonError> {
        match self {
            Self::Object(object) => Ok(object.get(key)),
            _ => Err(JsonError::NotSupported("Property access not supported")),
        }
    }

    /// Sets the value of the given property key if this token is an object.
    pub fn set_property(
        &mut self,
        key: impl Into<String>,
        value: Option<Self>,
    ) -> Result<(), JsonError> {
        match self {
            Self::Object(object) => {
                object.set(key.into(), value);
                Ok(())
            }
            _ => Err(JsonError::NotSupported("Property access not supported")),
        }
    }

    /// Attempts to view this token as a JSON array.
    #[must_use]
    pub const fn as_array(&self) -> Option<&JArray> {
        match self {
            Self::Array(array) => Some(array),
            _ => None,
        }
    }

    /// Attempts to view this token as a JSON object.
    #[must_use]
    pub const fn as_object(&self) -> Option<&JObject> {
        match self {
            Self::Object(object) => Some(object),
            _ => None,
        }
    }

    /// Returns the token's truthiness as a boolean (matches C# `AsBoolean`).
    #[must_use]
    pub fn as_boolean(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Boolean(value) => *value,
            Self::Number(value) => *value != 0.0,
            Self::String(value) => !value.is_empty(),
            // C# `JToken.AsBoolean()` returns `true` for all arrays/objects, even empty.
            Self::Array(_) | Self::Object(_) => true,
        }
    }

    /// Attempts to convert the token to an `f64` numeric value (matches C# `AsNumber`).
    #[must_use]
    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Boolean(value) => Some(if *value { 1.0 } else { 0.0 }),
            Self::Number(value) => Some(*value),
            Self::String(value) => {
                if value.is_empty() {
                    Some(0.0)
                } else {
                    value.trim().parse::<f64>().ok().filter(|n| n.is_finite())
                }
            }
            _ => None,
        }
    }

    /// Returns the underlying string value if the token represents a JSON string.
    #[must_use]
    pub fn as_string(&self) -> Option<String> {
        match self {
            Self::String(value) => Some(value.clone()),
            _ => None,
        }
    }

    /// Converts the token to a string representation (used for diagnostics/logging).
    #[must_use]
    pub fn to_string_value(&self) -> String {
        match self {
            Self::Null => "null".to_string(),
            Self::Boolean(value) => value.to_string(),
            Self::Number(value) => value.to_string(),
            Self::String(value) => value.clone(),
            Self::Array(array) => array.to_string(),
            Self::Object(object) => object.to_string(),
        }
    }

    /// Returns the boolean value or an error if the token is not a boolean.
    pub const fn try_as_boolean(&self) -> Result<bool, JsonError> {
        match self {
            Self::Boolean(value) => Ok(*value),
            _ => Err(JsonError::InvalidCast("Expected boolean token")),
        }
    }

    /// Returns the numeric value or an error if the token is not a number.
    pub const fn try_as_number(&self) -> Result<f64, JsonError> {
        match self {
            Self::Number(value) => Ok(*value),
            _ => Err(JsonError::InvalidCast("Expected number token")),
        }
    }

    /// Returns the string value or an error if the token is not a string.
    pub fn try_as_string(&self) -> Result<String, JsonError> {
        match self {
            Self::String(value) => Ok(value.clone()),
            _ => Err(JsonError::InvalidCast("Expected string token")),
        }
    }

    /// Returns the numeric value as an `i32`, or an error if not integral or out of range.
    pub fn try_as_int32(&self) -> Result<i32, JsonError> {
        let number = self.try_as_number()?;
        if number.fract() != 0.0 {
            return Err(JsonError::InvalidCast("Number is not integral"));
        }
        if number < f64::from(i32::MIN) || number > f64::from(i32::MAX) {
            return Err(JsonError::Overflow("Number out of range for i32"));
        }
        Ok(number as i32)
    }
}

pub(crate) fn drop_jtoken_children_iteratively(children: impl IntoIterator<Item = Option<JToken>>) {
    use std::cell::{Cell, RefCell};

    thread_local! {
        static DROP_ACTIVE: Cell<bool> = const { Cell::new(false) };
        static DROP_QUEUE: RefCell<Vec<JToken>> = const { RefCell::new(Vec::new()) };
    }

    let was_active = DROP_ACTIVE.with(|flag| flag.replace(true));
    DROP_QUEUE.with(|q| {
        let mut queue = q.borrow_mut();
        for item in children.into_iter().flatten() {
            if matches!(item, JToken::Array(_) | JToken::Object(_)) {
                queue.push(item);
            }
        }
    });
    if was_active {
        return;
    }

    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            DROP_ACTIVE.with(|flag| flag.set(false));
        }
    }
    let _guard = ResetGuard;

    loop {
        let next = DROP_QUEUE.with(|q| q.borrow_mut().pop());
        let Some(mut token) = next else {
            break;
        };
        match &mut token {
            JToken::Array(arr) => {
                let kids = arr.take_items_for_drop();
                DROP_QUEUE.with(|q| {
                    let mut queue = q.borrow_mut();
                    for item in kids.into_iter().flatten() {
                        if matches!(item, JToken::Array(_) | JToken::Object(_)) {
                            queue.push(item);
                        }
                    }
                });
            }
            JToken::Object(obj) => {
                let kids = obj.take_values_for_drop();
                DROP_QUEUE.with(|q| {
                    let mut queue = q.borrow_mut();
                    for item in kids.into_iter().flatten() {
                        if matches!(item, JToken::Array(_) | JToken::Object(_)) {
                            queue.push(item);
                        }
                    }
                });
            }
            _ => {}
        }
    }
}
