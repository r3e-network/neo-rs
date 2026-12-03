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

use crate::settings::OracleServiceSettings;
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
pub struct OracleNeoFsProtocol {
    client: reqwest::Client,
}

impl Default for OracleNeoFsProtocol {
    fn default() -> Self {
        Self::new()
    }
}

impl OracleNeoFsProtocol {
    /// Builds a NeoFS client with the standard oracle user agent.
    pub fn new() -> Self {
        let version = env!("CARGO_PKG_VERSION");
        let client = reqwest::Client::builder()
            .user_agent(format!("NeoOracleService/{version}"))
            .build()
            .expect("failed to build neofs http client");
        Self { client }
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
            Err(_) => (OracleResponseCode::Timeout, String::new()),
        }
    }
}
