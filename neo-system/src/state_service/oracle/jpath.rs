//! JSONPath evaluation directly over [`serde_json::Value`], matching C#
//! `Neo.Json.JPathToken` without allocating a duplicate DOM tree.

use neo_primitives::codec::json::{JsonError, parse_strict_str};
use serde_json::Value;

/// Maximum JSONPath descent depth (C# `JPathToken.ProcessJsonPath` `maxDepth = 6`).
pub(crate) const MAX_JPATH_DEPTH: usize = 6;

/// Maximum number of objects held at any JSONPath evaluation step (C# `maxObjects = 1024`).
pub(crate) const MAX_JPATH_OBJECTS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenType {
    Root,
    Dot,
    LeftBracket,
    RightBracket,
    Asterisk,
    Comma,
    Colon,
    Identifier,
    String,
    Number,
}

#[derive(Clone, Debug)]
struct JPathToken {
    token_type: TokenType,
    content: Option<String>,
}

/// Evaluates `expr` against `root` and returns matching borrowed sub-values.
pub(crate) fn evaluate_json_path<'a>(
    expr: &str,
    root: &'a Value,
) -> Result<Vec<&'a Value>, JsonError> {
    if expr.is_empty() {
        return Ok(vec![root]);
    }
    let tokens = parse(expr)?;
    evaluate(&tokens, root)
}

fn parse(expr: &str) -> Result<Vec<JPathToken>, JsonError> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = expr.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let mut token = JPathToken {
            token_type: TokenType::Root,
            content: None,
        };
        match chars[i] {
            '$' => token.token_type = TokenType::Root,
            '.' => token.token_type = TokenType::Dot,
            '[' => token.token_type = TokenType::LeftBracket,
            ']' => token.token_type = TokenType::RightBracket,
            '*' => token.token_type = TokenType::Asterisk,
            ',' => token.token_type = TokenType::Comma,
            ':' => token.token_type = TokenType::Colon,
            '\'' => {
                token.token_type = TokenType::String;
                let (content, len) = parse_string(&chars, i + 1)?;
                token.content = Some(content);
                i += len + 1;
            }
            '_' | 'a'..='z' | 'A'..='Z' => {
                token.token_type = TokenType::Identifier;
                let (content, len) = parse_identifier(&chars, i);
                token.content = Some(content);
                i += len - 1;
            }
            '-' | '0'..='9' => {
                token.token_type = TokenType::Number;
                let (content, len) = parse_number(&chars, i);
                token.content = Some(content);
                i += len - 1;
            }
            ch => {
                return Err(JsonError::format(format!(
                    "Invalid character '{ch}' at position {i}"
                )));
            }
        }
        tokens.push(token);
        i += 1;
    }
    Ok(tokens)
}

fn parse_string(chars: &[char], start: usize) -> Result<(String, usize), JsonError> {
    let mut end = start;
    while end < chars.len() {
        if chars[end] == '\'' {
            return Ok((chars[start..end].iter().collect(), end - start));
        }
        end += 1;
    }
    Err(JsonError::format("Unterminated string literal in JSONPath"))
}

fn parse_identifier(chars: &[char], start: usize) -> (String, usize) {
    let mut end = start;
    while end < chars.len() {
        match chars[end] {
            '_' | 'a'..='z' | 'A'..='Z' | '0'..='9' => end += 1,
            _ => break,
        }
    }
    (chars[start..end].iter().collect(), end - start)
}

fn parse_number(chars: &[char], start: usize) -> (String, usize) {
    let mut end = start + 1;
    while end < chars.len() && chars[end].is_ascii_digit() {
        end += 1;
    }
    (chars[start..end].iter().collect(), end - start)
}

fn dequeue<'t>(tokens: &'t [JPathToken], cursor: &mut usize) -> Result<&'t JPathToken, JsonError> {
    let token = tokens
        .get(*cursor)
        .ok_or_else(|| JsonError::format("Unexpected end of expression"))?;
    *cursor += 1;
    Ok(token)
}

fn decode_string_token(token: &JPathToken) -> Result<String, JsonError> {
    let raw = token
        .content
        .as_deref()
        .ok_or_else(|| JsonError::format("String token missing content"))?;
    let quoted = format!("\"{raw}\"");
    let parsed = parse_strict_str(&quoted, 64)
        .map_err(|_| JsonError::format(format!("Invalid string literal in JSONPath: '{raw}'")))?;
    match parsed {
        Value::String(s) => Ok(s),
        _ => Err(JsonError::format("Expected string literal in JSONPath")),
    }
}

fn parse_i32_token(token: &JPathToken) -> Result<i32, JsonError> {
    let s = token
        .content
        .as_deref()
        .ok_or_else(|| JsonError::format("Number token missing content"))?;
    s.parse::<i32>()
        .map_err(|_| JsonError::format(format!("Invalid integer '{s}' in JSONPath")))
}

fn evaluate<'a>(tokens: &[JPathToken], root: &'a Value) -> Result<Vec<&'a Value>, JsonError> {
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    if tokens[0].token_type != TokenType::Root {
        return Err(JsonError::format("JSONPath expression must start with '$'"));
    }

    let mut objects = vec![root];
    let mut cursor = 1;
    let mut max_depth = MAX_JPATH_DEPTH;

    while cursor < tokens.len() {
        let token = dequeue(tokens, &mut cursor)?;
        match token.token_type {
            TokenType::Dot => process_dot(&mut objects, &mut max_depth, tokens, &mut cursor)?,
            TokenType::LeftBracket => {
                process_bracket(&mut objects, &mut max_depth, tokens, &mut cursor)?;
            }
            other => return Err(JsonError::format(format!("Unexpected token {other:?}"))),
        }
    }
    Ok(objects)
}

fn process_dot(
    objects: &mut Vec<&Value>,
    max_depth: &mut usize,
    tokens: &[JPathToken],
    cursor: &mut usize,
) -> Result<(), JsonError> {
    let token = dequeue(tokens, cursor)?;
    match token.token_type {
        TokenType::Asterisk => descent_all(objects, max_depth),
        TokenType::Dot => process_recursive_descent(objects, max_depth, tokens, cursor),
        TokenType::Identifier => {
            let name = token
                .content
                .as_deref()
                .ok_or_else(|| JsonError::format("Identifier token missing content"))?;
            descent_names(objects, max_depth, &[name.to_owned()])
        }
        other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
    }
}

fn process_bracket(
    objects: &mut Vec<&Value>,
    max_depth: &mut usize,
    tokens: &[JPathToken],
    cursor: &mut usize,
) -> Result<(), JsonError> {
    let token = dequeue(tokens, cursor)?;
    match token.token_type {
        TokenType::Asterisk => {
            let right = dequeue(tokens, cursor)?;
            if right.token_type != TokenType::RightBracket {
                return Err(JsonError::format(format!(
                    "Unexpected token {:?}",
                    right.token_type
                )));
            }
            descent_all(objects, max_depth)
        }
        TokenType::Colon => process_slice(objects, max_depth, tokens, cursor, 0),
        TokenType::Number => {
            let first_num = parse_i32_token(token)?;
            let next = dequeue(tokens, cursor)?;
            match next.token_type {
                TokenType::Colon => process_slice(objects, max_depth, tokens, cursor, first_num),
                TokenType::Comma => process_union(objects, max_depth, tokens, cursor, token),
                TokenType::RightBracket => descent_indexes(objects, max_depth, &[first_num]),
                other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
            }
        }
        TokenType::String => {
            let next = dequeue(tokens, cursor)?;
            match next.token_type {
                TokenType::Comma => process_union(objects, max_depth, tokens, cursor, token),
                TokenType::RightBracket => {
                    let name = decode_string_token(token)?;
                    descent_names(objects, max_depth, &[name])
                }
                other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
            }
        }
        other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
    }
}

fn process_recursive_descent(
    objects: &mut Vec<&Value>,
    max_depth: &mut usize,
    tokens: &[JPathToken],
    cursor: &mut usize,
) -> Result<(), JsonError> {
    let token = dequeue(tokens, cursor)?;
    if token.token_type != TokenType::Identifier {
        return Err(JsonError::format(format!(
            "Unexpected token {:?}",
            token.token_type
        )));
    }
    let target = token
        .content
        .as_deref()
        .ok_or_else(|| JsonError::format("Identifier token missing content"))?;

    let mut results = Vec::new();
    while !objects.is_empty() {
        for item in objects.iter() {
            if let Value::Object(obj) = item
                && let Some(value) = obj.get(target)
            {
                push_bounded(&mut results, value)?;
            }
        }
        descent_all(objects, max_depth)?;
    }
    *objects = results;
    Ok(())
}

fn process_slice(
    objects: &mut Vec<&Value>,
    max_depth: &mut usize,
    tokens: &[JPathToken],
    cursor: &mut usize,
    start: i32,
) -> Result<(), JsonError> {
    let token = dequeue(tokens, cursor)?;
    match token.token_type {
        TokenType::Number => {
            let end = parse_i32_token(token)?;
            let next = dequeue(tokens, cursor)?;
            if next.token_type != TokenType::RightBracket {
                return Err(JsonError::format(format!(
                    "Unexpected token {:?}",
                    next.token_type
                )));
            }
            descent_range(objects, max_depth, start, end)
        }
        TokenType::RightBracket => descent_range(objects, max_depth, start, 0),
        other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
    }
}

fn process_union(
    objects: &mut Vec<&Value>,
    max_depth: &mut usize,
    tokens: &[JPathToken],
    cursor: &mut usize,
    first: &JPathToken,
) -> Result<(), JsonError> {
    let mut items = vec![first];
    loop {
        let token = dequeue(tokens, cursor)?;
        if token.token_type != first.token_type {
            return Err(JsonError::format(format!(
                "Unexpected token {:?} != {:?}",
                token.token_type, first.token_type
            )));
        }
        items.push(token);
        let sep = dequeue(tokens, cursor)?;
        match sep.token_type {
            TokenType::RightBracket => break,
            TokenType::Comma => {}
            other => {
                return Err(JsonError::format(format!(
                    "Unexpected token {other:?} != {:?}",
                    TokenType::Comma
                )));
            }
        }
    }

    match first.token_type {
        TokenType::Number => {
            let indexes = items
                .into_iter()
                .map(parse_i32_token)
                .collect::<Result<Vec<_>, _>>()?;
            descent_indexes(objects, max_depth, &indexes)
        }
        TokenType::String => {
            let names = items
                .into_iter()
                .map(decode_string_token)
                .collect::<Result<Vec<_>, _>>()?;
            descent_names(objects, max_depth, &names)
        }
        other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
    }
}

fn begin_descent(max_depth: &mut usize) -> Result<(), JsonError> {
    if *max_depth == 0 {
        return Err(JsonError::LimitExceeded("Exceeded max depth".to_string()));
    }
    *max_depth -= 1;
    Ok(())
}

fn push_bounded<'a>(out: &mut Vec<&'a Value>, value: &'a Value) -> Result<(), JsonError> {
    if out.len() >= MAX_JPATH_OBJECTS {
        return Err(JsonError::LimitExceeded("maxObjects".to_string()));
    }
    out.push(value);
    Ok(())
}

fn finish_descent<'a>(objects: &mut Vec<&'a Value>, next: Vec<&'a Value>) -> Result<(), JsonError> {
    if next.len() > MAX_JPATH_OBJECTS {
        return Err(JsonError::LimitExceeded("maxObjects".to_string()));
    }
    *objects = next;
    Ok(())
}

fn descent_all(objects: &mut Vec<&Value>, max_depth: &mut usize) -> Result<(), JsonError> {
    begin_descent(max_depth)?;
    let mut next = Vec::new();
    for item in objects.iter() {
        match item {
            Value::Array(arr) => {
                for child in arr {
                    push_bounded(&mut next, child)?;
                }
            }
            Value::Object(obj) => {
                for (_, value) in obj {
                    push_bounded(&mut next, value)?;
                }
            }
            _ => {}
        }
    }
    finish_descent(objects, next)
}

fn descent_names(
    objects: &mut Vec<&Value>,
    max_depth: &mut usize,
    names: &[String],
) -> Result<(), JsonError> {
    begin_descent(max_depth)?;
    let mut next = Vec::new();
    for item in objects.iter() {
        if let Value::Object(obj) = item {
            for name in names {
                if let Some(value) = obj.get(name.as_str()) {
                    push_bounded(&mut next, value)?;
                }
            }
        }
    }
    finish_descent(objects, next)
}

fn descent_indexes(
    objects: &mut Vec<&Value>,
    max_depth: &mut usize,
    indexes: &[i32],
) -> Result<(), JsonError> {
    begin_descent(max_depth)?;
    let mut next = Vec::new();
    for item in objects.iter() {
        if let Value::Array(arr) = item {
            let count = arr.len() as i64;
            for &idx in indexes {
                let resolved = if idx >= 0 {
                    i64::from(idx)
                } else {
                    i64::from(idx) + count
                };
                if resolved >= 0 && resolved < count {
                    push_bounded(&mut next, &arr[resolved as usize])?;
                }
            }
        }
    }
    finish_descent(objects, next)
}

fn descent_range(
    objects: &mut Vec<&Value>,
    max_depth: &mut usize,
    start: i32,
    end: i32,
) -> Result<(), JsonError> {
    begin_descent(max_depth)?;
    let mut next = Vec::new();
    for item in objects.iter() {
        if let Value::Array(arr) = item {
            let count = arr.len() as i64;
            let mut i_start = if start >= 0 {
                i64::from(start)
            } else {
                i64::from(start) + count
            };
            if i_start < 0 {
                i_start = 0;
            }
            let i_end = if end > 0 {
                i64::from(end)
            } else {
                i64::from(end) + count
            };
            let take = (i_end - i_start).max(0) as usize;
            for child in arr.iter().skip(i_start as usize).take(take) {
                push_bounded(&mut next, child)?;
            }
        }
    }
    finish_descent(objects, next)
}
