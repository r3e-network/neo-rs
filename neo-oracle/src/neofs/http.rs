//! HTTP REST transport for NeoFS oracle requests (`/v1/objects/<cid>/by_id/<oid>`).

use super::auth::strip_bearer_prefix;
use super::json::{build_neofs_header_payload, normalize_neofs_hex_header};
use super::{NeoFsAuth, NeoFsCommand, NeoFsRange, NeoFsRequest, OracleNeoFsProtocol};
use crate::security::is_ssrf_blocked_error;
use futures::StreamExt;
use neo_cryptography::Sha256Hasher;
use neo_primitives::{OracleResponseCode, UInt256};
use neo_protocol::payloads::oracle_response::MAX_RESULT_SIZE;
use reqwest::StatusCode;

pub(super) fn normalize_neofs_endpoint(endpoint: &str) -> Result<String, String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Err("NeoFS endpoint not configured".to_string());
    }
    if trimmed.contains("://") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("http://{trimmed}"))
    }
}

pub(super) fn map_neofs_status(status: StatusCode) -> Option<OracleResponseCode> {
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

fn range_header_value(range: NeoFsRange) -> Result<String, (OracleResponseCode, String)> {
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

async fn read_limited_body(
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
        if body.len().saturating_add(chunk.len()) > max_len {
            return Err(OracleResponseCode::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn hash_response_body(response: reqwest::Response) -> Result<UInt256, OracleResponseCode> {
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

async fn finish_get(builder: reqwest::RequestBuilder) -> (OracleResponseCode, String) {
    let response = match builder.send().await {
        Ok(response) => response,
        Err(err) if is_ssrf_blocked_error(&err) => {
            tracing::warn!(
                target: "neo::oracle",
                error = %err,
                "NeoFS request blocked by DNS SSRF guard"
            );
            return (OracleResponseCode::Forbidden, String::new());
        }
        Err(_) => return (OracleResponseCode::Error, String::new()),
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

fn map_send_error(err: &reqwest::Error) -> OracleResponseCode {
    if is_ssrf_blocked_error(err) {
        tracing::warn!(
            target: "neo::oracle",
            error = %err,
            "NeoFS request blocked by DNS SSRF guard"
        );
        OracleResponseCode::Forbidden
    } else {
        OracleResponseCode::Timeout
    }
}

impl OracleNeoFsProtocol {
    fn request_builder(
        client: &reqwest::Client,
        method: reqwest::Method,
        object_url: &str,
        auth: &NeoFsAuth,
    ) -> Result<reqwest::RequestBuilder, url::ParseError> {
        let mut url = reqwest::Url::parse(object_url)?;
        if auth.wallet_connect {
            url.query_pairs_mut().append_pair("walletConnect", "true");
        }

        let mut builder = client.request(method, url);
        if let Some(token) = auth
            .token
            .as_ref()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            let value = if strip_bearer_prefix(token) != token {
                token.to_string()
            } else {
                format!("Bearer {token}")
            };
            builder = builder.header(reqwest::header::AUTHORIZATION, value);
        }
        if let Some(signature) = auth
            .signature
            .as_ref()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            let normalized = normalize_neofs_hex_header(signature);
            builder = builder.header("X-Bearer-Signature", normalized);
        }
        if let Some(key) = auth
            .signature_key
            .as_ref()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            let normalized = normalize_neofs_hex_header(key);
            builder = builder.header("X-Bearer-Signature-Key", normalized);
        }

        Ok(builder)
    }

    pub(super) async fn execute_request(
        &self,
        client: &reqwest::Client,
        endpoint: &str,
        request: NeoFsRequest,
        auth: &NeoFsAuth,
    ) -> (OracleResponseCode, String) {
        let base = endpoint.trim_end_matches('/');
        let object_url = format!(
            "{base}/v1/objects/{}/by_id/{}",
            request.container, request.object
        );

        match request.command {
            NeoFsCommand::Payload => Self::fetch_payload(client, auth, &object_url).await,
            NeoFsCommand::Header => Self::fetch_header(client, auth, &object_url).await,
            NeoFsCommand::Range(range) => {
                if range.length > MAX_RESULT_SIZE as u64 {
                    return (OracleResponseCode::ResponseTooLarge, String::new());
                }
                Self::fetch_range(client, auth, &object_url, range).await
            }
            NeoFsCommand::Hash(range) => Self::fetch_hash(client, auth, &object_url, range).await,
        }
    }

    async fn fetch_payload(
        client: &reqwest::Client,
        auth: &NeoFsAuth,
        object_url: &str,
    ) -> (OracleResponseCode, String) {
        let Ok(builder) = Self::request_builder(client, reqwest::Method::GET, object_url, auth)
        else {
            return (OracleResponseCode::Error, String::new());
        };
        finish_get(builder).await
    }

    async fn fetch_header(
        client: &reqwest::Client,
        auth: &NeoFsAuth,
        object_url: &str,
    ) -> (OracleResponseCode, String) {
        let Ok(builder) = Self::request_builder(client, reqwest::Method::HEAD, object_url, auth)
        else {
            return (OracleResponseCode::Error, String::new());
        };
        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) => return (map_send_error(&err), String::new()),
        };

        if let Some(code) = map_neofs_status(response.status()) {
            return (code, String::new());
        }

        let payload = build_neofs_header_payload(response.headers());
        (OracleResponseCode::Success, payload)
    }

    async fn fetch_range(
        client: &reqwest::Client,
        auth: &NeoFsAuth,
        object_url: &str,
        range: NeoFsRange,
    ) -> (OracleResponseCode, String) {
        let header = match range_header_value(range) {
            Ok(header) => header,
            Err((code, message)) => return (code, message),
        };
        let Ok(builder) = Self::request_builder(client, reqwest::Method::GET, object_url, auth)
        else {
            return (OracleResponseCode::Error, String::new());
        };
        finish_get(builder.header(reqwest::header::RANGE, header)).await
    }

    async fn fetch_hash(
        client: &reqwest::Client,
        auth: &NeoFsAuth,
        object_url: &str,
        range: Option<NeoFsRange>,
    ) -> (OracleResponseCode, String) {
        let Ok(mut builder) = Self::request_builder(client, reqwest::Method::GET, object_url, auth)
        else {
            return (OracleResponseCode::Error, String::new());
        };
        if let Some(range) = range {
            let header = match range_header_value(range) {
                Ok(header) => header,
                Err((code, message)) => return (code, message),
            };
            builder = builder.header(reqwest::header::RANGE, header);
        }

        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) => return (map_send_error(&err), String::new()),
        };

        if let Some(code) = map_neofs_status(response.status()) {
            return (code, String::new());
        }

        let hash = match hash_response_body(response).await {
            Ok(hash) => hash,
            Err(code) => return (code, String::new()),
        };
        (OracleResponseCode::Success, format!("\"{hash}\""))
    }
}
