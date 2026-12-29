//! Outbound `SecureSign` gRPC client with workload HMAC request authentication.
//!
//! Compatible with the NeoGo patched `remotesigner` client (`client.go`,
//! `workload_contract.go`, `recovery.go`) and the `workload-request-auth-v1`
//! protocol vector. Unlike `signclient-grpc` (C# mTLS signer server), this module
//! uses plaintext HTTP/2 over a private network (e.g. WireGuard), workload HMAC
//! metadata, a strict request timeout, local ECDSA P-256 verification, and only
//! retries byte-identical protobuf requests under the signing recovery protocol.

use std::env;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use neo_cryptography::{Hex, MerkleTree, Secp256r1Crypto};
use neo_primitives::UInt256;
use ring::digest::{SHA256, digest};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use tonic::metadata::MetadataValue;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};
use zeroize::Zeroizing;

/// Workload authentication protocol version (`x-sign-contract-version`).
pub const CONTRACT_VERSION: &str = "1";
/// Default consensus workload role (`x-workload-role`).
pub const ROLE_CONSENSUS: &str = "consensus";
/// Default workload id (`x-workload-id`).
pub const DEFAULT_WORKLOAD_ID: &str = "dBFT-node";
/// Signing recovery protocol name (`x-signing-protocol`).
pub const PROTOCOL_RECOVERY: &str = "neoos.signing-recovery/v1";
/// Minimum raw workload token size in bytes.
pub const MIN_TOKEN_BYTES: usize = 32;
/// Default binding TTL in seconds (`not_after = now + 30`).
pub const DEFAULT_BINDING_TTL_SECS: i64 = 30;
/// Maximum binding TTL allowed by the contract.
pub const MAX_BINDING_TTL_SECS: i64 = 60;
/// Default overall RPC deadline (matches NeoGo `defaultTimeout`).
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(1);
/// Maximum gRPC message size accepted/encoded (1 MiB).
pub const MAX_MESSAGE_BYTES: usize = 1 << 20;

/// Full gRPC method path for `GetAccountStatus`.
pub const METHOD_GET_ACCOUNT_STATUS: &str = "/servicepb.SecureSign/GetAccountStatus";
/// Full gRPC method path for `SignBlock`.
pub const METHOD_SIGN_BLOCK: &str = "/servicepb.SecureSign/SignBlock";
/// Full gRPC method path for `SignExtensiblePayload`.
pub const METHOD_SIGN_EXTENSIBLE: &str = "/servicepb.SecureSign/SignExtensiblePayload";

/// Environment variable carrying the hex-encoded workload token.
pub const ENV_WORKLOAD_TOKEN: &str = "SECURE_SIGN_WORKLOAD_TOKEN";
/// Environment variable carrying the workload token file path.
pub const ENV_WORKLOAD_TOKEN_FILE: &str = "SECURE_SIGN_WORKLOAD_TOKEN_FILE";
/// Environment variable overriding workload id.
pub const ENV_WORKLOAD_ID: &str = "SECURE_SIGN_WORKLOAD_ID";
/// Environment variable overriding workload role.
pub const ENV_WORKLOAD_ROLE: &str = "SECURE_SIGN_WORKLOAD_ROLE";

const SIGNING_PROTOCOL: &str = "x-signing-protocol";
const SIGNING_OUTCOME: &str = "x-signing-outcome";
const SIGNING_DIGEST: &str = "x-signing-digest";

/// Generated `signpb` protobuf types (SecureSign wire-compatible).
#[allow(clippy::all, non_camel_case_types, non_snake_case, dead_code)]
#[allow(missing_docs)]
pub mod signpb {
    tonic::include_proto!("signpb");
}

/// Generated `servicepb` protobuf types (SecureSign wire-compatible).
#[allow(clippy::all, non_camel_case_types, non_snake_case, dead_code)]
#[allow(missing_docs)]
pub mod servicepb {
    tonic::include_proto!("servicepb");
}

use servicepb::{
    GetAccountStatusRequest, SignBlockRequest, SignExtensiblePayloadRequest,
    secure_sign_client::SecureSignClient,
};
use signpb::{AccountStatus, BlockHeader, ExtensiblePayload, TrimmedBlock};

/// Errors produced by the SecureSign workload client.
#[derive(Debug, thiserror::Error)]
pub enum SecureSignError {
    /// Neither env nor token file provided a token.
    #[error("missing SecureSign workload token")]
    MissingIdentity,
    /// Token hex decode failed, token shorter than 32 bytes, or bad id/role.
    #[error("invalid SecureSign workload identity: {0}")]
    InvalidIdentity(String),
    /// Both env and file tokens were set and disagreed.
    #[error("SecureSign workload token conflict between environment and file")]
    TokenSourceConflict,
    /// Token file is world-readable on Unix.
    #[error("SecureSign workload token file is world-readable")]
    WorldReadableToken,
    /// Token file could not be read.
    #[error("SecureSign workload token file error: {0}")]
    TokenFile(String),
    /// Endpoint, timeout, or public key parameter invalid.
    #[error("invalid SecureSign client configuration: {0}")]
    InvalidConfig(String),
    /// Block transaction hashes do not match header merkle root.
    #[error("block transaction hashes do not match the merkle root")]
    MerkleRootMismatch,
    /// gRPC channel connect or transport failure.
    #[error("SecureSign transport error: {0}")]
    Transport(String),
    /// gRPC call returned an error status (non-retryable or retries exhausted).
    #[error("SecureSign RPC failed: code={code} message={message}")]
    RpcStatus {
        /// gRPC status code.
        code: Code,
        /// Status message.
        message: String,
    },
    /// Recovery metadata present but operator review is required (no retry).
    #[error("SecureSign signing recovery requires operator review: {0}")]
    RecoveryOperatorReview(String),
    /// Overall RPC deadline elapsed.
    #[error("SecureSign RPC deadline exceeded")]
    Timeout,
    /// Response shape or signature failed local validation.
    #[error("SecureSign invalid response: {0}")]
    InvalidResponse(String),
}

/// SHA-256 digest helper.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let out = digest(&SHA256, data);
    let mut arr = [0u8; 32];
    arr.copy_from_slice(out.as_ref());
    arr
}

fn hex_lower(bytes: &[u8]) -> String {
    Hex::encode(bytes)
}

/// `SHA256(concat(u64be(len(part)) || part))` per `PayloadDigest` in `workload_contract.go`.
#[must_use]
pub fn payload_digest(parts: &[&[u8]]) -> [u8; 32] {
    let mut context = ring::digest::Context::new(&SHA256);
    for part in parts {
        context.update(&(part.len() as u64).to_be_bytes());
        context.update(part);
    }
    let out = context.finish();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(out.as_ref());
    arr
}

/// Appends a Neo compact-size unsigned integer.
pub fn append_neo_varint(out: &mut Vec<u8>, value: u64) {
    if value < 0xFD {
        out.push(value as u8);
    } else if value <= u64::from(u16::MAX) {
        out.push(0xFD);
        out.extend_from_slice(&(value as u16).to_le_bytes());
    } else if value <= u64::from(u32::MAX) {
        out.push(0xFE);
        out.extend_from_slice(&(value as u32).to_le_bytes());
    } else {
        out.push(0xFF);
        out.extend_from_slice(&value.to_le_bytes());
    }
}

/// Neo N3 unsigned extensible bytes: `VarInt(cat_len)||cat||u32le(start)||u32le(end)||sender20||VarInt(data_len)||data`.
#[must_use]
pub fn extensible_unsigned(
    category: &str,
    valid_block_start: u32,
    valid_block_end: u32,
    sender: &[u8; 20],
    data: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + category.len() + data.len());
    append_neo_varint(&mut out, category.len() as u64);
    out.extend_from_slice(category.as_bytes());
    out.extend_from_slice(&valid_block_start.to_le_bytes());
    out.extend_from_slice(&valid_block_end.to_le_bytes());
    out.extend_from_slice(sender);
    append_neo_varint(&mut out, data.len() as u64);
    out.extend_from_slice(data);
    out
}

/// `sign_data = u32le(network) || SHA256(unsigned)` (36 bytes).
#[must_use]
pub fn extensible_sign_data(network: u32, unsigned: &[u8]) -> [u8; 36] {
    signed_data_from_unsigned(network, unsigned)
}

/// `SHA256(sign_data_36)` (32 bytes) — MAC digest for `SignExtensiblePayload` and recovery digest.
#[must_use]
pub fn extensible_digest(sign_data: &[u8; 36]) -> [u8; 32] {
    sha256(sign_data)
}

fn signed_data_from_unsigned(network: u32, unsigned: &[u8]) -> [u8; 36] {
    let mut out = [0u8; 36];
    out[0..4].copy_from_slice(&network.to_le_bytes());
    out[4..36].copy_from_slice(&sha256(unsigned));
    out
}

/// Structured block header fields and transaction hashes for `SignBlock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockSignFields {
    /// Header version (`0` on Neo N3).
    pub version: u32,
    /// Previous block hash raw 32 bytes (internal/wire little-endian order).
    pub prev_hash: [u8; 32],
    /// Merkle root raw 32 bytes (internal/wire little-endian order).
    pub merkle_root: [u8; 32],
    /// Timestamp in Unix milliseconds.
    pub timestamp: u64,
    /// Consensus nonce.
    pub nonce: u64,
    /// Block height.
    pub block_index: u32,
    /// Primary validator index for the view.
    pub primary_index: u32,
    /// Next consensus script hash raw 20 bytes (internal order).
    pub next_consensus: [u8; 20],
    /// Previous state root (only used when `state_root_enabled`).
    pub prev_state_root: Option<[u8; 32]>,
    /// Whether state root is committed in the header.
    pub state_root_enabled: bool,
    /// Transaction hashes in block order, each raw 32 bytes (internal order).
    pub tx_hashes: Vec<[u8; 32]>,
}

impl BlockSignFields {
    /// Computes the transaction merkle root (`0x00..` for an empty list, matching Neo).
    #[must_use]
    pub fn merkle_root(&self) -> [u8; 32] {
        let hashes: Vec<UInt256> = self.tx_hashes.iter().map(|h| UInt256::from(*h)).collect();
        MerkleTree::compute_root(&hashes)
            .unwrap_or_else(UInt256::zero)
            .to_array()
    }

    /// Validates transaction commitment against `self.merkle_root`.
    pub fn validate_merkle_root(&self) -> Result<(), SecureSignError> {
        if self.merkle_root() != self.merkle_root {
            return Err(SecureSignError::MerkleRootMismatch);
        }
        Ok(())
    }

    /// Serializes the unsigned block header hashable fields in Neo N3 wire order.
    pub fn unsigned_header_bytes(&self) -> Result<Vec<u8>, SecureSignError> {
        let primary: u8 = self.primary_index.try_into().map_err(|_| {
            SecureSignError::InvalidConfig(format!(
                "primary_index {} does not fit in u8",
                self.primary_index
            ))
        })?;
        let mut out = Vec::with_capacity(if self.state_root_enabled { 141 } else { 109 });
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.prev_hash);
        out.extend_from_slice(&self.merkle_root);
        out.extend_from_slice(&self.timestamp.to_le_bytes());
        out.extend_from_slice(&self.nonce.to_le_bytes());
        out.extend_from_slice(&self.block_index.to_le_bytes());
        out.push(primary);
        out.extend_from_slice(&self.next_consensus);
        if self.state_root_enabled {
            let root = self.prev_state_root.ok_or_else(|| {
                SecureSignError::InvalidConfig(
                    "state_root_enabled is true but prev_state_root is missing".to_string(),
                )
            })?;
            out.extend_from_slice(&root);
        }
        Ok(out)
    }

    /// Block `sign_data` (`network_le4 || SHA256(unsigned_header)`, 36 bytes) and block hash.
    pub fn sign_data(&self, network: u32) -> Result<([u8; 36], [u8; 32]), SecureSignError> {
        let unsigned = self.unsigned_header_bytes()?;
        let block_hash = sha256(&unsigned);
        let mut sign_data = [0u8; 36];
        sign_data[0..4].copy_from_slice(&network.to_le_bytes());
        sign_data[4..36].copy_from_slice(&block_hash);
        Ok((sign_data, block_hash))
    }
}

/// Canonical 8-line LF-joined binding transcript (no trailing newline).
#[must_use]
pub fn binding_transcript(
    method: &str,
    network: u32,
    nonce_hex: &str,
    not_after: i64,
    digest_hex: &str,
    workload_id: &str,
    workload_role: &str,
) -> String {
    format!(
        "v1\nmethod={method}\nnetwork={network}\nnonce={nonce_hex}\nnot_after={not_after}\ndigest={digest_hex}\nworkload_id={workload_id}\nworkload_role={workload_role}"
    )
}

/// Lowercase hex `HMAC-SHA256(key = raw_token_bytes, msg = transcript)`.
#[must_use]
pub fn workload_hmac_hex(token_bytes: &[u8], transcript: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, token_bytes);
    hex_lower(hmac::sign(&key, transcript.as_bytes()).as_ref())
}

/// Workload identity bound to every SecureSign RPC via HMAC metadata.
#[derive(Clone)]
pub struct WorkloadIdentity {
    workload_id: String,
    workload_role: String,
    token_bytes: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for WorkloadIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkloadIdentity")
            .field("workload_id", &self.workload_id)
            .field("workload_role", &self.workload_role)
            .field("token_bytes", &"<redacted>")
            .finish()
    }
}

impl WorkloadIdentity {
    /// Constructs an identity from raw token bytes (must be >= 32 bytes).
    pub fn new(
        workload_id: impl Into<String>,
        workload_role: impl Into<String>,
        token_bytes: Vec<u8>,
    ) -> Result<Self, SecureSignError> {
        let workload_id = workload_id.into();
        let workload_role = workload_role.into();
        validate_label("workload_id", &workload_id)?;
        validate_label("workload_role", &workload_role)?;
        if token_bytes.len() < MIN_TOKEN_BYTES {
            return Err(SecureSignError::InvalidIdentity(format!(
                "token must be at least {MIN_TOKEN_BYTES} bytes"
            )));
        }
        let token_hex = Zeroizing::new(hex_lower(&token_bytes));
        MetadataValue::try_from(token_hex.as_str()).map_err(|_| {
            SecureSignError::InvalidIdentity("invalid token header encoding".to_string())
        })?;
        Ok(Self {
            workload_id,
            workload_role,
            token_bytes: Zeroizing::new(token_bytes),
        })
    }

    /// Loads identity following NeoGo `loadToken` rules: hex token in env or hex
    /// text file, constant-case conflict rejection, Unix world-readable file check.
    pub fn load(
        workload_id: Option<String>,
        workload_role: Option<String>,
        token_file: Option<&Path>,
    ) -> Result<Self, SecureSignError> {
        let env_token = env::var(ENV_WORKLOAD_TOKEN)
            .ok()
            .map(|v| {
                let raw = Zeroizing::new(v);
                Zeroizing::new(raw.trim().to_string())
            })
            .filter(|v| !v.is_empty());

        let resolved_file = token_file.map(Path::to_path_buf).or_else(|| {
            env::var(ENV_WORKLOAD_TOKEN_FILE)
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });

        let file_token = match resolved_file.as_deref() {
            Some(path) => {
                check_token_file_permissions(path)?;
                let raw = Zeroizing::new(
                    std::fs::read_to_string(path)
                        .map_err(|e| SecureSignError::TokenFile(e.to_string()))?,
                );
                let trimmed = Zeroizing::new(raw.trim().to_string());
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            }
            None => None,
        };

        let chosen: &str = match (env_token.as_ref(), file_token.as_ref()) {
            (Some(env_val), Some(file_val)) => {
                if !env_val.eq_ignore_ascii_case(file_val) {
                    return Err(SecureSignError::TokenSourceConflict);
                }
                env_val.as_str()
            }
            (Some(env_val), None) => env_val.as_str(),
            (None, Some(file_val)) => file_val.as_str(),
            (None, None) => return Err(SecureSignError::MissingIdentity),
        };

        let decoded =
            Zeroizing::new(Hex::try_decode(chosen).map_err(|_| {
                SecureSignError::InvalidIdentity("token is not valid hex".to_string())
            })?);
        if decoded.len() < MIN_TOKEN_BYTES {
            return Err(SecureSignError::InvalidIdentity(format!(
                "decoded token must be at least {MIN_TOKEN_BYTES} bytes"
            )));
        }

        let id = workload_id
            .or_else(|| env::var(ENV_WORKLOAD_ID).ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| DEFAULT_WORKLOAD_ID.to_string());
        let role = workload_role
            .or_else(|| env::var(ENV_WORKLOAD_ROLE).ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| ROLE_CONSENSUS.to_string());

        Self::new(id, role, decoded.to_vec())
    }

    /// Raw token bytes (HMAC key).
    #[must_use]
    pub fn token_bytes(&self) -> &[u8] {
        self.token_bytes.as_slice()
    }

    /// Workload id.
    #[must_use]
    pub fn workload_id(&self) -> &str {
        &self.workload_id
    }

    /// Workload role.
    #[must_use]
    pub fn workload_role(&self) -> &str {
        &self.workload_role
    }

    /// Inserts the 7 workload authentication metadata headers onto `request`.
    pub fn bind_metadata<T>(
        &self,
        request: &mut Request<T>,
        method: &str,
        network: u32,
        digest_32: &[u8; 32],
    ) -> Result<(), SecureSignError> {
        self.bind_metadata_at(request, method, network, digest_32, None, None)
    }

    fn bind_metadata_at<T>(
        &self,
        request: &mut Request<T>,
        method: &str,
        network: u32,
        digest_32: &[u8; 32],
        nonce_hex_override: Option<&str>,
        not_after_override: Option<i64>,
    ) -> Result<(), SecureSignError> {
        let nonce_hex = match nonce_hex_override {
            Some(n) => n.to_string(),
            None => {
                let mut bytes = [0u8; 16];
                SystemRandom::new().fill(&mut bytes).map_err(|_| {
                    SecureSignError::InvalidIdentity("OS randomness unavailable".to_string())
                })?;
                hex_lower(&bytes)
            }
        };
        let not_after = not_after_override.unwrap_or_else(|| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            now + DEFAULT_BINDING_TTL_SECS
        });
        debug_assert!((0..=MAX_BINDING_TTL_SECS).contains(&DEFAULT_BINDING_TTL_SECS));

        let digest_hex = hex_lower(digest_32);
        let transcript = binding_transcript(
            method,
            network,
            &nonce_hex,
            not_after,
            &digest_hex,
            &self.workload_id,
            &self.workload_role,
        );
        let mac_hex = workload_hmac_hex(&self.token_bytes, &transcript);

        let meta = request.metadata_mut();
        meta.insert(
            "x-sign-contract-version",
            MetadataValue::from_static(CONTRACT_VERSION),
        );
        meta.insert(
            "x-workload-id",
            MetadataValue::try_from(self.workload_id.as_str())
                .map_err(|_| SecureSignError::InvalidIdentity("invalid workload_id".to_string()))?,
        );
        meta.insert(
            "x-workload-role",
            MetadataValue::try_from(self.workload_role.as_str()).map_err(|_| {
                SecureSignError::InvalidIdentity("invalid workload_role".to_string())
            })?,
        );
        let token_hex = Zeroizing::new(hex_lower(&self.token_bytes));
        let token_header = MetadataValue::try_from(token_hex.as_str()).map_err(|_| {
            SecureSignError::InvalidIdentity("invalid token header encoding".to_string())
        })?;
        meta.insert("x-workload-token", token_header);
        meta.insert(
            "x-request-nonce",
            MetadataValue::try_from(nonce_hex)
                .map_err(|_| SecureSignError::InvalidIdentity("invalid nonce".to_string()))?,
        );
        meta.insert(
            "x-request-not-after",
            MetadataValue::try_from(not_after.to_string())
                .map_err(|_| SecureSignError::InvalidIdentity("invalid not_after".to_string()))?,
        );
        meta.insert(
            "x-request-mac",
            MetadataValue::try_from(mac_hex)
                .map_err(|_| SecureSignError::InvalidIdentity("invalid mac".to_string()))?,
        );
        Ok(())
    }
}

fn validate_label(name: &str, value: &str) -> Result<(), SecureSignError> {
    if value.is_empty()
        || !value.is_ascii()
        || value.bytes().any(|b| b < 0x21 || b == b'=' || b == 0x7F)
    {
        return Err(SecureSignError::InvalidIdentity(format!(
            "{name} must be non-empty printable ASCII without '=' or whitespace"
        )));
    }
    Ok(())
}

fn check_token_file_permissions(_path: &Path) -> Result<(), SecureSignError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(_path)
            .map_err(|e| SecureSignError::TokenFile(e.to_string()))?
            .permissions()
            .mode();
        if mode & 0o004 != 0 {
            return Err(SecureSignError::WorldReadableToken);
        }
    }
    Ok(())
}

/// Configuration for [`SecureSignWorkloadClient`].
#[derive(Clone, Debug)]
pub struct SecureSignClientConfig {
    /// gRPC endpoint (`host:port` or `http://host:port`); plaintext HTTP/2 over WireGuard.
    pub endpoint: String,
    /// Neo network magic (`u32`), e.g. `860_833_102` for mainnet.
    pub network: u32,
    /// SEC1 public key bytes (33-byte compressed recommended).
    pub public_key: Vec<u8>,
    /// Overall per-RPC timeout (default `1s`).
    pub timeout: Duration,
    /// Workload identity for HMAC metadata.
    pub identity: WorkloadIdentity,
}

/// Workload-authenticated `SecureSign` gRPC client.
#[derive(Clone)]
pub struct SecureSignWorkloadClient {
    client: SecureSignClient<Channel>,
    network: u32,
    public_key: Vec<u8>,
    uncompressed_public_key: [u8; 65],
    timeout: Duration,
    identity: WorkloadIdentity,
}

impl fmt::Debug for SecureSignWorkloadClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecureSignWorkloadClient")
            .field("network", &self.network)
            .field("public_key", &hex_lower(&self.public_key))
            .field("timeout", &self.timeout)
            .field("identity", &self.identity)
            .finish()
    }
}

impl SecureSignWorkloadClient {
    fn build_endpoint(config: &SecureSignClientConfig) -> Result<Endpoint, SecureSignError> {
        if config.timeout.is_zero() {
            return Err(SecureSignError::InvalidConfig(
                "timeout must be positive".to_string(),
            ));
        }
        let url =
            if config.endpoint.starts_with("http://") || config.endpoint.starts_with("https://") {
                config.endpoint.clone()
            } else {
                format!("http://{}", config.endpoint)
            };
        let connect_timeout = config
            .timeout
            .min(Duration::from_secs(3))
            .max(Duration::from_millis(200));
        Ok(Endpoint::from_shared(url)
            .map_err(|e| SecureSignError::InvalidConfig(format!("endpoint URI: {e}")))?
            .connect_timeout(connect_timeout)
            .http2_keep_alive_interval(Duration::from_secs(10))
            .keep_alive_timeout(Duration::from_secs(3))
            .keep_alive_while_idle(true)
            .tcp_nodelay(true)
            .timeout(config.timeout))
    }

    fn from_channel(
        config: SecureSignClientConfig,
        channel: Channel,
        uncompressed_public_key: [u8; 65],
    ) -> Self {
        let client = SecureSignClient::new(channel)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES);
        Self {
            client,
            network: config.network,
            public_key: config.public_key,
            uncompressed_public_key,
            timeout: config.timeout,
            identity: config.identity,
        }
    }

    /// Connects a persistent HTTP/2 channel with keep-alive and bounded timeouts.
    pub async fn connect(config: SecureSignClientConfig) -> Result<Self, SecureSignError> {
        let uncompressed_public_key = Secp256r1Crypto::decompress_uncompressed(&config.public_key)
            .map_err(|e| SecureSignError::InvalidConfig(format!("invalid public key: {e}")))?;
        let endpoint = Self::build_endpoint(&config)?;
        let channel = endpoint
            .connect()
            .await
            .map_err(|e| SecureSignError::Transport(e.to_string()))?;
        Ok(Self::from_channel(config, channel, uncompressed_public_key))
    }

    /// Builds a lazily connecting channel (tower reconnects in background) so
    /// node startup does not fail when SecureSign is temporarily unreachable.
    /// All signing RPCs still fail closed.
    pub fn connect_lazy(config: SecureSignClientConfig) -> Result<Self, SecureSignError> {
        let uncompressed_public_key = Secp256r1Crypto::decompress_uncompressed(&config.public_key)
            .map_err(|e| SecureSignError::InvalidConfig(format!("invalid public key: {e}")))?;
        let endpoint = Self::build_endpoint(&config)?;
        let channel = endpoint.connect_lazy();
        Ok(Self::from_channel(config, channel, uncompressed_public_key))
    }

    /// Network magic this client signs for.
    #[must_use]
    pub fn network(&self) -> u32 {
        self.network
    }

    /// Configured SEC1 public key bytes.
    #[must_use]
    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    /// Calls `GetAccountStatus` and returns the raw `AccountStatus` enum value (`Single = 2`).
    pub async fn account_status(&self) -> Result<i32, SecureSignError> {
        let req = GetAccountStatusRequest {
            public_key: self.public_key.clone(),
        };
        let mac_digest = payload_digest(&[&self.public_key]);
        // Never auto-retry GetAccountStatus.
        let resp = self
            .run_unary(
                req,
                METHOD_GET_ACCOUNT_STATUS,
                &mac_digest,
                None,
                |mut client, request| async move { client.get_account_status(request).await },
            )
            .await?;
        Ok(resp.status)
    }

    /// Signs a dBFT `ExtensiblePayload` and returns the raw 64-byte `r||s` signature.
    pub async fn sign_extensible_payload(
        &self,
        category: &str,
        valid_block_start: u32,
        valid_block_end: u32,
        sender: [u8; 20],
        data: Vec<u8>,
    ) -> Result<[u8; 64], SecureSignError> {
        let unsigned =
            extensible_unsigned(category, valid_block_start, valid_block_end, &sender, &data);
        let sign_data = extensible_sign_data(self.network, &unsigned);
        let digest = extensible_digest(&sign_data);

        let req = SignExtensiblePayloadRequest {
            payload: Some(ExtensiblePayload {
                category: category.to_string(),
                valid_block_start,
                valid_block_end,
                sender: sender.to_vec(),
                data,
            }),
            script_hashes: vec![sender.to_vec()],
            network: self.network,
        };

        let resp = self
            .run_unary(
                req,
                METHOD_SIGN_EXTENSIBLE,
                &digest,
                Some(&digest),
                |mut client, request| async move { client.sign_extensible_payload(request).await },
            )
            .await?;

        if resp.signs.len() != 1 {
            return Err(SecureSignError::InvalidResponse(format!(
                "expected 1 AccountSigns entry, got {}",
                resp.signs.len()
            )));
        }
        let account_signs = &resp.signs[0];
        if account_signs.status != AccountStatus::Single as i32 {
            return Err(SecureSignError::InvalidResponse(format!(
                "expected AccountStatus::Single, got {}",
                account_signs.status
            )));
        }
        if account_signs.signs.len() != 1 {
            return Err(SecureSignError::InvalidResponse(format!(
                "expected 1 signature, got {}",
                account_signs.signs.len()
            )));
        }
        let sign = &account_signs.signs[0];
        if sign.public_key != self.public_key
            && Secp256r1Crypto::decompress_uncompressed(&sign.public_key)
                != Ok(self.uncompressed_public_key)
        {
            return Err(SecureSignError::InvalidResponse(
                "remote signer returned an unexpected public key".to_string(),
            ));
        }
        self.verify_raw_signature(&sign_data, &sign.signature)
    }

    /// Signs a trimmed block (`SignBlock`, commit block-hash signature) and returns raw 64-byte signature.
    pub async fn sign_block(&self, fields: &BlockSignFields) -> Result<[u8; 64], SecureSignError> {
        fields.validate_merkle_root()?;
        let (sign_data, _) = fields.sign_data(self.network)?;

        let mut packed = Vec::with_capacity(fields.tx_hashes.len() * 32);
        let mut tx_hashes = Vec::with_capacity(fields.tx_hashes.len());
        for hash in &fields.tx_hashes {
            packed.extend_from_slice(hash);
            tx_hashes.push(hash.to_vec());
        }
        let index_be = fields.block_index.to_be_bytes();
        // MAC digest uses PayloadDigest(merkle_root, BE index, packed tx hashes).
        let mac_digest = payload_digest(&[&fields.merkle_root, &index_be, &packed]);
        // Recovery digest uses SHA256(sign_data), distinct from the MAC digest.
        let recovery_digest = sha256(&sign_data);

        let prev_state_root = if fields.state_root_enabled {
            fields.prev_state_root.map_or_default(|r| r.to_vec())
        } else {
            Vec::new()
        };
        let req = SignBlockRequest {
            block: Some(TrimmedBlock {
                header: Some(BlockHeader {
                    version: fields.version,
                    prev_hash: fields.prev_hash.to_vec(),
                    merkle_root: fields.merkle_root.to_vec(),
                    timestamp: fields.timestamp,
                    nonce: fields.nonce,
                    index: fields.block_index,
                    primary_index: fields.primary_index,
                    next_consensus: fields.next_consensus.to_vec(),
                    prev_state_root,
                    state_root_enabled: fields.state_root_enabled,
                }),
                tx_hashes,
            }),
            public_key: self.public_key.clone(),
            network: self.network,
        };

        let resp = self
            .run_unary(
                req,
                METHOD_SIGN_BLOCK,
                &mac_digest,
                Some(&recovery_digest),
                |mut client, request| async move { client.sign_block(request).await },
            )
            .await?;

        self.verify_raw_signature(&sign_data, &resp.signature)
    }

    fn verify_raw_signature(
        &self,
        sign_data: &[u8; 36],
        signature: &[u8],
    ) -> Result<[u8; 64], SecureSignError> {
        let sig: [u8; 64] = signature.try_into().map_err(|_| {
            SecureSignError::InvalidResponse(format!(
                "expected 64-byte signature, got {} bytes",
                signature.len()
            ))
        })?;
        let valid =
            Secp256r1Crypto::verify_uncompressed(sign_data, &sig, &self.uncompressed_public_key)
                .map_err(|e| {
                    SecureSignError::InvalidResponse(format!("signature check error: {e}"))
                })?;
        if !valid {
            return Err(SecureSignError::InvalidResponse(
                "remote signer signature failed local verification".to_string(),
            ));
        }
        Ok(sig)
    }

    async fn run_unary<Req, Resp, Fut>(
        &self,
        req: Req,
        method: &'static str,
        mac_digest: &[u8; 32],
        recovery_digest: Option<&[u8; 32]>,
        mut invoke: impl FnMut(SecureSignClient<Channel>, Request<Req>) -> Fut,
    ) -> Result<Resp, SecureSignError>
    where
        Req: Clone,
        Fut: Future<Output = Result<tonic::Response<Resp>, Status>>,
    {
        let started = tokio::time::Instant::now();
        let mut attempts = 0u32;
        loop {
            let elapsed = started.elapsed();
            if elapsed >= self.timeout {
                return Err(SecureSignError::Timeout);
            }
            let remaining = self.timeout - elapsed;
            let mut request = Request::new(req.clone());
            request.set_timeout(remaining);
            self.identity
                .bind_metadata(&mut request, method, self.network, mac_digest)?;

            match tokio::time::timeout(remaining, invoke(self.client.clone(), request)).await {
                Ok(Ok(response)) => return Ok(response.into_inner()),
                Ok(Err(status)) => {
                    attempts += 1;
                    // At most 2 identical-protobuf recovery resubmissions, always
                    // inside the single overall deadline. Fresh nonce/not_after/MAC
                    // per resubmission; protobuf payload bytes never change.
                    let retryable = attempts <= 2
                        && recovery_digest.is_some_and(|expected| {
                            is_identical_digest_retryable(&status, expected)
                        });
                    if retryable && started.elapsed() < self.timeout {
                        continue;
                    }
                    if has_recovery_claim(&status) && recovery_digest.is_some() {
                        return Err(SecureSignError::RecoveryOperatorReview(format!(
                            "code={} message={}",
                            status.code(),
                            status.message()
                        )));
                    }
                    return Err(SecureSignError::RpcStatus {
                        code: status.code(),
                        message: status.message().to_string(),
                    });
                }
                Err(_) => return Err(SecureSignError::Timeout),
            }
        }
    }
}

fn metadata_str<'a>(status: &'a Status, key: &str) -> Option<&'a str> {
    // Match NeoGo recoveryClaim: each recovery metadata key must appear exactly once.
    let mut values = status.metadata().get_all(key).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    Some(value)
}

fn has_recovery_claim(status: &Status) -> bool {
    status.metadata().get(SIGNING_PROTOCOL).is_some()
        || status.metadata().get(SIGNING_OUTCOME).is_some()
        || status.metadata().get(SIGNING_DIGEST).is_some()
}

/// Returns true only when the error is `Unavailable` with a fully valid
/// `neoos.signing-recovery/v1` claim whose outcome permits retrying the identical
/// request (`signing-outcome-unknown` or `result-commit-pending`) and whose
/// `x-signing-digest` equals lowercase hex of `expected_recovery_digest` (`SHA256(sign_data)`).
#[must_use]
pub fn is_identical_digest_retryable(status: &Status, expected_recovery_digest: &[u8; 32]) -> bool {
    if status.code() != Code::Unavailable {
        return false;
    }
    if metadata_str(status, SIGNING_PROTOCOL) != Some(PROTOCOL_RECOVERY) {
        return false;
    }
    if !matches!(
        metadata_str(status, SIGNING_OUTCOME),
        Some("signing-outcome-unknown" | "result-commit-pending")
    ) {
        return false;
    }
    metadata_str(status, SIGNING_DIGEST) == Some(hex_lower(expected_recovery_digest).as_str())
}

/// Extracts a non-retryable recovery outcome for diagnostics, if present and well-formed.
#[must_use]
pub fn recovery_outcome(status: &Status) -> Option<String> {
    let outcome = metadata_str(status, SIGNING_OUTCOME)?;
    if metadata_str(status, SIGNING_PROTOCOL) == Some(PROTOCOL_RECOVERY)
        && matches!(outcome, "result-conflict" | "invalid-enclave-result")
    {
        Some(outcome.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_workload_request_auth_v1_vector() {
        let token =
            Hex::try_decode("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .unwrap();
        let identity = WorkloadIdentity::new("dBFT-node", "consensus", token).unwrap();
        let sender: [u8; 20] = [0x11; 20];
        let data = Hex::try_decode("00090000000102").unwrap();

        let unsigned = extensible_unsigned("dBFT", 0, 9, &sender, &data);
        assert_eq!(
            hex_lower(&unsigned),
            "0464424654000000000900000011111111111111111111111111111111111111110700090000000102"
        );
        let sign_data = extensible_sign_data(860_833_102, &unsigned);
        assert_eq!(
            hex_lower(&sign_data),
            "4e454f3319fdc4e8f27be67302dcd3fab8dc27789cab0832f54396b04439d827171e6030"
        );
        let digest = extensible_digest(&sign_data);
        assert_eq!(
            hex_lower(&digest),
            "fd201da95db93157197ac47659d272cce51953be15237f612d1a3d714f34e05b"
        );
        assert_ne!(
            hex_lower(&digest),
            "c3b67ad52d2a5cfbdf040b5f7818e1ad6c936cbe63c449fcbd2e2089e26b9206"
        );

        let transcript = binding_transcript(
            METHOD_SIGN_EXTENSIBLE,
            860_833_102,
            "abababababababababababababababab",
            1_770_000_000,
            &hex_lower(&digest),
            "dBFT-node",
            "consensus",
        );
        assert_eq!(
            transcript,
            "v1\nmethod=/servicepb.SecureSign/SignExtensiblePayload\nnetwork=860833102\nnonce=abababababababababababababababab\nnot_after=1770000000\ndigest=fd201da95db93157197ac47659d272cce51953be15237f612d1a3d714f34e05b\nworkload_id=dBFT-node\nworkload_role=consensus"
        );
        assert_eq!(
            workload_hmac_hex(identity.token_bytes(), &transcript),
            "3b04f1f5d2443c76acb1a64cd24b032f241fd5ccc96c2f846ff73864b59f0412"
        );
    }

    #[test]
    fn metadata_headers_are_populated_and_token_is_redacted_in_debug() {
        let identity = WorkloadIdentity::new("dBFT-node", "consensus", vec![0xAA; 32]).unwrap();
        assert!(!format!("{identity:?}").contains(&hex_lower(&[0xAA; 32])));
        let mut req = Request::new(());
        let digest = [0x11u8; 32];
        identity
            .bind_metadata_at(
                &mut req,
                METHOD_SIGN_BLOCK,
                860_833_102,
                &digest,
                None,
                None,
            )
            .unwrap();
        let meta = req.metadata();
        assert_eq!(meta.get("x-sign-contract-version").unwrap(), "1");
        assert_eq!(meta.get("x-workload-id").unwrap(), "dBFT-node");
        assert_eq!(meta.get("x-workload-role").unwrap(), "consensus");
        assert_eq!(
            meta.get("x-workload-token").unwrap().to_str().unwrap(),
            hex_lower(&[0xAA; 32])
        );
        let nonce = meta.get("x-request-nonce").unwrap().to_str().unwrap();
        assert_eq!(nonce.len(), 32);
        assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()));
        let mac = meta.get("x-request-mac").unwrap().to_str().unwrap();
        let expected_transcript = binding_transcript(
            METHOD_SIGN_BLOCK,
            860_833_102,
            nonce,
            meta.get("x-request-not-after")
                .unwrap()
                .to_str()
                .unwrap()
                .parse::<i64>()
                .unwrap(),
            &hex_lower(&digest),
            "dBFT-node",
            "consensus",
        );
        assert_eq!(
            mac,
            workload_hmac_hex(identity.token_bytes(), &expected_transcript)
        );
    }

    #[test]
    fn recovery_retry_requires_unavailable_matching_protocol_outcome_and_digest() {
        let expected = [0x42u8; 32];
        let expected_hex = hex_lower(&expected);

        let status = Status::unavailable("temp");
        assert!(!is_identical_digest_retryable(&status, &expected));

        let mut status = Status::unavailable("temp");
        let md = status.metadata_mut();
        md.insert(
            "x-signing-protocol",
            MetadataValue::from_static(PROTOCOL_RECOVERY),
        );
        md.insert(
            "x-signing-outcome",
            MetadataValue::from_static("signing-outcome-unknown"),
        );
        md.insert(
            "x-signing-digest",
            MetadataValue::try_from(expected_hex.clone()).unwrap(),
        );
        assert!(is_identical_digest_retryable(&status, &expected));

        status.metadata_mut().insert(
            "x-signing-outcome",
            MetadataValue::from_static("result-conflict"),
        );
        assert!(!is_identical_digest_retryable(&status, &expected));

        let mut wrong_code = Status::new(Code::DeadlineExceeded, "timeout");
        wrong_code.metadata_mut().insert(
            "x-signing-protocol",
            MetadataValue::from_static(PROTOCOL_RECOVERY),
        );
        wrong_code.metadata_mut().insert(
            "x-signing-outcome",
            MetadataValue::from_static("signing-outcome-unknown"),
        );
        wrong_code.metadata_mut().insert(
            "x-signing-digest",
            MetadataValue::try_from(expected_hex).unwrap(),
        );
        assert!(!is_identical_digest_retryable(&wrong_code, &expected));
    }

    #[test]
    fn block_sign_fields_check_merkle_and_produce_36_byte_sign_data() {
        let mut fields = BlockSignFields {
            version: 0,
            prev_hash: [0x11; 32],
            merkle_root: [0u8; 32],
            timestamp: 1_700_000_000_000,
            nonce: 7,
            block_index: 9,
            primary_index: 1,
            next_consensus: [0x33; 20],
            prev_state_root: None,
            state_root_enabled: false,
            tx_hashes: vec![[0x44; 32], [0x55; 32]],
        };
        fields.merkle_root = fields.merkle_root();
        assert!(fields.validate_merkle_root().is_ok());
        assert_eq!(fields.unsigned_header_bytes().unwrap().len(), 109);
        let (sign_data, block_hash) = fields.sign_data(860_833_102).unwrap();
        assert_eq!(&sign_data[..4], &860_833_102u32.to_le_bytes());
        assert_eq!(&sign_data[4..], &block_hash);

        fields.tx_hashes.pop();
        assert!(matches!(
            fields.validate_merkle_root(),
            Err(SecureSignError::MerkleRootMismatch)
        ));
        let empty = BlockSignFields {
            tx_hashes: Vec::new(),
            ..fields
        };
        assert_eq!(empty.merkle_root(), [0u8; 32]);
    }

    #[test]
    fn varint_boundaries_match_neo_compact_size() {
        let mut out = Vec::new();
        append_neo_varint(&mut out, 0xFC);
        assert_eq!(out, vec![0xFC]);
        out.clear();
        append_neo_varint(&mut out, 0xFD);
        assert_eq!(out, vec![0xFD, 0xFD, 0x00]);
        out.clear();
        append_neo_varint(&mut out, 65_536);
        assert_eq!(out, vec![0xFE, 0x00, 0x00, 0x01, 0x00]);
    }
}
