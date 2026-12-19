//! HTTPS oracle protocol implementation.
//!
//! Handles fetching URLs with SSRF protection, redirect validation,
//! content-type checking, and response size limits.

use crate::state_service::oracle::security::{
    ValidatedHostAddresses, validated_external_addresses,
};
use crate::state_service::oracle::settings::OracleServiceSettings;
use futures::StreamExt;
use neo_primitives::OracleResponseCode;

/// HTTPS client wrapper for oracle requests.
#[derive(Debug, Clone)]
pub struct OracleHttpsProtocol {
    client: reqwest::Client,
}

impl OracleHttpsProtocol {
    /// Fallibly creates a new HTTPS protocol handler.
    pub fn try_new() -> Result<Self, String> {
        let client = Self::base_client_builder()
            .build()
            .map_err(|err| format!("failed to build oracle http client: {err}"))?;
        Ok(Self { client })
    }

    /// Creates a new HTTPS protocol handler.
    pub fn new() -> Self {
        Self::try_new().expect("failed to build oracle http client")
    }

    /// Base builder for oracle HTTP clients. Pinned-address variants
    /// must share this configuration.
    pub fn base_client_builder() -> reqwest::ClientBuilder {
        let version = env!("CARGO_PKG_VERSION");
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .user_agent(format!("NeoOracleService/{version}"))
    }

    /// Returns a reference to the underlying HTTP client.
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Processes an HTTPS URL and returns the response code and body.
    pub async fn process(
        &self,
        settings: &OracleServiceSettings,
        mut uri: url::Url,
    ) -> (OracleResponseCode, String) {
        if uri.scheme() != "https" && !(settings.allow_private_host && uri.scheme() == "http") {
            return (OracleResponseCode::ProtocolNotSupported, String::new());
        }

        // Check URL against whitelist/blacklist and SSRF policy
        if !settings.is_url_allowed(uri.as_str())
            || (!settings.allow_private_host
                && crate::state_service::oracle::security::validate_url_for_ssrf(uri.as_str())
                    .is_err())
        {
            tracing::warn!(
                target: "neo::oracle",
                url = %uri,
                "URL blocked by whitelist/blacklist or SSRF policy"
            );
            return (OracleResponseCode::Forbidden, String::new());
        }

        let exchange = async {
            let mut redirects = settings.max_redirects;
            loop {
                // Resolve once per hop, validate EVERY address, and pin the
                // connection to those addresses so the address that was checked
                // and the address actually connected to cannot diverge (DNS
                // rebind or multi-address fallback).
                let pinned_client = if settings.allow_private_host {
                    None
                } else {
                    match validated_external_addresses(&uri).await {
                        Ok(ValidatedHostAddresses::Literal) => None,
                        Ok(ValidatedHostAddresses::Resolved(addrs)) => {
                            let host = uri.host_str().unwrap_or_default().to_string();
                            let builder =
                                Self::base_client_builder().resolve_to_addrs(host.as_str(), &addrs);
                            Some(match builder.build() {
                                Ok(client) => client,
                                Err(e) => {
                                    tracing::warn!(
                                        target: "neo::oracle",
                                        url = %uri,
                                        error = %e,
                                        "Failed to build address-pinned HTTP client"
                                    );
                                    return (OracleResponseCode::Error, String::new());
                                }
                            })
                        }
                        Ok(ValidatedHostAddresses::Blocked) => {
                            tracing::warn!(
                                target: "neo::oracle",
                                url = %uri,
                                "Blocked request to internal host"
                            );
                            return (OracleResponseCode::Forbidden, String::new());
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: "neo::oracle",
                                url = %uri,
                                error = %e,
                                "DNS lookup failed"
                            );
                            return (OracleResponseCode::Timeout, String::new());
                        }
                    }
                };
                let client = pinned_client.as_ref().unwrap_or_else(|| self.client());

                let request = client
                    .get(uri.clone())
                    .timeout(settings.https_timeout)
                    .header(
                        reqwest::header::ACCEPT,
                        settings.allowed_content_types.join(", "),
                    );

                let response: reqwest::Response = match request.send().await {
                    Ok(response) => response,
                    Err(e) => {
                        tracing::warn!(
                            target: "neo::oracle",
                            url = %uri,
                            error = %e,
                            "HTTP request failed"
                        );
                        return (OracleResponseCode::Timeout, String::new());
                    }
                };

                // Handle redirects
                if response.status().is_redirection()
                    && let Some(location) = response.headers().get(reqwest::header::LOCATION)
                {
                    if let Ok(location) = location.to_str()
                        && let Ok(next_uri) = uri.join(location)
                    {
                        if !is_allowed_redirect_scheme(
                            uri.scheme(),
                            next_uri.scheme(),
                            settings.allow_private_host,
                        ) {
                            tracing::warn!(
                                target: "neo::oracle",
                                url = %next_uri,
                                "Redirect uses unsupported or downgraded scheme"
                            );
                            return (OracleResponseCode::ProtocolNotSupported, String::new());
                        }

                        // Check redirect URL against whitelist/blacklist and SSRF policy
                        if !settings.is_url_allowed(next_uri.as_str())
                            || (!settings.allow_private_host
                                && crate::state_service::oracle::security::validate_url_for_ssrf(
                                    next_uri.as_str(),
                                )
                                .is_err())
                        {
                            tracing::warn!(
                                target: "neo::oracle",
                                url = %next_uri,
                                "Redirect URL blocked by whitelist/blacklist or SSRF policy"
                            );
                            return (OracleResponseCode::Forbidden, String::new());
                        }

                        uri = next_uri;
                        if redirects > 0 {
                            redirects -= 1;
                            continue;
                        }
                        return (OracleResponseCode::Timeout, String::new());
                    }
                    return (OracleResponseCode::ProtocolNotSupported, String::new());
                }

                // Check HTTP status codes
                if response.status() == reqwest::StatusCode::NOT_FOUND {
                    return (OracleResponseCode::NotFound, String::new());
                }
                if response.status() == reqwest::StatusCode::FORBIDDEN {
                    return (OracleResponseCode::Forbidden, String::new());
                }
                if !response.status().is_success() {
                    return (OracleResponseCode::Error, response.status().to_string());
                }

                // Validate content type
                let content_type = response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.split(';').next())
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let Some(content_type) = content_type else {
                    return (OracleResponseCode::ContentTypeNotSupported, String::new());
                };
                if !settings.is_content_type_allowed(content_type) {
                    tracing::warn!(
                        target: "neo::oracle",
                        url = %uri,
                        content_type = %content_type,
                        "Content type not allowed"
                    );
                    return (OracleResponseCode::ContentTypeNotSupported, String::new());
                }

                // Check content length header if present
                if let Some(len) = response.content_length()
                    && usize::try_from(len).unwrap_or(usize::MAX) > settings.max_response_size
                {
                    tracing::warn!(
                        target: "neo::oracle",
                        url = %uri,
                        size = len,
                        max_size = settings.max_response_size,
                        "Response too large (Content-Length)"
                    );
                    return (OracleResponseCode::ResponseTooLarge, String::new());
                }

                // Capture charset header before consuming the response stream, then enforce body
                // size limits BEFORE rejecting unsupported charsets (C# OracleHttpsProtocol order).
                let charset = response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_content_type_charset);

                // Read response body with size limit
                let mut body = Vec::new();
                let mut stream = response.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    let chunk = match chunk {
                        Ok(chunk) => chunk,
                        Err(e) => {
                            tracing::warn!(
                                target: "neo::oracle",
                                url = %uri,
                                error = %e,
                                "Failed to read response chunk"
                            );
                            return if e.is_timeout() {
                                (OracleResponseCode::Timeout, String::new())
                            } else {
                                (OracleResponseCode::Error, String::new())
                            };
                        }
                    };

                    if body.len().saturating_add(chunk.len()) > settings.max_response_size {
                        tracing::warn!(
                            target: "neo::oracle",
                            url = %uri,
                            size = body.len().saturating_add(chunk.len()),
                            max_size = settings.max_response_size,
                            "Response too large"
                        );
                        return (OracleResponseCode::ResponseTooLarge, String::new());
                    }
                    body.extend_from_slice(&chunk);
                }

                // Validate charset (only UTF-8 allowed; explicit empty charset="" is rejected).
                if let Some(charset) = charset
                    && charset != "utf-8"
                {
                    tracing::warn!(
                        target: "neo::oracle",
                        url = %uri,
                        charset = %charset,
                        "Non-UTF-8 charset not supported"
                    );
                    return (OracleResponseCode::Error, String::new());
                }

                let text = match String::from_utf8(body) {
                    Ok(text) => text,
                    Err(e) => {
                        tracing::warn!(
                            target: "neo::oracle",
                            url = %uri,
                            error = %e,
                            "Response is not valid UTF-8"
                        );
                        return (OracleResponseCode::Error, String::new());
                    }
                };

                return (OracleResponseCode::Success, text);
            }
        };

        // Enforce `https_timeout` across the entire exchange (redirects + body streaming).
        match tokio::time::timeout(settings.https_timeout, exchange).await {
            Ok(result) => result,
            Err(_) => (OracleResponseCode::Timeout, String::new()),
        }
    }
}

impl Default for OracleHttpsProtocol {
    fn default() -> Self {
        Self::new()
    }
}

fn is_allowed_redirect_scheme(
    current_scheme: &str,
    next_scheme: &str,
    allow_private_host: bool,
) -> bool {
    if next_scheme == "https" {
        return true;
    }
    current_scheme != "https" && allow_private_host && next_scheme == "http"
}

fn parse_content_type_charset(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        let cleaned = value.trim().trim_matches('"').trim();
        Some(cleaned.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::parse_content_type_charset;

    #[test]
    fn content_type_charset_parses_case_insensitively_and_strips_quotes() {
        assert_eq!(
            parse_content_type_charset("application/json; charset=utf-8").as_deref(),
            Some("utf-8")
        );
        assert_eq!(
            parse_content_type_charset("application/json; CHARSET=\"UTF-8\"").as_deref(),
            Some("utf-8")
        );
        assert_eq!(
            parse_content_type_charset("text/plain; Charset = \"latin1\"").as_deref(),
            Some("latin1")
        );
        assert_eq!(parse_content_type_charset("application/json"), None);
    }

    #[tokio::test]
    async fn process_allows_responses_larger_than_64kib_when_settings_permit() {
        use super::{OracleHttpsProtocol, OracleResponseCode, OracleServiceSettings};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let body = format!("\"{}\"", "a".repeat(70 * 1024));
        let expected_body = body.clone();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = socket.read(&mut req_buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket
                .write_all(header.as_bytes())
                .await
                .expect("write header");
            socket.write_all(body.as_bytes()).await.expect("write body");
            let _ = socket.shutdown().await;
        });

        let mut settings = OracleServiceSettings::default();
        settings.allow_private_host = true;
        settings.url_blacklist.clear();
        settings.max_response_size = 96 * 1024;

        let url = url::Url::parse(&format!("http://{addr}/big")).expect("url");
        let (code, text) = OracleHttpsProtocol::new().process(&settings, url).await;
        server.await.expect("server task");

        assert_eq!(code, OracleResponseCode::Success);
        assert_eq!(text, expected_body);
    }

    #[tokio::test]
    async fn process_accepts_content_type_ows_and_maps_body_timeout() {
        use super::{OracleHttpsProtocol, OracleResponseCode, OracleServiceSettings};
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. OWS around ';' in Content-Type must be trimmed like C# MediaTypeHeaderValue.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = socket.read(&mut req_buf).await;
            let payload = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json ; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            socket.write_all(resp.as_bytes()).await.expect("write");
            let _ = socket.shutdown().await;
        });

        let mut settings = OracleServiceSettings::default();
        settings.allow_private_host = true;
        settings.url_blacklist.clear();

        let url = url::Url::parse(&format!("http://{addr}/ows")).expect("url");
        let (code, text) = OracleHttpsProtocol::new().process(&settings, url).await;
        server.await.expect("server");
        assert_eq!(code, OracleResponseCode::Success);
        assert_eq!(text, r#"{"ok":true}"#);

        // 2. Slow-body stream hitting https_timeout maps to Timeout, not Error.
        let stall_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let stall_addr = stall_listener.local_addr().expect("local addr");
        let stall_server = tokio::spawn(async move {
            let (mut socket, _) = stall_listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = socket.read(&mut req_buf).await;
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"a\":";
            socket.write_all(headers.as_bytes()).await.expect("write");
            tokio::time::sleep(Duration::from_millis(600)).await;
        });

        settings.https_timeout = Duration::from_millis(100);
        let stall_url = url::Url::parse(&format!("http://{stall_addr}/stall")).expect("url");
        let (stall_code, _) = OracleHttpsProtocol::new()
            .process(&settings, stall_url)
            .await;
        let _ = stall_server.await;
        assert_eq!(stall_code, OracleResponseCode::Timeout);
    }

    #[tokio::test]
    async fn process_matches_csharp_content_type_charset_and_size_limit() {
        use super::{OracleHttpsProtocol, OracleResponseCode, OracleServiceSettings};
        use crate::state_service::oracle::settings::MAX_ORACLE_RESPONSE_SIZE;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        assert_eq!(MAX_ORACLE_RESPONSE_SIZE, 65_535);

        let mut settings = OracleServiceSettings::default();
        settings.allow_private_host = true;

        // 1. Missing Content-Type -> ContentTypeNotSupported (not Error).
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = socket.read(&mut req_buf).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .expect("write");
            let _ = socket.shutdown().await;
        });
        let (code, _) = OracleHttpsProtocol::new()
            .process(
                &settings,
                url::Url::parse(&format!("http://{addr}/")).unwrap(),
            )
            .await;
        srv.await.expect("server");
        assert_eq!(code, OracleResponseCode::ContentTypeNotSupported);

        // 2. Non-standard `charset=utf8` (missing hyphen) -> Error.
        let listener2 = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr2 = listener2.local_addr().expect("addr");
        let srv2 = tokio::spawn(async move {
            let (mut socket, _) = listener2.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = socket.read(&mut req_buf).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf8\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .expect("write");
            let _ = socket.shutdown().await;
        });
        let (code2, _) = OracleHttpsProtocol::new()
            .process(
                &settings,
                url::Url::parse(&format!("http://{addr2}/")).unwrap(),
            )
            .await;
        srv2.await.expect("server2");
        assert_eq!(code2, OracleResponseCode::Error);

        // 3. Explicit empty `charset=""` -> Error (matching C# Encoding.GetEncoding("")).
        let listener3 = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr3 = listener3.local_addr().expect("addr");
        let srv3 = tokio::spawn(async move {
            let (mut socket, _) = listener3.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = socket.read(&mut req_buf).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=\"\"\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .expect("write");
            let _ = socket.shutdown().await;
        });
        let (code3, _) = OracleHttpsProtocol::new()
            .process(
                &settings,
                url::Url::parse(&format!("http://{addr3}/")).unwrap(),
            )
            .await;
        srv3.await.expect("server3");
        assert_eq!(code3, OracleResponseCode::Error);

        // 4. Body size limit checked BEFORE charset rejection -> ResponseTooLarge.
        let listener4 = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr4 = listener4.local_addr().expect("addr");
        let srv4 = tokio::spawn(async move {
            let (mut socket, _) = listener4.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = socket.read(&mut req_buf).await;
            let oversized = "a".repeat(256);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=latin1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                oversized.len(),
                oversized
            );
            socket.write_all(resp.as_bytes()).await.expect("write");
            let _ = socket.shutdown().await;
        });
        let mut small_limit_settings = settings.clone();
        small_limit_settings.max_response_size = 64;
        let (code4, _) = OracleHttpsProtocol::new()
            .process(
                &small_limit_settings,
                url::Url::parse(&format!("http://{addr4}/")).unwrap(),
            )
            .await;
        srv4.await.expect("server4");
        assert_eq!(code4, OracleResponseCode::ResponseTooLarge);

        // 5. Redirect limit uses configurable `settings.max_redirects`.
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let redir_addr = redir_listener.local_addr().expect("addr");
        let redir_srv = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut socket, _)) = redir_listener.accept().await {
                    let mut req_buf = [0u8; 1024];
                    let _ = socket.read(&mut req_buf).await;
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{redir_addr}/next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                }
            }
        });
        let mut no_redir_settings = settings.clone();
        no_redir_settings.max_redirects = 0;
        let (code5, _) = OracleHttpsProtocol::new()
            .process(
                &no_redir_settings,
                url::Url::parse(&format!("http://{redir_addr}/start")).unwrap(),
            )
            .await;
        redir_srv.abort();
        assert_eq!(code5, OracleResponseCode::Timeout);
        assert_eq!(OracleServiceSettings::default().https_timeout.as_secs(), 5);
        assert_eq!(OracleServiceSettings::default().max_redirects, 2);

        // 6. Reject HTTPS -> HTTP redirect downgrades even when allow_private_host is enabled.
        assert!(!super::is_allowed_redirect_scheme("https", "http", true));
        assert!(!super::is_allowed_redirect_scheme("https", "http", false));
        assert!(super::is_allowed_redirect_scheme("https", "https", false));
        assert!(super::is_allowed_redirect_scheme("http", "http", true));
    }

    #[tokio::test]
    async fn process_rejects_plaintext_http_by_default_for_csharp_parity() {
        use super::{OracleHttpsProtocol, OracleResponseCode, OracleServiceSettings};

        let settings = OracleServiceSettings::default();
        assert!(!settings.allow_private_host);

        for raw in ["http://example.com/data.json", "http://127.0.0.1:8080/x"] {
            let url = url::Url::parse(raw).expect("valid url");
            let (code, body) = OracleHttpsProtocol::new().process(&settings, url).await;
            assert_eq!(code, OracleResponseCode::ProtocolNotSupported, "url={raw}");
            assert!(body.is_empty());
        }
    }
}
