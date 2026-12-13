//! Fixtures shared by the `neo-json` integration tests.

use neo_json::{JToken, OrderedDictionary};

/// Builds an object token from ordered `(key, value)` pairs, keeping
/// insertion order and `null` members.
pub(crate) fn make_object(entries: Vec<(String, Option<JToken>)>) -> JToken {
    let mut dict = OrderedDictionary::new();
    for (key, value) in entries {
        dict.insert(key, value);
    }
    JToken::from_object(dict)
}
