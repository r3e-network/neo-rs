//! Simplified JSONPath compatibility tests.

mod common;

use common::make_object;
use neo_json::{JPathToken, JToken};

#[test]
fn test_json_path_simple_properties() {
    let json = make_object(vec![
        ("name".to_string(), Some(JToken::String("Neo".to_string()))),
        ("version".to_string(), Some(JToken::Number(3.0))),
    ]);

    let tokens = JPathToken::parse("$.name").unwrap();
    let results = JPathToken::evaluate(&tokens, &json).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0], Some(&JToken::String("Neo".to_string())));

    let tokens = JPathToken::parse("$.version").unwrap();
    let results = JPathToken::evaluate(&tokens, &json).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0], Some(&JToken::Number(3.0)));
}

#[test]
fn test_json_path_array_index() {
    let array = JToken::from_array(vec![
        Some(JToken::String("first".to_string())),
        Some(JToken::String("second".to_string())),
        Some(JToken::Number(42.0)),
    ]);
    let json = make_object(vec![("items".to_string(), Some(array))]);

    let tokens = JPathToken::parse("$.items[0]").unwrap();
    let results = JPathToken::evaluate(&tokens, &json).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0], Some(&JToken::String("first".to_string())));

    let tokens = JPathToken::parse("$.items[2]").unwrap();
    let results = JPathToken::evaluate(&tokens, &json).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0], Some(&JToken::Number(42.0)));
}

#[test]
fn test_json_path_wildcard() {
    let array = JToken::from_array(vec![
        Some(JToken::String("a".to_string())),
        Some(JToken::String("b".to_string())),
        Some(JToken::String("c".to_string())),
    ]);
    let json = make_object(vec![("letters".to_string(), Some(array))]);

    let tokens = JPathToken::parse("$.letters[*]").unwrap();
    let results = JPathToken::evaluate(&tokens, &json).unwrap();
    assert_eq!(results.len(), 3);
    assert!(
        results
            .iter()
            .any(|value| *value == Some(&JToken::String("a".to_string())))
    );
    assert!(
        results
            .iter()
            .any(|value| *value == Some(&JToken::String("b".to_string())))
    );
    assert!(
        results
            .iter()
            .any(|value| *value == Some(&JToken::String("c".to_string())))
    );
}

#[test]
fn test_json_path_csharp_operators_and_syntax_checks() {
    let doc = JToken::parse(
        r#"{
            "a": 1,
            "b": 2,
            "items": [
                {"name": "x", "price": 10},
                {"name": "y", "price": 20},
                {"name": "z", "price": 30},
                {"name": "w", "price": 40}
            ]
        }"#,
        16,
    )
    .expect("json");

    // Recursive descent `..`
    let prices = doc.json_path("$..price").expect("..price");
    assert_eq!(prices.to_string(), "[10,20,30,40]");

    // Negative index `$[-1]`
    let last = doc.json_path("$.items[-1].name").expect("[-1]");
    assert_eq!(last.to_string(), r#"["w"]"#);

    // Array slicing `[0:2]` and `[-2:]`
    let first_two = doc.json_path("$.items[0:2]").expect("[0:2]");
    assert_eq!(first_two.len(), 2);
    let last_two = doc.json_path("$.items[-2:]").expect("[-2:]");
    assert_eq!(last_two.len(), 2);

    // Numeric union `[0,2]` and string property union `['a','b']`
    let union_idx = doc.json_path("$.items[0,2].price").expect("[0,2]");
    assert_eq!(union_idx.to_string(), "[10,30]");
    let union_props = doc.json_path("$['a','b']").expect("['a','b']");
    assert_eq!(union_props.to_string(), "[1,2]");

    // Dot wildcard `$.*`
    let wildcard = doc.json_path("$.items[0].*").expect(".*");
    assert_eq!(wildcard.len(), 2);

    // Invalid JSONPath expressions must fail instead of silently succeeding
    for bad in ["$.items.", "$[]", "$.a]", "$.items[-]", "items"] {
        assert!(
            doc.json_path(bad).is_err(),
            "expected error for malformed path {bad}"
        );
    }

    // Exponential bracket union amplification must abort cleanly via LimitExceeded.
    let nested = neo_json::JToken::parse("[[[[[[[[[[0]]]]]]]]]]", 16).expect("nested array");
    let amp_path = format!("${}", "[0,0,0,0]".repeat(10));
    let err = nested
        .json_path(&amp_path)
        .expect_err("4^10 amplification must be capped");
    assert!(
        matches!(err, neo_json::JsonError::LimitExceeded(_)),
        "expected LimitExceeded, got {err:?}"
    );

    // Bounded-result streaming also stops 65.5 KiB * 100k reference amplification without cloning.
    let big_body = format!(r#"[[[[["{}"]]]]]"#, "A".repeat(65_500));
    let big_doc = neo_json::JToken::parse(&big_body, 16).expect("big nested string");
    let fanout_100k = format!("${}", "[0,0,0,0,0,0,0,0,0,0]".repeat(5));
    assert!(matches!(
        big_doc.json_path(&fanout_100k),
        Err(neo_json::JsonError::LimitExceeded(_))
    ));
    assert!(matches!(
        big_doc.json_path_to_bytes_bounded(&fanout_100k, 65_535),
        Err(neo_json::JsonError::LimitExceeded(_))
    ));
    let large_pair = JToken::parse(
        &format!(r#"["{}","{}"]"#, "A".repeat(40_000), "B".repeat(40_000)),
        16,
    )
    .expect("large pair");
    assert!(matches!(
        large_pair.json_path_to_bytes_bounded("$[*]", 65_535),
        Err(neo_json::JsonError::OutputTooLarge(65_535))
    ));
    assert_eq!(
        doc.json_path_to_bytes_bounded("$.items[*].name", 65_535)
            .expect("bounded stream"),
        br#"["x","y","z","w"]"#
    );
}

fn csharp_ut_jpath_fixture() -> JToken {
    JToken::parse(
        r#"{
            "store": {
                "book": [
                    {
                        "category": "reference",
                        "author": "Nigel Rees",
                        "title": "Sayings of the Century",
                        "price": 8.95
                    },
                    {
                        "category": "fiction",
                        "author": "Evelyn Waugh",
                        "title": "Sword of Honour",
                        "price": 12.99
                    },
                    {
                        "category": "fiction",
                        "author": "Herman Melville",
                        "title": "Moby Dick",
                        "isbn": "0-553-21311-3",
                        "price": 8.99
                    },
                    {
                        "category": "fiction",
                        "author": "J. R. R. Tolkien",
                        "title": "The Lord of the Rings",
                        "isbn": "0-395-19395-8",
                        "price": null
                    }
                ],
                "bicycle": {
                    "color": "red",
                    "price": 19.95
                }
            },
            "expensive": 10,
            "data": null
        }"#,
        16,
    )
    .expect("fixture")
}

#[test]
fn csharp_ut_jpath_test_json_path_vectors() {
    let json = csharp_ut_jpath_fixture();

    assert_eq!(
        json.json_path("$.store.book[*].author")
            .unwrap()
            .to_string(),
        r#"["Nigel Rees","Evelyn Waugh","Herman Melville","J. R. R. Tolkien"]"#
    );
    assert_eq!(
        json.json_path("$..author").unwrap().to_string(),
        r#"["Nigel Rees","Evelyn Waugh","Herman Melville","J. R. R. Tolkien"]"#
    );
    assert_eq!(
        json.json_path("$.store.*").unwrap().to_string(),
        r#"[[{"category":"reference","author":"Nigel Rees","title":"Sayings of the Century","price":8.95},{"category":"fiction","author":"Evelyn Waugh","title":"Sword of Honour","price":12.99},{"category":"fiction","author":"Herman Melville","title":"Moby Dick","isbn":"0-553-21311-3","price":8.99},{"category":"fiction","author":"J. R. R. Tolkien","title":"The Lord of the Rings","isbn":"0-395-19395-8","price":null}],{"color":"red","price":19.95}]"#
    );
    assert_eq!(
        json.json_path("$.store..price").unwrap().to_string(),
        "[19.95,8.95,12.99,8.99,null]"
    );
    assert_eq!(
        json.json_path("$..book[2]").unwrap().to_string(),
        r#"[{"category":"fiction","author":"Herman Melville","title":"Moby Dick","isbn":"0-553-21311-3","price":8.99}]"#
    );
    assert_eq!(
        json.json_path("$..book[-2]").unwrap().to_string(),
        r#"[{"category":"fiction","author":"Herman Melville","title":"Moby Dick","isbn":"0-553-21311-3","price":8.99}]"#
    );
    assert_eq!(
        json.json_path("$..book[0,1]").unwrap().to_string(),
        r#"[{"category":"reference","author":"Nigel Rees","title":"Sayings of the Century","price":8.95},{"category":"fiction","author":"Evelyn Waugh","title":"Sword of Honour","price":12.99}]"#
    );
    assert_eq!(
        json.json_path("$..book[:2]").unwrap().to_string(),
        r#"[{"category":"reference","author":"Nigel Rees","title":"Sayings of the Century","price":8.95},{"category":"fiction","author":"Evelyn Waugh","title":"Sword of Honour","price":12.99}]"#
    );
    assert_eq!(
        json.json_path("$..book[1:2]").unwrap().to_string(),
        r#"[{"category":"fiction","author":"Evelyn Waugh","title":"Sword of Honour","price":12.99}]"#
    );
    assert_eq!(
        json.json_path("$..book[-2:]").unwrap().to_string(),
        r#"[{"category":"fiction","author":"Herman Melville","title":"Moby Dick","isbn":"0-553-21311-3","price":8.99},{"category":"fiction","author":"J. R. R. Tolkien","title":"The Lord of the Rings","isbn":"0-395-19395-8","price":null}]"#
    );
    assert_eq!(
        json.json_path("$..book[2:]").unwrap().to_string(),
        r#"[{"category":"fiction","author":"Herman Melville","title":"Moby Dick","isbn":"0-553-21311-3","price":8.99},{"category":"fiction","author":"J. R. R. Tolkien","title":"The Lord of the Rings","isbn":"0-395-19395-8","price":null}]"#
    );
    assert_eq!(
        json.json_path("").unwrap().to_string(),
        r#"[{"store":{"book":[{"category":"reference","author":"Nigel Rees","title":"Sayings of the Century","price":8.95},{"category":"fiction","author":"Evelyn Waugh","title":"Sword of Honour","price":12.99},{"category":"fiction","author":"Herman Melville","title":"Moby Dick","isbn":"0-553-21311-3","price":8.99},{"category":"fiction","author":"J. R. R. Tolkien","title":"The Lord of the Rings","isbn":"0-395-19395-8","price":null}],"bicycle":{"color":"red","price":19.95}},"expensive":10,"data":null}]"#
    );
    assert_eq!(
        json.json_path("$.*").unwrap().to_string(),
        r#"[{"book":[{"category":"reference","author":"Nigel Rees","title":"Sayings of the Century","price":8.95},{"category":"fiction","author":"Evelyn Waugh","title":"Sword of Honour","price":12.99},{"category":"fiction","author":"Herman Melville","title":"Moby Dick","isbn":"0-553-21311-3","price":8.99},{"category":"fiction","author":"J. R. R. Tolkien","title":"The Lord of the Rings","isbn":"0-395-19395-8","price":null}],"bicycle":{"color":"red","price":19.95}},10,null]"#
    );
    assert_eq!(json.json_path("$..invalidfield").unwrap().to_string(), "[]");
}

#[test]
fn csharp_ut_jpath_test_oom_max_depth_and_invalid_format() {
    // TestOOM: 6 steps of 65 elements each hits maxObjects=1024.
    let filter = format!("${}", format!("[0{}]", ",0".repeat(64)).repeat(6));
    let nested = JToken::parse("[[[[[[{}]]]]]]", 16).expect("nested");
    assert!(matches!(
        nested.json_path(&filter),
        Err(neo_json::JsonError::LimitExceeded(_))
    ));

    // TestMaxDepth: $..book (BFS 5 levels) + [*] (6) + .author (7 > maxDepth=6).
    let json = csharp_ut_jpath_fixture();
    assert!(matches!(
        json.json_path("$..book[*].author"),
        Err(neo_json::JsonError::LimitExceeded(_))
    ));

    // TestInvalidFormat cases from C# UT_JPath.cs
    for invalid in [
        "$..*",
        "..book",
        "$..",
        "@#$%^&*()",
        "$.store.book[",
        "$.store.book)]",
        "$.store.book=>2",
        "$.store.'book'",
        "$.store.[book]",
        "$.store.book[?(@.price<",
        "$..*..author",
        "$.store.book.length()",
        "$.store.book[?(@.price)]",
        "$.store.book[*],$.invalid",
        "$.store.book[\\]",
        "$.store.'b?ook'",
        "$.store.book[?(@.price AND @.title)]",
        "$.store.book[?(@.price[?(@ < 10)])]",
        "$..@.book",
        "$.store.book..[0]",
        "$.store.book[(@.length-1)]",
    ] {
        assert!(
            matches!(json.json_path(invalid), Err(neo_json::JsonError::Format(_))),
            "expected Format error for {invalid}"
        );
    }
}

#[test]
fn jpath_fanout_bomb_rejects_early_and_recursive_descent_is_indexed() {
    // 1. Fan-out bomb: 1,000 duplicate references to a 10,000-element array followed by `.*`
    // must fail cleanly at MAX_JPATH_OBJECTS (1024) without materializing 10M entries.
    let inner = JToken::Array(
        (0..10_000)
            .map(|i| JToken::Number(f64::from(i)))
            .collect::<Vec<_>>()
            .into(),
    );
    let doc = JToken::Array(
        vec![Some(JToken::Array(
            vec![Some(JToken::Array(vec![Some(inner)].into()))].into(),
        ))]
        .into(),
    );
    let filter = format!("${}.*", "[0,0,0,0,0,0,0,0,0,0]".repeat(3));
    let started = std::time::Instant::now();
    assert!(matches!(
        doc.json_path(&filter),
        Err(neo_json::JsonError::LimitExceeded(_))
    ));
    assert!(started.elapsed().as_millis() < 500);

    // 2. Recursive descent `..target` on a 1,000-key object runs via O(1) property lookup.
    let mut big_obj = neo_json::JObject::new();
    for i in 0..1_000 {
        big_obj.insert(format!("k{i}"), JToken::Number(f64::from(i)));
    }
    big_obj.insert("needle".to_string(), JToken::Number(42.0));
    let big_doc = JToken::Array(vec![Some(JToken::Object(big_obj))].into());
    let found = big_doc.json_path("$..needle").expect("recursive descent");
    assert_eq!(found.to_string(), "[42]");
}

#[test]
fn deep_jtoken_drop_format_and_parse_cap_do_not_overflow_stack() {
    // Parsing beyond safe nest limit fails cleanly instead of blowing the native stack.
    let too_deep = format!("{}{}", "[".repeat(600), "]".repeat(600));
    assert!(JToken::parse(&too_deep, usize::MAX).is_err());

    // serde_json::from_str::<JToken> also enforces depth bounds.
    let over_128 = format!("{}{}", "[".repeat(200), "]".repeat(200));
    assert!(serde_json::from_str::<JToken>(&over_128).is_err());

    // Programmatic 50,000-deep nesting formats & drops cleanly on a 1 MiB stack.
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| {
            let mut deep = JToken::Null;
            for _ in 0..50_000 {
                deep = JToken::Array(vec![Some(deep)].into());
            }
            let rendered = deep.to_string();
            assert_eq!(rendered.len(), 50_000 * 2 + 4);
            drop(deep);
        })
        .expect("spawn")
        .join()
        .expect("50k deep JToken format and drop should not overflow 1 MiB stack");
}
