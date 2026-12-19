//! JSONPath filter execution for oracle responses.

use crate::state_service::oracle::error::OracleServiceError;
use crate::state_service::oracle::jpath::evaluate_json_path;
use neo_primitives::codec::json::{JsonError, parse_strict_str, write_csharp_json_slice_bounded};
use neo_protocol::payloads::oracle_response::MAX_RESULT_SIZE;
use serde_json::Value;

/// Maximum nesting depth for JSON parsing in oracle filters.
pub const FILTER_MAX_NEST: usize = 64;

/// Applies a JSONPath filter to the input string.
///
/// If `filter` is `None` or empty, returns the raw input bytes.
/// Otherwise parses the input as JSON, evaluates the JSONPath expression, and
/// streams the result directly into a byte buffer capped at [`MAX_RESULT_SIZE`].
pub fn filter_json(input: &str, filter: Option<&str>) -> Result<Vec<u8>, OracleServiceError> {
    if filter.is_none_or(str::is_empty) {
        return Ok(input.as_bytes().to_vec());
    }

    let token = parse_strict_str(input, FILTER_MAX_NEST)
        .map_err(|err| OracleServiceError::Processing(err.to_string()))?;
    if matches!(token, Value::Null) {
        return Err(OracleServiceError::Processing(
            "Cannot apply JSONPath filter to null JSON root".to_string(),
        ));
    }
    let matches = evaluate_json_path(filter.unwrap_or(""), &token)
        .map_err(|err| OracleServiceError::Processing(err.to_string()))?;
    write_csharp_json_slice_bounded(&matches, MAX_RESULT_SIZE).map_err(|err| match err {
        JsonError::OutputTooLarge(limit) => OracleServiceError::ResponseTooLarge(format!(
            "JSONPath result serialized length exceeded maximum of {limit} bytes"
        )),
        other => OracleServiceError::Processing(other.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_matches_csharp_examples() {
        let json = r#"
        {
            "Stores": ["Lambton Quay",  "Willis Street"],
            "Manufacturers": [{
                "Name": "Acme Co",
                "Products": [{ "Name": "Anvil", "Price": 50 }]
            },{
                "Name": "Contoso",
                "Products": [
                    { "Name": "Elbow Grease", "Price": 99.95 },
                    { "Name": "Headlight Fluid", "Price": 4 }
                ]
            }]
        }
        "#;

        assert_eq!(
            r#"["Acme Co"]"#,
            String::from_utf8(filter_json(json, Some("$.Manufacturers[0].Name")).unwrap()).unwrap()
        );
        assert_eq!(
            "[50]",
            String::from_utf8(
                filter_json(json, Some("$.Manufacturers[0].Products[0].Price")).unwrap()
            )
            .unwrap()
        );
        assert_eq!(
            r#"["Elbow Grease"]"#,
            String::from_utf8(
                filter_json(json, Some("$.Manufacturers[1].Products[0].Name")).unwrap()
            )
            .unwrap()
        );
        assert_eq!(
            r#"[{"Name":"Elbow Grease","Price":99.95}]"#,
            String::from_utf8(filter_json(json, Some("$.Manufacturers[1].Products[0]")).unwrap())
                .unwrap()
        );
        assert_eq!(
            "[50,99.95,4]",
            String::from_utf8(filter_json(json, Some("$..Price")).unwrap()).unwrap()
        );
        assert_eq!(
            r#"["Headlight Fluid"]"#,
            String::from_utf8(
                filter_json(json, Some("$.Manufacturers[-1].Products[-1].Name")).unwrap()
            )
            .unwrap()
        );
        assert_eq!(
            r#"[{"Name":"Elbow Grease","Price":99.95},{"Name":"Headlight Fluid","Price":4}]"#,
            String::from_utf8(filter_json(json, Some("$.Manufacturers[1].Products[0:2]")).unwrap())
                .unwrap()
        );
        assert!(filter_json(json, Some("$.Manufacturers[")).is_err());
    }

    #[test]
    fn filter_returns_raw_bytes_when_no_filter() {
        let input = r#"{"key": "value"}"#;
        assert_eq!(filter_json(input, None).unwrap(), input.as_bytes().to_vec());
        assert_eq!(
            filter_json(input, Some("")).unwrap(),
            input.as_bytes().to_vec()
        );
    }

    #[test]
    fn filter_maps_jpath_limits_to_error_and_byte_overflow_to_response_too_large() {
        // Depth > 6 and objects > 1024 map to OracleServiceError::Processing (OracleResponseCode::Error),
        // matching C# OracleService.Filter catch-all behavior.
        let path = format!("${}", "[0,0,0,0]".repeat(10));
        let err = filter_json("[[[[[[[[[[0]]]]]]]]]]", Some(&path))
            .expect_err("must reject 4^10 fan-out");
        assert!(
            matches!(err, OracleServiceError::Processing(_)),
            "JPath limit must map to Processing/Error, got: {err:?}"
        );

        let big_body = format!(r#"[[[[["{}"]]]]]"#, "A".repeat(65_500));
        let fanout_100k = format!("${}", "[0,0,0,0,0,0,0,0,0,0]".repeat(5));
        let err = filter_json(&big_body, Some(&fanout_100k))
            .expect_err("must reject 100k fan-out via maxObjects");
        assert!(
            matches!(err, OracleServiceError::Processing(_)),
            "JPath maxObjects must map to Processing/Error, got: {err:?}"
        );

        // Actual serialized byte overflow > MAX_RESULT_SIZE maps to ResponseTooLarge.
        let large_pair = format!(r#"["{}","{}"]"#, "A".repeat(40_000), "B".repeat(40_000));
        let err = filter_json(&large_pair, Some("$[*]"))
            .expect_err("must reject serialized output > MAX_RESULT_SIZE");
        assert!(
            matches!(err, OracleServiceError::ResponseTooLarge(_)),
            "serialized byte overflow must map to ResponseTooLarge, got: {err:?}"
        );

        // Syntax errors remain Processing errors (OracleResponseCode::Error).
        let syntax_err = filter_json("{}", Some("$.[bad")).expect_err("invalid path");
        assert!(matches!(syntax_err, OracleServiceError::Processing(_)));

        // Null root JSON with non-empty filter maps to Processing (C# NullReferenceException -> Error).
        let null_err = filter_json("null", Some("$.x")).expect_err("null root");
        assert!(matches!(null_err, OracleServiceError::Processing(_)));
    }
}
