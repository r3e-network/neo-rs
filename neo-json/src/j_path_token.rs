//! `JPathToken` - matches C# Neo.Json.JPathToken exactly

use crate::error::JsonError;
use crate::j_path_token_type::JPathTokenType;
use crate::j_token::JToken;

/// Maximum JSONPath descent depth (C# `JPathToken.ProcessJsonPath` `maxDepth = 6`).
pub const MAX_JPATH_DEPTH: usize = 6;

/// Maximum number of objects held at any JSONPath evaluation step (C# `maxObjects = 1024`).
pub const MAX_JPATH_OBJECTS: usize = 1024;

/// JSON path token (matches C# `JPathToken`)
#[derive(Clone, Debug)]
pub struct JPathToken {
    /// The type of this path token.
    pub token_type: JPathTokenType,
    /// Optional content payload (identifier name, string literal, or number).
    pub content: Option<String>,
}

impl JPathToken {
    /// Returns `true` if this token is the JSONPath root (`$`).
    #[must_use]
    pub const fn is_root(&self) -> bool {
        matches!(self.token_type, JPathTokenType::Root)
    }

    /// Parse JSON path expression into tokens (matches C# `JPathToken.Parse`).
    pub fn parse(expr: &str) -> Result<Vec<Self>, JsonError> {
        if expr.is_empty() {
            return Err(JsonError::format("JSONPath expression cannot be empty"));
        }

        let mut tokens = Vec::new();
        let chars: Vec<char> = expr.chars().collect();
        let mut i = 0;

        while i < chars.len() {
            let mut token = Self {
                token_type: JPathTokenType::Root,
                content: None,
            };

            match chars[i] {
                '$' => token.token_type = JPathTokenType::Root,
                '.' => token.token_type = JPathTokenType::Dot,
                '[' => token.token_type = JPathTokenType::LeftBracket,
                ']' => token.token_type = JPathTokenType::RightBracket,
                '*' => token.token_type = JPathTokenType::Asterisk,
                ',' => token.token_type = JPathTokenType::Comma,
                ':' => token.token_type = JPathTokenType::Colon,
                '\'' => {
                    token.token_type = JPathTokenType::String;
                    let (content, len) = Self::parse_string(&chars, i + 1)?;
                    token.content = Some(content);
                    i += len + 1;
                }
                '_' | 'a'..='z' | 'A'..='Z' => {
                    token.token_type = JPathTokenType::Identifier;
                    let (content, len) = Self::parse_identifier(&chars, i);
                    token.content = Some(content);
                    i += len - 1;
                }
                '-' | '0'..='9' => {
                    token.token_type = JPathTokenType::Number;
                    let (content, len) = Self::parse_number(&chars, i);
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
                let slice: String = chars[start..end].iter().collect();
                return Ok((slice, end - start));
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

    fn dequeue<'t>(tokens: &'t [Self], cursor: &mut usize) -> Result<&'t Self, JsonError> {
        let token = tokens
            .get(*cursor)
            .ok_or_else(|| JsonError::format("Unexpected end of expression"))?;
        *cursor += 1;
        Ok(token)
    }

    fn decode_string_token(token: &Self) -> Result<String, JsonError> {
        let raw = token
            .content
            .as_deref()
            .ok_or_else(|| JsonError::format("String token missing content"))?;
        let quoted = format!("\"{raw}\"");
        let parsed = JToken::parse(&quoted, 64).map_err(|_| {
            JsonError::format(format!("Invalid string literal in JSONPath: '{raw}'"))
        })?;
        parsed
            .try_as_string()
            .map_err(|_| JsonError::format("Expected string literal in JSONPath"))
    }

    fn parse_i32_token(token: &Self) -> Result<i32, JsonError> {
        let s = token
            .content
            .as_deref()
            .ok_or_else(|| JsonError::format("Number token missing content"))?;
        s.parse::<i32>()
            .map_err(|_| JsonError::format(format!("Invalid integer '{s}' in JSONPath")))
    }

    /// Evaluates parsed JSONPath tokens against `root` (matches C# `JPathToken.ProcessJsonPath`).
    pub fn evaluate<'a>(
        tokens: &[Self],
        root: &'a JToken,
    ) -> Result<Vec<Option<&'a JToken>>, JsonError> {
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        if tokens[0].token_type != JPathTokenType::Root {
            return Err(JsonError::format("JSONPath expression must start with '$'"));
        }

        let mut objects: Vec<Option<&'a JToken>> = vec![Some(root)];
        let mut cursor = 1;
        let mut max_depth = MAX_JPATH_DEPTH;

        while cursor < tokens.len() {
            let token = Self::dequeue(tokens, &mut cursor)?;
            match token.token_type {
                JPathTokenType::Dot => {
                    Self::process_dot(&mut objects, &mut max_depth, tokens, &mut cursor)?;
                }
                JPathTokenType::LeftBracket => {
                    Self::process_bracket(&mut objects, &mut max_depth, tokens, &mut cursor)?;
                }
                other => {
                    return Err(JsonError::format(format!("Unexpected token {other:?}")));
                }
            }
        }

        Ok(objects)
    }

    fn process_dot(
        objects: &mut Vec<Option<&JToken>>,
        max_depth: &mut usize,
        tokens: &[Self],
        cursor: &mut usize,
    ) -> Result<(), JsonError> {
        let token = Self::dequeue(tokens, cursor)?;
        match token.token_type {
            JPathTokenType::Asterisk => Self::descent_all(objects, max_depth),
            JPathTokenType::Dot => {
                Self::process_recursive_descent(objects, max_depth, tokens, cursor)
            }
            JPathTokenType::Identifier => {
                let name = token
                    .content
                    .as_deref()
                    .ok_or_else(|| JsonError::format("Identifier token missing content"))?;
                Self::descent_names(objects, max_depth, &[name.to_string()])
            }
            other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
        }
    }

    fn process_bracket(
        objects: &mut Vec<Option<&JToken>>,
        max_depth: &mut usize,
        tokens: &[Self],
        cursor: &mut usize,
    ) -> Result<(), JsonError> {
        let token = Self::dequeue(tokens, cursor)?;
        match token.token_type {
            JPathTokenType::Asterisk => {
                let right = Self::dequeue(tokens, cursor)?;
                if right.token_type != JPathTokenType::RightBracket {
                    return Err(JsonError::format(format!(
                        "Unexpected token {:?}",
                        right.token_type
                    )));
                }
                Self::descent_all(objects, max_depth)
            }
            JPathTokenType::Colon => Self::process_slice(objects, max_depth, tokens, cursor, 0),
            JPathTokenType::Number => {
                let first_num = Self::parse_i32_token(token)?;
                let next = Self::dequeue(tokens, cursor)?;
                match next.token_type {
                    JPathTokenType::Colon => {
                        Self::process_slice(objects, max_depth, tokens, cursor, first_num)
                    }
                    JPathTokenType::Comma => {
                        Self::process_union(objects, max_depth, tokens, cursor, token)
                    }
                    JPathTokenType::RightBracket => {
                        Self::descent_indexes(objects, max_depth, &[first_num])
                    }
                    other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
                }
            }
            JPathTokenType::String => {
                let next = Self::dequeue(tokens, cursor)?;
                match next.token_type {
                    JPathTokenType::Comma => {
                        Self::process_union(objects, max_depth, tokens, cursor, token)
                    }
                    JPathTokenType::RightBracket => {
                        let name = Self::decode_string_token(token)?;
                        Self::descent_names(objects, max_depth, &[name])
                    }
                    other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
                }
            }
            other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
        }
    }

    fn process_recursive_descent<'a>(
        objects: &mut Vec<Option<&'a JToken>>,
        max_depth: &mut usize,
        tokens: &[Self],
        cursor: &mut usize,
    ) -> Result<(), JsonError> {
        let token = Self::dequeue(tokens, cursor)?;
        if token.token_type != JPathTokenType::Identifier {
            return Err(JsonError::format(format!(
                "Unexpected token {:?}",
                token.token_type
            )));
        }
        let target = token
            .content
            .as_deref()
            .ok_or_else(|| JsonError::format("Identifier token missing content"))?;

        let mut results: Vec<Option<&'a JToken>> = Vec::new();
        while !objects.is_empty() {
            for item in objects.iter().flatten() {
                if let JToken::Object(obj) = item
                    && let Some(value) = obj.properties().get(target)
                {
                    Self::push_bounded_jpath_object(&mut results, value.as_ref())?;
                }
            }
            Self::descent_all(objects, max_depth)?;
        }
        *objects = results;
        Ok(())
    }

    fn process_slice(
        objects: &mut Vec<Option<&JToken>>,
        max_depth: &mut usize,
        tokens: &[Self],
        cursor: &mut usize,
        start: i32,
    ) -> Result<(), JsonError> {
        let token = Self::dequeue(tokens, cursor)?;
        match token.token_type {
            JPathTokenType::Number => {
                let end = Self::parse_i32_token(token)?;
                let next = Self::dequeue(tokens, cursor)?;
                if next.token_type != JPathTokenType::RightBracket {
                    return Err(JsonError::format(format!(
                        "Unexpected token {:?}",
                        next.token_type
                    )));
                }
                Self::descent_range(objects, max_depth, start, end)
            }
            JPathTokenType::RightBracket => Self::descent_range(objects, max_depth, start, 0),
            other => Err(JsonError::format(format!("Unexpected token {other:?}"))),
        }
    }

    fn process_union(
        objects: &mut Vec<Option<&JToken>>,
        max_depth: &mut usize,
        tokens: &[Self],
        cursor: &mut usize,
        first: &Self,
    ) -> Result<(), JsonError> {
        let mut items = vec![first];
        loop {
            let token = Self::dequeue(tokens, cursor)?;
            if token.token_type != first.token_type {
                return Err(JsonError::format(format!(
                    "Unexpected token {:?} != {:?}",
                    token.token_type, first.token_type
                )));
            }
            items.push(token);
            let sep = Self::dequeue(tokens, cursor)?;
            match sep.token_type {
                JPathTokenType::RightBracket => break,
                JPathTokenType::Comma => {}
                other => {
                    return Err(JsonError::format(format!(
                        "Unexpected token {other:?} != {:?}",
                        JPathTokenType::Comma
                    )));
                }
            }
        }

        match first.token_type {
            JPathTokenType::Number => {
                let indexes = items
                    .into_iter()
                    .map(Self::parse_i32_token)
                    .collect::<Result<Vec<_>, _>>()?;
                Self::descent_indexes(objects, max_depth, &indexes)
            }
            JPathTokenType::String => {
                let names = items
                    .into_iter()
                    .map(Self::decode_string_token)
                    .collect::<Result<Vec<_>, _>>()?;
                Self::descent_names(objects, max_depth, &names)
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

    fn push_bounded_jpath_object<'a>(
        out: &mut Vec<Option<&'a JToken>>,
        value: Option<&'a JToken>,
    ) -> Result<(), JsonError> {
        if out.len() >= MAX_JPATH_OBJECTS {
            return Err(JsonError::LimitExceeded("maxObjects".to_string()));
        }
        out.push(value);
        Ok(())
    }

    fn finish_descent<'a>(
        objects: &mut Vec<Option<&'a JToken>>,
        next: Vec<Option<&'a JToken>>,
    ) -> Result<(), JsonError> {
        if next.len() > MAX_JPATH_OBJECTS {
            return Err(JsonError::LimitExceeded("maxObjects".to_string()));
        }
        *objects = next;
        Ok(())
    }

    fn descent_all(
        objects: &mut Vec<Option<&JToken>>,
        max_depth: &mut usize,
    ) -> Result<(), JsonError> {
        Self::begin_descent(max_depth)?;
        let mut next = Vec::new();
        for item in objects.iter().flatten() {
            match item {
                JToken::Array(arr) => {
                    for child in arr.children() {
                        Self::push_bounded_jpath_object(&mut next, child.as_ref())?;
                    }
                }
                JToken::Object(obj) => {
                    for (_, value) in obj.iter() {
                        Self::push_bounded_jpath_object(&mut next, value.as_ref())?;
                    }
                }
                _ => {}
            }
        }
        Self::finish_descent(objects, next)
    }

    fn descent_names(
        objects: &mut Vec<Option<&JToken>>,
        max_depth: &mut usize,
        names: &[String],
    ) -> Result<(), JsonError> {
        Self::begin_descent(max_depth)?;
        let mut next = Vec::new();
        for item in objects.iter().flatten() {
            if let JToken::Object(obj) = item {
                for name in names {
                    if let Some(value) = obj.properties().get(name.as_str()) {
                        Self::push_bounded_jpath_object(&mut next, value.as_ref())?;
                    }
                }
            }
        }
        Self::finish_descent(objects, next)
    }

    fn descent_indexes(
        objects: &mut Vec<Option<&JToken>>,
        max_depth: &mut usize,
        indexes: &[i32],
    ) -> Result<(), JsonError> {
        Self::begin_descent(max_depth)?;
        let mut next = Vec::new();
        for item in objects.iter().flatten() {
            if let JToken::Array(arr) = item {
                let count = arr.len() as i64;
                for &idx in indexes {
                    let resolved = if idx >= 0 {
                        i64::from(idx)
                    } else {
                        i64::from(idx) + count
                    };
                    if resolved >= 0 && resolved < count {
                        Self::push_bounded_jpath_object(
                            &mut next,
                            arr.children()[resolved as usize].as_ref(),
                        )?;
                    }
                }
            }
        }
        Self::finish_descent(objects, next)
    }

    fn descent_range(
        objects: &mut Vec<Option<&JToken>>,
        max_depth: &mut usize,
        start: i32,
        end: i32,
    ) -> Result<(), JsonError> {
        Self::begin_descent(max_depth)?;
        let mut next = Vec::new();
        for item in objects.iter().flatten() {
            if let JToken::Array(arr) = item {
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
                for child in arr.children().iter().skip(i_start as usize).take(take) {
                    Self::push_bounded_jpath_object(&mut next, child.as_ref())?;
                }
            }
        }
        Self::finish_descent(objects, next)
    }
}
