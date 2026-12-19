//! Off-chain `OracleService` JSONPath filter, scheme, MIME/charset, redirect,
//! and SSRF `is_internal_ip` differential handlers.

use neo_primitives::OracleResponseCode;
use neo_protocol::payloads::oracle_response::MAX_RESULT_SIZE;
use neo_system::state_service::oracle::https::{
    is_allowed_redirect_scheme, parse_content_type_charset,
};
use neo_system::state_service::oracle::{
    OracleHttpsProtocol, OracleServiceError, OracleServiceSettings, filter_json, is_internal_ip,
};
use serde_json::{Value, json};
use std::net::IpAddr;
use tokio::runtime::Runtime;

pub(crate) fn handle_oracle_filter(req: &Value) -> Value {
    let input = req.get("input").and_then(Value::as_str).unwrap_or("");
    let filter = req.get("filter").and_then(Value::as_str);

    match filter_json(input, filter) {
        Ok(bytes) => {
            if bytes.len() > MAX_RESULT_SIZE {
                json!({
                    "code": "ResponseTooLarge",
                    "result_hex": "",
                })
            } else {
                json!({
                    "code": "Success",
                    "result_hex": hex::encode(bytes),
                })
            }
        }
        Err(OracleServiceError::ResponseTooLarge(_)) => json!({
            "code": "ResponseTooLarge",
            "result_hex": "",
        }),
        Err(err) => json!({
            "code": "Error",
            "result_hex": "",
            "error": err.to_string(),
        }),
    }
}

pub(crate) fn handle_oracle_policy(req: &Value, rt: &Runtime) -> Value {
    let kind = req.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "scheme" => {
            let raw = req.get("url").and_then(Value::as_str).unwrap_or("");
            let Ok(uri) = url::Url::parse(raw) else {
                return json!({ "code": "Error" });
            };
            if uri.scheme() == "neofs" {
                return json!({ "code": "Supported" });
            }
            if uri.scheme() == "https" {
                return json!({ "code": "Supported" });
            }
            // Drive the real OracleHttpsProtocol::process entry point for unsupported schemes.
            let protocol = OracleHttpsProtocol::new();
            let settings = OracleServiceSettings::default();
            let (code, _) = rt.block_on(protocol.process(&settings, uri));
            let label = match code {
                OracleResponseCode::ProtocolNotSupported => "ProtocolNotSupported",
                OracleResponseCode::Forbidden => "Forbidden",
                OracleResponseCode::Error => "Error",
                _ => "Supported",
            };
            json!({ "code": label })
        }
        "redirect" => {
            let current_raw = req.get("current").and_then(Value::as_str).unwrap_or("");
            let location_raw = req.get("location").and_then(Value::as_str).unwrap_or("");
            let Ok(current) = url::Url::parse(current_raw) else {
                return json!({ "harness_error": "invalid current url" });
            };
            let Ok(next) = current.join(location_raw) else {
                return json!({
                    "allowed": false,
                    "code": "ProtocolNotSupported",
                    "next": Value::Null,
                });
            };
            let ok = is_allowed_redirect_scheme(current.scheme(), next.scheme(), false);
            json!({
                "allowed": ok,
                "code": if ok { "Allowed" } else { "ProtocolNotSupported" },
                "next": if ok { Value::String(next.to_string()) } else { Value::Null },
            })
        }
        "content_type" => {
            let header = req.get("header").and_then(Value::as_str).unwrap_or("");
            let mut settings = OracleServiceSettings::default();
            if let Some(arr) = req.get("allowed").and_then(Value::as_array) {
                settings.allowed_content_types = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
            }
            let media_type = header
                .split(';')
                .next()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let Some(media_type) = media_type else {
                return json!({ "code": "ContentTypeNotSupported" });
            };
            if !settings.is_content_type_allowed(media_type) {
                return json!({ "code": "ContentTypeNotSupported" });
            }
            if let Some(charset) = parse_content_type_charset(header)
                && charset != "utf-8"
            {
                return json!({ "code": "Error" });
            }
            json!({ "code": "Success" })
        }
        "is_internal_ip" => {
            let ip_text = req.get("ip").and_then(Value::as_str).unwrap_or("");
            let Ok(ip) = ip_text.parse::<IpAddr>() else {
                return json!({ "harness_error": format!("bad ip: {ip_text}") });
            };
            json!({ "is_internal": is_internal_ip(ip) })
        }
        other => json!({ "harness_error": format!("unknown oracle_policy kind: {other}") }),
    }
}
