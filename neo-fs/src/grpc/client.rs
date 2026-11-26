//! Object API client for NeoFS storage nodes (the `neo.fs.v2.object`
//! service), with the request-signing protocol of neofs-sdk-go
//! (`crypto.SignRequestWithBuffer`) for API versions below 2.25: the
//! verification header carries RFC 6979 signatures of the body, the meta
//! header, and the empty origin of a fresh request, all with scheme
//! [`SCHEME_ECDSA_RFC6979_SHA256`](crate::signer::SCHEME_ECDSA_RFC6979_SHA256).
//!
//! `get`/`head`/`search` mirror neo-go's helper (`Get`, the `header`
//! command, `ObjectSearch`): non-OK status codes surface as errors, search
//! pages are retried with the helper's backoff policy, and like the Go
//! reference the response verification header is not checked (the payload
//! checksum is the integrity gate for GET).

use super::proto::neo::fs::v2::{container, object, refs, session};
use crate::address::ObjectAddress;
use crate::error::NeoFsError;
use crate::ids::{ContainerId, ObjectId};
use crate::pool::{DEFAULT_DIAL_TIMEOUT, DEFAULT_STREAM_TIMEOUT, DEFAULT_TIMEOUT};
use crate::retry;
use crate::signer::{NeoFsSigner, SCHEME_ECDSA_RFC6979_SHA256};
use neo_crypto::Crypto;
use prost::Message;
use std::time::Duration;
use tonic::Request;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};

/// Meta-header API version reported to storage nodes: 2.17, the protocol
/// level of the vendored `neo.fs.v2` protos. Requests below 2.25 use the
/// three-signature verification matryoshka, and servers attach response
/// verification headers to `<= 2.17` requests.
pub const API_VERSION_MAJOR: u32 = 2;
pub const API_VERSION_MINOR: u32 = 17;

/// Request TTL: maximum number of intermediate nodes in the route (the SDK
/// default meta header value).
pub const REQUEST_TTL: u32 = 2;

/// Upper bound of one SearchV2 page (`SearchV2Request.Body.count`).
pub const SEARCH_PAGE_SIZE_MAX: u32 = 1_000;

/// Status code: request processed successfully.
pub const STATUS_OK: u32 = 0;
/// Status code: wrong NeoFS network magic (`CommonFail`, section 1).
pub const STATUS_WRONG_MAGIC_NUMBER: u32 = 1_025;
/// Status code: access denied by ACL (object section 2, code 0).
pub const STATUS_ACCESS_DENIED: u32 = 2_048;
/// Status code: object not found in container.
pub const STATUS_OBJECT_NOT_FOUND: u32 = 2_049;
/// Status code: object marked as deleted.
pub const STATUS_OBJECT_ALREADY_REMOVED: u32 = 2_052;
/// Status code: container not found (container section 3, code 0).
pub const STATUS_CONTAINER_NOT_FOUND: u32 = 3_072;

/// Wire value of `refs.ChecksumType.SHA256`.
const CHECKSUM_TYPE_SHA256: i32 = 2;

/// Wire value of `object.MatchType.STRING_EQUAL`.
const MATCH_TYPE_STRING_EQUAL: i32 = 1;

/// Wire value of `object.MatchType.NUM_GE` (numeric 'greater or equal
/// than').
const MATCH_TYPE_NUM_GE: i32 = 6;

/// Full GET result: object metadata plus the assembled payload.
#[derive(Debug, Clone)]
pub struct NeoFsObject {
    /// Object ID reported by the server (SDK `object.Object.GetID`).
    pub object_id: Option<ObjectId>,
    /// Signature of the object ID (surfaced unchecked, like neo-go).
    pub signature: Option<refs::Signature>,
    /// Object header.
    pub header: Option<object::Header>,
    /// Payload bytes from all response chunks, in receiving order.
    pub payload: Vec<u8>,
}

/// HEAD result: the full header with the signed object ID.
#[derive(Debug, Clone)]
pub struct NeoFsHead {
    /// The requested object ID.
    pub object_id: ObjectId,
    /// Signature of the object ID.
    pub signature: Option<refs::Signature>,
    /// Full object header (`HeaderWithSignature.header`).
    pub header: object::Header,
}

/// One SearchV2 result row: object ID plus the values of the requested
/// attributes (SDK `client.SearchResultItem`).
#[derive(Debug, Clone)]
pub struct SearchResultItem {
    /// Matching object ID.
    pub id: ObjectId,
    /// Values of the attributes requested in [`NeoFsClient::search`].
    pub attributes: Vec<String>,
}

/// CONTAINER GET result: the container definition with its user attributes
/// (SDK `container.Container`).
#[derive(Debug, Clone)]
pub struct NeoFsContainer {
    /// The requested container ID.
    pub container_id: ContainerId,
    /// Full protobuf container (attributes, placement policy, basic ACL).
    pub container: container::Container,
}

impl NeoFsContainer {
    /// The value of a user attribute, if present (SDK `Container.Attribute`).
    pub fn attribute(&self, key: &str) -> Option<&str> {
        self.container
            .attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .map(|attribute| attribute.value.as_str())
    }
}

/// Client bound to one NeoFS storage node (SDK `client.Client` over one
/// endpoint). Clone to share the pooled connection.
#[derive(Clone)]
pub struct NeoFsClient {
    client: object::object_service_client::ObjectServiceClient<Channel>,
    container_client: container::container_service_client::ContainerServiceClient<Channel>,
    magic_number: u64,
}

impl NeoFsClient {
    /// Connects to a storage node with the helper's dial timeout (neo-go
    /// `GetClient`).
    pub async fn connect(address: &str) -> Result<Self, NeoFsError> {
        Self::connect_with_timeout(address, DEFAULT_DIAL_TIMEOUT).await
    }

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
            .connect_timeout(dial_timeout);
        if tls {
            builder = builder
                .tls_config(ClientTlsConfig::new())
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
            magic_number: 0,
        })
    }

    /// Sets the NeoFS network magic attached to request meta headers
    /// (`RequestMetaHeader.magic_number`). Unset (0) matches protocol
    /// levels that predate the field.
    #[must_use]
    pub fn with_magic_number(mut self, magic_number: u64) -> Self {
        self.magic_number = magic_number;
        self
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
        while let Some(response) = stream.message().await.map_err(grpc_error)? {
            check_status(response.meta_header.as_ref())?;
            match response.body.and_then(|body| body.object_part) {
                Some(object::get_response::body::ObjectPart::Init(init)) => {
                    result.object_id = init
                        .object_id
                        .as_ref()
                        .map(|id| ObjectId::from_raw(&id.value))
                        .transpose()?;
                    result.signature = init.signature;
                    result.header = init.header;
                }
                Some(object::get_response::body::ObjectPart::Chunk(chunk)) => {
                    result.payload.extend_from_slice(&chunk);
                }
                Some(object::get_response::body::ObjectPart::SplitInfo(info)) => {
                    return Err(split_object_error(address, &info));
                }
                None => {}
            }
        }
        verify_payload_checksum(&result)?;
        Ok(result)
    }

    /// HEAD: returns the full object header (the `header` command of the
    /// helper, without the JSON marshaling step).
    pub async fn head(
        &mut self,
        signer: &NeoFsSigner,
        address: &ObjectAddress,
    ) -> Result<NeoFsHead, NeoFsError> {
        let body = object::head_request::Body {
            address: Some(proto_address(address)),
            main_only: false,
            raw: false,
        };
        let (meta, verify) = self.signed_parts(signer, &body)?;
        let mut request = Request::new(object::HeadRequest {
            body: Some(body),
            meta_header: Some(meta),
            verify_header: Some(verify),
        });
        request.set_timeout(DEFAULT_TIMEOUT);
        let response = self
            .client
            .head(request)
            .await
            .map_err(grpc_error)?
            .into_inner();
        check_status(response.meta_header.as_ref())?;
        let head = response
            .body
            .and_then(|body| body.head)
            .ok_or_else(|| NeoFsError::Client("empty head response".to_string()))?;
        match head {
            object::head_response::body::Head::Header(with_signature) => {
                let header = with_signature.header.ok_or_else(|| {
                    NeoFsError::Client("head response carries no header".to_string())
                })?;
                Ok(NeoFsHead {
                    object_id: address.object,
                    signature: with_signature.signature,
                    header,
                })
            }
            object::head_response::body::Head::ShortHeader(_) => Err(NeoFsError::Client(
                "unexpected short header response".to_string(),
            )),
            object::head_response::body::Head::SplitInfo(info) => {
                Err(split_object_error(address, &info))
            }
        }
    }

    /// SEARCH: collects every page of SearchV2 results (matching object IDs
    /// plus the values of `attributes`) by following the continuation
    /// cursor. `page_size` is clamped to [`SEARCH_PAGE_SIZE_MAX`].
    pub async fn search(
        &mut self,
        signer: &NeoFsSigner,
        container: &ContainerId,
        filters: Vec<object::SearchFilter>,
        attributes: Vec<String>,
        page_size: u32,
    ) -> Result<Vec<SearchResultItem>, NeoFsError> {
        let page_size = page_size.clamp(1, SEARCH_PAGE_SIZE_MAX);
        let mut results = Vec::new();
        let mut cursor = String::new();
        loop {
            let (page, next_cursor) = self
                .search_page(
                    signer,
                    container,
                    filters.clone(),
                    attributes.clone(),
                    page_size,
                    &cursor,
                )
                .await?;
            results.extend(page);
            if next_cursor.is_empty() {
                return Ok(results);
            }
            cursor = next_cursor;
        }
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
                request.set_timeout(DEFAULT_STREAM_TIMEOUT);
                let mut client = base_client.clone();
                async move { run_search_page(&mut client, request).await }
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
        Ok(NeoFsContainer {
            container_id: *container,
            container: proto,
        })
    }

    /// Builds the request meta header: version 2.17, TTL 2, epoch unset
    /// (proto: "Set to 0 if unknown"), optional network magic.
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
            magic_number: self.magic_number,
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
    pool: &crate::pool::Pool,
    signer: &NeoFsSigner,
    address: &ObjectAddress,
) -> Result<NeoFsObject, NeoFsError> {
    retry::retry(
        |_| {
            let endpoint = pool.current_endpoint().to_string();
            let dial_timeout = pool.config().dial_timeout;
            async move {
                let mut client = NeoFsClient::connect_with_timeout(&endpoint, dial_timeout).await?;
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

/// Builds a `STRING_EQUAL` object attribute filter.
pub fn string_equal_filter(key: &str, value: &str) -> object::SearchFilter {
    object::SearchFilter {
        match_type: MATCH_TYPE_STRING_EQUAL,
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

/// Verifies the GET result payload against the header's SHA-256 checksum
/// (`Header.payload_hash`, checksum type `SHA256`).
fn verify_payload_checksum(result: &NeoFsObject) -> Result<(), NeoFsError> {
    let Some(checksum) = result
        .header
        .as_ref()
        .and_then(|header| header.payload_hash.as_ref())
    else {
        return Ok(());
    };
    if checksum.r#type == CHECKSUM_TYPE_SHA256 {
        let digest = Crypto::sha256(&result.payload);
        if checksum.sum.as_slice() != digest.as_slice() {
            return Err(NeoFsError::Client(
                "object payload checksum mismatch".to_string(),
            ));
        }
    }
    Ok(())
}

/// Builds the error for GET/HEAD responses that report a split object
/// (assembling split hierarchies is out of scope of the helper port).
fn split_object_error(address: &ObjectAddress, info: &object::SplitInfo) -> NeoFsError {
    NeoFsError::Client(match info.first_part.as_ref() {
        Some(first) => format!(
            "object {address} is split; split assembly is not supported (first part {})",
            hex::encode(&first.value)
        ),
        None => format!("object {address} is split; split assembly is not supported"),
    })
}

/// Maps a tonic RPC error to the crate error type.
fn grpc_error(status: tonic::Status) -> NeoFsError {
    NeoFsError::Client(format!("neofs grpc call failed: {status}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numeric search predicate targets `MatchType.NUM_GE` (wire 6) so
    /// servers compare block indexes as integers, not strings.
    #[test]
    fn number_ge_filter_uses_the_numeric_match_type() {
        let filter = number_ge_filter("Block", "1000000");
        assert_eq!(filter.match_type, MATCH_TYPE_NUM_GE);
        assert_eq!(filter.key, "Block");
        assert_eq!(filter.value, "1000000");
    }

    /// Container attribute lookup drives the fetchers' container magic
    /// check (SDK `Container.Attribute`).
    #[test]
    fn container_attribute_lookup_matches_by_key() {
        let mut proto = container::Container::default();
        proto.attributes.push(container::container::Attribute {
            key: "Magic".to_string(),
            value: "860833102".to_string(),
        });
        let container = NeoFsContainer {
            container_id: ContainerId::from_base58("C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc")
                .expect("sdk container vector"),
            container: proto,
        };
        assert_eq!(container.attribute("Magic"), Some("860833102"));
        assert_eq!(container.attribute("missing"), None);
    }
}
