use super::{JToken, ParseLimits};
use crate::JsonError;

fn limits(
    max_input_bytes: usize,
    max_string_length: usize,
    max_members: usize,
    max_total_nodes: usize,
) -> ParseLimits {
    ParseLimits::new(
        max_input_bytes,
        max_string_length,
        max_members,
        max_total_nodes,
    )
}

#[test]
fn default_limits_accept_small_documents() {
    assert_eq!(JToken::parse("0", 1).expect("scalar"), JToken::Number(0.0));
    assert!(JToken::parse("[0]", 2).is_ok());
    assert!(JToken::parse_bytes(br#"{"a":[1,2,3],"b":null}"#, 3).is_ok());
}

#[test]
fn input_byte_budget_rejects_before_deserializing() {
    let err = JToken::parse_bytes_with_limits(b"[1,2,3]", 4, limits(4, 64, 64, 64))
        .expect_err("input over budget");
    match err {
        JsonError::LimitExceeded(message) => {
            assert!(message.contains("exceeds maximum of 4 bytes"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn string_length_budget_rejects_long_values_and_keys() {
    let err = JToken::parse_with_limits("\"abcdef\"", 4, limits(1024, 3, 64, 64))
        .expect_err("string over budget");
    assert!(
        err.to_string()
            .contains("String length 6 exceeds maximum of 3")
    );

    let err = JToken::parse_with_limits(r#"{"abcdef":1}"#, 4, limits(1024, 3, 64, 64))
        .expect_err("key over budget");
    assert!(
        err.to_string()
            .contains("String length 6 exceeds maximum of 3")
    );
}

#[test]
fn member_budget_rejects_wide_containers() {
    let err = JToken::parse_with_limits("[1,2,3,4]", 4, limits(1024, 64, 3, 64))
        .expect_err("array too wide");
    assert!(
        err.to_string()
            .contains("member count 4 exceeds maximum of 3")
    );

    let err = JToken::parse_with_limits(r#"{"a":1,"b":2,"c":3}"#, 4, limits(1024, 64, 2, 64))
        .expect_err("object too wide");
    assert!(
        err.to_string()
            .contains("member count 3 exceeds maximum of 2")
    );
}

#[test]
fn node_budget_rejects_oversized_documents() {
    let err = JToken::parse_with_limits("[1,2,3]", 4, limits(1024, 64, 64, 3))
        .expect_err("too many nodes");
    assert!(err.to_string().contains("Exceeded maximum node count (3)"));
}

#[test]
fn unbounded_limits_accept_any_document() {
    let token = JToken::parse_with_limits("[[1,2],[3]]", 8, ParseLimits::unbounded())
        .expect("unbounded parse");
    assert!(!token.to_string_value().is_empty());
}
