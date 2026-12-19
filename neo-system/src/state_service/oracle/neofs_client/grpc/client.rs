//! Object API client for NeoFS storage nodes (the `neo.fs.v2.object`
//! service), with the request-signing protocol of neofs-sdk-go
//! (`crypto.SignRequestWithBuffer`) for API versions below 2.25: the
//! verification header carries RFC 6979 signatures of the body, the meta
//! header, and the empty origin of a fresh request, all with scheme
//! [`SCHEME_ECDSA_RFC6979_SHA256`](crate::state_service::oracle::neofs_client::signer::SCHEME_ECDSA_RFC6979_SHA256).
//!
//! `get`/`head`/`search` mirror neo-go's helper (`Get`, the `header`
//! command, `ObjectSearch`): non-OK status codes surface as errors, search
//! pages are retried with the helper's backoff policy, GET verifies header
//! content addressing, object ID signatures, and payload SHA-256 checksums,
//! and `container_get` verifies the container SHA-256 ID.

use super::proto::neo::fs::v2::{container, object, refs, session};
use crate::state_service::oracle::neofs_client::address::ObjectAddress;
use crate::state_service::oracle::neofs_client::error::NeoFsError;
use crate::state_service::oracle::neofs_client::ids::{ContainerId, ObjectId};
use crate::state_service::oracle::neofs_client::pool::{DEFAULT_STREAM_TIMEOUT, DEFAULT_TIMEOUT};
use crate::state_service::oracle::neofs_client::retry;
use crate::state_service::oracle::neofs_client::signer::{
    NeoFsSigner, SCHEME_ECDSA_RFC6979_SHA256, UserId,
};
use neo_cryptography::ecc::ECPoint;
use neo_cryptography::{Crypto, Hex, Secp256r1Crypto};
use prost::Message;
use std::time::Duration;
use tonic::Request;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};

#[cfg(test)]
mod tests;
mod types;

pub use types::{
    API_VERSION_MAJOR, API_VERSION_MINOR, NeoFsContainer, NeoFsObject, REQUEST_TTL,
    SEARCH_PAGE_SIZE_MAX, STATUS_ACCESS_DENIED, STATUS_CONTAINER_NOT_FOUND,
    STATUS_OBJECT_ALREADY_REMOVED, STATUS_OBJECT_NOT_FOUND, STATUS_OK, STATUS_WRONG_MAGIC_NUMBER,
    SearchResultItem,
};

/// Wire value of `refs.ChecksumType.SHA256`.
const CHECKSUM_TYPE_SHA256: i32 = 2;

/// Wire value of `refs.SignatureScheme.ECDSA_SHA512`.
const SCHEME_ECDSA_SHA512: i32 = 0;

/// Uncompressed `(0x04 || r || s)` length of NeoFS `ECDSA_SHA512` signatures.
const NEOFS_ECDSA_SHA512_SIGNATURE_LEN: usize = 65;

/// Maximum object payload bytes accepted from a single streamed `Get` response.
const MAX_OBJECT_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Wire value of `object.MatchType.STRING_EQUAL` (exact string equality).
const MATCH_TYPE_STRING_EQUAL: i32 = 1;

/// Wire value of `object.MatchType.NUM_GE` (numeric 'greater or equal
/// than').
const MATCH_TYPE_NUM_GE: i32 = 6;

/// Client bound to one NeoFS storage node (SDK `client.Client` over one
/// endpoint). Clone to share the pooled connection.
#[derive(Clone)]
pub struct NeoFsClient {
    client: object::object_service_client::ObjectServiceClient<Channel>,
    container_client: container::container_service_client::ContainerServiceClient<Channel>,
}

impl std::fmt::Debug for NeoFsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NeoFsClient").finish_non_exhaustive()
    }
}

impl NeoFsClient {
    /// Connects to a storage node. Addresses accept the SDK pool forms:
    /// `host:port` or `grpc://` (plaintext), and `grpcs://`, `tls://` or
    /// `https://` (TLS).
    pub async fn connect_with_timeout(
        address: &str,
        dial_timeout: Duration,
    ) -> Result<Self, NeoFsError> {
        let (uri, tls) = normalize_grpc_address(address)?;
        let mut builder = Endpoint::from_shared(uri)
            .map_err(|err| NeoFsError::Client(format!("invalid neofs endpoint: {err}")))?
            .connect_timeout(dial_timeout)
            .timeout(DEFAULT_TIMEOUT)
            .http2_keep_alive_interval(Duration::from_secs(30))
            .keep_alive_timeout(Duration::from_secs(10));
        if tls {
            builder = builder
                .tls_config(ClientTlsConfig::new().with_enabled_roots())
                .map_err(|err| NeoFsError::Client(format!("invalid neofs tls config: {err}")))?;
        }
        let channel = builder
            .connect()
            .await
            .map_err(|err| NeoFsError::Client(format!("neofs grpc connect failed: {err}")))?;
        Ok(Self {
            client: object::object_service_client::ObjectServiceClient::new(channel.clone()),
            container_client: container::container_service_client::ContainerServiceClient::new(
                channel,
            ),
        })
    }

    /// GET: reads the full object and returns header plus payload (neo-go
    /// helper `Get`). The response status is checked and the payload is
    /// verified against the header's SHA-256 checksum.
    pub async fn get(
        &mut self,
        signer: &NeoFsSigner,
        address: &ObjectAddress,
    ) -> Result<NeoFsObject, NeoFsError> {
        let body = object::get_request::Body {
            address: Some(proto_address(address)),
            raw: false,
        };
        let (meta, verify) = self.signed_parts(signer, &body)?;
        let mut request = Request::new(object::GetRequest {
            body: Some(body),
            meta_header: Some(meta),
            verify_header: Some(verify),
        });
        request.set_timeout(DEFAULT_TIMEOUT);
        let mut stream = self
            .client
            .get(request)
            .await
            .map_err(grpc_error)?
            .into_inner();
        let mut result = NeoFsObject {
            object_id: None,
            signature: None,
            header: None,
            payload: Vec::new(),
        };
        let mut expected_payload_len: Option<usize> = None;
        const GET_FRAME_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
        const MAX_GET_FRAMES: usize = 65_536;
        let overall_deadline = tokio::time::Instant::now() + DEFAULT_TIMEOUT;
        let mut frame_count: usize = 0;
        loop {
            let remaining = overall_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(NeoFsError::Client(
                    "neofs GET stream exceeded overall deadline".to_string(),
                ));
            }
            let frame_timeout = remaining.min(GET_FRAME_IDLE_TIMEOUT);
            let next = tokio::time::timeout(frame_timeout, stream.message())
                .await
                .map_err(|_| {
                    NeoFsError::Client("neofs GET stream timed out awaiting next frame".to_string())
                })?
                .map_err(grpc_error)?;
            let Some(response) = next else {
                break;
            };
            frame_count += 1;
            if frame_count > MAX_GET_FRAMES {
                return Err(NeoFsError::Client(
                    "neofs GET response exceeded maximum frame count".to_string(),
                ));
            }
            check_status(response.meta_header.as_ref())?;
            match response.body.and_then(|body| body.object_part) {
                Some(object::get_response::body::ObjectPart::Init(init)) => {
                    if result.header.is_some() {
                        return Err(NeoFsError::Client(
                            "duplicate Init frame in neofs GET response".to_string(),
                        ));
                    }
                    let header = init.header.ok_or_else(|| {
                        NeoFsError::Client("neofs GET Init frame missing header".to_string())
                    })?;
                    verify_object_identity_and_signature(
                        address,
                        init.object_id.as_ref(),
                        &header,
                        init.signature.as_ref(),
                    )?;
                    let object_id = address.object;
                    let declared_len = usize::try_from(header.payload_length).map_err(|_| {
                        NeoFsError::Client("neofs GET payload length overflows usize".to_string())
                    })?;
                    if declared_len > MAX_OBJECT_PAYLOAD_BYTES {
                        return Err(NeoFsError::Client(format!(
                            "neofs GET payload length {declared_len} exceeds cap {MAX_OBJECT_PAYLOAD_BYTES}"
                        )));
                    }
                    expected_payload_len = Some(declared_len);
                    result.object_id = Some(object_id);
                    result.signature = init.signature;
                    result.header = Some(header);
                }
                Some(object::get_response::body::ObjectPart::Chunk(chunk)) => {
                    let Some(declared_len) = expected_payload_len else {
                        return Err(NeoFsError::Client(
                            "neofs GET received Chunk before Init frame".to_string(),
                        ));
                    };
                    if chunk.is_empty() {
                        return Err(NeoFsError::Client(
                            "neofs GET received empty Chunk frame".to_string(),
                        ));
                    }
                    let next_len =
                        result
                            .payload
                            .len()
                            .checked_add(chunk.len())
                            .ok_or_else(|| {
                                NeoFsError::Client("neofs GET payload size overflow".to_string())
                            })?;
                    if next_len > declared_len || next_len > MAX_OBJECT_PAYLOAD_BYTES {
                        return Err(NeoFsError::Client(
                            "neofs GET payload exceeded declared length or cap".to_string(),
                        ));
                    }
                    result.payload.extend_from_slice(&chunk);
                }
                Some(object::get_response::body::ObjectPart::SplitInfo(info)) => {
                    return Err(split_object_error(address, &info));
                }
                None => {
                    return Err(NeoFsError::Client(
                        "neofs GET response carried empty object_part frame".to_string(),
                    ));
                }
            }
        }
        let Some(declared_len) = expected_payload_len else {
            return Err(NeoFsError::Client(
                "neofs GET response missing Init frame".to_string(),
            ));
        };
        if result.payload.len() != declared_len {
            return Err(NeoFsError::Client(format!(
                "neofs GET payload length mismatch: received {} bytes, header declared {declared_len}",
                result.payload.len()
            )));
        }
        verify_payload_checksum(&result)?;
        Ok(result)
    }

    /// SEARCH (one page): executes a single SearchV2 page and returns the
    /// result rows plus the continuation cursor (empty when exhausted),
    /// retrying the page with the helper's backoff policy. Archive sync
    /// consumers stream a container through this instead of materializing
    /// every object ID at once.
    pub async fn search_page(
        &mut self,
        signer: &NeoFsSigner,
        container: &ContainerId,
        filters: Vec<object::SearchFilter>,
        attributes: Vec<String>,
        page_size: u32,
        cursor: &str,
    ) -> Result<(Vec<SearchResultItem>, String), NeoFsError> {
        let page_size = page_size.clamp(1, SEARCH_PAGE_SIZE_MAX);
        let body = object::search_v2_request::Body {
            container_id: Some(refs::ContainerId {
                value: container.as_bytes().to_vec(),
            }),
            version: 0,
            filters,
            cursor: cursor.to_string(),
            count: page_size,
            attributes,
        };
        let (meta, verify) = self.signed_parts(signer, &body)?;
        // Requests are rebuilt per retry attempt because tonic::Request
        // is not Clone (its http::Extensions cannot be cloned).
        let base_client = self.client.clone();
        retry::retry(
            |_| {
                let mut request = Request::new(object::SearchV2Request {
                    body: Some(body.clone()),
                    meta_header: Some(meta.clone()),
                    verify_header: Some(verify.clone()),
                });
                request.set_timeout(DEFAULT_STREAM_TIMEOUT.min(Duration::from_secs(30)));
                let mut client = base_client.clone();
                async move { run_search_page(&mut client, request, page_size as usize).await }
            },
            || false,
        )
        .await
    }

    /// CONTAINER GET: reads the container definition, including its user
    /// attributes (SDK pool `ContainerGet`). The response status is checked.
    pub async fn container_get(
        &mut self,
        signer: &NeoFsSigner,
        container: &ContainerId,
    ) -> Result<NeoFsContainer, NeoFsError> {
        let body = container::get_request::Body {
            container_id: Some(refs::ContainerId {
                value: container.as_bytes().to_vec(),
            }),
        };
        let (meta, verify) = self.signed_parts(signer, &body)?;
        let mut request = Request::new(container::GetRequest {
            body: Some(body),
            meta_header: Some(meta),
            verify_header: Some(verify),
        });
        request.set_timeout(DEFAULT_TIMEOUT);
        let mut client = self.container_client.clone();
        let response = client.get(request).await.map_err(grpc_error)?.into_inner();
        check_status(response.meta_header.as_ref())?;
        let proto = response
            .body
            .and_then(|body| body.container)
            .ok_or_else(|| {
                NeoFsError::Client("container get response carries no container".to_string())
            })?;
        verify_container_id(container, &proto)?;
        Ok(NeoFsContainer {
            container_id: *container,
            container: proto,
        })
    }

    /// Builds the request meta header: version 2.17, TTL 2, epoch unset
    /// (proto: "Set to 0 if unknown"), network magic unset (0; protocol
    /// levels that predate the field).
    fn meta_header(&self) -> session::RequestMetaHeader {
        session::RequestMetaHeader {
            version: Some(refs::Version {
                major: API_VERSION_MAJOR,
                minor: API_VERSION_MINOR,
            }),
            epoch: 0,
            ttl: REQUEST_TTL,
            x_headers: Vec::new(),
            session_token: None,
            session_token_v2: None,
            bearer_token: None,
            origin: None,
            magic_number: 0,
        }
    }

    /// Builds the meta header and its verification header for a fresh
    /// request (SDK `SignRequestWithBuffer`, API < 2.25): the body and the
    /// meta header are signed with the signer's RFC 6979 key, and the empty
    /// origin is signed as well.
    fn signed_parts(
        &self,
        signer: &NeoFsSigner,
        body: &impl Message,
    ) -> Result<
        (
            session::RequestMetaHeader,
            session::RequestVerificationHeader,
        ),
        NeoFsError,
    > {
        let meta = self.meta_header();
        let signature = |data: &[u8]| -> Result<refs::Signature, NeoFsError> {
            let sign = signer.sign(data)?;
            Ok(refs::Signature {
                key: signer.public_key().to_vec(),
                sign: sign.to_vec(),
                scheme: SCHEME_ECDSA_RFC6979_SHA256,
            })
        };
        let verify = session::RequestVerificationHeader {
            body_signature: Some(signature(&body.encode_to_vec())?),
            meta_signature: Some(signature(&meta.encode_to_vec())?),
            origin_signature: Some(signature(&[])?),
            origin: None,
        };
        Ok((meta, verify))
    }
}

/// GET convenience mirroring the helper's block/state fetcher pattern:
/// retry with the helper's backoff, reconnecting to the next pool node
/// after each failed attempt.
pub async fn get_from_pool(
    pool: &crate::state_service::oracle::neofs_client::pool::Pool,
    signer: &NeoFsSigner,
    address: &ObjectAddress,
) -> Result<NeoFsObject, NeoFsError> {
    retry::retry(
        |_| {
            let endpoint = pool.current_endpoint().to_string();
            let dial_timeout = pool.config().dial_timeout;
            async move {
                let mut client =
                    match NeoFsClient::connect_with_timeout(&endpoint, dial_timeout).await {
                        Ok(client) => client,
                        Err(err) => {
                            pool.rotate();
                            return Err(err);
                        }
                    };
                let result = client.get(signer, address).await;
                if result.is_err() {
                    pool.rotate();
                }
                result
            }
        },
        || false,
    )
    .await
}

/// Builds a `STRING_EQUAL` object attribute filter (`attribute == value`).
pub fn string_eq_filter(key: &str, value: &str) -> object::SearchFilter {
    object::SearchFilter {
        match_type: MATCH_TYPE_STRING_EQUAL,
        key: key.to_string(),
        value: value.to_string(),
    }
}

/// Builds a `NUM_GE` object attribute filter: `attribute >= value` with
/// base-10 integers on both sides (the fetchers' numeric search predicate,
/// neo-go `filters.AddFilter(..., MatchNumGE)`).
pub fn number_ge_filter(key: &str, value: &str) -> object::SearchFilter {
    object::SearchFilter {
        match_type: MATCH_TYPE_NUM_GE,
        key: key.to_string(),
        value: value.to_string(),
    }
}

/// Fetches one SearchV2 page: result rows plus the continuation cursor.
/// The vendored 2.17 proto declares `SearchV2` as a unary RPC: one response
/// per page, paginated by repeating the call with the returned cursor.
async fn run_search_page(
    client: &mut object::object_service_client::ObjectServiceClient<Channel>,
    request: Request<object::SearchV2Request>,
    max_items: usize,
) -> Result<(Vec<SearchResultItem>, String), NeoFsError> {
    let response = client
        .search_v2(request)
        .await
        .map_err(grpc_error)?
        .into_inner();
    check_status(response.meta_header.as_ref())?;
    let mut items = Vec::new();
    let mut cursor = String::new();
    if let Some(body) = response.body {
        if body.result.len() > max_items {
            return Err(NeoFsError::Client(format!(
                "neofs SearchV2 returned {} rows, exceeding page size {max_items}",
                body.result.len()
            )));
        }
        cursor = body.cursor;
        for row in body.result {
            items.push(SearchResultItem {
                id: row
                    .id
                    .as_ref()
                    .map(|id| ObjectId::from_raw(&id.value))
                    .transpose()?
                    .ok_or_else(|| {
                        NeoFsError::Client("search result row carries no object id".to_string())
                    })?,
                attributes: row.attributes,
            });
        }
    }
    Ok((items, cursor))
}

/// Converts an [`ObjectAddress`] into the protobuf `refs.Address`.
fn proto_address(address: &ObjectAddress) -> refs::Address {
    refs::Address {
        container_id: Some(refs::ContainerId {
            value: address.container.as_bytes().to_vec(),
        }),
        object_id: Some(refs::ObjectId {
            value: address.object.as_bytes().to_vec(),
        }),
    }
}

/// Normalizes a pool-style address into a tonic endpoint URI plus a TLS
/// flag (SDK `pool` address handling): bare `host:port` and `grpc://` are
/// plaintext; `grpcs://`, `tls://` and `https://` use TLS.
fn normalize_grpc_address(address: &str) -> Result<(String, bool), NeoFsError> {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return Err(NeoFsError::Client("address is empty".to_string()));
    }
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => (String::new(), trimmed),
    };
    let (uri, tls) = match scheme.as_str() {
        "" | "grpc" => (format!("http://{rest}"), false),
        "grpcs" | "tls" | "https" => (format!("https://{rest}"), true),
        other => {
            return Err(NeoFsError::Client(format!(
                "unsupported neofs address scheme: {other}"
            )));
        }
    };
    Ok((uri, tls))
}

/// Maps the response status to `Ok(())` for success and reports every
/// non-OK code as an error (SDK behavior), preferring the server message
/// and falling back to the canonical code name.
fn check_status(meta: Option<&session::ResponseMetaHeader>) -> Result<(), NeoFsError> {
    let Some(status) = meta.and_then(|meta| meta.status.as_ref()) else {
        return Ok(());
    };
    if status.code == STATUS_OK {
        return Ok(());
    }
    let text = if status.message.is_empty() {
        status_text(status.code).to_string()
    } else {
        status.message.clone()
    };
    Err(NeoFsError::Client(format!(
        "neofs request failed with status {}: {text}",
        status.code
    )))
}

/// Canonical status names for the codes the object service documents.
fn status_text(code: u32) -> &'static str {
    match code {
        STATUS_WRONG_MAGIC_NUMBER => "WRONG_MAGIC_NUMBER",
        1_026 => "SIGNATURE_VERIFICATION_FAIL",
        1_028 => "BAD_REQUEST",
        STATUS_ACCESS_DENIED => "ACCESS_DENIED",
        STATUS_OBJECT_NOT_FOUND => "OBJECT_NOT_FOUND",
        2_050 => "LOCKED",
        STATUS_OBJECT_ALREADY_REMOVED => "OBJECT_ALREADY_REMOVED",
        2_053 => "OUT_OF_RANGE",
        2_054 => "QUOTA_EXCEEDED",
        STATUS_CONTAINER_NOT_FOUND => "CONTAINER_NOT_FOUND",
        4_097 => "TOKEN_EXPIRED",
        _ => "failure",
    }
}

/// Decodes and normalizes a P-256 public key to its 33-byte compressed SEC1 form.
fn normalize_p256_public_key(key: &[u8]) -> Result<[u8; 33], NeoFsError> {
    let point = ECPoint::decode_secp256r1(key)
        .map_err(|err| NeoFsError::Crypto(format!("invalid P-256 public key: {err}")))?;
    let compressed: [u8; 33] = point
        .as_bytes()
        .try_into()
        .map_err(|_| NeoFsError::Crypto("invalid P-256 compressed key length".to_string()))?;
    Ok(compressed)
}

/// Verifies a NeoFS signature over `payload`, returning the normalized 33-byte
/// compressed signer public key.
fn verify_neofs_signature(
    scheme: i32,
    payload: &[u8],
    sig: &refs::Signature,
    label: &str,
) -> Result<[u8; 33], NeoFsError> {
    let pubkey = normalize_p256_public_key(&sig.key)?;
    let valid = match scheme {
        SCHEME_ECDSA_SHA512 => {
            if sig.sign.len() != NEOFS_ECDSA_SHA512_SIGNATURE_LEN {
                return Err(NeoFsError::Crypto(format!(
                    "invalid {label} SHA-512 signature length: expected {NEOFS_ECDSA_SHA512_SIGNATURE_LEN}, got {}",
                    sig.sign.len()
                )));
            }
            Secp256r1Crypto::verify_neofs_sha512(payload, &sig.sign, &pubkey).map_err(|err| {
                NeoFsError::Crypto(format!("invalid {label} SHA-512 signature: {err}"))
            })?
        }
        SCHEME_ECDSA_RFC6979_SHA256 => {
            let signature: &[u8; 64] = sig.sign.as_slice().try_into().map_err(|_| {
                NeoFsError::Crypto(format!(
                    "invalid {label} RFC6979 signature length: expected 64, got {}",
                    sig.sign.len()
                ))
            })?;
            Secp256r1Crypto::verify(payload, signature, &pubkey).map_err(|err| {
                NeoFsError::Crypto(format!("invalid {label} RFC6979 signature: {err}"))
            })?
        }
        other => {
            return Err(NeoFsError::Client(format!(
                "unsupported {label} signature scheme {other}"
            )));
        }
    };
    if !valid {
        return Err(NeoFsError::Client(format!(
            "neofs GET {label} signature verification failed"
        )));
    }
    Ok(pubkey)
}

/// Verifies a NeoFS v1 object-put session token delegating signing authority
/// from `header_owner_id` to `signer_pubkey`.
fn verify_object_session_token(
    token: &session::SessionToken,
    address: &ObjectAddress,
    creation_epoch: u64,
    header_owner_id: &UserId,
    signer_pubkey: &[u8; 33],
) -> Result<(), NeoFsError> {
    let body = token.body.as_ref().ok_or_else(|| {
        NeoFsError::Client("neofs GET object session_token missing body".to_string())
    })?;
    let sig = token.signature.as_ref().ok_or_else(|| {
        NeoFsError::Client("neofs GET object session_token missing signature".to_string())
    })?;
    let body_bytes = body.encode_to_vec();
    let token_signer_pubkey =
        verify_neofs_signature(sig.scheme, &body_bytes, sig, "session_token")?;

    let token_owner_raw = body.owner_id.as_ref().ok_or_else(|| {
        NeoFsError::Client("neofs GET object session_token missing owner_id".to_string())
    })?;
    let token_owner = UserId::from_raw(&token_owner_raw.value)?;
    if token_owner != *header_owner_id {
        return Err(NeoFsError::Client(
            "neofs GET object session_token owner_id mismatch".to_string(),
        ));
    }
    if UserId::from_public_key(&token_signer_pubkey) != *header_owner_id {
        return Err(NeoFsError::Client(
            "neofs GET object session_token signature key does not match owner_id".to_string(),
        ));
    }
    let delegated_key = normalize_p256_public_key(&body.session_key)?;
    if delegated_key != *signer_pubkey {
        return Err(NeoFsError::Client(
            "neofs GET object signer key does not match session_token session_key".to_string(),
        ));
    }

    let lifetime = body.lifetime.as_ref().ok_or_else(|| {
        NeoFsError::Client("neofs GET object session_token missing lifetime".to_string())
    })?;
    if creation_epoch < lifetime.nbf || creation_epoch > lifetime.exp {
        return Err(NeoFsError::Client(format!(
            "neofs GET object creation_epoch {creation_epoch} outside session_token lifetime [{}..={}]",
            lifetime.nbf, lifetime.exp
        )));
    }

    let Some(session::session_token::body::Context::Object(ctx)) = body.context.as_ref() else {
        return Err(NeoFsError::Client(
            "neofs GET object session_token must carry object session context".to_string(),
        ));
    };
    if ctx.verb != session::object_session_context::Verb::Put as i32 {
        return Err(NeoFsError::Client(format!(
            "neofs GET object session_token verb {} is not Put",
            ctx.verb
        )));
    }
    let target = ctx.target.as_ref().ok_or_else(|| {
        NeoFsError::Client("neofs GET object session_token missing target".to_string())
    })?;
    let target_container_raw = target.container.as_ref().ok_or_else(|| {
        NeoFsError::Client("neofs GET object session_token missing target container".to_string())
    })?;
    let target_container = ContainerId::from_raw(&target_container_raw.value)?;
    if target_container != address.container {
        return Err(NeoFsError::Client(
            "neofs GET object session_token container mismatch".to_string(),
        ));
    }
    if !target.objects.is_empty()
        && !target
            .objects
            .iter()
            .any(|obj| obj.value == address.object.as_bytes())
    {
        return Err(NeoFsError::Client(
            "neofs GET object_id is not listed in session_token target objects".to_string(),
        ));
    }
    Ok(())
}

/// Verifies object content addressing (`SHA-256(header) == address.object`),
/// reported container/object IDs, the cryptographic signature over
/// `refs.ObjectID`, and owner / session-token authority binding.
fn verify_object_identity_and_signature(
    address: &ObjectAddress,
    object_id: Option<&refs::ObjectId>,
    header: &object::Header,
    signature: Option<&refs::Signature>,
) -> Result<(), NeoFsError> {
    let reported_id = object_id
        .ok_or_else(|| NeoFsError::Client("neofs GET Init frame missing object_id".to_string()))
        .and_then(|id| ObjectId::from_raw(&id.value))?;
    if reported_id != address.object {
        return Err(NeoFsError::Client(format!(
            "neofs GET returned mismatched object_id {reported_id} (expected {})",
            address.object
        )));
    }
    let container_id = header
        .container_id
        .as_ref()
        .ok_or_else(|| NeoFsError::Client("neofs GET header missing container_id".to_string()))
        .and_then(|id| ContainerId::from_raw(&id.value))?;
    if container_id != address.container {
        return Err(NeoFsError::Client(format!(
            "neofs GET returned mismatched container_id {container_id} (expected {})",
            address.container
        )));
    }
    let owner_id = header
        .owner_id
        .as_ref()
        .ok_or_else(|| NeoFsError::Client("neofs GET header missing owner_id".to_string()))
        .and_then(|id| UserId::from_raw(&id.value))?;
    let header_hash = Crypto::sha256(&header.encode_to_vec());
    if header_hash != *address.object.as_bytes() {
        return Err(NeoFsError::Client(
            "neofs GET object header SHA-256 mismatch".to_string(),
        ));
    }
    let sig = signature.ok_or_else(|| {
        NeoFsError::Client("neofs GET Init frame missing object signature".to_string())
    })?;
    let signed_id = refs::ObjectId {
        value: address.object.as_bytes().to_vec(),
    };
    let signed_bytes = signed_id.encode_to_vec();
    let signer_pubkey = verify_neofs_signature(sig.scheme, &signed_bytes, sig, "object")?;

    match (
        header.session_token.as_ref(),
        header.session_token_v2.as_ref(),
    ) {
        (Some(_), Some(_)) => {
            return Err(NeoFsError::Client(
                "neofs GET header carries both session_token and session_token_v2".to_string(),
            ));
        }
        (None, Some(_)) => {
            return Err(NeoFsError::Client(
                "neofs GET header uses unsupported session_token_v2".to_string(),
            ));
        }
        (Some(token), None) => {
            verify_object_session_token(
                token,
                address,
                header.creation_epoch,
                &owner_id,
                &signer_pubkey,
            )?;
        }
        (None, None) => {
            if UserId::from_public_key(&signer_pubkey) != owner_id {
                return Err(NeoFsError::Client(
                    "neofs GET object signer key does not match header owner_id".to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// Verifies container content addressing (`SHA-256(container) == expected`).
fn verify_container_id(
    expected: &ContainerId,
    container: &container::Container,
) -> Result<(), NeoFsError> {
    let digest = Crypto::sha256(&container.encode_to_vec());
    if digest != *expected.as_bytes() {
        return Err(NeoFsError::Client(
            "neofs container definition SHA-256 mismatch".to_string(),
        ));
    }
    Ok(())
}

/// Verifies the GET result payload against the header's SHA-256 checksum
/// (`Header.payload_hash`, checksum type `SHA256`).
fn verify_payload_checksum(result: &NeoFsObject) -> Result<(), NeoFsError> {
    let checksum = result
        .header
        .as_ref()
        .and_then(|header| header.payload_hash.as_ref())
        .ok_or_else(|| {
            NeoFsError::Client("object header missing payload SHA-256 checksum".to_string())
        })?;
    if checksum.r#type != CHECKSUM_TYPE_SHA256 {
        return Err(NeoFsError::Client(format!(
            "unsupported object payload checksum type {}",
            checksum.r#type
        )));
    }
    let digest = Crypto::sha256(&result.payload);
    if checksum.sum.as_slice() != digest.as_slice() {
        return Err(NeoFsError::Client(
            "object payload checksum mismatch".to_string(),
        ));
    }
    Ok(())
}

/// Builds the error for GET/HEAD responses that report a split object
/// (assembling split hierarchies is out of scope of the helper port).
fn split_object_error(address: &ObjectAddress, info: &object::SplitInfo) -> NeoFsError {
    NeoFsError::Client(match info.first_part.as_ref() {
        Some(first) => format!(
            "object {address} is split; split assembly is not supported (first part {})",
            Hex::encode(&first.value)
        ),
        None => format!("object {address} is split; split assembly is not supported"),
    })
}

/// Maps a tonic RPC error to the crate error type.
fn grpc_error(status: tonic::Status) -> NeoFsError {
    NeoFsError::Client(format!("neofs grpc call failed: {status}"))
}
