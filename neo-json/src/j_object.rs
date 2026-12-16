//! `JObject` - Rust port of Neo.Json.JObject

use std::fmt;

use crate::j_token::JToken;
use crate::ordered_dictionary::OrderedDictionary;

/// Represents a JSON object (mirrors the behaviour of the C# implementation).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JObject {
    properties: OrderedDictionary<String, Option<JToken>>,
}

impl JObject {
    /// Creates an empty object.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds an object from an ordered dictionary of properties.
    #[must_use]
    pub const fn from_properties(properties: OrderedDictionary<String, Option<JToken>>) -> Self {
        Self { properties }
    }

    /// Returns the underlying ordered dictionary.
    #[must_use]
    pub const fn properties(&self) -> &OrderedDictionary<String, Option<JToken>> {
        &self.properties
    }

    /// Mutable reference to the underlying ordered dictionary.
    pub fn properties_mut(&mut self) -> &mut OrderedDictionary<String, Option<JToken>> {
        &mut self.properties
    }

    /// Returns a property value by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&JToken> {
        self.properties.get(name).and_then(|value| value.as_ref())
    }

    /// Sets or replaces the property identified by `name`.
    pub fn set(&mut self, name: String, value: Option<JToken>) {
        self.properties.insert(name, value);
    }

    /// Convenience helper mirroring the older API that accepted a `JToken` directly.
    pub fn insert(&mut self, name: String, value: JToken) {
        self.set(name, Some(value));
    }

    /// Number of stored properties.
    #[must_use]
    pub fn len(&self) -> usize {
        self.properties.len()
    }

    /// Returns `true` when the object has no properties.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.properties.is_empty()
    }

    /// Returns the values in insertion order.
    #[must_use]
    pub fn children(&self) -> Vec<&Option<JToken>> {
        self.properties.iter().map(|(_, value)| value).collect()
    }

    /// Returns an iterator over the `(key, value)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Option<JToken>)> {
        self.properties.iter()
    }

    /// Returns `true` if the object contains a property with the supplied name.
    #[must_use]
    pub fn contains_property(&self, key: &str) -> bool {
        self.properties.contains_key(key)
    }

    /// Removes all properties.
    pub fn clear(&mut self) {
        let props = std::mem::take(&mut self.properties);
        crate::j_token::drop_jtoken_children_iteratively(props.items.into_values());
    }

    pub(crate) fn take_values_for_drop(&mut self) -> Vec<Option<JToken>> {
        std::mem::take(&mut self.properties)
            .items
            .into_values()
            .collect()
    }
}

impl fmt::Display for JObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = Vec::new();
        crate::j_token::write_csharp_json_object(self, &mut buf, false, 0)
            .map_err(|_| fmt::Error)?;
        let text = String::from_utf8(buf).map_err(|_| fmt::Error)?;
        f.write_str(&text)
    }
}

impl From<OrderedDictionary<String, Option<JToken>>> for JObject {
    fn from(value: OrderedDictionary<String, Option<JToken>>) -> Self {
        Self::from_properties(value)
    }
}

impl FromIterator<(String, Option<JToken>)> for JObject {
    fn from_iter<T: IntoIterator<Item = (String, Option<JToken>)>>(iter: T) -> Self {
        let mut dict = OrderedDictionary::new();
        for (key, value) in iter {
            dict.insert(key, value);
        }
        Self::from_properties(dict)
    }
}

impl Drop for JObject {
    fn drop(&mut self) {
        if !self.properties.is_empty() {
            let props = std::mem::take(&mut self.properties);
            crate::j_token::drop_jtoken_children_iteratively(props.items.into_values());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::j_token::JToken;

    #[test]
    fn display_escapes_keys_json_path_single_quotes_and_f64_boundary() {
        let mut obj = JObject::new();
        obj.properties_mut()
            .insert("a\"b\\c".to_string(), Some(JToken::Number(42.0)));
        assert_eq!(obj.to_string(), r#"{"a\u0022b\\c":42}"#);

        let mut inner = JObject::new();
        inner
            .properties_mut()
            .insert("k".to_string(), Some(JToken::String("ok".to_string())));
        let root = JToken::Object(inner);
        let tokens = crate::j_path_token::JPathToken::parse("$['k']").expect("parse");
        let found = crate::j_path_token::JPathToken::evaluate(&tokens, &root).expect("eval");
        assert_eq!(found.len(), 1);

        let boundary = serde_json::to_string(&JToken::Number(9_223_372_036_854_775_808.0))
            .expect("serialize 2^63");
        assert_ne!(boundary, "9223372036854775807");
    }
}
