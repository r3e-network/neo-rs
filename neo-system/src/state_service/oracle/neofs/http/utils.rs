use futures::StreamExt;
use neo_cryptography::Sha256Hasher;
use neo_primitives::OracleResponseCode;
use neo_primitives::UInt256;
use neo_protocol::payloads::oracle_response::MAX_RESULT_SIZE;
use reqwest::StatusCode;

use super::super::NeoFsRange;

/// Validates a NeoFS range and renders its HTTP `Range` header value.
pub(super) fn range_header_value(
    range: NeoFsRange,
) -> Result<String, (OracleResponseCode, String)> {
    if range.length == 0 {
        return Err((
            OracleResponseCode::Error,
            "object range is invalid (expected 'Offset|Length')".to_string(),
        ));
    }
    let end = range
        .offset
        .checked_add(range.length.saturating_sub(1))
        .ok_or_else(|| {
            (
                OracleResponseCode::Error,
                "object range is invalid (expected 'Offset|Length')".to_string(),
            )
        })?;
    Ok(format!("bytes={}-{}", range.offset, end))
}

pub(crate) fn normalize_neofs_endpoint(endpoint: &str) -> Result<String, String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Err("NeoFS endpoint not configured".to_string());
    }
    let normalized = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    Ok(normalized)
}

pub(crate) fn map_neofs_status(status: StatusCode) -> Option<OracleResponseCode> {
    if status == StatusCode::OK || status == StatusCode::PARTIAL_CONTENT {
        return None;
    }
    if status == StatusCode::NOT_FOUND {
        return Some(OracleResponseCode::NotFound);
    }
    if status == StatusCode::FORBIDDEN {
        return Some(OracleResponseCode::Forbidden);
    }
    if status == StatusCode::REQUEST_TIMEOUT || status == StatusCode::GATEWAY_TIMEOUT {
        return Some(OracleResponseCode::Timeout);
    }
    Some(OracleResponseCode::Error)
}

pub(super) async fn read_limited_body(
    response: reqwest::Response,
    max_len: usize,
) -> Result<Vec<u8>, OracleResponseCode> {
    if let Some(len) = response.content_length()
        && usize::try_from(len).unwrap_or(usize::MAX) > max_len
    {
        return Err(OracleResponseCode::ResponseTooLarge);
    }

    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| OracleResponseCode::Error)?;
        if body.len() + chunk.len() > max_len {
            return Err(OracleResponseCode::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(super) async fn hash_response_body(
    response: reqwest::Response,
) -> Result<UInt256, OracleResponseCode> {
    const MAX_HASH_BODY_BYTES: usize = 64 * 1024 * 1024;
    if let Some(len) = response.content_length()
        && usize::try_from(len).unwrap_or(usize::MAX) > MAX_HASH_BODY_BYTES
    {
        return Err(OracleResponseCode::ResponseTooLarge);
    }
    let mut hasher = Sha256Hasher::new();
    let mut total_read: usize = 0;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| OracleResponseCode::Error)?;
        total_read = total_read
            .checked_add(chunk.len())
            .ok_or(OracleResponseCode::ResponseTooLarge)?;
        if total_read > MAX_HASH_BODY_BYTES {
            return Err(OracleResponseCode::ResponseTooLarge);
        }
        hasher.update(&chunk);
    }

    let digest = hasher.finalize();
    UInt256::from_bytes(&digest).map_err(|_| OracleResponseCode::Error)
}

/// Sends the GET request, maps the NeoFS status and reads the body as a
/// size-limited UTF-8 result string — the tail shared by the payload and
/// range fetches.
pub(super) async fn finish_get(builder: reqwest::RequestBuilder) -> (OracleResponseCode, String) {
    let Ok(response) = builder.send().await else {
        return (OracleResponseCode::Error, String::new());
    };

    if let Some(code) = map_neofs_status(response.status()) {
        return (code, String::new());
    }

    let body = match read_limited_body(response, MAX_RESULT_SIZE).await {
        Ok(body) => body,
        Err(code) => return (code, String::new()),
    };
    match String::from_utf8(body) {
        Ok(text) => (OracleResponseCode::Success, text),
        Err(_) => (OracleResponseCode::Error, String::new()),
    }
}
