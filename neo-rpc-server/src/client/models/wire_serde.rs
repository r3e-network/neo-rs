// Copyright (C) 2015-2025 The Neo Project.
//
// wire_serde.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

//! Wire-exact serde for the `neo-json` based RPC models.
//!
//! Every model already owns its C# wire form through `from_json`/`to_json`.
//! These impls delegate to those two methods, so the serde path and the
//! `neo-json` path can never drift apart.
use serde::Deserialize;
use serde_json::{Map, Value};

/// Reads one JSON object and hands it to the model's `from_json`.
pub(crate) fn deserialize_wire_object<'de, D, T, E>(
    deserializer: D,
    parse: impl FnOnce(&Map<String, Value>) -> Result<T, E>,
) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    E: std::fmt::Display,
{
    match Value::deserialize(deserializer)? {
        Value::Object(json) => parse(&json).map_err(serde::de::Error::custom),
        other => Err(serde::de::Error::custom(format!(
            "expected a JSON object, got {other}"
        ))),
    }
}

/// Implements serde for a model by delegating to its wire codec.
///
/// `$to_json` and `$from_json` are the model's own `to_json`/`from_json`.
///
/// * `fallible` is for a `to_json` that returns a `Result`.
/// * `, render <settings>` is for codecs where both methods take the protocol settings.
/// * `, parse <settings>` is for codecs where only `from_json` takes them.
macro_rules! wire_serde {
    ($ty:ty, $to_json:path, $from_json:path) => {
        impl serde::Serialize for $ty {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                let json: Map<String, Value> = $to_json(self);
                serde::Serialize::serialize(&Value::Object(json), serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                $crate::client::models::wire_serde::deserialize_wire_object(
                    deserializer,
                    $from_json,
                )
            }
        }
    };
    ($ty:ty, fallible $to_json:path, $from_json:path) => {
        impl serde::Serialize for $ty {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                let json = $to_json(self).map_err(serde::ser::Error::custom)?;
                serde::Serialize::serialize(&serde_json::Value::Object(json), serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                $crate::client::models::wire_serde::deserialize_wire_object(
                    deserializer,
                    $from_json,
                )
            }
        }
    };
    ($ty:ty, $to_json:path, $from_json:path, render $settings:expr) => {
        impl serde::Serialize for $ty {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                let settings = $settings;
                let json: Map<String, Value> = $to_json(self, &settings);
                serde::Serialize::serialize(&Value::Object(json), serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let settings = $settings;
                $crate::client::models::wire_serde::deserialize_wire_object(deserializer, |json| {
                    $from_json(json, &settings)
                })
            }
        }
    };
    ($ty:ty, $to_json:path, $from_json:path, parse $settings:expr) => {
        impl serde::Serialize for $ty {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                let json: Map<String, Value> = $to_json(self);
                serde::Serialize::serialize(&Value::Object(json), serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let settings = $settings;
                $crate::client::models::wire_serde::deserialize_wire_object(deserializer, |json| {
                    $from_json(json, &settings)
                })
            }
        }
    };
    ($ty:ty, $to_json:path, $from_json:path, render_mut $settings:expr) => {
        impl serde::Serialize for $ty {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                let settings = $settings;
                let mut cloned = self.clone();
                let json: Map<String, Value> = $to_json(&mut cloned, &settings);
                serde::Serialize::serialize(&Value::Object(json), serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let settings = $settings;
                $crate::client::models::wire_serde::deserialize_wire_object(deserializer, |json| {
                    $from_json(json, &settings)
                })
            }
        }
    };
}
