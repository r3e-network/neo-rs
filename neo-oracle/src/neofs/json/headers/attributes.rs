use super::super::helpers::{header_str, neofs_attribute_entry_json};

pub(super) fn build_neofs_attribute_list(
    headers: &reqwest::header::HeaderMap,
) -> Option<Vec<(String, String)>> {
    if let Some(value) = header_str(headers, "X-Attributes")
        && let Ok(attrs) = serde_json::from_str::<std::collections::HashMap<String, String>>(&value)
    {
        if attrs.is_empty() {
            return None;
        }
        let mut list = attrs.into_iter().collect::<Vec<_>>();
        list.sort_by(|a, b| a.0.cmp(&b.0));
        return Some(list);
    }

    build_neofs_attribute_headers(headers)
}

fn build_neofs_attribute_headers(
    headers: &reqwest::header::HeaderMap,
) -> Option<Vec<(String, String)>> {
    // `reqwest::HeaderMap` stores header names normalized to ASCII lowercase.
    const PREFIX: &str = "x-attribute-";
    let mut attrs = Vec::new();
    for (name, value) in headers {
        if let Some(key) = name.as_str().strip_prefix(PREFIX)
            && let Ok(value) = value.to_str()
        {
            attrs.push((key.to_string(), value.to_string()));
        }
    }
    if attrs.is_empty() {
        None
    } else {
        attrs.sort_by(|a, b| a.0.cmp(&b.0));
        Some(attrs)
    }
}

pub(super) fn build_neofs_attribute_json(attributes: &[(String, String)]) -> String {
    let mut json = String::from("[ ");
    for (idx, (key, value)) in attributes.iter().enumerate() {
        if idx > 0 {
            json.push_str(", ");
        }
        json.push_str(&neofs_attribute_entry_json(key, value));
    }
    json.push_str(" ]");
    json
}
