#[cfg(feature = "neofs-grpc")]
use super::super::super::json::{build_neofs_grpc_header_json, neofs_json_header};
#[cfg(feature = "neofs-grpc")]
use super::super::super::proto::neofs_v2;
#[cfg(feature = "neofs-grpc")]
use base64::Engine as _;

#[cfg(feature = "neofs-grpc")]
#[test]
fn neofs_json_header_matches_csharp_format() {
    let container_bytes = vec![1u8; 32];
    let owner_bytes = vec![2u8; 25];
    let checksum_bytes = vec![3u8; 32];
    let container_b64 = base64::engine::general_purpose::STANDARD.encode(&container_bytes);
    let owner_b64 = base64::engine::general_purpose::STANDARD.encode(&owner_bytes);
    let checksum_b64 = base64::engine::general_purpose::STANDARD.encode(&checksum_bytes);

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
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(parsed["creationEpoch"], "42");
    assert_eq!(parsed["payloadLength"], "512");
    assert_eq!(parsed["objectType"], "LOCK");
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
        base64::engine::general_purpose::STANDARD.encode(&object_id.value)
    );
    assert_eq!(parsed["signature"]["scheme"], "ECDSA_RFC6979_SHA256");
    // Proto3 default ObjectType::REGULAR (0) must be omitted from JSON output.
    assert!(parsed["header"].get("objectType").is_none());
    assert_eq!(parsed["header"]["creationEpoch"], "1");
    assert_eq!(parsed["header"]["payloadLength"], "10");
    assert_eq!(parsed["header"]["homomorphicHash"]["type"], "TZ");
    assert_eq!(parsed["header"]["split"]["parentSignature"]["scheme"], "N3");
    assert_eq!(
        parsed["header"]["split"]["splitID"],
        base64::engine::general_purpose::STANDARD.encode([0x11; 16])
    );
    assert_eq!(parsed["header"]["attributes"][0]["key"], "k\"1\\x");
    assert_eq!(
        parsed["header"]["attributes"][0]["value"],
        "line1\n\"quoted\""
    );

    // Check remaining ObjectType enum variants and raw integer unknown enums + empty defaults.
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

    // Header.Attribute with empty key/value omits default empty strings per proto3 JSON.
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
