use super::*;

#[test]
fn test_deserialize_numbers() {
    let cases = [
        ("0", Some(BigInt::from(0))),
        ("123", Some(BigInt::from(123))),
        ("-456", Some(BigInt::from(-456))),
        ("1.0", Some(BigInt::from(1))),
        ("1e5", Some(BigInt::from(100000))),
        ("1000000000000000000000", BigInt::from_f64(1e21)),
        ("1.5", None),
        ("-2.7", None),
    ];
    for (json_str, expected) in cases {
        let res = JsonSerializer::deserialize(json_str.as_bytes(), 10);
        match expected {
            Some(exp) => {
                let item = res.unwrap_or_else(|e| panic!("failed to parse {json_str}: {e}"));
                assert_eq!(item.as_int().unwrap(), exp, "mismatch for {json_str}");
            }
            None => {
                assert!(res.is_err(), "expected error for {json_str}, got {res:?}");
            }
        }
    }
}

#[test]
fn csharp_encoding_escapes_quotes_inside_strings_as_unicode() {
    let value = serde_json::json!({
        "Deployment": "{\"p\":\"neoz-20\",\"op\":\"deploy\"}"
    });

    let encoded = JsonSerializer::encode_value_csharp_compatible(&value);

    assert_eq!(
        encoded,
        br#"{"Deployment":"{\u0022p\u0022:\u0022neoz-20\u0022,\u0022op\u0022:\u0022deploy\u0022}"}"#
    );
}

#[test]
fn test_deserialize_block_1497790_payload() {
    let json_payload = br#"{"nft":{"tokenid":"1"},"settings":{"jd_name":"OG","price":1000000000000000000000,"init_supply":80,"is_transferable":true}}"#;
    let item = JsonSerializer::deserialize(json_payload, 10).expect("should deserialize");
    assert!(item.as_map().is_ok());
}

#[test]
fn serialize_dag_hits_max_size_without_oom_and_rejects_invalid_utf8() {
    let mut item = StackItem::from_byte_string(b"x".to_vec());
    for _ in 0..28 {
        item = StackItem::from_array(vec![item.clone(), item]);
    }
    let err = JsonSerializer::serialize_to_byte_array(&item, 4096)
        .expect_err("exponential DAG must abort cleanly once max_size is exceeded");
    assert!(err.contains("too large"));

    let bad_utf8 = StackItem::from_byte_string(vec![0xff]);
    assert!(JsonSerializer::serialize_to_byte_array(&bad_utf8, 1024).is_err());
}

#[test]
fn deserialize_rejects_duplicate_keys_oversized_int_and_matches_ieee754_double() {
    let dup = JsonSerializer::deserialize(br#"{"a":1,"a":2}"#, 10);
    assert!(dup.is_err(), "duplicate JSON keys must fail");

    let prec = JsonSerializer::deserialize(b"9007199254740993", 10)
        .expect("2^53+1 rounds via IEEE-754 double like C#")
        .as_int()
        .expect("int");
    assert_eq!(prec, BigInt::from(9007199254740992u64));

    let huge = JsonSerializer::deserialize(b"1e100", 10);
    assert!(huge.is_err(), "integer > 32 bytes must fail");

    let long_key = format!(r#"{{"{}":1}}"#, "k".repeat(65));
    assert!(
        JsonSerializer::deserialize(long_key.as_bytes(), 10).is_err(),
        "map key > 64 bytes must fail in JsonSerializer::deserialize"
    );
    let parsed_val: JsonValue = serde_json::from_str(&long_key).expect("valid json");
    assert!(
        JsonSerializer::deserialize_from_json(&parsed_val, 10).is_err(),
        "map key > 64 bytes must fail in JsonSerializer::deserialize_from_json"
    );
}

#[test]
fn deserialize_allows_ten_nested_containers_with_scalar_leaf() {
    let depth10 = "[[[[[[[[[[1]]]]]]]]]]";
    let item = JsonSerializer::deserialize(depth10.as_bytes(), 10)
        .expect("10 nested containers with scalar leaf must succeed");
    assert!(matches!(item, StackItem::Array(_)));

    let depth11 = "[[[[[[[[[[[1]]]]]]]]]]]";
    assert!(
        JsonSerializer::deserialize(depth11.as_bytes(), 10).is_err(),
        "11 nested containers must exceed max_depth = 10"
    );
}

#[test]
fn deserialize_with_max_items_aborts_large_arrays_and_objects_early() {
    let big_array = format!("[{}]", vec!["0"; 5_000].join(","));
    let err = JsonSerializer::deserialize_with_max_items(big_array.as_bytes(), 10, 2048)
        .expect_err("5000-element array must fail at max_items=2048");
    assert!(err.contains("Maximum stack size exceeded"));

    let big_obj_entries: Vec<String> = (0..20_000).map(|i| format!(r#""k{i}":0"#)).collect();
    let big_obj = format!("{{{}}}", big_obj_entries.join(","));
    let err = JsonSerializer::deserialize_with_max_items(big_obj.as_bytes(), 10, 2048)
        .expect_err("20000-key object must fail quickly at max_items=2048");
    assert!(err.contains("Maximum stack size exceeded"));
}

#[test]
fn deserialize_basilisk_uses_decimal_bigint_and_skips_comments() {
    let pre = JsonSerializer::deserialize_with_max_items_for_hardfork(
        b"100000000000000000000000",
        10,
        2048,
        false,
    )
    .unwrap()
    .as_int()
    .unwrap();
    assert_eq!(pre, "99999999999999991611392".parse::<BigInt>().unwrap());

    let post = JsonSerializer::deserialize_with_max_items_for_hardfork(
        b"100000000000000000000000",
        10,
        2048,
        true,
    )
    .unwrap()
    .as_int()
    .unwrap();
    assert_eq!(post, "100000000000000000000000".parse::<BigInt>().unwrap());

    let neg_post =
        JsonSerializer::deserialize_with_max_items_for_hardfork(b"-9.05e28", 10, 2048, true)
            .unwrap()
            .as_int()
            .unwrap();
    assert_eq!(
        neg_post,
        "-90500000000000000000000000000".parse::<BigInt>().unwrap()
    );

    let commented = JsonSerializer::deserialize_with_max_items_for_hardfork(
        b"/* header */ [1, // line comment\n \"a/*not*/b//c\"]",
        10,
        2048,
        true,
    )
    .expect("JSON comments must be skipped like C# JsonCommentHandling.Skip");
    let arr = commented.as_array().unwrap();
    assert_eq!(arr.first().unwrap().as_int().unwrap(), BigInt::from(1));
    assert_eq!(arr.get(1).unwrap().as_bytes().unwrap(), b"a/*not*/b//c");

    assert!(
        JsonSerializer::deserialize_with_max_items_for_hardfork(
            b"/* unterminated",
            10,
            2048,
            true,
        )
        .is_err()
    );

    // Property keys in JsonValue::Object must also consume item budget like C#.
    let big_obj: serde_json::Map<String, serde_json::Value> = (0..1025)
        .map(|i| (format!("k{i}"), serde_json::Value::Null))
        .collect();
    assert!(
        JsonSerializer::deserialize_from_json(&serde_json::Value::Object(big_obj), 10).is_err()
    );
}

#[test]
fn deserialize_from_json_allows_depth_10_primitive_rejects_depth_11() {
    let mut depth10 = serde_json::json!(1);
    for _ in 0..10 {
        depth10 = serde_json::Value::Array(vec![depth10]);
    }
    JsonSerializer::deserialize_from_json(&depth10, 10)
        .expect("10 nested arrays around a primitive must pass at max_depth=10");

    let depth11 = serde_json::Value::Array(vec![depth10]);
    assert!(JsonSerializer::deserialize_from_json(&depth11, 10).is_err());
}

#[test]
fn json_deserialize_rejects_comments_between_key_and_colon() {
    for bad in [
        br#"{"a"/*c*/:1}"#.as_slice(),
        b"{\"a\"//c\n:1}".as_slice(),
        br#"[{"a" /*c*/ : 1}]"#.as_slice(),
    ] {
        assert!(
            JsonSerializer::deserialize_with_max_items_for_hardfork(bad, 10, 2048, true).is_err(),
            "should reject {}",
            String::from_utf8_lossy(bad)
        );
    }
    for ok in [
        br#"{/*c*/"a":1}"#.as_slice(),
        br#"{"a":/*c*/1}"#.as_slice(),
        br#"{"a":"x"/*c*/,"b":2}"#.as_slice(),
    ] {
        assert!(
            JsonSerializer::deserialize_with_max_items_for_hardfork(ok, 10, 2048, true).is_ok(),
            "should allow {}",
            String::from_utf8_lossy(ok)
        );
    }
}

#[test]
fn serialize_enforces_depth_1000_and_rejects_u2028_u2029_line_comments() {
    let mut nested = StackItem::from_int(1);
    for _ in 0..1000 {
        nested = StackItem::from_array(vec![nested]);
    }
    assert!(JsonSerializer::serialize_to_byte_array(&nested, 131_070).is_ok());
    let depth1001 = StackItem::from_array(vec![nested]);
    assert!(JsonSerializer::serialize_to_byte_array(&depth1001, 131_070).is_err());

    let mut deep_map = StackItem::from_int(1);
    for _ in 0..1001 {
        let m = crate::stack_item::Map::new(vec![(StackItem::from_byte_string(b"a"), deep_map)]);
        deep_map = StackItem::Map(m);
    }
    assert!(JsonSerializer::serialize_to_byte_array(&deep_map, 131_070).is_err());

    assert!(
        JsonSerializer::deserialize_with_max_items_for_hardfork(
            b"//\xe2\x80\xa8\n1",
            10,
            2048,
            true,
        )
        .is_err()
    );
    assert!(
        JsonSerializer::deserialize_with_max_items_for_hardfork(b"1//\xe2\x80\xa9", 10, 2048, true)
            .is_err()
    );
    assert!(
        JsonSerializer::deserialize_with_max_items_for_hardfork(
            b"/*\xe2\x80\xa8*/1",
            10,
            2048,
            true,
        )
        .is_ok()
    );
}
