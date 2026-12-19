use super::*;
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use neo_wallets::helper::Helper as WalletHelper;
use serde_json::{Map, Value};

#[test]
fn optional_string_or_null_preserves_present_and_absent_values() {
    assert_eq!(
        optional_string_or_null(Some("value")).to_string(),
        r#""value""#
    );
    assert_eq!(optional_string_or_null(None::<&str>), Value::Null);

    let mut json = Map::new();
    insert_optional_string(&mut json, "label", Some("main"));
    insert_optional_string(&mut json, "missing", None::<&str>);
    assert_eq!(
        json.get("label")
            .and_then(neo_primitives::codec::json::as_csharp_string)
            .unwrap(),
        "main"
    );
    assert_eq!(json.get("missing"), Some(&Value::Null));
}

#[test]
fn integer_token_parsers_accept_numbers_and_strings() {
    assert_eq!(
        parse_u32_token(&neo_primitives::codec::json::number_value(10.0), "height"),
        Ok(10)
    );
    assert_eq!(
        parse_u64_token(&Value::String("42".to_string()), "id"),
        Ok(42)
    );
    assert_eq!(
        parse_i64_token(&Value::String("-7".to_string()), "sysfee"),
        Ok(-7)
    );
}

#[test]
fn integer_token_parsers_preserve_legacy_errors() {
    assert_eq!(
        parse_u32_token(&Value::String("bad".to_string()), "height")
            .expect_err("invalid unsigned integer"),
        "Invalid unsigned integer for 'height': invalid digit found in string"
    );
    assert_eq!(
        parse_i64_token(&Value::String("bad".to_string()), "sysfee")
            .expect_err("invalid signed integer"),
        "Invalid signed integer for 'sysfee': invalid digit found in string"
    );
    assert_eq!(
        parse_u64_token(&Value::Null, "id").expect_err("non-number token"),
        "Field 'id' must be a number"
    );
}

#[test]
fn object_array_lossy_keeps_only_successful_objects() {
    let mut valid = Map::new();
    valid.insert("value".to_string(), Value::String("ok".to_string()));

    let mut invalid = Map::new();
    invalid.insert("value".to_string(), Value::String("skip".to_string()));

    let entries = vec![
        Value::Object(valid),
        Value::Null,
        Value::String("not an object".to_string()),
        Value::Object(invalid),
    ];

    let mut root = Map::new();
    root.insert("items".to_string(), Value::Array(entries));

    let parsed = parse_object_array_lossy(&root, "items", |obj| {
        let value = obj
            .get("value")
            .and_then(neo_primitives::codec::json::as_csharp_string)
            .unwrap();
        if value == "ok" {
            Ok(value)
        } else {
            Err("skip".to_string())
        }
    });

    assert_eq!(parsed, vec!["ok".to_string()]);
    let missing = parse_object_array_lossy(&root, "missing", |_| Ok::<_, String>("unused"));
    assert!(missing.is_empty());
}

#[test]
fn script_hash_or_address_parsing_accepts_hex_and_address() {
    let settings = ProtocolSettings::default_settings();
    let hash = UInt160::zero();
    let address = WalletHelper::to_address(&hash, settings.address_version);

    assert_eq!(
        parse_script_hash_or_address(&hash.to_string(), &settings).unwrap(),
        hash
    );
    assert_eq!(
        parse_script_hash_or_address(&address, &settings).unwrap(),
        hash
    );
}

#[test]
fn optional_script_hash_or_address_is_lossy() {
    let settings = ProtocolSettings::default_settings();
    let mut json = Map::new();
    json.insert(
        "transferaddress".to_string(),
        Value::String("not a valid address".to_string()),
    );

    assert_eq!(
        optional_script_hash_or_address_lossy(&json, "transferaddress", &settings),
        None
    );
}

#[test]
fn required_address_script_hash_preserves_parent_address_semantics() {
    let settings = ProtocolSettings::default_settings();
    let hash = UInt160::zero();
    let address = WalletHelper::to_address(&hash, settings.address_version);

    let mut base58 = Map::new();
    base58.insert("address".to_string(), Value::String(address));
    assert_eq!(
        required_address_script_hash(&base58, "address", &settings).unwrap(),
        hash
    );

    let mut prefixed_hex = Map::new();
    prefixed_hex.insert("address".to_string(), Value::String(hash.to_string()));
    assert_eq!(
        required_address_script_hash(&prefixed_hex, "address", &settings).unwrap(),
        hash
    );

    let mut bare_hex = Map::new();
    bare_hex.insert(
        "address".to_string(),
        Value::String(hash.to_string().trim_start_matches("0x").to_string()),
    );
    assert!(required_address_script_hash(&bare_hex, "address", &settings).is_err());
}

#[test]
fn object_array_preserves_item_order() {
    let values = ["first", "second"];
    let token = object_array(&values, |value| {
        let mut object = Map::new();
        object.insert("value".to_string(), Value::String((*value).to_string()));
        object
    });

    assert_eq!(
        token.to_string(),
        r#"[{"value":"first"},{"value":"second"}]"#
    );
}

#[test]
fn object_array_from_iter_preserves_item_order() {
    let values = ["first", "second"];
    let token = object_array_from_iter(values.into_iter().map(|value| {
        let mut object = Map::new();
        object.insert("value".to_string(), Value::String(value.to_string()));
        object
    }));

    assert_eq!(
        token.to_string(),
        r#"[{"value":"first"},{"value":"second"}]"#
    );
}

#[test]
fn fallible_object_array_preserves_item_order() {
    let values = ["first", "second"];
    let token = fallible_object_array(&values, |value| {
        let mut object = Map::new();
        object.insert("value".to_string(), Value::String((*value).to_string()));
        Ok::<_, String>(object)
    })
    .expect("fallible object array");

    assert_eq!(
        token.to_string(),
        r#"[{"value":"first"},{"value":"second"}]"#
    );
}

#[test]
fn fallible_object_array_propagates_errors() {
    let values = ["ok", "bad"];

    let err = fallible_object_array(&values, |value| {
        if *value == "bad" {
            return Err("bad value".to_string());
        }
        let mut object = Map::new();
        object.insert("value".to_string(), Value::String((*value).to_string()));
        Ok(object)
    })
    .expect_err("fallible object array should propagate mapper errors");

    assert_eq!(err, "bad value");
}

#[test]
fn token_array_preserves_item_order() {
    let values = ["first", "second"];
    let token = token_array(&values, |value| Value::String((*value).to_string()));

    assert_eq!(token.to_string(), r#"["first","second"]"#);
}

#[test]
fn cloned_token_array_preserves_item_order() {
    let values = [
        Value::String("first".to_string()),
        Value::String("second".to_string()),
    ];
    let token = cloned_token_array(&values);

    assert_eq!(token.to_string(), r#"["first","second"]"#);
}

#[test]
fn empty_array_builds_array_token() {
    assert_eq!(empty_array().to_string(), "[]");
}

#[test]
fn string_array_lossy_keeps_only_strings() {
    let entries = vec![
        Value::String("first".to_string()),
        Value::Null,
        neo_primitives::codec::json::number_value(1.0),
        Value::String("second".to_string()),
    ];

    let mut root = Map::new();
    root.insert("items".to_string(), Value::Array(entries));

    assert_eq!(
        parse_string_array_lossy(&root, "items"),
        vec!["first".to_string(), "second".to_string()]
    );
    assert!(parse_string_array_lossy(&root, "missing").is_empty());
}

#[test]
fn uint256_array_lossy_keeps_only_valid_hash_strings() {
    let entries = vec![
        Value::String(UInt256::zero().to_string()),
        Value::String("not a hash".to_string()),
        Value::Null,
    ];

    let mut root = Map::new();
    root.insert("hashes".to_string(), Value::Array(entries));

    assert_eq!(
        parse_uint256_array_lossy(&root, "hashes"),
        vec![UInt256::zero()]
    );
}

#[test]
fn optional_present_token_array_strict_rejects_null_and_invalid_tokens() {
    let entries = vec![
        neo_primitives::codec::json::number_value(1.0),
        neo_primitives::codec::json::number_value(2.0),
    ];

    let mut root = Map::new();
    root.insert("items".to_string(), Value::Array(entries));

    let parsed = parse_optional_present_token_array_strict(&root, "items", |token| {
        token
            .as_f64()
            .map(|value| value as u8)
            .ok_or_else(|| "entry must be a number".to_string())
    })
    .expect("strict present entries");
    assert_eq!(parsed, vec![1, 2]);
    let mut with_null = Map::new();
    with_null.insert("items".to_string(), Value::Array(vec![Value::Null]));
    assert!(
        parse_optional_present_token_array_strict(&with_null, "items", |token| {
            token
                .as_f64()
                .map(|value| value as u8)
                .ok_or_else(|| "entry must be a number".to_string())
        })
        .is_err()
    );
    assert!(
        parse_optional_present_token_array_strict(&root, "missing", |_| Ok::<_, String>(0))
            .expect("missing defaults")
            .is_empty()
    );
    let mut non_array = Map::new();
    non_array.insert("items".to_string(), Value::Bool(true));
    assert!(
        parse_optional_present_token_array_strict(&non_array, "items", |_| { Ok::<_, String>(0) })
            .expect("non-array defaults")
            .is_empty()
    );

    let mut invalid = Map::new();
    invalid.insert(
        "items".to_string(),
        Value::Array(vec![Value::String("bad".to_string())]),
    );
    assert_eq!(
        parse_optional_present_token_array_strict(&invalid, "items", |token| {
            token
                .as_f64()
                .map(|value| value as u8)
                .ok_or_else(|| "entry must be a number".to_string())
        })
        .expect_err("present invalid token errors"),
        "entry must be a number"
    );
}

#[test]
fn optional_token_array_strict_errors_on_empty_or_invalid_slots() {
    let entries = vec![
        neo_primitives::codec::json::number_value(1.0),
        neo_primitives::codec::json::number_value(2.0),
    ];

    let mut root = Map::new();
    root.insert("items".to_string(), Value::Array(entries));

    let parsed =
        parse_optional_token_array_strict(&root, "items", "entry must be a number", |token| {
            token
                .as_f64()
                .map(|value| value as u8)
                .ok_or_else(|| "entry must be a number".to_string())
        })
        .expect("strict tokens");
    assert_eq!(parsed, vec![1, 2]);
    assert!(
        parse_optional_token_array_strict(&root, "missing", "entry must be a number", |_| {
            Ok::<_, String>(0)
        })
        .expect("missing defaults")
        .is_empty()
    );
    let mut non_array = Map::new();
    non_array.insert("items".to_string(), Value::Bool(true));
    assert!(
        parse_optional_token_array_strict(&non_array, "items", "entry must be a number", |_| {
            Ok::<_, String>(0)
        })
        .expect("non-array defaults")
        .is_empty()
    );

    let missing_slot = vec![Value::Null];
    let mut invalid = Map::new();
    invalid.insert("items".to_string(), Value::Array(missing_slot));
    assert_eq!(
        parse_optional_token_array_strict(&invalid, "items", "entry must be a number", |_| Ok::<
            _,
            String,
        >(
            0
        ))
        .expect_err("empty slot errors"),
        "entry must be a number"
    );

    invalid.insert(
        "items".to_string(),
        Value::Array(vec![Value::String("bad".to_string())]),
    );
    assert_eq!(
        parse_optional_token_array_strict(&invalid, "items", "entry must be a number", |token| {
            token
                .as_f64()
                .map(|value| value as u8)
                .ok_or_else(|| "entry parse failed".to_string())
        },)
        .expect_err("present invalid token errors"),
        "entry parse failed"
    );
}

#[test]
fn optional_string_array_strict_errors_on_empty_or_non_string_slots() {
    let entries = vec![
        Value::String("first".to_string()),
        Value::String("second".to_string()),
    ];

    let mut root = Map::new();
    root.insert("items".to_string(), Value::Array(entries));

    assert_eq!(
        parse_optional_string_array_strict(&root, "items", "entry must be a string")
            .expect("strict strings"),
        vec!["first".to_string(), "second".to_string()]
    );
    assert!(
        parse_optional_string_array_strict(&root, "missing", "entry must be a string")
            .expect("missing defaults")
            .is_empty()
    );
    let mut non_array = Map::new();
    non_array.insert("items".to_string(), Value::Bool(true));
    assert!(
        parse_optional_string_array_strict(&non_array, "items", "entry must be a string")
            .expect("non-array defaults")
            .is_empty()
    );

    let missing_slot = vec![Value::Null];
    let mut invalid = Map::new();
    invalid.insert("items".to_string(), Value::Array(missing_slot));
    assert_eq!(
        parse_optional_string_array_strict(&invalid, "items", "entry must be a string")
            .expect_err("empty slot errors"),
        "entry must be a string"
    );

    invalid.insert(
        "items".to_string(),
        Value::Array(vec![neo_primitives::codec::json::number_value(1.0)]),
    );
    assert_eq!(
        parse_optional_string_array_strict(&invalid, "items", "entry must be a string")
            .expect_err("non-string errors"),
        "entry must be a string"
    );
}
