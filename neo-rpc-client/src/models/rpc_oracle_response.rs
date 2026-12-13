// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_oracle_response.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use serde::{Deserialize, Serialize};

mod oracle_code_serde {
    use neo_primitives::OracleResponseCode;
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub(super) fn serialize<S>(code: &i32, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if let Ok(byte) = u8::try_from(*code)
            && let Some(known) = OracleResponseCode::from_byte(byte)
        {
            return serializer.serialize_str(&known.to_string());
        }
        serializer.serialize_i32(*code)
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<i32, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        if let Some(num) = value.as_i64() {
            return i32::try_from(num).map_err(|_| {
                de::Error::custom(format!("oracle response code out of range: {num}"))
            });
        }
        if let Some(text) = value.as_str() {
            let known = match text {
                "Success" => Some(OracleResponseCode::Success),
                "ProtocolNotSupported" => Some(OracleResponseCode::ProtocolNotSupported),
                "ConsensusUnreachable" => Some(OracleResponseCode::ConsensusUnreachable),
                "NotFound" => Some(OracleResponseCode::NotFound),
                "Timeout" => Some(OracleResponseCode::Timeout),
                "Forbidden" => Some(OracleResponseCode::Forbidden),
                "ResponseTooLarge" => Some(OracleResponseCode::ResponseTooLarge),
                "InsufficientFunds" => Some(OracleResponseCode::InsufficientFunds),
                "ContentTypeNotSupported" => Some(OracleResponseCode::ContentTypeNotSupported),
                "Error" => Some(OracleResponseCode::Error),
                _ => None,
            };
            if let Some(code) = known {
                return Ok(i32::from(code.to_byte()));
            }
            let normalized = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"));
            if let Some(hex) = normalized
                && let Ok(byte) = u8::from_str_radix(hex, 16)
            {
                return Ok(i32::from(byte));
            }
            if let Ok(parsed) = text.parse::<i32>() {
                return Ok(parsed);
            }
            return Err(de::Error::custom(format!(
                "unknown oracle response code '{text}'"
            )));
        }
        Err(de::Error::custom(
            "oracle response code must be a string or integer",
        ))
    }
}

/// Lightweight representation of an oracle response entry.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RpcOracleResponse {
    /// Oracle request hash or identifier.
    pub id: u64,
    /// Oracle response code.
    #[serde(with = "oracle_code_serde")]
    pub code: i32,
    /// Result payload encoded as base64.
    pub result: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oracle_response_roundtrip() {
        let resp = RpcOracleResponse {
            id: 42,
            code: 0x16,
            result: "aGVsbG8=".to_string(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["code"], "Timeout");
        let parsed: RpcOracleResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.id, resp.id);
        assert_eq!(parsed.code, resp.code);
        assert_eq!(parsed.result, resp.result);

        // Accepts integer and hex forms as well as enum names.
        let from_int: RpcOracleResponse =
            serde_json::from_str(r#"{"id":7,"code":20,"result":"AA=="}"#).unwrap();
        assert_eq!(from_int.code, 20);
        let from_hex: RpcOracleResponse =
            serde_json::from_str(r#"{"id":7,"code":"0x14","result":"AA=="}"#).unwrap();
        assert_eq!(from_hex.code, 0x14);
        let from_unknown = RpcOracleResponse {
            id: 9,
            code: 99,
            result: String::new(),
        };
        let unknown_json = serde_json::to_string(&from_unknown).unwrap();
        let reparsed: RpcOracleResponse = serde_json::from_str(&unknown_json).unwrap();
        assert_eq!(reparsed.code, 99);
    }
}
