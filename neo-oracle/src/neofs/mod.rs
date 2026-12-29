//! NeoFS oracle protocol implementation (parity with Neo.Plugins.OracleService).

mod auth;
#[cfg(feature = "neofs-grpc")]
mod grpc;
#[cfg(feature = "neofs-grpc")]
mod grpc_requests;
mod http;
mod json;
#[cfg(feature = "neofs-grpc")]
mod json_session;
mod parse;

#[cfg(test)]
mod tests;

use crate::https::OracleHttpsProtocol;
use crate::security::{SsrfGuardDnsResolver, SsrfHostPolicy, validate_url_for_ssrf_with_policy};
use crate::settings::OracleServiceSettings;
use auth::build_neofs_auth;
use http::normalize_neofs_endpoint;
use neo_neofs::{ContainerId, ObjectId};
use neo_primitives::OracleResponseCode;
use neo_wallets::KeyPair;
use parse::{parse_neofs_request, parse_neofs_request_neogo};
use std::sync::{Arc, OnceLock};

#[cfg(feature = "neofs-grpc")]
pub(super) use neo_neofs::grpc::proto::neo::fs::v2 as neofs_v2;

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
    container: ContainerId,
    object: ObjectId,
    command: NeoFsCommand,
}

#[derive(Clone, Debug, Default)]
struct NeoFsAuth {
    token: Option<String>,
    signature: Option<String>,
    signature_key: Option<String>,
    wallet_connect: bool,
}

/// Client for the NeoFS oracle protocol (REST, plus gRPC under `neofs-grpc`).
///
/// HTTP transport always installs [`SsrfGuardDnsResolver`] so DNS rebinding
/// cannot silently open unexpected internal hosts. gRPC resolves under the same
/// [`SsrfHostPolicy`] and pins validated A/AAAA into the tonic connector (no
/// default DNS rebind). Operator-configured private endpoints remain reachable
/// as IP literals or via [`OracleServiceSettings::allow_private_host`] for DNS
/// names.
#[derive(Debug)]
pub struct OracleNeoFsProtocol {
    /// Strict SSRF-guarded client (blocks private DNS answers).
    client: reqwest::Client,
    /// Lazily initialized AllowPrivate SSRF-guarded client.
    private_client: Arc<OnceLock<reqwest::Client>>,
}

impl Default for OracleNeoFsProtocol {
    fn default() -> Self {
        Self::new()
    }
}

impl OracleNeoFsProtocol {
    fn build_client(resolver: SsrfGuardDnsResolver) -> Result<reqwest::Client, String> {
        OracleHttpsProtocol::base_client_builder()
            .dns_resolver(Arc::new(resolver))
            .build()
            .map_err(|err| format!("failed to build neofs http client: {err}"))
    }

    /// Fallibly builds a NeoFS client with the standard oracle user agent and SSRF DNS guard.
    pub fn try_new() -> Result<Self, String> {
        Ok(Self {
            client: Self::build_client(SsrfGuardDnsResolver::STRICT)?,
            private_client: Arc::new(OnceLock::new()),
        })
    }

    /// Builds a NeoFS client with the standard oracle user agent.
    pub fn new() -> Self {
        Self::try_new().expect("failed to build neofs http client")
    }

    fn private_client(&self) -> Result<&reqwest::Client, String> {
        if let Some(client) = self.private_client.get() {
            return Ok(client);
        }
        let built = Self::build_client(SsrfGuardDnsResolver::ALLOW_PRIVATE)?;
        Ok(self.private_client.get_or_init(|| built))
    }

    fn http_client_for(
        &self,
        settings: &OracleServiceSettings,
    ) -> Result<&reqwest::Client, String> {
        if settings.allow_private_host {
            self.private_client()
        } else {
            Ok(&self.client)
        }
    }

    /// Resolves a `neofs:` oracle request against the configured endpoint.
    pub async fn process(
        &self,
        settings: &OracleServiceSettings,
        url: &str,
        oracle_key: Option<&KeyPair>,
    ) -> (OracleResponseCode, String) {
        if !settings.is_url_allowed(url) {
            tracing::warn!(
                target: "neo::oracle",
                url = %url,
                "NeoFS URL blocked by policy"
            );
            return (OracleResponseCode::Forbidden, String::new());
        }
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

        // Operator endpoints still go through SSRF host policy: link-local /
        // metadata are always refused. Private/loopback IP literals are treated
        // as explicit operator config; DNS names require AllowPrivateHost.
        let endpoint_policy = neofs_endpoint_ssrf_policy(&endpoint, settings.allow_private_host);
        if validate_url_for_ssrf_with_policy(&endpoint, endpoint_policy).is_err() {
            tracing::warn!(
                target: "neo::oracle",
                endpoint = %endpoint,
                "NeoFS endpoint blocked by SSRF policy"
            );
            return (OracleResponseCode::Forbidden, String::new());
        }

        let auth = build_neofs_auth(settings, oracle_key);

        if settings.neofs_use_grpc {
            #[cfg(feature = "neofs-grpc")]
            {
                let Some(key) = oracle_key else {
                    return (OracleResponseCode::Error, String::new());
                };
                let fut =
                    self.execute_grpc_request(&endpoint, request, &auth, key, endpoint_policy);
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

        let client = match self.http_client_for(settings) {
            Ok(client) => client,
            Err(err) => {
                tracing::warn!(target: "neo::oracle", error = %err);
                return (OracleResponseCode::Error, String::new());
            }
        };

        let fut = self.execute_request(client, &endpoint, request, &auth);
        match tokio::time::timeout(settings.neofs_timeout, fut).await {
            Ok(result) => result,
            Err(_) => (OracleResponseCode::Error, String::new()),
        }
    }
}

/// Chooses the SSRF policy for an operator-configured NeoFS endpoint.
///
/// Explicit private/loopback IP literals are permitted without
/// `allow_private_host` (operator pinned the address). DNS hostnames that are
/// not public require `allow_private_host`. Link-local / metadata stay blocked.
fn neofs_endpoint_ssrf_policy(endpoint: &str, allow_private_host: bool) -> SsrfHostPolicy {
    if allow_private_host {
        return SsrfHostPolicy::AllowPrivate;
    }
    let Ok(uri) = url::Url::parse(endpoint) else {
        return SsrfHostPolicy::Strict;
    };
    match uri.host() {
        Some(url::Host::Ipv4(v4))
            if neo_p2p::ssrf::is_permitted_private_destination(std::net::IpAddr::V4(v4)) =>
        {
            SsrfHostPolicy::AllowPrivate
        }
        Some(url::Host::Ipv6(v6))
            if neo_p2p::ssrf::is_permitted_private_destination(std::net::IpAddr::V6(v6)) =>
        {
            SsrfHostPolicy::AllowPrivate
        }
        _ => SsrfHostPolicy::Strict,
    }
}

#[cfg(test)]
mod neofs_timeout_tests {
    use super::{OracleNeoFsProtocol, neofs_endpoint_ssrf_policy};
    use crate::security::SsrfHostPolicy;
    use crate::settings::OracleServiceSettings;
    use neo_primitives::OracleResponseCode;
    use std::time::Duration;
    use tokio::net::TcpListener;

    fn sample_neofs_oracle_url() -> String {
        use neo_cryptography::Base58;
        let container = Base58::encode(&[0x2Bu8; 32]);
        let object = Base58::encode(&[0x2Cu8; 32]);
        format!("neofs:{container}/{object}")
    }

    #[tokio::test]
    async fn neofs_timeout_maps_to_error_matching_csharp() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let _server = tokio::spawn(async move {
            if let Ok((_socket, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });

        let settings = OracleServiceSettings {
            neofs_endpoint: format!("http://{addr}"),
            neofs_timeout: Duration::from_millis(50),
            ..Default::default()
        };

        let url = sample_neofs_oracle_url();
        let (code, body) = OracleNeoFsProtocol::new()
            .process(&settings, &url, None)
            .await;
        assert_eq!(code, OracleResponseCode::Error);
        assert!(body.is_empty());
    }

    #[test]
    fn neofs_endpoint_policy_allows_operator_private_literals_not_metadata() {
        assert_eq!(
            neofs_endpoint_ssrf_policy("http://127.0.0.1:8080", false),
            SsrfHostPolicy::AllowPrivate
        );
        assert_eq!(
            neofs_endpoint_ssrf_policy("http://10.0.0.5:8080", false),
            SsrfHostPolicy::AllowPrivate
        );
        assert_eq!(
            neofs_endpoint_ssrf_policy("http://neofs.example.com", false),
            SsrfHostPolicy::Strict
        );
        assert_eq!(
            neofs_endpoint_ssrf_policy("http://neofs.example.com", true),
            SsrfHostPolicy::AllowPrivate
        );
        // Link-local is never treated as a permitted operator private destination.
        assert_eq!(
            neofs_endpoint_ssrf_policy("http://169.254.169.254/", false),
            SsrfHostPolicy::Strict
        );
    }

    #[tokio::test]
    async fn neofs_rejects_metadata_endpoint_even_with_allow_private() {
        let settings = OracleServiceSettings {
            neofs_endpoint: "http://169.254.169.254/".to_string(),
            allow_private_host: true,
            network: 0x3554_334E,
            ..Default::default()
        };
        let url = sample_neofs_oracle_url();
        let (code, body) = OracleNeoFsProtocol::new()
            .process(&settings, &url, None)
            .await;
        assert_eq!(code, OracleResponseCode::Forbidden);
        assert!(body.is_empty());
    }

    #[test]
    fn neofs_clients_install_ssrf_dns_guard() {
        let protocol = OracleNeoFsProtocol::new();
        let private = protocol
            .private_client()
            .expect("private NeoFS client builds with SSRF DNS guard");
        assert!(!std::ptr::eq(private, &protocol.client));
    }

    /// Parallel to [`neofs_clients_install_ssrf_dns_guard`]: gRPC must resolve
    /// under the shared SSRF policy and pin validated IPs into the tonic
    /// connector (not tonic's default DNS).
    #[cfg(feature = "neofs-grpc")]
    #[tokio::test]
    async fn neofs_grpc_installs_ssrf_dns_pin() {
        use super::grpc::{neofs_grpc_client, resolve_neofs_grpc_pins};

        let pins = resolve_neofs_grpc_pins("http://127.0.0.1:9", SsrfHostPolicy::AllowPrivate)
            .await
            .expect("operator loopback literal pins without DNS");
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].ip().to_string(), "127.0.0.1");
        assert_eq!(pins[0].port(), 9);

        // Connect attempt uses the pin path; refusal of metadata proves the
        // SSRF gate runs before tonic dials.
        let blocked =
            neofs_grpc_client("http://169.254.169.254:80", SsrfHostPolicy::AllowPrivate).await;
        assert!(blocked.is_err(), "gRPC must refuse metadata endpoints");

        // A reachable pin still goes through connect_with_connector (may fail
        // at HTTP/2 handshake on a raw TCP acceptor — that is fine).
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let _server = tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        let endpoint = format!("http://{addr}");
        let pins = resolve_neofs_grpc_pins(&endpoint, SsrfHostPolicy::AllowPrivate)
            .await
            .expect("listener literal");
        assert_eq!(pins, vec![addr]);
        // Exercise the full client builder; handshake failure is acceptable.
        let _ = neofs_grpc_client(&endpoint, SsrfHostPolicy::AllowPrivate).await;
    }
}
