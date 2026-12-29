//! Unit tests for NeoFS oracle URI parsing, auth signing, HTTP status mapping, and JSON rendering.

use super::NeoFsCommand;
use super::auth::{salt_message_wallet_connect, strip_bearer_prefix};
use super::http::{map_neofs_status, normalize_neofs_endpoint};
#[cfg(feature = "neofs-grpc")]
use super::json::{
    build_neofs_grpc_header_json, neofs_json_header, neofs_json_object_id, neofs_json_version,
};
use super::json::{build_neofs_header_payload, normalize_neofs_hex_header};
#[cfg(feature = "neofs-grpc")]
use super::json_session::neofs_json_session_token;
#[cfg(feature = "neofs-grpc")]
use super::neofs_v2;
use super::parse::{parse_neofs_range, parse_neofs_request, parse_neofs_request_neogo};
use neo_cryptography::{Base58, Base64, Hex};
use neo_primitives::OracleResponseCode;
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue};

const GO_REF_CONTAINER: &str = "C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc";
const GO_REF_OBJECT: &str = "3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk";

fn sample_neofs_id(byte: u8) -> String {
    Base58::encode(&[byte; 32])
}

#[test]
fn normalize_neofs_hex_header_strips_prefix_and_converts_base64() {
    assert_eq!(normalize_neofs_hex_header("0xdeadbeef"), "deadbeef");
    assert_eq!(normalize_neofs_hex_header("aGVsbG8="), "68656c6c6f");
    assert_eq!(normalize_neofs_hex_header("cafebabe"), "cafebabe");
}

#[test]
fn strip_bearer_prefix_handles_case() {
    assert_eq!(strip_bearer_prefix("Bearer token"), "token");
    assert_eq!(strip_bearer_prefix("bearer token"), "token");
    assert_eq!(strip_bearer_prefix("token"), "token");
}

#[test]
fn salt_message_wallet_connect_includes_salt_and_suffix() {
    let data = b"payload";
    let salt = [0x11u8; 16];
    let message = salt_message_wallet_connect(data, &salt);
    assert!(message.starts_with(&[0x01, 0x00, 0x01, 0xf0]));
    assert_eq!(&message[message.len() - 2..], [0x00, 0x00]);

    let salt_hex = Hex::encode(salt);
    let salt_bytes = salt_hex.as_bytes();
    assert!(message.windows(salt_bytes.len()).any(|w| w == salt_bytes));
    assert!(message.windows(data.len()).any(|w| w == data));
}

#[test]
fn normalize_neofs_endpoint_requires_value_and_preserves_or_adds_scheme() {
    assert!(normalize_neofs_endpoint("").is_err());
    assert!(normalize_neofs_endpoint("   ").is_err());
    assert_eq!(
        normalize_neofs_endpoint("127.0.0.1:8080").expect("normalize"),
        "http://127.0.0.1:8080"
    );
    assert_eq!(
        normalize_neofs_endpoint("https://neofs.example").expect("normalize"),
        "https://neofs.example"
    );
}

#[test]
fn map_neofs_status_codes() {
    assert!(map_neofs_status(StatusCode::OK).is_none());
    assert!(map_neofs_status(StatusCode::PARTIAL_CONTENT).is_none());
    assert_eq!(
        map_neofs_status(StatusCode::NOT_FOUND),
        Some(OracleResponseCode::NotFound)
    );
    assert_eq!(
        map_neofs_status(StatusCode::FORBIDDEN),
        Some(OracleResponseCode::Forbidden)
    );
    assert_eq!(
        map_neofs_status(StatusCode::REQUEST_TIMEOUT),
        Some(OracleResponseCode::Error)
    );
    assert_eq!(
        map_neofs_status(StatusCode::GATEWAY_TIMEOUT),
        Some(OracleResponseCode::Error)
    );
    assert_eq!(
        map_neofs_status(StatusCode::BAD_REQUEST),
        Some(OracleResponseCode::Error)
    );
}

#[test]
fn build_neofs_header_payload_includes_fields() {
    let container_bytes = [1u8; 32];
    let object_bytes = [2u8; 32];
    let owner_bytes = [3u8; 25];
    let container = Base58::encode(&container_bytes);
    let object = Base58::encode(&object_bytes);
    let owner = Base58::encode(&owner_bytes);
    let container_b64 = Base64::encode(container_bytes);
    let object_b64 = Base64::encode(object_bytes);
    let owner_b64 = Base64::encode(owner_bytes);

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
    assert_eq!(parsed["header"]["payloadLength"], "42");
    let attributes = parsed["header"]["attributes"]
        .as_array()
        .expect("attributes array");
    let mut attrs = std::collections::HashMap::new();
    for attr in attributes {
        attrs.insert(
            attr["key"].as_str().expect("attr key").to_string(),
            attr["value"].as_str().expect("attr value").to_string(),
        );
    }
    assert_eq!(attrs.get("k").map(String::as_str), Some("v"));
}

#[test]
fn build_neofs_header_payload_falls_back_to_attribute_headers() {
    let container_bytes = [1u8; 32];
    let container = Base58::encode(&container_bytes);
    let container_b64 = Base64::encode(container_bytes);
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

#[test]
fn parse_neofs_range_rejects_invalid_format() {
    assert!(parse_neofs_range("not-a-range").is_err());
    assert!(parse_neofs_range("10|").is_err());
    assert!(parse_neofs_range("|10").is_err());
}

#[test]
fn parse_neofs_request_variants_and_errors() {
    let container = sample_neofs_id(1);
    let object = sample_neofs_id(2);

    let payload_req =
        parse_neofs_request(&format!("neofs:{container}/{object}")).expect("parse payload");
    assert_eq!(payload_req.container.to_string(), container);
    assert_eq!(payload_req.object.to_string(), object);
    assert!(matches!(payload_req.command, NeoFsCommand::Payload));

    assert!(
        parse_neofs_request(&format!("neofs://{container}/{object}"))
            .expect_err("authority-style URL should fail")
            .contains("Invalid neofs url")
    );
    assert!(
        parse_neofs_request(&format!("neofs:{container}//{object}"))
            .expect_err("double slash should fail")
            .contains("Invalid neofs url")
    );

    let range_req =
        parse_neofs_request(&format!("neofs:{container}/{object}/range/10|20")).expect("range");
    assert!(matches!(
        range_req.command,
        NeoFsCommand::Range(r) if r.offset == 10 && r.length == 20
    ));

    let pct_req =
        parse_neofs_request(&format!("neofs:{container}/{object}/range/10%7C20")).expect("pct");
    assert!(matches!(
        pct_req.command,
        NeoFsCommand::Range(r) if r.offset == 10 && r.length == 20
    ));

    let header =
        parse_neofs_request(&format!("neofs:{container}/{object}/header?foo=1#bar")).expect("hdr");
    assert!(matches!(header.command, NeoFsCommand::Header));
    assert_eq!(header.container.to_string(), container);
    assert_eq!(header.object.to_string(), object);

    let hash = parse_neofs_request(&format!("neofs:{container}/{object}/hash")).expect("hash");
    assert!(matches!(hash.command, NeoFsCommand::Hash(None)));

    let hash_range =
        parse_neofs_request(&format!("neofs:{container}/{object}/hash/5|7")).expect("hash range");
    assert!(matches!(
        hash_range.command,
        NeoFsCommand::Hash(Some(r)) if r.offset == 5 && r.length == 7
    ));

    assert!(
        parse_neofs_request(&format!("neofs:{container}/{object}/range"))
            .expect_err("missing range")
            .contains("missing object range")
    );
    assert!(
        parse_neofs_request(&format!("neofs:0/{object}"))
            .expect_err("invalid id")
            .contains("invalid neofs container id")
    );
}

#[test]
fn parses_neogo_uri_dialect_and_rejects_malformed() {
    for url in [
        format!("neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}"),
        format!("neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}/"),
    ] {
        let request = parse_neofs_request_neogo(&url).expect("parse payload");
        assert_eq!(request.container.to_string(), GO_REF_CONTAINER);
        assert_eq!(request.object.to_string(), GO_REF_OBJECT);
        assert!(matches!(request.command, NeoFsCommand::Payload));
    }

    let range_req = parse_neofs_request_neogo(&format!(
        "neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}/range/13|87"
    ))
    .expect("parse range");
    assert!(matches!(
        range_req.command,
        NeoFsCommand::Range(r) if r.offset == 13 && r.length == 87
    ));

    let header =
        parse_neofs_request_neogo(&format!("neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}/header"))
            .expect("parse header");
    assert!(matches!(header.command, NeoFsCommand::Header));

    let hash = parse_neofs_request_neogo(&format!("neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}/hash"))
        .expect("parse hash");
    assert!(matches!(hash.command, NeoFsCommand::Hash(None)));

    let hash_range = parse_neofs_request_neogo(&format!(
        "neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}/hash/100|200"
    ))
    .expect("parse hash range");
    assert!(matches!(
        hash_range.command,
        NeoFsCommand::Hash(Some(r)) if r.offset == 100 && r.length == 200
    ));

    assert!(
        parse_neofs_request_neogo(&format!("neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}/badcmd"))
            .expect_err("unknown command")
            .contains("invalid command")
    );
    assert!(
        parse_neofs_request_neogo(&format!("neofs://{GO_REF_CONTAINER}/{GO_REF_OBJECT}"))
            .expect_err("authority form")
            .contains("object ID is missing from URI")
    );
    for url in [
        format!("neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}/range/10%7C20"),
        format!("neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}/range/+1|2"),
        format!("neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}/range/1|2|3"),
    ] {
        assert!(
            parse_neofs_request_neogo(&url)
                .expect_err("malformed range")
                .contains("object range is invalid")
        );
    }
}

#[cfg(feature = "neofs-grpc")]
#[test]
fn neofs_json_header_and_empty_message_match_csharp_format() {
    let version = neofs_v2::refs::Version { major: 0, minor: 0 };
    assert_eq!(neofs_json_version(&version), "{}");
    let v2_only = neofs_v2::refs::Version { major: 2, minor: 0 };
    assert_eq!(neofs_json_version(&v2_only), r#"{ "major": 2 }"#);
    let empty_id = neofs_v2::refs::ObjectId { value: Vec::new() };
    assert_eq!(neofs_json_object_id(&empty_id), Some("{}".to_string()));

    let container_bytes = vec![1u8; 32];
    let owner_bytes = vec![2u8; 25];
    let checksum_bytes = vec![3u8; 32];
    let container_b64 = Base64::encode(&container_bytes);
    let owner_b64 = Base64::encode(&owner_bytes);
    let checksum_b64 = Base64::encode(&checksum_bytes);

    let header = neofs_v2::object::Header {
        version: Some(neofs_v2::refs::Version {
            major: 2,
            minor: 11,
        }),
        container_id: Some(neofs_v2::refs::ContainerId {
            value: container_bytes,
        }),
        owner_id: Some(neofs_v2::refs::OwnerId { value: owner_bytes }),
        creation_epoch: 42,
        payload_length: 512,
        payload_hash: Some(neofs_v2::refs::Checksum {
            r#type: neofs_v2::refs::ChecksumType::Sha256 as i32,
            sum: checksum_bytes,
        }),
        object_type: neofs_v2::object::ObjectType::Lock as i32,
        homomorphic_hash: None,
        session_token: None,
        attributes: vec![neofs_v2::object::header::Attribute {
            key: "k".to_string(),
            value: "v".to_string(),
        }],
        split: None,
        session_token_v2: None,
    };

    let json = neofs_json_header(&header).expect("header json");
    let expected = format!(
        "{{ \"version\": {{ \"major\": 2, \"minor\": 11 }}, \
 \"containerID\": {{ \"value\": \"{container_b64}\" }}, \
 \"ownerID\": {{ \"value\": \"{owner_b64}\" }}, \
 \"creationEpoch\": \"42\", \
 \"payloadLength\": \"512\", \
 \"payloadHash\": {{ \"type\": \"SHA256\", \"sum\": \"{checksum_b64}\" }}, \
 \"objectType\": \"LOCK\", \
 \"attributes\": [ {{ \"key\": \"k\", \"value\": \"v\" }} ] }}"
    );
    assert_eq!(json, expected);
}

#[cfg(feature = "neofs-grpc")]
#[test]
fn neofs_grpc_header_json_escapes_attributes_and_wraps_object_id() {
    let object_id = neofs_v2::refs::ObjectId {
        value: vec![0x44; 32],
    };
    let signature = neofs_v2::refs::Signature {
        key: vec![0x02; 33],
        sign: vec![0x01; 64],
        scheme: neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256 as i32,
    };
    let header = neofs_v2::object::Header {
        version: Some(neofs_v2::refs::Version {
            major: 2,
            minor: 11,
        }),
        container_id: None,
        owner_id: None,
        creation_epoch: 1,
        payload_length: 10,
        payload_hash: None,
        object_type: neofs_v2::object::ObjectType::Regular as i32,
        homomorphic_hash: Some(neofs_v2::refs::Checksum {
            r#type: neofs_v2::refs::ChecksumType::Tz as i32,
            sum: vec![0xAA; 64],
        }),
        session_token: None,
        attributes: vec![neofs_v2::object::header::Attribute {
            key: "k\"1\\x".to_string(),
            value: "line1\n\"quoted\"".to_string(),
        }],
        split: Some(Box::new(neofs_v2::object::header::Split {
            parent: None,
            previous: None,
            parent_signature: Some(neofs_v2::refs::Signature {
                key: vec![0x03; 20],
                sign: vec![0x04; 64],
                scheme: neofs_v2::refs::SignatureScheme::N3 as i32,
            }),
            parent_header: None,
            children: Vec::new(),
            split_id: vec![0x11; 16],
            first: Some(neofs_v2::refs::ObjectId {
                value: vec![0x22; 32],
            }),
        })),
        session_token_v2: None,
    };

    let json = build_neofs_grpc_header_json(Some(&object_id), Some(&signature), &header);
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid wrapper JSON");
    assert_eq!(
        parsed["objectID"]["value"],
        Base64::encode(&object_id.value)
    );
    assert_eq!(parsed["signature"]["scheme"], "ECDSA_RFC6979_SHA256");
    assert!(parsed["header"].get("objectType").is_none());
    assert_eq!(parsed["header"]["creationEpoch"], "1");
    assert_eq!(parsed["header"]["payloadLength"], "10");
    assert_eq!(parsed["header"]["homomorphicHash"]["type"], "TZ");
    assert_eq!(parsed["header"]["split"]["parentSignature"]["scheme"], "N3");
    assert_eq!(
        parsed["header"]["split"]["splitID"],
        Base64::encode([0x11; 16])
    );
    assert_eq!(parsed["header"]["attributes"][0]["key"], "k\"1\\x");
    assert_eq!(
        parsed["header"]["attributes"][0]["value"],
        "line1\n\"quoted\""
    );

    for (variant, name) in [
        (neofs_v2::object::ObjectType::StorageGroup, "STORAGE_GROUP"),
        (neofs_v2::object::ObjectType::Link, "LINK"),
    ] {
        let mut typed = header.clone();
        typed.object_type = variant as i32;
        let typed_json = neofs_json_header(&typed).expect("typed header");
        let typed_val: serde_json::Value = serde_json::from_str(&typed_json).expect("valid json");
        assert_eq!(typed_val["objectType"], name);
    }

    let mut unknown_enum_header = header;
    unknown_enum_header.object_type = 42;
    unknown_enum_header.homomorphic_hash = Some(neofs_v2::refs::Checksum {
        r#type: 99,
        sum: vec![0xAA],
    });
    let default_sig = neofs_v2::refs::Signature {
        key: Vec::new(),
        sign: Vec::new(),
        scheme: 0,
    };
    let unknown_sig = neofs_v2::refs::Signature {
        key: vec![0x02],
        sign: vec![0x03],
        scheme: 77,
    };
    let unknown_wrapped =
        build_neofs_grpc_header_json(None, Some(&default_sig), &unknown_enum_header);
    let parsed_unknown: serde_json::Value =
        serde_json::from_str(&unknown_wrapped).expect("valid json");
    assert_eq!(parsed_unknown["signature"], serde_json::json!({}));
    assert_eq!(parsed_unknown["header"]["objectType"], 42);
    assert_eq!(parsed_unknown["header"]["homomorphicHash"]["type"], 99);

    let unknown_scheme_wrapped =
        build_neofs_grpc_header_json(None, Some(&unknown_sig), &unknown_enum_header);
    let parsed_scheme: serde_json::Value =
        serde_json::from_str(&unknown_scheme_wrapped).expect("valid json");
    assert_eq!(parsed_scheme["signature"]["scheme"], 77);

    let attr_header = neofs_v2::object::Header {
        attributes: vec![
            neofs_v2::object::header::Attribute {
                key: String::new(),
                value: "only-val".to_string(),
            },
            neofs_v2::object::header::Attribute {
                key: "only-key".to_string(),
                value: String::new(),
            },
            neofs_v2::object::header::Attribute {
                key: String::new(),
                value: String::new(),
            },
        ],
        ..Default::default()
    };
    let attr_json = neofs_json_header(&attr_header).expect("attr header");
    let parsed_attr: serde_json::Value = serde_json::from_str(&attr_json).expect("valid json");
    assert_eq!(
        parsed_attr["attributes"],
        serde_json::json!([
            { "value": "only-val" },
            { "key": "only-key" },
            {}
        ])
    );
}

#[cfg(feature = "neofs-grpc")]
#[test]
fn neofs_json_session_token_matches_csharp_format() {
    let id_bytes = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let owner_bytes = vec![2u8; 25];
    let session_key = vec![3u8; 33];
    let container_bytes = vec![4u8; 32];
    let object_bytes = vec![5u8; 32];
    let key_bytes = vec![6u8; 33];
    let sign_bytes = vec![7u8; 65];

    let id_b64 = Base64::encode(&id_bytes);
    let owner_b64 = Base64::encode(&owner_bytes);
    let session_b64 = Base64::encode(&session_key);
    let container_b64 = Base64::encode(&container_bytes);
    let object_b64 = Base64::encode(&object_bytes);
    let key_b64 = Base64::encode(&key_bytes);
    let sign_b64 = Base64::encode(&sign_bytes);

    let token = neofs_v2::session::SessionToken {
        body: Some(neofs_v2::session::session_token::Body {
            id: id_bytes,
            owner_id: Some(neofs_v2::refs::OwnerId { value: owner_bytes }),
            lifetime: Some(neofs_v2::session::session_token::body::TokenLifetime {
                exp: 12,
                nbf: 34,
                iat: 56,
            }),
            session_key,
            context: Some(neofs_v2::session::session_token::body::Context::Object(
                neofs_v2::session::ObjectSessionContext {
                    verb: neofs_v2::session::object_session_context::Verb::Get as i32,
                    target: Some(neofs_v2::session::object_session_context::Target {
                        container: Some(neofs_v2::refs::ContainerId {
                            value: container_bytes,
                        }),
                        objects: vec![neofs_v2::refs::ObjectId {
                            value: object_bytes,
                        }],
                    }),
                },
            )),
        }),
        signature: Some(neofs_v2::refs::Signature {
            key: key_bytes,
            sign: sign_bytes,
            scheme: neofs_v2::refs::SignatureScheme::EcdsaSha512 as i32,
        }),
    };

    let json = neofs_json_session_token(&token).expect("token json");
    let expected = format!(
        "{{ \"body\": {{ \"id\": \"{id_b64}\", \"ownerID\": {{ \"value\": \"{owner_b64}\" }}, \
 \"lifetime\": {{ \"exp\": \"12\", \"nbf\": \"34\", \"iat\": \"56\" }}, \
 \"sessionKey\": \"{session_b64}\", \
 \"object\": {{ \"verb\": \"GET\", \"address\": {{ \"containerID\": {{ \"value\": \"{container_b64}\" }}, \
 \"objectID\": {{ \"value\": \"{object_b64}\" }} }} }} }}, \
 \"signature\": {{ \"key\": \"{key_b64}\", \"signature\": \"{sign_b64}\" }} }}"
    );
    assert_eq!(json, expected);
}

#[test]
fn validate_range_response_enforces_206_and_content_range() {
    use super::http::validate_range_response;
    use crate::neofs::NeoFsRange;

    let range = NeoFsRange {
        offset: 5,
        length: 4,
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_RANGE,
        HeaderValue::from_static("bytes 5-8/20"),
    );
    assert!(validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, range).is_ok());
    assert_eq!(
        validate_range_response(StatusCode::OK, &headers, range),
        Err(OracleResponseCode::Error)
    );
    assert_eq!(
        validate_range_response(StatusCode::PARTIAL_CONTENT, &HeaderMap::new(), range),
        Err(OracleResponseCode::Error)
    );
    let mut bad = HeaderMap::new();
    bad.insert(
        reqwest::header::CONTENT_RANGE,
        HeaderValue::from_static("bytes 5-7/20"),
    );
    assert_eq!(
        validate_range_response(StatusCode::PARTIAL_CONTENT, &bad, range),
        Err(OracleResponseCode::Error)
    );
    assert_eq!(
        validate_range_response(
            StatusCode::PARTIAL_CONTENT,
            &headers,
            NeoFsRange {
                offset: 5,
                length: 0,
            }
        ),
        Err(OracleResponseCode::Error)
    );
}

#[tokio::test]
async fn non_range_neofs_http_rejects_206_partial_content() {
    use super::{NeoFsAuth, OracleNeoFsProtocol};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let resp = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/100\r\nContent-Length: 4\r\nConnection: close\r\n\r\npart";
            stream.write_all(resp.as_bytes()).await.expect("write");
        }
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let proto = OracleNeoFsProtocol::default();
    let auth = NeoFsAuth::default();
    let endpoint = format!("http://{addr}");
    for url in [
        format!("neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}"),
        format!("neofs:{GO_REF_CONTAINER}/{GO_REF_OBJECT}/hash"),
    ] {
        let req = parse_neofs_request_neogo(&url).expect("parse request");
        let (code, _) = proto.execute_request(&client, &endpoint, req, &auth).await;
        assert_eq!(code, OracleResponseCode::Error);
    }
    server.await.expect("server");
}
