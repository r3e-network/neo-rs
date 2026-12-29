//! NeoFS gRPC channel construction, request signing, and matryoshka response verification.

use super::auth::{sign_neofs_sha512, strip_bearer_prefix};
use super::json::normalize_neofs_hex_header;
use super::{NeoFsAuth, NeoFsRequest, neofs_v2};
use crate::security::{
    SsrfHostPolicy, ValidatedHostAddresses, validated_external_addresses_with_policy,
};
use hyper_util::rt::TokioIo;
use neo_cryptography::{Base64, Hex, NEOFS_ECDSA_SHA512_SIGNATURE_LEN, Secp256r1Crypto};
use neo_wallets::KeyPair;
use prost::Message;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::net::TcpStream;
use tonic::codegen::http::Uri;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tower_service::Service;

const NEOFS_GRPC_CONNECT_TIMEOUT: Duration = Duration::from_millis(120_000);
const NEOFS_SDK_VERSION_MAJOR: u32 = 2;
const NEOFS_SDK_VERSION_MINOR: u32 = 11;
const MAX_MATRYOSHKA_DEPTH: usize = 8;

/// Connector that dials only pre-validated socket addresses.
///
/// Keeps the original Endpoint URI (Host / TLS SNI) while preventing tonic's
/// default DNS resolver from rebinding to an unchecked address after the SSRF
/// check — the same pin model [`crate::security::SsrfGuardDnsResolver`] gives
/// reqwest on the NeoFS HTTP path.
#[derive(Clone, Debug)]
struct PinnedTcpConnector {
    addrs: Arc<[SocketAddr]>,
}

impl PinnedTcpConnector {
    fn new(addrs: Vec<SocketAddr>) -> Self {
        Self {
            addrs: Arc::from(addrs),
        }
    }
}

impl Service<Uri> for PinnedTcpConnector {
    type Response = TokioIo<TcpStream>;
    type Error = std::io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _dst: Uri) -> Self::Future {
        let addrs = Arc::clone(&self.addrs);
        Box::pin(async move {
            let mut last_err = std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                "no pinned addresses to dial",
            );
            for addr in addrs.iter() {
                match TcpStream::connect(addr).await {
                    Ok(stream) => return Ok(TokioIo::new(stream)),
                    Err(err) => last_err = err,
                }
            }
            Err(last_err)
        })
    }
}

/// Resolves `endpoint` under `policy` and returns socket addresses suitable for
/// a DNS-pinned tonic connector.
///
/// - IP literals that pass policy → single-element pin list (no DNS).
/// - Hostnames → every A/AAAA is validated; all survivors are returned with the
///   endpoint port applied (lookup uses port 0).
/// - Any blocked answer → `Err`.
pub(super) async fn resolve_neofs_grpc_pins(
    endpoint: &str,
    policy: SsrfHostPolicy,
) -> Result<Vec<SocketAddr>, String> {
    let uri = url::Url::parse(endpoint).map_err(|err| format!("invalid neofs endpoint: {err}"))?;
    let port = uri
        .port_or_known_default()
        .ok_or_else(|| "neofs endpoint missing port".to_string())?;

    match validated_external_addresses_with_policy(&uri, policy)
        .await
        .map_err(|err| format!("neofs grpc dns resolve failed: {err}"))?
    {
        ValidatedHostAddresses::Blocked => Err("neofs endpoint blocked by SSRF policy".to_string()),
        ValidatedHostAddresses::Literal => {
            let host = uri
                .host_str()
                .ok_or_else(|| "neofs endpoint missing host".to_string())?;
            let literal = host.trim_start_matches('[').trim_end_matches(']');
            let ip: std::net::IpAddr = literal
                .parse()
                .map_err(|err| format!("invalid neofs endpoint literal: {err}"))?;
            Ok(vec![SocketAddr::new(ip, port)])
        }
        ValidatedHostAddresses::Resolved(addrs) => {
            let pinned: Vec<SocketAddr> = addrs
                .into_iter()
                .map(|addr| SocketAddr::new(addr.ip(), port))
                .collect();
            if pinned.is_empty() {
                return Err("neofs grpc dns lookup returned no addresses".to_string());
            }
            Ok(pinned)
        }
    }
}

pub(super) async fn neofs_grpc_client(
    endpoint: &str,
    policy: SsrfHostPolicy,
) -> Result<neofs_v2::object::object_service_client::ObjectServiceClient<Channel>, String> {
    // Resolve + validate ALL answers under the same host policy as HTTPS / NeoFS
    // HTTP, then pin those IPs into the connector so a later DNS rebind cannot
    // open private/metadata hosts after the check.
    let pinned = resolve_neofs_grpc_pins(endpoint, policy).await?;

    let mut builder = Endpoint::from_shared(endpoint.to_string())
        .map_err(|err| format!("invalid neofs endpoint: {err}"))?
        .connect_timeout(NEOFS_GRPC_CONNECT_TIMEOUT)
        .timeout(NEOFS_GRPC_CONNECT_TIMEOUT);
    if endpoint.to_ascii_lowercase().starts_with("https://") {
        builder = builder
            .tls_config(ClientTlsConfig::new().with_enabled_roots())
            .map_err(|err| format!("invalid neofs tls config: {err}"))?;
    }
    let channel = builder
        .connect_with_connector(PinnedTcpConnector::new(pinned))
        .await
        .map_err(|err| format!("neofs grpc connect failed: {err}"))?;
    Ok(neofs_v2::object::object_service_client::ObjectServiceClient::new(channel))
}

pub(super) fn build_neofs_grpc_address(request: &NeoFsRequest) -> neofs_v2::refs::Address {
    neofs_v2::refs::Address {
        container_id: Some(neofs_v2::refs::ContainerId {
            value: request.container.as_bytes().to_vec(),
        }),
        object_id: Some(neofs_v2::refs::ObjectId {
            value: request.object.as_bytes().to_vec(),
        }),
    }
}

pub(super) fn build_neofs_meta_header(
    auth: &NeoFsAuth,
) -> Result<neofs_v2::session::RequestMetaHeader, String> {
    let mut meta = neofs_v2::session::RequestMetaHeader {
        version: Some(neofs_v2::refs::Version {
            major: NEOFS_SDK_VERSION_MAJOR,
            minor: NEOFS_SDK_VERSION_MINOR,
        }),
        ttl: 2,
        ..Default::default()
    };
    if let Some(token) = build_neofs_bearer_token(auth)? {
        meta.bearer_token = Some(token);
    }
    Ok(meta)
}

fn build_neofs_bearer_token(
    auth: &NeoFsAuth,
) -> Result<Option<neofs_v2::acl::BearerToken>, String> {
    let token = auth
        .token
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let Some(token) = token else {
        return Ok(None);
    };
    let data = Base64::try_decode(strip_bearer_prefix(token))
        .map_err(|_| "invalid bearer token".to_string())?;
    if data.is_empty() {
        return Ok(None);
    }

    let signature = auth
        .signature
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let signature_key = auth
        .signature_key
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());

    match (signature, signature_key) {
        (Some(signature), Some(signature_key)) => {
            let body = neofs_v2::acl::bearer_token::Body::decode(data.as_slice())
                .map_err(|_| "invalid bearer token body".to_string())?;
            let signature_bytes = decode_neofs_signature_bytes(signature)?;
            let key_bytes = decode_neofs_signature_bytes(signature_key)?;
            let scheme = if auth.wallet_connect {
                neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256WalletConnect as i32
            } else {
                neofs_v2::refs::SignatureScheme::EcdsaSha512 as i32
            };
            Ok(Some(neofs_v2::acl::BearerToken {
                body: Some(body),
                signature: Some(neofs_v2::refs::Signature {
                    key: key_bytes,
                    sign: signature_bytes,
                    scheme,
                }),
            }))
        }
        (None, None) => {
            let token = neofs_v2::acl::BearerToken::decode(data.as_slice())
                .map_err(|_| "invalid bearer token".to_string())?;
            Ok(Some(token))
        }
        _ => Err("missing bearer signature or key".to_string()),
    }
}

fn decode_neofs_signature_bytes(value: &str) -> Result<Vec<u8>, String> {
    let trimmed = value.trim();
    let normalized = normalize_neofs_hex_header(trimmed);
    if let Ok(decoded) = Hex::try_decode(&normalized) {
        return Ok(decoded);
    }
    Base64::try_decode(trimmed).map_err(|_| "invalid neofs signature".to_string())
}

pub(super) fn build_neofs_request_verification_header<B: Message>(
    body: &B,
    meta: &neofs_v2::session::RequestMetaHeader,
    key: &KeyPair,
) -> Result<neofs_v2::session::RequestVerificationHeader, String> {
    let body_signature = neofs_sign_message_part(&body.encode_to_vec(), key)?;
    let meta_signature = neofs_sign_message_part(&meta.encode_to_vec(), key)?;
    let origin_signature = neofs_sign_message_part(&[], key)?;
    Ok(neofs_v2::session::RequestVerificationHeader {
        body_signature: Some(body_signature),
        meta_signature: Some(meta_signature),
        origin_signature: Some(origin_signature),
        origin: None,
    })
}

fn neofs_sign_message_part(
    data: &[u8],
    key: &KeyPair,
) -> Result<neofs_v2::refs::Signature, String> {
    let signature = sign_neofs_sha512(data, key)?;
    Ok(neofs_v2::refs::Signature {
        key: key.compressed_public_key(),
        sign: signature,
        scheme: neofs_v2::refs::SignatureScheme::EcdsaSha512 as i32,
    })
}

pub(super) fn validate_neofs_response<B: Message>(
    body: &B,
    meta: Option<&neofs_v2::session::ResponseMetaHeader>,
    verify: Option<&neofs_v2::session::ResponseVerificationHeader>,
) -> Result<(), String> {
    let meta = meta.ok_or_else(|| "missing meta header".to_string())?;
    let verify = verify.ok_or_else(|| "missing verify header".to_string())?;
    if !verify_neofs_matryoshka(body, meta, verify) {
        return Err("invalid neofs response signature".to_string());
    }
    if let Some(status) = meta.status.as_ref()
        && !is_neofs_status_success(status)
    {
        return Err("neofs response status error".to_string());
    }
    Ok(())
}

fn normalize_p256_pubkey(key: &[u8]) -> Option<Vec<u8>> {
    neo_cryptography::ECPoint::decode(key, neo_cryptography::ECCurve::Secp256r1)
        .ok()?
        .encode_compressed()
        .ok()
}

fn verify_neofs_matryoshka<B: Message>(
    body: &B,
    meta: &neofs_v2::session::ResponseMetaHeader,
    verify: &neofs_v2::session::ResponseVerificationHeader,
) -> bool {
    let mut current_meta = meta;
    let mut current_verify = verify;
    for _depth in 0..MAX_MATRYOSHKA_DEPTH {
        let Some(meta_sig) = current_verify.meta_signature.as_ref() else {
            return false;
        };
        let Some(meta_key) = normalize_p256_pubkey(&meta_sig.key) else {
            return false;
        };
        if !verify_neofs_signature_bytes(meta_sig, &current_meta.encode_to_vec()) {
            return false;
        }

        let origin_bytes = current_verify
            .origin
            .as_ref()
            .map_or_default(prost::Message::encode_to_vec);
        let Some(origin_sig) = current_verify.origin_signature.as_ref() else {
            return false;
        };
        let Some(origin_key) = normalize_p256_pubkey(&origin_sig.key) else {
            return false;
        };
        if origin_key != meta_key {
            return false;
        }
        if !verify_neofs_signature_bytes(origin_sig, &origin_bytes) {
            return false;
        }

        let Some(next_verify) = current_verify.origin.as_deref() else {
            if current_meta.origin.is_some() {
                return false;
            }
            let Some(body_sig) = current_verify.body_signature.as_ref() else {
                return false;
            };
            let Some(body_key) = normalize_p256_pubkey(&body_sig.key) else {
                return false;
            };
            if body_key != meta_key {
                return false;
            }
            return verify_neofs_signature_bytes(body_sig, &body.encode_to_vec());
        };

        if current_verify.body_signature.is_some() {
            return false;
        }
        let Some(next_meta) = current_meta.origin.as_deref() else {
            return false;
        };
        current_meta = next_meta;
        current_verify = next_verify;
    }
    false
}

pub(super) fn verify_neofs_signature_bytes(
    signature: &neofs_v2::refs::Signature,
    data: &[u8],
) -> bool {
    if signature.key.is_empty() {
        return false;
    }
    match neofs_v2::refs::SignatureScheme::try_from(signature.scheme) {
        Ok(neofs_v2::refs::SignatureScheme::EcdsaSha512) => {
            if signature.sign.len() != NEOFS_ECDSA_SHA512_SIGNATURE_LEN {
                return false;
            }
            Secp256r1Crypto::verify_neofs_sha512(data, &signature.sign, &signature.key)
                .unwrap_or(false)
        }
        Ok(neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256) => {
            let Ok(sig): Result<[u8; 64], _> = signature.sign.as_slice().try_into() else {
                return false;
            };
            Secp256r1Crypto::verify(data, &sig, &signature.key).unwrap_or(false)
        }
        Ok(
            neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256WalletConnect
            | neofs_v2::refs::SignatureScheme::N3,
        )
        | Err(_) => false,
    }
}

fn is_neofs_status_success(status: &neofs_v2::status::Status) -> bool {
    status.code < 1024
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::SsrfHostPolicy;

    #[tokio::test]
    async fn resolve_neofs_grpc_pins_literals_and_blocks_metadata() {
        let public = resolve_neofs_grpc_pins("http://8.8.8.8:8080", SsrfHostPolicy::Strict)
            .await
            .expect("public literal");
        assert_eq!(public, vec!["8.8.8.8:8080".parse().expect("addr")]);

        let loopback =
            resolve_neofs_grpc_pins("http://127.0.0.1:8080", SsrfHostPolicy::AllowPrivate)
                .await
                .expect("loopback under AllowPrivate");
        assert_eq!(loopback, vec!["127.0.0.1:8080".parse().expect("addr")]);

        assert!(
            resolve_neofs_grpc_pins("http://127.0.0.1:8080", SsrfHostPolicy::Strict)
                .await
                .is_err(),
            "strict policy must refuse loopback literals"
        );
        assert!(
            resolve_neofs_grpc_pins("http://169.254.169.254/", SsrfHostPolicy::AllowPrivate)
                .await
                .is_err(),
            "link-local metadata must stay blocked"
        );
        assert!(
            resolve_neofs_grpc_pins(
                "http://metadata.google.internal/",
                SsrfHostPolicy::AllowPrivate
            )
            .await
            .is_err(),
            "cloud metadata hostnames must stay blocked"
        );
    }

    #[tokio::test]
    async fn neofs_grpc_client_refuses_unpinned_metadata_before_connect() {
        let err = neofs_grpc_client("http://169.254.169.254:80", SsrfHostPolicy::AllowPrivate)
            .await
            .expect_err("metadata must not dial");
        assert!(
            err.contains("SSRF") || err.contains("blocked"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn verifies_neofs_signature_from_core_signing_path() {
        let private_key = Secp256r1Crypto::generate_private_key();
        let key = KeyPair::from_private_key(&*private_key).expect("test key");
        let data = b"neofs response body";
        let signature = neofs_v2::refs::Signature {
            key: key.compressed_public_key(),
            sign: sign_neofs_sha512(data, &key).expect("neofs signature"),
            scheme: neofs_v2::refs::SignatureScheme::EcdsaSha512 as i32,
        };

        assert!(verify_neofs_signature_bytes(&signature, data));
        assert!(!verify_neofs_signature_bytes(&signature, b"mutated"));
    }

    #[test]
    fn verifies_rfc6979_sha256_and_rejects_mismatched_or_unsupported_schemes() {
        let private_key = Secp256r1Crypto::generate_private_key();
        let key = KeyPair::from_private_key(&*private_key).expect("test key");
        let data = b"neofs rfc6979 body";
        let digest = neo_cryptography::Crypto::sha256(data);
        let rfc6979_sig =
            Secp256r1Crypto::sign_prehash_raw(&digest, &private_key).expect("rfc6979 sign");

        let valid = neofs_v2::refs::Signature {
            key: key.compressed_public_key(),
            sign: rfc6979_sig.to_vec(),
            scheme: neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256 as i32,
        };
        assert!(verify_neofs_signature_bytes(&valid, data));
        assert!(!verify_neofs_signature_bytes(&valid, b"tampered"));

        let wrong_scheme = neofs_v2::refs::Signature {
            key: key.compressed_public_key(),
            sign: rfc6979_sig.to_vec(),
            scheme: neofs_v2::refs::SignatureScheme::EcdsaSha512 as i32,
        };
        assert!(!verify_neofs_signature_bytes(&wrong_scheme, data));

        let sha512_as_sha256 = neofs_v2::refs::Signature {
            key: key.compressed_public_key(),
            sign: sign_neofs_sha512(data, &key).expect("sha512 sig"),
            scheme: neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256 as i32,
        };
        assert!(!verify_neofs_signature_bytes(&sha512_as_sha256, data));

        for scheme in [
            neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256WalletConnect as i32,
            neofs_v2::refs::SignatureScheme::N3 as i32,
            99,
        ] {
            let unsupported = neofs_v2::refs::Signature {
                key: key.compressed_public_key(),
                sign: rfc6979_sig.to_vec(),
                scheme,
            };
            assert!(!verify_neofs_signature_bytes(&unsupported, data));
        }
    }

    #[test]
    fn matryoshka_rejects_mismatched_hop_keys_and_leaf_meta_origin() {
        let priv_a = Secp256r1Crypto::generate_private_key();
        let key_a = KeyPair::from_private_key(&*priv_a).expect("key a");
        let priv_b = Secp256r1Crypto::generate_private_key();
        let key_b = KeyPair::from_private_key(&*priv_b).expect("key b");
        let sign = |key: &KeyPair, bytes: &[u8]| neofs_v2::refs::Signature {
            key: key.compressed_public_key(),
            sign: sign_neofs_sha512(bytes, key).expect("sign"),
            scheme: neofs_v2::refs::SignatureScheme::EcdsaSha512 as i32,
        };
        let body = neofs_v2::object::GetResponse {
            body: None,
            meta_header: None,
            verify_header: None,
        };
        let meta = neofs_v2::session::ResponseMetaHeader {
            version: None,
            epoch: 1,
            ttl: 2,
            x_headers: Vec::new(),
            origin: None,
            status: None,
        };
        let ok_verify = neofs_v2::session::ResponseVerificationHeader {
            body_signature: Some(sign(&key_a, &body.encode_to_vec())),
            meta_signature: Some(sign(&key_a, &meta.encode_to_vec())),
            origin_signature: Some(sign(&key_a, &[])),
            origin: None,
        };
        assert!(verify_neofs_matryoshka(&body, &meta, &ok_verify));

        let mixed_verify = neofs_v2::session::ResponseVerificationHeader {
            body_signature: Some(sign(&key_b, &body.encode_to_vec())),
            ..ok_verify.clone()
        };
        assert!(!verify_neofs_matryoshka(&body, &meta, &mixed_verify));

        let meta_with_origin = neofs_v2::session::ResponseMetaHeader {
            origin: Some(Box::new(meta.clone())),
            ..meta
        };
        let trailing_verify = neofs_v2::session::ResponseVerificationHeader {
            meta_signature: Some(sign(&key_a, &meta_with_origin.encode_to_vec())),
            ..ok_verify
        };
        assert!(!verify_neofs_matryoshka(
            &body,
            &meta_with_origin,
            &trailing_verify
        ));
    }
}
