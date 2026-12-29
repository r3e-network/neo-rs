//! HTTPS oracle protocol implementation.
//!
//! Handles fetching URLs with SSRF protection, redirect validation,
//! content-type checking, and response size limits.

use crate::security::{
    SsrfGuardDnsResolver, SsrfHostPolicy, is_ssrf_blocked_error, validate_url_for_ssrf_with_policy,
};
use crate::settings::OracleServiceSettings;
use futures::StreamExt;
use neo_primitives::OracleResponseCode;
use std::sync::{Arc, OnceLock};

/// HTTPS client wrapper for oracle requests, reusing pooled `reqwest::Client`
/// instances across requests and redirects while enforcing DNS-level SSRF checks.
#[derive(Debug, Clone)]
pub struct OracleHttpsProtocol {
    /// Production client with strict [`SsrfGuardDnsResolver`] baked in.
    client: reqwest::Client,
    /// Lazily initialized client used when `allow_private_host == true`.
    /// Still installs [`SsrfGuardDnsResolver`] under [`SsrfHostPolicy::AllowPrivate`].
    private_client: Arc<OnceLock<reqwest::Client>>,
    /// Lazily initialized client for operator-configured peer oracle `settings.nodes`
    /// (`submitoracleresponse`), independent of untrusted user-URL SSRF DNS blocks so
    /// private VPC / Kubernetes / localhost oracle clusters can exchange signatures.
    peer_client: Arc<OnceLock<reqwest::Client>>,
}

impl OracleHttpsProtocol {
    /// Fallibly creates a new HTTPS protocol handler.
    pub fn try_new() -> Result<Self, String> {
        let client = Self::build_client(SsrfGuardDnsResolver::STRICT)
            .map_err(|err| format!("failed to build oracle http client: {err}"))?;
        Ok(Self {
            client,
            private_client: Arc::new(OnceLock::new()),
            peer_client: Arc::new(OnceLock::new()),
        })
    }

    /// Creates a new HTTPS protocol handler.
    pub fn new() -> Self {
        Self::try_new().expect("failed to build oracle http client")
    }

    /// Base builder for oracle HTTP clients.
    pub fn base_client_builder() -> reqwest::ClientBuilder {
        let version = env!("CARGO_PKG_VERSION");
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .user_agent(format!("NeoOracleService/{version}"))
    }

    fn build_client(resolver: SsrfGuardDnsResolver) -> Result<reqwest::Client, reqwest::Error> {
        Self::base_client_builder()
            .dns_resolver(Arc::new(resolver))
            .build()
    }

    /// Returns a reference to the underlying strict SSRF-guarded HTTP client.
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Returns a dedicated HTTP client for operator-configured peer oracle RPC
    /// endpoints (`settings.nodes`), keeping `Policy::none()` and `.no_proxy()`
    /// without blocking private/VPC/localhost peer hostnames.
    pub fn peer_client(&self) -> Result<&reqwest::Client, String> {
        if let Some(client) = self.peer_client.get() {
            return Ok(client);
        }
        let built = Self::base_client_builder()
            .build()
            .map_err(|err| format!("failed to build peer oracle http client: {err}"))?;
        Ok(self.peer_client.get_or_init(|| built))
    }

    fn private_client(&self) -> Result<&reqwest::Client, String> {
        if let Some(client) = self.private_client.get() {
            return Ok(client);
        }
        let built = Self::build_client(SsrfGuardDnsResolver::ALLOW_PRIVATE)
            .map_err(|err| format!("failed to build private oracle http client: {err}"))?;
        Ok(self.private_client.get_or_init(|| built))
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

        let ssrf_policy = SsrfHostPolicy::from_allow_private(settings.allow_private_host);

        // Check URL against whitelist/blacklist and SSRF policy (including literal IPs).
        // SSRF validation always runs — AllowPrivate only relaxes loopback/RFC1918/ULA.
        if !settings.is_url_allowed(uri.as_str())
            || validate_url_for_ssrf_with_policy(uri.as_str(), ssrf_policy).is_err()
        {
            tracing::warn!(
                target: "neo::oracle",
                url = %uri,
                "URL blocked by whitelist/blacklist or SSRF policy"
            );
            return (OracleResponseCode::Forbidden, String::new());
        }

        let client = if settings.allow_private_host {
            match self.private_client() {
                Ok(client) => client,
                Err(err) => {
                    tracing::warn!(target: "neo::oracle", error = %err);
                    return (OracleResponseCode::Error, String::new());
                }
            }
        } else {
            self.client()
        };

        let exchange = async {
            let mut redirects = settings.max_redirects;
            loop {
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
                        if is_ssrf_blocked_error(&e) {
                            tracing::warn!(
                                target: "neo::oracle",
                                url = %uri,
                                error = %e,
                                "Blocked request to internal host via DNS SSRF guard"
                            );
                            return (OracleResponseCode::Forbidden, String::new());
                        }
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

                        if redirects == 0 {
                            return (OracleResponseCode::Timeout, String::new());
                        }

                        // Redirect targets always re-validate scheme/host SSRF policy.
                        if !settings.is_url_allowed(next_uri.as_str())
                            || validate_url_for_ssrf_with_policy(next_uri.as_str(), ssrf_policy)
                                .is_err()
                        {
                            tracing::warn!(
                                target: "neo::oracle",
                                url = %next_uri,
                                "Redirect URL blocked by whitelist/blacklist or SSRF policy"
                            );
                            return (OracleResponseCode::Forbidden, String::new());
                        }

                        uri = next_uri;
                        redirects -= 1;
                        continue;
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

                // Read response body with size limit (cap initial preallocation at 64 KiB)
                let initial_cap = response
                    .content_length()
                    .and_then(|l| usize::try_from(l).ok())
                    .map_or(0, |l| l.min(settings.max_response_size).min(64 * 1024));
                let mut body = Vec::with_capacity(initial_cap);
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

/// Returns whether redirecting from `current_scheme` to `next_scheme` is allowed.
pub fn is_allowed_redirect_scheme(
    current_scheme: &str,
    next_scheme: &str,
    allow_private_host: bool,
) -> bool {
    if next_scheme == "https" {
        return true;
    }
    current_scheme != "https" && allow_private_host && next_scheme == "http"
}

/// Parses the lowercased `charset` parameter from an HTTP `Content-Type` header.
///
/// Intentionally preserves surrounding quotes to match C# `v3.11.3`
/// `OracleHttpsProtocol.GetEncoding`, which passes `MediaTypeHeaderValue.CharSet`
/// directly to `Encoding.GetEncoding(...)` (so `charset="UTF-8"` throws and maps
/// to `OracleResponseCode.Error`).
pub fn parse_content_type_charset(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        Some(value.trim().to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::parse_content_type_charset;

    #[test]
    fn content_type_charset_matches_csharp_media_type_header_behavior() {
        assert_eq!(
            parse_content_type_charset("application/json; charset=utf-8").as_deref(),
            Some("utf-8")
        );
        assert_eq!(
            parse_content_type_charset("application/json; CHARSET=UTF-8").as_deref(),
            Some("utf-8")
        );
        // C# MediaTypeHeaderValue.CharSet keeps quotes, causing Encoding.GetEncoding to fail.
        assert_eq!(
            parse_content_type_charset("application/json; CHARSET=\"UTF-8\"").as_deref(),
            Some("\"utf-8\"")
        );
        assert_eq!(
            parse_content_type_charset("text/plain; Charset = \"latin1\"").as_deref(),
            Some("\"latin1\"")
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

        let mut settings = OracleServiceSettings {
            allow_private_host: true,
            network: 0x3554_334E, // TestNet
            max_response_size: 96 * 1024,
            ..Default::default()
        };
        settings.url_blacklist.clear();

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

        let mut settings = OracleServiceSettings {
            allow_private_host: true,
            network: 0x3554_334E, // TestNet
            ..Default::default()
        };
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
        use crate::settings::MAX_ORACLE_RESPONSE_SIZE;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        assert_eq!(MAX_ORACLE_RESPONSE_SIZE, 65_535);

        let settings = OracleServiceSettings {
            allow_private_host: true,
            network: 0x3554_334E, // TestNet
            ..Default::default()
        };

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

    #[tokio::test]
    async fn allow_private_still_blocks_metadata_and_validates_redirects() {
        use super::{OracleHttpsProtocol, OracleResponseCode, OracleServiceSettings};
        use crate::security::{SsrfHostPolicy, validate_url_for_ssrf_with_policy};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let allow = SsrfHostPolicy::AllowPrivate;
        assert!(
            validate_url_for_ssrf_with_policy("https://169.254.169.254/latest", allow).is_err()
        );
        assert!(
            validate_url_for_ssrf_with_policy("https://metadata.google.internal/", allow).is_err()
        );

        // Private client must still be DNS-guarded: metadata IP literal is refused
        // before the request is sent.
        let mut settings = OracleServiceSettings {
            allow_private_host: true,
            network: 0x3554_334E, // TestNet — MainNet refuses AllowPrivateHost
            ..Default::default()
        };
        settings.url_blacklist.clear();
        let (code, _) = OracleHttpsProtocol::new()
            .process(
                &settings,
                url::Url::parse("https://169.254.169.254/latest").unwrap(),
            )
            .await;
        assert_eq!(code, OracleResponseCode::Forbidden);

        // Redirect target is re-validated even when allow_private_host is enabled.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = socket.read(&mut req_buf).await;
            let resp = "HTTP/1.1 302 Found\r\nLocation: https://169.254.169.254/latest\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            socket.write_all(resp.as_bytes()).await.expect("write");
            let _ = socket.shutdown().await;
        });

        let (redir_code, _) = OracleHttpsProtocol::new()
            .process(
                &settings,
                url::Url::parse(&format!("http://{addr}/start")).unwrap(),
            )
            .await;
        server.await.expect("server");
        assert_eq!(redir_code, OracleResponseCode::Forbidden);
    }

    #[test]
    fn private_client_installs_ssrf_dns_guard() {
        let protocol = super::OracleHttpsProtocol::new();
        let client = protocol
            .private_client()
            .expect("private client builds with SSRF DNS guard");
        // Smoke: client exists and is distinct from the strict client handle.
        assert!(!std::ptr::eq(client, protocol.client()));
    }

    #[tokio::test]
    async fn final_redirect_to_private_host_returns_timeout_matching_csharp() {
        use super::{OracleHttpsProtocol, OracleResponseCode, OracleServiceSettings};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mut settings = OracleServiceSettings {
            allow_private_host: true,
            network: 0x3554_334E,
            ..Default::default()
        };
        settings.url_blacklist.clear();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let max_redirects = settings.max_redirects;
        let server = tokio::spawn(async move {
            for i in 0..=max_redirects {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut req_buf = [0u8; 1024];
                let _ = socket.read(&mut req_buf).await;
                let loc = if i == max_redirects {
                    "https://127.0.0.1/blocked".to_string()
                } else {
                    format!("http://{addr}/step{}", i + 1)
                };
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                socket.write_all(resp.as_bytes()).await.expect("write");
                let _ = socket.shutdown().await;
            }
        });
        let (code, _) = OracleHttpsProtocol::new()
            .process(
                &settings,
                url::Url::parse(&format!("http://{addr}/step0")).unwrap(),
            )
            .await;
        server.await.expect("server");
        assert_eq!(code, OracleResponseCode::Timeout);
    }
}
