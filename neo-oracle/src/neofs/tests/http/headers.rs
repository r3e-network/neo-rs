#[cfg(feature = "neofs-grpc")]
use super::super::super::json::build_neofs_header_payload;
#[cfg(feature = "neofs-grpc")]
use base64::Engine as _;
#[cfg(feature = "neofs-grpc")]
use neo_cryptography::Base58;
#[cfg(feature = "neofs-grpc")]
use reqwest::header::{HeaderMap, HeaderValue};

#[cfg(feature = "neofs-grpc")]
#[test]
fn build_neofs_header_payload_includes_fields() {
    let container_bytes = [1u8; 32];
    let object_bytes = [2u8; 32];
    let owner_bytes = [3u8; 25];
    let container = Base58::encode(&container_bytes);
    let object = Base58::encode(&object_bytes);
    let owner = Base58::encode(&owner_bytes);
    let container_b64 = base64::engine::general_purpose::STANDARD.encode(container_bytes);
    let object_b64 = base64::engine::general_purpose::STANDARD.encode(object_bytes);
    let owner_b64 = base64::engine::general_purpose::STANDARD.encode(owner_bytes);

    let mut headers = HeaderMap::new();
    headers.insert("X-Container-Id", HeaderValue::from_str(&container).unwrap());
    headers.insert("X-Object-Id", HeaderValue::from_str(&object).unwrap());
    headers.insert("X-Owner-Id", HeaderValue::from_str(&owner).unwrap());
    headers.insert("Content-Length", HeaderValue::from_static("42"));
    headers.insert("X-Attributes", HeaderValue::from_static("{\"k\":\"v\"}"));

    let payload = build_neofs_header_payload(&headers);
    let parsed: serde_json::Value = serde_json::from_str(&payload).expect("valid json");
    assert_eq!(parsed["objectID"]["value"], object_b64);
    assert_eq!(parsed["header"]["containerID"]["value"], container_b64);
    assert_eq!(parsed["header"]["ownerID"]["value"], owner_b64);
    assert_eq!(parsed["header"]["payloadLength"], "42"); // Content-Length header is string
    let attributes = parsed["header"]["attributes"]
        .as_array()
        .expect("attributes array");
    let mut attrs = std::collections::HashMap::new();
    for attr in attributes {
        let key = attr["key"].as_str().expect("attr key");
        let value = attr["value"].as_str().expect("attr value");
        attrs.insert(key.to_string(), value.to_string());
    }
    assert_eq!(attrs.get("k").map(String::as_str), Some("v"));
}

#[cfg(feature = "neofs-grpc")]
#[test]
fn build_neofs_header_payload_falls_back_to_attribute_headers() {
    let container_bytes = [1u8; 32];
    let container = Base58::encode(&container_bytes);
    let container_b64 = base64::engine::general_purpose::STANDARD.encode(container_bytes);
    let mut headers = HeaderMap::new();
    headers.insert("X-Container-Id", HeaderValue::from_str(&container).unwrap());
    headers.insert("Content-Length", HeaderValue::from_static("0"));
    headers.insert("X-Attribute-Filename", HeaderValue::from_static("file.txt"));
    headers.insert("X-Attribute-Custom", HeaderValue::from_static("value"));

    let payload = build_neofs_header_payload(&headers);
    let parsed: serde_json::Value = serde_json::from_str(&payload).expect("valid json");
    assert_eq!(parsed["header"]["containerID"]["value"], container_b64);
    assert!(parsed["header"].get("payloadLength").is_none());
    let attributes = parsed["header"]["attributes"]
        .as_array()
        .expect("attributes array from X-Attribute-* headers");
    let mut attrs = std::collections::HashMap::new();
    for attr in attributes {
        attrs.insert(
            attr["key"].as_str().expect("attr key").to_string(),
            attr["value"].as_str().expect("attr value").to_string(),
        );
    }
    assert_eq!(attrs.get("filename").map(String::as_str), Some("file.txt"));
    assert_eq!(attrs.get("custom").map(String::as_str), Some("value"));

    // Empty attribute values/keys must follow proto3 JSON omission rules.
    headers.insert("X-Attribute-EmptyVal", HeaderValue::from_static(""));
    let payload_empty = build_neofs_header_payload(&headers);
    let parsed_empty: serde_json::Value = serde_json::from_str(&payload_empty).expect("valid json");
    let empty_entry = parsed_empty["header"]["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a.get("key").and_then(|v| v.as_str()) == Some("emptyval"))
        .expect("emptyval attribute");
    assert!(empty_entry.get("value").is_none());
}
