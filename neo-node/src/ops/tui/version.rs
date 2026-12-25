//! Read only the getversion fields displayed by the dashboard and stdio.
//! Walk discarded values with deserialize_any too, so malformed strings,
//! out-of-range numbers and excessive nesting still fail the whole read.

use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

pub(crate) fn take_user_agent(version: &mut Value) -> Option<String> {
    match version.get_mut("useragent")?.take() {
        Value::String(agent) => Some(agent),
        _ => None,
    }
}

/// The dashboard keeps RPC errors intact and accepts the last duplicate key.
pub(super) fn decode_reply(raw: &[u8]) -> serde_json::Result<Value> {
    let mut de = serde_json::Deserializer::from_slice(raw);
    let reply = Part::Envelope.deserialize(&mut de)?;
    de.end()?;
    Ok(reply)
}

/// Stdio retains its own stricter RPC envelope in decode_snapshot.
#[cfg(feature = "mcp")]
pub(crate) struct VersionResult(pub(crate) Value);

#[cfg(feature = "mcp")]
impl<'de> Deserialize<'de> for VersionResult {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        Part::Version.deserialize(de).map(Self)
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "lowercase")]
enum Key {
    Jsonrpc,
    Id,
    Error,
    Result,
    Useragent,
    Protocol,
    Network,
    #[serde(rename = "$serde_json::private::RawValue")]
    Raw,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy)]
enum Part {
    Envelope,
    Version,
    Protocol,
    UserAgent,
    Network,
    Skip,
}

impl<'de> DeserializeSeed<'de> for Part {
    type Value = Value;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Value, D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Part {
    type Value = Value;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, _: bool) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_u64<E>(self, n: u64) -> Result<Value, E> {
        Ok(if matches!(self, Self::Network) {
            Value::from(n)
        } else {
            Value::Null
        })
    }
    fn visit_str<E>(self, s: &str) -> Result<Value, E> {
        Ok(if matches!(self, Self::UserAgent) {
            Value::from(s)
        } else {
            Value::Null
        })
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        while items.next_element_seed(Self::Skip)?.is_some() {}
        Ok(Value::Null)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Value, A::Error> {
        let mut out = serde_json::Map::new();
        let mut first = true;
        while let Some(key) = fields.next_key::<Key>()? {
            if first && matches!(key, Key::Raw) {
                // With raw_value enabled serde_json interprets this reserved
                // first key specially. Let Value validate the wrapped JSON.
                let raw = fields.next_value::<String>()?;
                let wrapper = [("$serde_json::private::RawValue", raw)];
                return Value::deserialize(serde::de::value::MapDeserializer::new(
                    wrapper.into_iter(),
                ));
            }
            first = false;
            let (name, value) = match (self, key) {
                (Self::Envelope, Key::Jsonrpc) => ("jsonrpc", fields.next_value()?),
                (Self::Envelope, Key::Id) => ("id", fields.next_value()?),
                (Self::Envelope, Key::Error) => ("error", fields.next_value()?),
                (Self::Envelope, Key::Result) => ("result", fields.next_value_seed(Self::Version)?),
                (Self::Version, Key::Useragent) => {
                    ("useragent", fields.next_value_seed(Self::UserAgent)?)
                }
                (Self::Version, Key::Protocol) => {
                    ("protocol", fields.next_value_seed(Self::Protocol)?)
                }
                (Self::Version | Self::Protocol, Key::Network) => {
                    ("network", fields.next_value_seed(Self::Network)?)
                }
                _ => {
                    fields.next_value_seed(Self::Skip)?;
                    continue;
                }
            };
            // A present but invalid protocol.network must block the TUI's
            // fallback to the top-level network, even if it is null.
            out.insert(name.to_owned(), value);
        }
        Ok(if out.is_empty() {
            Value::Null
        } else {
            Value::Object(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::decode_rpc_reply;
    use serde_json::{Value, json};

    fn observations(mut v: Value) -> Value {
        let protocol = v["protocol"].get("network");
        let seen = json!([
            v["useragent"].as_str(),
            protocol.and_then(Value::as_u64),
            protocol
                .or_else(|| v.get("network"))
                .and_then(Value::as_u64)
        ]);
        assert_eq!(json!(super::take_user_agent(&mut v)), seen[0]);
        seen
    }

    fn check(raw: &[u8]) {
        // All other TUI methods still use the original full-Value decoder.
        let old = decode_rpc_reply(raw, "reference")
            .map(observations)
            .map_err(|e| e.to_string().replacen("reference", "getversion", 1));
        let new = decode_rpc_reply(raw, "getversion")
            .map(observations)
            .map_err(|e| e.to_string());
        assert_eq!(new, old);
        #[cfg(feature = "mcp")]
        {
            use super::super::decode_snapshot;
            assert_eq!(
                decode_snapshot::<super::VersionResult>(raw).map(|v| observations(v.0)),
                decode_snapshot::<Value>(raw).map(observations),
            );
        }
    }

    #[test]
    fn observations_preserve_duplicates_fallback_and_envelope_errors() {
        for raw in [
            r#"{"result":{"useragent":"","network":7}}"#,
            r#"{"result":{"useragent":"v1","useragent":"v2","network":7,"protocol":{"network":8,"network":null}}}"#,
            r#"{"result":{"protocol":{"network":8},"protocol":{},"network":7}}"#,
            r#"{"result":{"network":7,"protocol":{"network":false}}}"#,
            r#"{"result":{"useragent":"\u03bb","network":7,"protocol":{"network":-0}}}"#,
            r#"{"result":{"network":7,"protocol":{"network":4294967296}}}"#,
            r#"{"id":0,"id":1,"result":null,"result":{"protocol":{"network":4294967295}}}"#,
            r#"{"jsonrpc":"1.0","id":2,"result":true}"#,
            r#"{"id":null,"result":[]}"#,
            r#"{"error":{"message":"a\"b","code":-1,"data":[0,null]},"result":{}}"#,
            r#"{"id":1}"#,
            r#"{"result":{}} {}"#,
        ] {
            check(raw.as_bytes());
        }
    }

    #[test]
    fn discarded_fields_are_still_validated() {
        for extra in ["1e9999", "01", r#""\ud800""#, r#"{"\udfff":1}"#, r#""\q""#] {
            let raw = format!(r#"{{"result":{{"useragent":"v","extra":{extra}}}}}"#);
            check(raw.as_bytes());
            assert!(decode_rpc_reply(raw.as_bytes(), "getversion").is_err());
        }
        check(b"{\"result\":{\"useragent\":\"v\",\"extra\":\"\xff\"}}");
        for depth in [124, 125, 126, 127, 128, 150] {
            let nested = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
            let raw = format!(r#"{{"result":{{"useragent":"v","extra":{nested}}}}}"#);
            check(raw.as_bytes());
        }
        let large = format!(
            r#"{{"result":{{"useragent":"v","extra":[{}1]}}}}"#,
            "0,".repeat(4096)
        );
        assert_eq!(
            decode_rpc_reply(large.as_bytes(), "getversion").unwrap(),
            json!({"useragent":"v"})
        );
    }

    #[test]
    fn reserved_first_key_matches_full_value() {
        for raw in [
            r#"{"result":{"\u0024serde_json::private::RawValue":"{\"useragent\":\"v\"}"}}"#,
            r#"{"result":{"protocol":{"network":{"$serde_json::private::RawValue":"7"}}}}"#,
            r#"{"result":{"$serde_json::private::RawValue":"null","useragent":"v"}}"#,
            r#"{"result":{"useragent":"v","$serde_json::private::RawValue":"bad"}}"#,
            r#"{"result":{"useragent":"v","extra":{"$serde_json::private::RawValue":1}}}"#,
            r#"{"result":{"useragent":"v","extra":{"$serde_json::private::RawValue":" 1"}}}"#,
        ] {
            check(raw.as_bytes());
        }
    }
}
