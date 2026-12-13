//! Edge-case regression tests for the Neo JSON parser and serializer.

use neo_json::{JToken, JsonError, MAX_SAFE_INTEGER, MIN_SAFE_INTEGER};

#[test]
fn duplicate_properties_and_trailing_content_are_rejected() {
    let duplicate = JToken::parse(r#"{"a":1,"a":2}"#, 16).unwrap_err();
    assert!(duplicate.to_string().contains("Duplicate property name: a"));

    let trailing = JToken::parse("true false", 16).unwrap_err();
    assert!(matches!(trailing, JsonError::Serde(_)));
}

#[test]
fn nesting_limit_is_enforced_at_the_exact_boundary() {
    // C# Utf8JsonReader: MaxDepth = 0 defaults to 64; MaxDepth = k allows k container levels,
    // and scalars do not consume an extra container depth level.
    assert!(JToken::parse("0", 0).is_ok());
    assert!(JToken::parse("0", 1).is_ok());
    assert!(JToken::parse("[0]", 1).is_ok());
    let error = JToken::parse("[[0]]", 1).unwrap_err();
    assert!(error.to_string().contains("Exceeded max depth"));
    assert!(JToken::parse("[[0]]", 2).is_ok());
    assert!(JToken::parse("[[[0]]]", 2).is_err());
}

#[test]
fn csharp_utf8_json_writer_escaping_numbers_and_comments_parity() {
    let parsed = JToken::parse(
        "/* header */\n{\"a\":\"\\\"<&>'+`\\u0080😀\"}\n// tail\n",
        16,
    )
    .expect("comments skipped");
    assert_eq!(
        parsed.to_string_formatted(false).unwrap(),
        r#"{"a":"\u0022\u003C\u0026\u003E\u0027\u002B\u0060\u0080\uD83D\uDE00"}"#
    );
    assert_eq!(
        JToken::Number(-0.0).to_string_formatted(false).unwrap(),
        "-0"
    );
    assert_eq!(
        JToken::Number(1e16).to_string_formatted(false).unwrap(),
        "10000000000000000"
    );
    assert_eq!(
        JToken::Number(1e17).to_string_formatted(false).unwrap(),
        "1E+17"
    );
    assert_eq!(
        JToken::Number(1e-4).to_string_formatted(false).unwrap(),
        "0.0001"
    );
    assert_eq!(
        JToken::Number(1e-5).to_string_formatted(false).unwrap(),
        "1E-05"
    );
    assert_eq!(
        JToken::Number(-9.05e28).to_string_formatted(false).unwrap(),
        "-9.05E+28"
    );
    assert_eq!(
        String::from_utf8(parsed.json_path_to_bytes_bounded("$.a", 1024).unwrap()).unwrap(),
        r#"["\u0022\u003C\u0026\u003E\u0027\u002B\u0060\u0080\uD83D\uDE00"]"#
    );
}

#[test]
fn safe_integer_boundaries_round_trip_without_precision_loss() {
    for value in [MIN_SAFE_INTEGER, MAX_SAFE_INTEGER] {
        let token = JToken::parse(&value.to_string(), 16).expect("safe integer");
        assert_eq!(token.try_as_number().unwrap(), value as f64);
        assert_eq!(token.to_string(), value.to_string());
        assert_eq!(
            JToken::parse(&token.to_string(), 16).expect("round trip"),
            token
        );
    }
}

#[test]
fn int32_conversion_checks_type_integrality_and_range() {
    assert_eq!(
        JToken::Number(f64::from(i32::MIN)).try_as_int32().unwrap(),
        i32::MIN
    );
    assert_eq!(
        JToken::Number(f64::from(i32::MAX)).try_as_int32().unwrap(),
        i32::MAX
    );
    assert!(matches!(
        JToken::Number(f64::from(i32::MAX) + 1.0).try_as_int32(),
        Err(JsonError::Overflow(_))
    ));
    assert!(matches!(
        JToken::Number(1.5).try_as_int32(),
        Err(JsonError::InvalidCast(_))
    ));
    assert!(matches!(
        JToken::String("1".into()).try_as_int32(),
        Err(JsonError::InvalidCast(_))
    ));
}

#[test]
fn unicode_escapes_and_controls_round_trip() {
    let token = JToken::parse(r#""\uD83D\uDE00\n\t""#, 16).expect("unicode");
    assert_eq!(token.as_string().as_deref(), Some("😀\n\t"));
    let encoded = token.to_string();
    assert!(encoded.contains("\\n") && encoded.contains("\\t"));
    assert_eq!(JToken::parse(&encoded, 16).unwrap(), token);
    assert!(JToken::parse(r#""\uD83D""#, 16).is_err());
}

#[test]
fn explicit_null_and_absent_optional_entries_both_serialize_as_null() {
    let parsed = JToken::parse("[null]", 16).expect("null array");
    assert_eq!(parsed.get_index(0).unwrap(), Some(&JToken::Null));

    let optional = JToken::from_array(vec![None, Some(JToken::Null)]);
    assert_eq!(optional.to_string(), "[null,null]");
}

#[test]
fn object_property_order_is_stable_across_serialization() {
    let token = JToken::parse(r#"{"b":1,"a":2}"#, 16).expect("object");
    assert_eq!(token.to_string(), r#"{"b":1,"a":2}"#);
    assert_eq!(JToken::parse(&token.to_string(), 16).unwrap(), token);
}

#[test]
fn writer_and_byte_serialization_match_display_output() {
    let token = JToken::parse(r#"{"items":[1,true,null],"text":"neo"}"#, 16).unwrap();
    let bytes = token.to_byte_array(false).unwrap();
    let mut writer = Vec::new();
    token.write(&mut writer, false).unwrap();
    assert_eq!(writer, bytes);
    assert_eq!(String::from_utf8(bytes).unwrap(), token.to_string());

    let pretty = token.to_string_formatted(true).unwrap();
    assert!(pretty.contains('\n'));
    assert_eq!(JToken::parse(&pretty, 16).unwrap(), token);
}

#[test]
fn scalar_accessors_do_not_silently_accept_unrelated_container_types() {
    assert_eq!(JToken::Boolean(true).as_number(), Some(1.0));
    assert_eq!(JToken::String("2.5".into()).as_number(), Some(2.5));
    assert_eq!(JToken::String("not-a-number".into()).as_number(), None);
    assert!(matches!(
        JToken::Null.get_index(0),
        Err(JsonError::NotSupported(_))
    ));
    assert!(matches!(
        JToken::from_array(vec![]).get_property("key"),
        Err(JsonError::NotSupported(_))
    ));
}

#[test]
fn empty_json_path_returns_the_original_token() {
    let token = JToken::parse(r#"{"a":[1,2]}"#, 16).expect("object");
    let result = token.json_path("").expect("identity path");
    assert_eq!(result.len(), 1);
    assert_eq!(result.get(0), Some(&token));
}

#[test]
fn csharp_comment_crlf_boolean_number_depth_and_display_parity() {
    use neo_json::{JArray, JObject};

    // 1. Line comment ends at '\r' in CRLF inputs.
    let parsed = JToken::parse("// line comment\r{\"ok\":true}", 16).expect("CR terminates //");
    assert_eq!(
        parsed.get_property("ok").unwrap(),
        Some(&JToken::Boolean(true))
    );

    // 2. Empty containers are truthy in C# JToken.AsBoolean().
    assert!(JToken::Array(JArray::new()).as_boolean());
    assert!(JToken::Object(JObject::new()).as_boolean());
    assert!(!JToken::Null.as_boolean());

    // 3. String AsNumber() matches C# JString.AsNumber() ("" -> 0.0, whitespace trimmed).
    assert_eq!(JToken::String(String::new()).as_number(), Some(0.0));
    assert_eq!(
        JToken::String("  42.5 \r\n".to_string()).as_number(),
        Some(42.5)
    );
    assert_eq!(JToken::String("   ".to_string()).as_number(), None);

    // 4. Depth > 128 succeeds when explicit max_nest allows it.
    let depth = 150;
    let deep = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    assert!(JToken::parse(&deep, depth).is_ok());

    // 5. Display on JToken / JObject / JArray uses C# escaping and non-finite JNumber formatting.
    let mut obj = JObject::new();
    obj.insert("a+b".to_string(), JToken::String("x+y".to_string()));
    assert_eq!(obj.to_string(), r#"{"a\u002Bb":"x\u002By"}"#);
    let arr = JArray::from_vec(vec![Some(JToken::String("1<2".to_string()))]);
    assert_eq!(arr.to_string(), r#"["1\u003C2"]"#);
    assert_eq!(JToken::Number(f64::NAN).to_string(), "NaN");
    assert_eq!(JToken::Number(f64::INFINITY).to_string(), "Infinity");
    assert_eq!(JToken::Number(f64::NEG_INFINITY).to_string(), "-Infinity");
}
