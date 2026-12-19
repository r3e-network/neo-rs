//! NeoFS oracle protocol implementation (parity with Neo.Plugins.OracleService).

mod auth;
#[cfg(feature = "neofs-grpc")]
mod grpc;
mod http;
mod json;
mod parse;
#[cfg(feature = "neofs-grpc")]
mod proto;

#[cfg(test)]
mod tests;

use crate::state_service::oracle::settings::OracleServiceSettings;
use auth::build_neofs_auth;
use http::normalize_neofs_endpoint;
use neo_primitives::OracleResponseCode;
use neo_wallets::KeyPair;
use parse::{parse_neofs_request, parse_neofs_request_neogo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NeoFsRange {
    offset: u64,
    length: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NeoFsCommand {
    Payload,
    Range(NeoFsRange),
    Header,
    Hash(Option<NeoFsRange>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NeoFsRequest {
    container: String,
    object: String,
    command: NeoFsCommand,
}

#[derive(Clone, Debug, Default)]
struct NeoFsAuth {
    token: Option<String>,
    signature: Option<String>,
    signature_key: Option<String>,
    wallet_connect: bool,
}

fn decode_raw_base58(value: &str, expected_len: Option<usize>) -> Option<Vec<u8>> {
    let decoded = neo_cryptography::Base58::decode(value).ok()?;
    if expected_len.is_some_and(|len| decoded.len() != len) {
        return None;
    }
    Some(decoded)
}

/// Client for the NeoFS oracle protocol (REST, plus gRPC under `neofs-grpc`).
#[derive(Debug)]
pub struct OracleNeoFsProtocol {
    client: reqwest::Client,
}

impl Default for OracleNeoFsProtocol {
    fn default() -> Self {
        Self::new()
    }
}

impl OracleNeoFsProtocol {
    /// Fallibly builds a NeoFS client with the standard oracle user agent.
    pub fn try_new() -> Result<Self, String> {
        let version = env!("CARGO_PKG_VERSION");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .user_agent(format!("NeoOracleService/{version}"))
            .build()
            .map_err(|err| format!("failed to build neofs http client: {err}"))?;
        Ok(Self { client })
    }

    /// Builds a NeoFS client with the standard oracle user agent.
    pub fn new() -> Self {
        Self::try_new().expect("failed to build neofs http client")
    }

    /// Resolves a `neofs://` oracle request against the configured endpoint.
    pub async fn process(
        &self,
        settings: &OracleServiceSettings,
        url: &str,
        oracle_key: Option<&KeyPair>,
    ) -> (OracleResponseCode, String) {
        // C# dialect first (parity with Neo.Plugins.OracleService); the
        // ported neo-go dialect is the interop fallback for URLs produced
        // by neo-go nodes.
        let request = parse_neofs_request(url).or_else(|_| parse_neofs_request_neogo(url));
        let Ok(request) = request else {
            return (OracleResponseCode::Error, String::new());
        };
        let Ok(endpoint) = normalize_neofs_endpoint(&settings.neofs_endpoint) else {
            return (OracleResponseCode::Error, String::new());
        };
        let auth = build_neofs_auth(settings, oracle_key);

        if settings.neofs_use_grpc {
            #[cfg(feature = "neofs-grpc")]
            {
                let Some(key) = oracle_key else {
                    return (OracleResponseCode::Error, String::new());
                };
                let fut = self.execute_grpc_request(&endpoint, request, &auth, key);
                return match tokio::time::timeout(settings.neofs_timeout, fut).await {
                    Ok(result) => result,
                    Err(_) => (OracleResponseCode::Error, String::new()),
                };
            }
            #[cfg(not(feature = "neofs-grpc"))]
            {
                return (OracleResponseCode::Error, String::new());
            }
        }

        let fut = self.execute_request(&endpoint, request, &auth);
        match tokio::time::timeout(settings.neofs_timeout, fut).await {
            Ok(result) => result,
            Err(_) => (OracleResponseCode::Error, String::new()),
        }
    }
}

#[cfg(test)]
mod neofs_timeout_tests {
    use super::OracleNeoFsProtocol;
    use crate::state_service::oracle::settings::OracleServiceSettings;
    use neo_primitives::OracleResponseCode;
    use std::time::Duration;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn neofs_timeout_maps_to_error_matching_csharp() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let _server = tokio::spawn(async move {
            if let Ok((_socket, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });

        let mut settings = OracleServiceSettings::default();
        settings.neofs_endpoint = format!("http://{addr}");
        settings.neofs_timeout = Duration::from_millis(50);

        let url = "neofs://2B157953A1C4E7877D53A1E921672A8B7A6F5888D79D3B0335A8C77F3A1D0E43/2B157953A1C4E7877D53A1E921672A8B7A6F5888D79D3B0335A8C77F3A1D0E43";
        let (code, body) = OracleNeoFsProtocol::new()
            .process(&settings, url, None)
            .await;
        assert_eq!(code, OracleResponseCode::Error);
        assert!(body.is_empty());
    }
}
