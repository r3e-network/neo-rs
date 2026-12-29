//! Official Neo C# `v3.11.3` `SignClient` gRPC interoperability (`servicepb` / `signpb`).
//!
//! Exposes both the gRPC server trait implementation ([`SignClientGrpcService`])
//! backed by any [`SignClientBackend`] (including [`SealedKeySignClientBackend`])
//! and the generated `SecureSignClient` client so Rust and C# nodes/signers can
//! interoperate bidirectionally.

use crate::signer_server::config::ClientAuthorizationPolicy;
use crate::signer_server::keys::SealedSigningKey;
use crate::signing::{DoubleSignGuard, KeyRef, SignPurpose, WatermarkSlot};
use anyhow::{Context, Result as AnyhowResult};
use neo_cryptography::{Crypto, Hex, MerkleTree, ct_hash_eq};
use neo_primitives::UInt256;
use neo_primitives::durable_fs::{JsonlJournal, OpenError, TailRepair};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use tonic::{Request, Response, Status};
use tracing::warn;

/// Generated Protobuf/gRPC types matching `neo-node-v3.11.3/plugins/SignClient/proto`.
#[allow(missing_docs, missing_debug_implementations, clippy::all)]
pub mod proto {
    pub mod signpb {
        tonic::include_proto!("signpb");
    }
    pub mod servicepb {
        tonic::include_proto!("servicepb");
    }
}

use proto::servicepb::secure_sign_server::{SecureSign, SecureSignServer};
use proto::servicepb::{
    GetAccountStatusRequest, GetAccountStatusResponse, SignBlockRequest, SignBlockResponse,
    SignExtensiblePayloadRequest, SignExtensiblePayloadResponse,
};
use proto::signpb::{AccountContract, AccountSign, AccountSigns, AccountStatus};

/// Maximum accepted `ExtensiblePayload.category` byte length.
const MAX_CATEGORY_BYTES: usize = 32;
/// Maximum accepted `ExtensiblePayload.data` byte length.
const MAX_PAYLOAD_DATA_BYTES: usize = 1024 * 1024;
/// Maximum accepted `TrimmedBlock.tx_hashes` entries.
const MAX_BLOCK_TX_HASHES: usize = u16::MAX as usize;
/// Maximum decoded gRPC message size for SignClient server and client (4 MiB).
const MAX_GRPC_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum `script_hashes` entries accepted in one `SignExtensiblePayload` call.
const MAX_EXTENSIBLE_SCRIPT_HASHES: usize = 64;
/// `System.Crypto.CheckSig` 4-byte interop ID (little-endian).
const CHECK_SIG_SYSCALL: [u8; 4] = [0x56, 0xe7, 0xb3, 0x27];

/// Abstract signing backend powering [`SignClientGrpcService`].
#[tonic::async_trait]
pub trait SignClientBackend: Send + Sync + 'static {
    /// Returns the account status for `public_key` (33-byte compressed SEC1).
    async fn account_status(&self, public_key: &[u8]) -> Result<AccountStatus, Status>;

    /// Signs a Neo N3 `sign_data` 36-byte payload (SHA-256 hashed internally before ECDSA P-256).
    async fn sign_block_data(
        &self,
        public_key: &[u8],
        block_index: u32,
        sign_data: [u8; 36],
        network: u32,
    ) -> Result<[u8; 64], Status>;

    /// Pre-validates an `ExtensiblePayload` signing request before any durable
    /// anti-double-sign watermark is advanced so malformed or unauthorized
    /// requests cannot permanently brick the validator height watermark.
    #[allow(clippy::result_large_err)]
    fn validate_extensible_request(
        &self,
        _category: &str,
        _script_hashes: &[[u8; 20]],
        _network: u32,
    ) -> Result<(), Status> {
        Ok(())
    }

    /// Produces `AccountSigns` entries corresponding 1:1 with `script_hashes`.
    async fn sign_extensible_payload(
        &self,
        script_hashes: &[[u8; 20]],
        sign_data: [u8; 36],
        network: u32,
    ) -> Result<Vec<AccountSigns>, Status>;
}

/// File name of the durable `SignClient` block anti-double-sign journal.
pub const SIGNCLIENT_BLOCK_JOURNAL_FILE: &str = "signclient-block-journal.log";
/// File name of the durable `SignClient` `StateService` extensible-payload anti-double-sign journal.
pub const SIGNCLIENT_EXTENSIBLE_JOURNAL_FILE: &str = "signclient-extensible-journal.log";
/// Maximum exact `(network, block_index)` replay entries held in memory.
const MAX_BLOCK_REPLAY_ENTRIES: usize = 65_536;

/// Classification of an `ExtensiblePayload` for fail-closed anti-double-sign enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensibleSlotClassification {
    /// Equivocation-critical single-shot message guarded by `(kind, height, view)`.
    SingleShot {
        /// Canonical slot kind (`"vote"`, `"state-root"`, `"dbft-prepare-request"`,
        /// `"dbft-prepare-response"`, or `"dbft-commit"`).
        kind: &'static str,
        /// Block or state-root height.
        height: u32,
        /// Consensus view number (pinned to `0` for height-only slots such as
        /// `"dbft-commit"`, `"vote"`, and `"state-root"`).
        view_number: u8,
    },
    /// Known non-single-shot consensus liveness message (`ChangeView = 0x00`,
    /// `RecoveryRequest = 0x40`, `RecoveryMessage = 0x41`).
    ExemptLiveness,
    /// Malformed, truncated, or unknown payload type — MUST fail closed!
    Malformed(&'static str),
}

/// Classifies an official Neo N3 `StateService` or `dBFT` `ExtensiblePayload`
/// failing closed on truncated or unknown message types so malformed bytes can
/// never silently bypass anti-double-sign enforcement.
#[must_use]
pub fn classify_extensible_slot(category: &str, data: &[u8]) -> ExtensibleSlotClassification {
    match category {
        "StateService" => match data.first().copied() {
            // Vote: [tag=0][ValidatorIndex: i32 LE][RootIndex: u32 LE]...
            Some(0x00) if data.len() >= 9 => {
                let root_index = u32::from_le_bytes([data[5], data[6], data[7], data[8]]);
                ExtensibleSlotClassification::SingleShot {
                    kind: "vote",
                    height: root_index,
                    view_number: 0,
                }
            }
            // StateRoot: [tag=1][Version: u8][Index: u32 LE]...
            Some(0x01) if data.len() >= 6 => {
                let root_index = u32::from_le_bytes([data[2], data[3], data[4], data[5]]);
                ExtensibleSlotClassification::SingleShot {
                    kind: "state-root",
                    height: root_index,
                    view_number: 0,
                }
            }
            Some(0x00 | 0x01) => {
                ExtensibleSlotClassification::Malformed("truncated StateService payload")
            }
            _ => ExtensibleSlotClassification::Malformed("unknown or empty StateService payload"),
        },
        "dBFT" => {
            if data.len() < 7 {
                return ExtensibleSlotClassification::Malformed("truncated dBFT payload");
            }
            // ConsensusMessage: [Type: u8][BlockIndex: u32 LE][ValidatorIndex: u8][ViewNumber: u8]...
            let block_index = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
            let view_number = data[6];
            match data[0] {
                0x20 => ExtensibleSlotClassification::SingleShot {
                    kind: "dbft-prepare-request",
                    height: block_index,
                    view_number,
                },
                0x21 => ExtensibleSlotClassification::SingleShot {
                    kind: "dbft-prepare-response",
                    height: block_index,
                    view_number,
                },
                // dBFT 2.0 forbids committing two different blocks at the same
                // height across views, so `dbft-commit` is strictly height-only.
                0x30 => ExtensibleSlotClassification::SingleShot {
                    kind: "dbft-commit",
                    height: block_index,
                    view_number: 0,
                },
                // ChangeView (0x00), RecoveryRequest (0x40), RecoveryMessage (0x41)
                // are exempt from single-shot locking for restart/recovery liveness.
                0x00 | 0x40 | 0x41 => ExtensibleSlotClassification::ExemptLiveness,
                _ => ExtensibleSlotClassification::Malformed("unknown dBFT consensus message type"),
            }
        }
        _ => ExtensibleSlotClassification::Malformed("unsupported extensible payload category"),
    }
}

/// Extracts `(slot_kind, height, view)` from an official Neo N3 `StateService`
/// or `dBFT` `ExtensiblePayload` for equivocation-critical single-shot messages:
/// - `StateService`: `Vote` (`0x00`), `StateRoot` (`0x01`)
/// - `dBFT`: `PrepareRequest` (`0x20`), `PrepareResponse` (`0x21`), `Commit` (`0x30`, height-only)
///   (`ChangeView`, `RecoveryRequest`, and `RecoveryMessage` return `None`).
#[must_use]
pub fn extract_extensible_slot(category: &str, data: &[u8]) -> Option<(&'static str, u32, u8)> {
    match classify_extensible_slot(category, data) {
        ExtensibleSlotClassification::SingleShot {
            kind,
            height,
            view_number,
        } => Some((kind, height, view_number)),
        ExtensibleSlotClassification::ExemptLiveness
        | ExtensibleSlotClassification::Malformed(_) => None,
    }
}

/// Backward-compatible helper returning `(kind, root_index)` for `StateService` payloads.
#[must_use]
pub fn extract_stateservice_slot(category: &str, data: &[u8]) -> Option<(&'static str, u32)> {
    if category != "StateService" {
        return None;
    }
    let (kind, idx, _) = extract_extensible_slot(category, data)?;
    Some((kind, idx))
}

#[derive(Debug, Serialize, Deserialize)]
struct ExtensibleSlotRecord {
    network: u32,
    kind: String,
    root_index: u32,
    #[serde(default)]
    view_number: u8,
    sign_data_hex: String,
}

/// Durable, restart-surviving anti-double-sign guard for `StateService`
/// (`Vote`/`StateRoot`) and equivocation-critical `dBFT` (`PrepareRequest`,
/// `PrepareResponse`, `Commit`) `ExtensiblePayload` signing requests.
struct ExtensibleSignGuard {
    journal: JsonlJournal,
    entries: BTreeMap<(u32, String, u32, u8), [u8; 36]>,
    order: VecDeque<(u32, String, u32, u8)>,
    highest_by_network_kind: BTreeMap<(u32, String), u32>,
}

impl ExtensibleSignGuard {
    fn open(sealed_data_dir: &Path) -> AnyhowResult<Self> {
        std::fs::create_dir_all(sealed_data_dir).with_context(|| {
            format!(
                "failed to create sealed-data directory {}",
                sealed_data_dir.display()
            )
        })?;
        let path = sealed_data_dir.join(SIGNCLIENT_EXTENSIBLE_JOURNAL_FILE);
        let mut entries = BTreeMap::new();
        let mut order = VecDeque::new();
        let mut highest_by_network_kind = BTreeMap::new();
        let journal = JsonlJournal::open(&path, |rec: ExtensibleSlotRecord| {
            let raw = Hex::decode(&rec.sign_data_hex)
                .map_err(|_| "invalid sign_data hex in extensible journal")?;
            let sign_data: [u8; 36] = raw
                .try_into()
                .map_err(|_| "sign_data must be 36 bytes in extensible journal")?;
            Self::insert_entry(
                &mut entries,
                &mut order,
                &mut highest_by_network_kind,
                (rec.network, rec.kind, rec.root_index, rec.view_number),
                sign_data,
            );
            Ok::<(), &'static str>(())
        })
        .map_err(|err| match err {
            OpenError::Io(io_err) => {
                anyhow::Error::new(io_err).context(format!("failed to open {}", path.display()))
            }
            other => anyhow::Error::new(other),
        })?;
        if !matches!(journal.repaired(), TailRepair::None) {
            warn!(
                target: "neo::signer::signclient",
                path = %path.display(),
                repair = ?journal.repaired(),
                "repaired trailing record in signclient extensible journal"
            );
        }
        Ok(Self {
            journal,
            entries,
            order,
            highest_by_network_kind,
        })
    }

    fn insert_entry(
        entries: &mut BTreeMap<(u32, String, u32, u8), [u8; 36]>,
        order: &mut VecDeque<(u32, String, u32, u8)>,
        highest_by_network_kind: &mut BTreeMap<(u32, String), u32>,
        key: (u32, String, u32, u8),
        sign_data: [u8; 36],
    ) {
        let nk = (key.0, key.1.clone());
        let height = key.2;
        if entries.insert(key.clone(), sign_data).is_none() {
            order.push_back(key);
            while order.len() > MAX_BLOCK_REPLAY_ENTRIES {
                if let Some(oldest) = order.pop_front() {
                    entries.remove(&oldest);
                }
            }
        }
        highest_by_network_kind
            .entry(nk)
            .and_modify(|h| {
                if height > *h {
                    *h = height;
                }
            })
            .or_insert(height);
    }

    fn check_and_record(
        &mut self,
        network: u32,
        kind: &str,
        root_index: u32,
        view_number: u8,
        sign_data: [u8; 36],
    ) -> Result<(), String> {
        let key = (network, kind.to_string(), root_index, view_number);
        if let Some(existing) = self.entries.get(&key) {
            if ct_hash_eq(existing, &sign_data) {
                return Ok(());
            }
            return Err(format!(
                "double-sign refused: conflicting '{kind}' payload for height {root_index} view {view_number}"
            ));
        }
        // Fail closed once a height drops below the monotonic watermark so
        // FIFO eviction after `MAX_BLOCK_REPLAY_ENTRIES` can never reopen an
        // old `StateRoot`, `Vote`, or `dBFT` slot to equivocation.
        if let Some(&highest) = self
            .highest_by_network_kind
            .get(&(network, kind.to_string()))
            && root_index < highest
        {
            return Err(format!(
                "double-sign refused: '{kind}' height {root_index} is below watermark {highest}"
            ));
        }
        let rec = ExtensibleSlotRecord {
            network,
            kind: kind.to_string(),
            root_index,
            view_number,
            sign_data_hex: Hex::encode(sign_data),
        };
        self.journal.append(&rec).map_err(|err| {
            format!("failed to persist signclient extensible anti-double-sign record: {err}")
        })?;
        Self::insert_entry(
            &mut self.entries,
            &mut self.order,
            &mut self.highest_by_network_kind,
            key,
            sign_data,
        );
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct BlockSignRecord {
    network: u32,
    block_index: u32,
    sign_data_hex: String,
    signature_hex: String,
}

#[derive(Debug)]
struct BlockSignEntry {
    sign_data: [u8; 36],
    signature: [u8; 64],
}

/// Durable, restart-surviving anti-double-sign guard for `SignBlock` requests.
#[derive(Debug)]
struct BlockSignGuard {
    journal: JsonlJournal,
    entries: BTreeMap<(u32, u32), BlockSignEntry>,
    order: VecDeque<(u32, u32)>,
    highest_by_network: BTreeMap<u32, u32>,
}

impl BlockSignGuard {
    fn open(sealed_data_dir: &Path) -> AnyhowResult<Self> {
        std::fs::create_dir_all(sealed_data_dir).with_context(|| {
            format!(
                "failed to create sealed-data directory {}",
                sealed_data_dir.display()
            )
        })?;
        let path = sealed_data_dir.join(SIGNCLIENT_BLOCK_JOURNAL_FILE);
        let mut entries = BTreeMap::new();
        let mut order = VecDeque::new();
        let mut highest_by_network = BTreeMap::new();

        let journal = JsonlJournal::open(&path, |record: BlockSignRecord| {
            let sign_data_vec = Hex::decode(&record.sign_data_hex)
                .map_err(|_| "invalid sign_data_hex in signclient block journal")?;
            let sign_data: [u8; 36] = sign_data_vec
                .try_into()
                .map_err(|_| "sign_data_hex must decode to 36 bytes")?;
            let sig_vec = Hex::decode(&record.signature_hex)
                .map_err(|_| "invalid signature_hex in signclient block journal")?;
            let signature: [u8; 64] = sig_vec
                .try_into()
                .map_err(|_| "signature_hex must decode to 64 bytes")?;
            Self::apply_entry(
                &mut entries,
                &mut order,
                &mut highest_by_network,
                record.network,
                record.block_index,
                BlockSignEntry {
                    sign_data,
                    signature,
                },
            );
            Ok::<(), &'static str>(())
        })
        .map_err(|error| match error {
            OpenError::Io(io_err) => {
                anyhow::Error::new(io_err).context(format!("failed to open {}", path.display()))
            }
            other => anyhow::Error::new(other),
        })?;

        if !matches!(journal.repaired(), TailRepair::None) {
            warn!(
                target: "neo::signer::signclient",
                path = %path.display(),
                repair = ?journal.repaired(),
                "repaired trailing record in signclient block journal"
            );
        }

        Ok(Self {
            journal,
            entries,
            order,
            highest_by_network,
        })
    }

    fn apply_entry(
        entries: &mut BTreeMap<(u32, u32), BlockSignEntry>,
        order: &mut VecDeque<(u32, u32)>,
        highest_by_network: &mut BTreeMap<u32, u32>,
        network: u32,
        block_index: u32,
        entry: BlockSignEntry,
    ) {
        let key = (network, block_index);
        if entries.insert(key, entry).is_none() {
            order.push_back(key);
            while order.len() > MAX_BLOCK_REPLAY_ENTRIES {
                if let Some(oldest) = order.pop_front() {
                    entries.remove(&oldest);
                }
            }
        }
        highest_by_network
            .entry(network)
            .and_modify(|h| {
                if block_index > *h {
                    *h = block_index;
                }
            })
            .or_insert(block_index);
    }

    fn check_existing(
        &self,
        network: u32,
        block_index: u32,
        sign_data: &[u8; 36],
    ) -> Result<Option<[u8; 64]>, &'static str> {
        let key = (network, block_index);
        if let Some(existing) = self.entries.get(&key) {
            if ct_hash_eq(&existing.sign_data, sign_data) {
                return Ok(Some(existing.signature));
            }
            return Err("double-sign refused: conflicting block payload for already-signed height");
        }
        if let Some(&highest) = self.highest_by_network.get(&network)
            && block_index <= highest
        {
            return Err("double-sign refused: block height is at or below evicted watermark");
        }
        Ok(None)
    }

    fn record(
        &mut self,
        network: u32,
        block_index: u32,
        sign_data: [u8; 36],
        signature: [u8; 64],
    ) -> Result<(), String> {
        let rec = BlockSignRecord {
            network,
            block_index,
            sign_data_hex: Hex::encode(sign_data),
            signature_hex: Hex::encode(signature),
        };
        self.journal.append(&rec).map_err(|err| {
            format!("failed to persist signclient anti-double-sign record: {err}")
        })?;
        Self::apply_entry(
            &mut self.entries,
            &mut self.order,
            &mut self.highest_by_network,
            network,
            block_index,
            BlockSignEntry {
                sign_data,
                signature,
            },
        );
        Ok(())
    }
}

/// Default [`SignClientBackend`] wrapping a [`SealedSigningKey`] for one Neo network.
#[derive(Debug, Clone)]
pub struct SealedKeySignClientBackend {
    key: Arc<SealedSigningKey>,
    network: u32,
    script: Vec<u8>,
    script_hash: [u8; 20],
    block_guard: Option<Arc<Mutex<BlockSignGuard>>>,
    double_sign_guard: Option<Arc<DoubleSignGuard>>,
    allow_block_sign: bool,
    allow_consensus_extensible: bool,
    allow_stateroot_extensible: bool,
}

impl SealedKeySignClientBackend {
    /// Creates a backend bound to `key` and `network`, rejecting requests for other networks.
    #[must_use]
    pub fn new(key: Arc<SealedSigningKey>, network: u32) -> Self {
        let script = single_sig_verification_script(key.public_key());
        let script_hash = Crypto::hash160(&script);
        Self {
            key,
            network,
            script,
            script_hash,
            block_guard: None,
            double_sign_guard: None,
            allow_block_sign: true,
            allow_consensus_extensible: true,
            allow_stateroot_extensible: true,
        }
    }

    /// Attaches a durable `fsync` anti-double-sign journal stored in `sealed_data_dir`.
    pub fn with_block_guard(mut self, sealed_data_dir: &Path) -> AnyhowResult<Self> {
        let guard = BlockSignGuard::open(sealed_data_dir)?;
        self.block_guard = Some(Arc::new(Mutex::new(guard)));
        Ok(self)
    }

    /// Attaches a shared [`DoubleSignGuard`] synchronized with the HTTPS signer
    /// service so block signing and consensus commits share one durable ledger.
    #[must_use]
    pub fn with_double_sign_guard(mut self, guard: Arc<DoubleSignGuard>) -> Self {
        self.double_sign_guard = Some(guard);
        self
    }

    /// Restricts which RPC signing operations this backend permits.
    #[must_use]
    pub const fn with_purpose_flags(
        mut self,
        allow_block_sign: bool,
        allow_extensible_sign: bool,
    ) -> Self {
        self.allow_block_sign = allow_block_sign;
        self.allow_consensus_extensible = allow_extensible_sign;
        self.allow_stateroot_extensible = allow_extensible_sign;
        self
    }

    /// Restricts block, `"dBFT"` consensus extensible, and `"StateService"`
    /// state-root extensible signing independently.
    #[must_use]
    pub const fn with_split_purpose_flags(
        mut self,
        allow_block_sign: bool,
        allow_consensus_extensible: bool,
        allow_stateroot_extensible: bool,
    ) -> Self {
        self.allow_block_sign = allow_block_sign;
        self.allow_consensus_extensible = allow_consensus_extensible;
        self.allow_stateroot_extensible = allow_stateroot_extensible;
        self
    }

    /// Standard single-signature verification script for this backend's public key.
    #[must_use]
    pub fn verification_script(&self) -> &[u8] {
        &self.script
    }

    /// Little-endian 20-byte script hash for this backend's single-sig account.
    #[must_use]
    pub const fn script_hash(&self) -> &[u8; 20] {
        &self.script_hash
    }
}

#[tonic::async_trait]
impl SignClientBackend for SealedKeySignClientBackend {
    async fn account_status(&self, public_key: &[u8]) -> Result<AccountStatus, Status> {
        if public_key == self.key.public_key() {
            Ok(AccountStatus::Single)
        } else {
            Ok(AccountStatus::NoSuchAccount)
        }
    }

    async fn sign_block_data(
        &self,
        public_key: &[u8],
        block_index: u32,
        sign_data: [u8; 36],
        network: u32,
    ) -> Result<[u8; 64], Status> {
        if !self.allow_block_sign {
            return Err(Status::permission_denied(
                "consensus block signing is not authorized on this signer",
            ));
        }
        if network != self.network {
            return Err(Status::permission_denied("network magic mismatch"));
        }
        if public_key != self.key.public_key() {
            return Err(Status::not_found("unknown signing public key"));
        }
        let digest = Crypto::sha256(&sign_data);
        if let Some(shared_guard) = &self.double_sign_guard {
            shared_guard
                .check_and_record(
                    WatermarkSlot::consensus(network, block_index, 0, "block"),
                    digest,
                )
                .map_err(|err| Status::failed_precondition(err.to_string()))?;
        }
        if let Some(guard_arc) = &self.block_guard {
            let mut guard = guard_arc.lock();
            if let Some(cached_sig) = guard
                .check_existing(network, block_index, &sign_data)
                .map_err(Status::failed_precondition)?
            {
                return Ok(cached_sig);
            }
            let sig = self
                .key
                .sign_prehash(&digest)
                .map_err(|err| Status::internal(format!("signing failed: {err}")))?;
            guard
                .record(network, block_index, sign_data, sig)
                .map_err(Status::internal)?;
            return Ok(sig);
        }
        self.key
            .sign_prehash(&digest)
            .map_err(|err| Status::internal(format!("signing failed: {err}")))
    }

    #[allow(clippy::result_large_err)]
    fn validate_extensible_request(
        &self,
        category: &str,
        script_hashes: &[[u8; 20]],
        network: u32,
    ) -> Result<(), Status> {
        if network != self.network {
            return Err(Status::permission_denied("network magic mismatch"));
        }
        match category {
            "dBFT" if self.allow_consensus_extensible => {}
            "StateService" if self.allow_stateroot_extensible => {}
            "dBFT" => {
                return Err(Status::permission_denied(
                    "dBFT extensible payload signing is not authorized on this signer",
                ));
            }
            "StateService" => {
                return Err(Status::permission_denied(
                    "StateService extensible payload signing is not authorized on this signer",
                ));
            }
            _ => {
                return Err(Status::permission_denied(format!(
                    "extensible payload category '{category}' is not authorized"
                )));
            }
        }
        if script_hashes.is_empty() || !script_hashes.iter().any(|h| h == &self.script_hash) {
            return Err(Status::invalid_argument(
                "script_hashes must include this signer's account script hash",
            ));
        }
        Ok(())
    }

    async fn sign_extensible_payload(
        &self,
        script_hashes: &[[u8; 20]],
        sign_data: [u8; 36],
        network: u32,
    ) -> Result<Vec<AccountSigns>, Status> {
        if !self.allow_consensus_extensible && !self.allow_stateroot_extensible {
            return Err(Status::permission_denied(
                "extensible payload signing is not authorized on this signer",
            ));
        }
        if network != self.network {
            return Err(Status::permission_denied("network magic mismatch"));
        }
        let digest = Crypto::sha256(&sign_data);
        let mut results = Vec::with_capacity(script_hashes.len());
        for hash in script_hashes {
            if hash == &self.script_hash {
                let sig = self
                    .key
                    .sign_prehash(&digest)
                    .map_err(|err| Status::internal(format!("signing failed: {err}")))?;
                results.push(AccountSigns {
                    signs: vec![AccountSign {
                        signature: sig.to_vec(),
                        public_key: self.key.public_key().to_vec(),
                    }],
                    contract: Some(AccountContract {
                        script: self.script.clone(),
                        // Neo C# ContractParameterType.Signature == 0x17
                        parameters: vec![u32::from(
                            neo_primitives::ContractParameterType::Signature as u8,
                        )],
                        deployed: false,
                    }),
                    status: AccountStatus::Single as i32,
                });
            } else {
                results.push(AccountSigns {
                    signs: Vec::new(),
                    contract: None,
                    status: AccountStatus::NoSuchAccount as i32,
                });
            }
        }
        Ok(results)
    }
}

/// Builds a mutual-TLS [`tonic::transport::ServerTlsConfig`] from `tls` so
/// official C# `SignClient` peers authenticate with client certificates over TLS.
pub fn build_signclient_tls_config(
    tls: &crate::signer_server::config::TlsPaths,
) -> AnyhowResult<tonic::transport::ServerTlsConfig> {
    let cert_pem = std::fs::read(&tls.server_certificate_path).with_context(|| {
        format!(
            "failed to read SignClient server certificate '{}'",
            tls.server_certificate_path.display()
        )
    })?;
    let key_pem = zeroize::Zeroizing::new(
        std::fs::read(&tls.server_private_key_path).with_context(|| {
            format!(
                "failed to read SignClient server private key '{}'",
                tls.server_private_key_path.display()
            )
        })?,
    );
    let ca_pem = std::fs::read(&tls.ca_certificate_path).with_context(|| {
        format!(
            "failed to read SignClient client CA certificate '{}'",
            tls.ca_certificate_path.display()
        )
    })?;
    if cert_pem.is_empty() || key_pem.is_empty() || ca_pem.is_empty() {
        anyhow::bail!("SignClient mTLS certificate, key, and CA PEM files must be non-empty");
    }
    let identity = tonic::transport::Identity::from_pem(cert_pem, key_pem.as_slice());
    let client_ca = tonic::transport::Certificate::from_pem(ca_pem);
    Ok(tonic::transport::ServerTlsConfig::new()
        .identity(identity)
        .client_ca_root(client_ca))
}

/// Filesystem locations of mutual-TLS material used by [`SignClientGrpcClient`].
#[derive(Debug, Clone)]
pub struct ClientTlsPaths {
    /// PEM file with the server CA trust anchor.
    pub ca_certificate_path: std::path::PathBuf,
    /// PEM file with the client certificate presented to the SignClient server.
    pub client_certificate_path: std::path::PathBuf,
    /// PEM file with the client private key.
    pub client_private_key_path: std::path::PathBuf,
    /// Expected TLS DNS/SAN hostname of the remote SignClient server.
    pub domain_name: String,
}

/// Builds a mutual-TLS [`tonic::transport::ClientTlsConfig`] so `neo-rs` nodes
/// can connect to official C# `SignClient` gRPC servers (or Rust `neo-signer-server`).
pub fn build_signclient_client_tls_config(
    tls: &ClientTlsPaths,
) -> AnyhowResult<tonic::transport::ClientTlsConfig> {
    if tls.domain_name.trim().is_empty() {
        anyhow::bail!("SignClient TLS domain_name must be non-empty");
    }
    let ca_pem = std::fs::read(&tls.ca_certificate_path).with_context(|| {
        format!(
            "failed to read SignClient CA certificate '{}'",
            tls.ca_certificate_path.display()
        )
    })?;
    let cert_pem = std::fs::read(&tls.client_certificate_path).with_context(|| {
        format!(
            "failed to read SignClient client certificate '{}'",
            tls.client_certificate_path.display()
        )
    })?;
    let key_pem = zeroize::Zeroizing::new(
        std::fs::read(&tls.client_private_key_path).with_context(|| {
            format!(
                "failed to read SignClient client private key '{}'",
                tls.client_private_key_path.display()
            )
        })?,
    );
    if ca_pem.is_empty() || cert_pem.is_empty() || key_pem.is_empty() {
        anyhow::bail!("SignClient client CA, certificate, and key PEM files must be non-empty");
    }
    let ca = tonic::transport::Certificate::from_pem(ca_pem);
    let identity = tonic::transport::Identity::from_pem(cert_pem, key_pem.as_slice());
    Ok(tonic::transport::ClientTlsConfig::new()
        .ca_certificate(ca)
        .identity(identity)
        .domain_name(tls.domain_name.clone()))
}

/// Tonic `SecureSign` gRPC client compatible with official C# `SignClient` v3.11.3
/// and Rust `neo-signer-server` (bidirectional hybrid deployment).
#[derive(Clone)]
pub struct SignClientGrpcClient {
    inner: proto::servicepb::secure_sign_client::SecureSignClient<tonic::transport::Channel>,
}

impl std::fmt::Debug for SignClientGrpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignClientGrpcClient")
            .finish_non_exhaustive()
    }
}

impl SignClientGrpcClient {
    /// Connects over plaintext HTTP/2 (intended for loopback, tests, or trusted tunnels).
    pub async fn connect_plaintext(endpoint: impl Into<String>) -> AnyhowResult<Self> {
        let ep = tonic::transport::Endpoint::from_shared(endpoint.into())
            .context("invalid SignClient gRPC endpoint URI")?
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30));
        let channel = ep
            .connect()
            .await
            .context("failed to connect to SignClient gRPC server")?;
        Ok(Self {
            inner: proto::servicepb::secure_sign_client::SecureSignClient::new(channel)
                .max_decoding_message_size(MAX_GRPC_MESSAGE_BYTES),
        })
    }

    /// Connects over mutual-TLS using `tls`.
    pub async fn connect_mtls(
        endpoint: impl Into<String>,
        tls: &ClientTlsPaths,
    ) -> AnyhowResult<Self> {
        let tls_config = build_signclient_client_tls_config(tls)?;
        let ep = tonic::transport::Endpoint::from_shared(endpoint.into())
            .context("invalid SignClient gRPC endpoint URI")?
            .tls_config(tls_config)
            .context("failed to configure SignClient client mTLS")?
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30));
        let channel = ep
            .connect()
            .await
            .context("failed to connect to SignClient gRPC server over mTLS")?;
        Ok(Self {
            inner: proto::servicepb::secure_sign_client::SecureSignClient::new(channel)
                .max_decoding_message_size(MAX_GRPC_MESSAGE_BYTES),
        })
    }

    /// Queries the remote signer account status for a 33-byte compressed SEC1 public key.
    pub async fn get_account_status(&self, public_key: &[u8]) -> AnyhowResult<AccountStatus> {
        if public_key.len() != 33 {
            anyhow::bail!("SignClient public_key must be 33 compressed bytes");
        }
        let mut client = self.inner.clone();
        let resp = client
            .get_account_status(GetAccountStatusRequest {
                public_key: public_key.to_vec(),
            })
            .await
            .context("SignClient GetAccountStatus RPC failed")?
            .into_inner();
        AccountStatus::try_from(resp.status)
            .map_err(|_| anyhow::anyhow!("unknown SignClient AccountStatus {}", resp.status))
    }

    /// Requests a 64-byte `r || s` block signature from the remote SignClient server.
    pub async fn sign_block(
        &self,
        block: proto::signpb::TrimmedBlock,
        public_key: &[u8],
        network: u32,
    ) -> AnyhowResult<[u8; 64]> {
        if public_key.len() != 33 {
            anyhow::bail!("SignClient public_key must be 33 compressed bytes");
        }
        encode_unsigned_trimmed_block(&block).map_err(|e| anyhow::anyhow!(e))?;
        let mut client = self.inner.clone();
        let resp = client
            .sign_block(SignBlockRequest {
                block: Some(block),
                public_key: public_key.to_vec(),
                network,
            })
            .await
            .context("SignClient SignBlock RPC failed")?
            .into_inner();
        resp.signature.try_into().map_err(|v: Vec<u8>| {
            anyhow::anyhow!(
                "SignClient returned {} signature bytes; expected 64",
                v.len()
            )
        })
    }

    /// Requests signatures for an `ExtensiblePayload` across `script_hashes`, verifying
    /// a strict 1:1 response length match.
    pub async fn sign_extensible_payload(
        &self,
        payload: proto::signpb::ExtensiblePayload,
        script_hashes: &[[u8; 20]],
        network: u32,
    ) -> AnyhowResult<Vec<AccountSigns>> {
        encode_unsigned_extensible_payload(&payload).map_err(|e| anyhow::anyhow!(e))?;
        let mut client = self.inner.clone();
        let resp = client
            .sign_extensible_payload(SignExtensiblePayloadRequest {
                payload: Some(payload),
                script_hashes: script_hashes.iter().map(|h| h.to_vec()).collect(),
                network,
            })
            .await
            .context("SignClient SignExtensiblePayload RPC failed")?
            .into_inner();
        if resp.signs.len() != script_hashes.len() {
            anyhow::bail!(
                "SignClient returned {} AccountSigns entries for {} requested script hashes",
                resp.signs.len(),
                script_hashes.len()
            );
        }
        Ok(resp.signs)
    }
}

/// Tonic `SecureSign` gRPC service compatible with official C# `SignClient`.
#[derive(Clone)]
pub struct SignClientGrpcService<B> {
    backend: Arc<B>,
    extensible_guard: Option<Arc<Mutex<ExtensibleSignGuard>>>,
    double_sign_guard: Option<Arc<DoubleSignGuard>>,
    allowed_client_cns: Option<Arc<std::collections::BTreeSet<String>>>,
    client_authorization: Option<Arc<(ClientAuthorizationPolicy, KeyRef)>>,
}

impl<B> std::fmt::Debug for SignClientGrpcService<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignClientGrpcService")
            .field("mtls_cn_restricted", &self.allowed_client_cns.is_some())
            .field(
                "client_authorization_enforced",
                &self.client_authorization.is_some(),
            )
            .finish_non_exhaustive()
    }
}

impl<B: SignClientBackend> SignClientGrpcService<B> {
    /// Wraps `backend` in a gRPC service instance.
    #[must_use]
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            extensible_guard: None,
            double_sign_guard: None,
            allowed_client_cns: None,
            client_authorization: None,
        }
    }

    /// Attaches a durable `fsync` anti-double-sign journal guarding
    /// `StateService` `Vote` and `StateRoot` `ExtensiblePayload` requests.
    pub fn with_extensible_guard(mut self, sealed_data_dir: &Path) -> AnyhowResult<Self> {
        let guard = ExtensibleSignGuard::open(sealed_data_dir)?;
        self.extensible_guard = Some(Arc::new(Mutex::new(guard)));
        Ok(self)
    }

    /// Attaches a shared [`DoubleSignGuard`] synchronized with the HTTPS signer
    /// service so conflicting dBFT or StateService payloads across protocols
    /// cannot equivocate.
    #[must_use]
    pub fn with_double_sign_guard(mut self, guard: Arc<DoubleSignGuard>) -> Self {
        self.double_sign_guard = Some(guard);
        self
    }

    /// Restricts gRPC RPCs to mTLS clients whose leaf certificate CN is in `allowed`.
    #[must_use]
    pub fn with_allowed_client_cns(mut self, allowed: std::collections::BTreeSet<String>) -> Self {
        self.allowed_client_cns = Some(Arc::new(allowed));
        self
    }

    /// Enforces [`ClientAuthorizationPolicy`] per mTLS client CN, key, and RPC
    /// signing purpose (mirroring the HTTPS signer listener).
    #[must_use]
    pub fn with_client_authorization(
        mut self,
        policy: ClientAuthorizationPolicy,
        key_ref: KeyRef,
    ) -> Self {
        self.client_authorization = Some(Arc::new((policy, key_ref)));
        self
    }

    #[allow(clippy::result_large_err)]
    fn check_peer_cert_auth<T>(
        &self,
        request: &Request<T>,
        purpose: Option<&SignPurpose>,
    ) -> Result<(), Status> {
        if self.allowed_client_cns.is_none() && self.client_authorization.is_none() {
            return Ok(());
        }
        let Some(certs) = request.peer_certs() else {
            return Err(Status::unauthenticated(
                "mTLS client certificate is required for SignClient gRPC",
            ));
        };
        let Some(leaf) = certs.first() else {
            return Err(Status::unauthenticated(
                "mTLS client certificate chain is empty",
            ));
        };
        let identity = super::identity::ClientIdentity::from_certificate_der(leaf.as_ref())
            .ok_or_else(|| Status::unauthenticated("invalid client certificate DER"))?;
        if let Some(ref allowed) = self.allowed_client_cns
            && !allowed.contains(identity.common_name())
        {
            return Err(Status::permission_denied(format!(
                "client '{}' is not authorized for SignClient gRPC",
                identity.common_name()
            )));
        }
        if let Some(ref authz) = self.client_authorization {
            let (policy, key_ref) = authz.as_ref();
            if !policy.is_authorized(identity.common_name(), key_ref, purpose) {
                return Err(Status::permission_denied(format!(
                    "client '{}' is not authorized for key '{}:{}' on SignClient gRPC",
                    identity.common_name(),
                    key_ref.provider,
                    key_ref.key_id
                )));
            }
        }
        Ok(())
    }

    /// Converts this service into a tonic [`SecureSignServer`].
    #[must_use]
    pub fn into_server(self) -> SecureSignServer<Self> {
        SecureSignServer::new(self).max_decoding_message_size(MAX_GRPC_MESSAGE_BYTES)
    }
}

#[tonic::async_trait]
impl<B: SignClientBackend> SecureSign for SignClientGrpcService<B> {
    async fn sign_extensible_payload(
        &self,
        request: Request<SignExtensiblePayloadRequest>,
    ) -> Result<Response<SignExtensiblePayloadResponse>, Status> {
        let purpose = match request
            .get_ref()
            .payload
            .as_ref()
            .map(|p| p.category.as_str())
        {
            Some("dBFT") => Some(SignPurpose::Consensus),
            Some("StateService") => Some(SignPurpose::StateRoot),
            Some(other) => {
                // Still require authenticated mTLS identity before returning category errors.
                self.check_peer_cert_auth(&request, None)?;
                return Err(Status::permission_denied(format!(
                    "extensible payload category '{other}' is not authorized"
                )));
            }
            None => {
                self.check_peer_cert_auth(&request, None)?;
                return Err(Status::invalid_argument("missing ExtensiblePayload"));
            }
        };
        self.check_peer_cert_auth(&request, purpose.as_ref())?;
        let req = request.into_inner();
        let payload = req
            .payload
            .ok_or_else(|| Status::invalid_argument("missing ExtensiblePayload"))?;

        // Validate script hashes, network magic, and payload category BEFORE
        // advancing the durable watermark so malformed or unauthorized requests
        // can never permanently brick the validator at height u32::MAX.
        if req.script_hashes.len() > MAX_EXTENSIBLE_SCRIPT_HASHES {
            return Err(Status::invalid_argument(format!(
                "script_hashes exceeds maximum count {MAX_EXTENSIBLE_SCRIPT_HASHES}"
            )));
        }
        let mut script_hashes = Vec::with_capacity(req.script_hashes.len());
        for raw in req.script_hashes {
            let hash: [u8; 20] = raw
                .try_into()
                .map_err(|_| Status::invalid_argument("script_hash must be 20 bytes"))?;
            script_hashes.push(hash);
        }
        self.backend
            .validate_extensible_request(&payload.category, &script_hashes, req.network)?;

        let slot_class = classify_extensible_slot(&payload.category, &payload.data);
        let single_shot_slot = match slot_class {
            ExtensibleSlotClassification::SingleShot {
                kind,
                height,
                view_number,
            } => Some((kind, height, view_number)),
            ExtensibleSlotClassification::ExemptLiveness => None,
            ExtensibleSlotClassification::Malformed(reason) => {
                return Err(Status::invalid_argument(reason));
            }
        };

        let unsigned =
            encode_unsigned_extensible_payload(&payload).map_err(Status::invalid_argument)?;
        let sign_data = neo_sign_data(req.network, &unsigned);

        if let Some((kind, root_index, view_number)) = single_shot_slot {
            if let Some(shared_guard) = &self.double_sign_guard {
                let wm_slot = match kind {
                    "state-root" => WatermarkSlot::state_root_announcement(req.network, root_index),
                    "vote" => WatermarkSlot::state_root_vote(req.network, root_index),
                    "dbft-prepare-request" => WatermarkSlot::consensus(
                        req.network,
                        root_index,
                        view_number,
                        "prepare_request",
                    ),
                    "dbft-prepare-response" => WatermarkSlot::consensus(
                        req.network,
                        root_index,
                        view_number,
                        "prepare_response",
                    ),
                    "dbft-commit" => {
                        WatermarkSlot::consensus(req.network, root_index, 0, "dbft-commit")
                    }
                    other => WatermarkSlot::consensus(req.network, root_index, view_number, other),
                };
                shared_guard
                    .check_and_record(wm_slot, Crypto::sha256(&sign_data))
                    .map_err(|err| Status::failed_precondition(err.to_string()))?;
            }
            if let Some(guard_arc) = &self.extensible_guard {
                guard_arc
                    .lock()
                    .check_and_record(req.network, kind, root_index, view_number, sign_data)
                    .map_err(Status::failed_precondition)?;
            }
        }

        let signs = self
            .backend
            .sign_extensible_payload(&script_hashes, sign_data, req.network)
            .await?;
        Ok(Response::new(SignExtensiblePayloadResponse { signs }))
    }

    async fn sign_block(
        &self,
        request: Request<SignBlockRequest>,
    ) -> Result<Response<SignBlockResponse>, Status> {
        self.check_peer_cert_auth(&request, Some(&SignPurpose::Consensus))?;
        let req = request.into_inner();
        let block = req
            .block
            .ok_or_else(|| Status::invalid_argument("missing TrimmedBlock"))?;
        let (block_index, unsigned) =
            encode_unsigned_trimmed_block(&block).map_err(Status::invalid_argument)?;
        let sign_data = neo_sign_data(req.network, &unsigned);
        let signature = self
            .backend
            .sign_block_data(&req.public_key, block_index, sign_data, req.network)
            .await?;
        Ok(Response::new(SignBlockResponse {
            signature: signature.to_vec(),
        }))
    }

    async fn get_account_status(
        &self,
        request: Request<GetAccountStatusRequest>,
    ) -> Result<Response<GetAccountStatusResponse>, Status> {
        self.check_peer_cert_auth(&request, None)?;
        let req = request.into_inner();
        let status = self.backend.account_status(&req.public_key).await?;
        Ok(Response::new(GetAccountStatusResponse {
            status: status as i32,
        }))
    }
}

/// Computes Neo N3 `IVerifiable.GetSignData(network)`: `network_le || sha256(unsigned)`.
#[must_use]
pub fn neo_sign_data(network: u32, unsigned_bytes: &[u8]) -> [u8; 36] {
    let hash = Crypto::sha256(unsigned_bytes);
    let mut out = [0u8; 36];
    out[..4].copy_from_slice(&network.to_le_bytes());
    out[4..].copy_from_slice(&hash);
    out
}

fn write_var_int(dst: &mut Vec<u8>, value: u64) {
    if value < 0xFD {
        dst.push(value as u8);
    } else if value <= 0xFFFF {
        dst.push(0xFD);
        dst.extend_from_slice(&(value as u16).to_le_bytes());
    } else if value <= 0xFFFF_FFFF {
        dst.push(0xFE);
        dst.extend_from_slice(&(value as u32).to_le_bytes());
    } else {
        dst.push(0xFF);
        dst.extend_from_slice(&value.to_le_bytes());
    }
}

fn write_var_bytes(dst: &mut Vec<u8>, bytes: &[u8]) {
    write_var_int(dst, bytes.len() as u64);
    dst.extend_from_slice(bytes);
}

fn single_sig_verification_script(pubkey: &[u8]) -> Vec<u8> {
    let mut script = Vec::with_capacity(2 + pubkey.len() + 5);
    script.push(0x0C); // PUSHDATA1
    script.push(pubkey.len() as u8);
    script.extend_from_slice(pubkey);
    script.push(0x41); // SYSCALL
    script.extend_from_slice(&CHECK_SIG_SYSCALL);
    script
}

/// Encodes `signpb::ExtensiblePayload` matching C# `ExtensiblePayload.SerializeUnsigned`.
pub fn encode_unsigned_extensible_payload(
    payload: &proto::signpb::ExtensiblePayload,
) -> Result<Vec<u8>, &'static str> {
    if payload.category.len() > MAX_CATEGORY_BYTES {
        return Err("category exceeds 32 bytes");
    }
    if payload.sender.len() != 20 {
        return Err("sender must be 20 bytes");
    }
    if payload.data.len() > MAX_PAYLOAD_DATA_BYTES {
        return Err("payload data exceeds 1 MiB");
    }
    let mut buf = Vec::with_capacity(32 + payload.category.len() + payload.data.len());
    write_var_bytes(&mut buf, payload.category.as_bytes());
    buf.extend_from_slice(&payload.valid_block_start.to_le_bytes());
    buf.extend_from_slice(&payload.valid_block_end.to_le_bytes());
    buf.extend_from_slice(&payload.sender);
    write_var_bytes(&mut buf, &payload.data);
    Ok(buf)
}

/// Encodes `signpb::TrimmedBlock` header matching C# `Header.SerializeUnsigned`.
pub fn encode_unsigned_trimmed_block(
    block: &proto::signpb::TrimmedBlock,
) -> Result<(u32, Vec<u8>), &'static str> {
    let header = block.header.as_ref().ok_or("missing BlockHeader")?;
    if header.prev_hash.len() != 32 {
        return Err("prev_hash must be 32 bytes");
    }
    if header.merkle_root.len() != 32 {
        return Err("merkle_root must be 32 bytes");
    }
    if header.next_consensus.len() != 20 {
        return Err("next_consensus must be 20 bytes");
    }
    let primary_index =
        u8::try_from(header.primary_index).map_err(|_| "primary_index exceeds u8")?;
    if block.tx_hashes.len() > MAX_BLOCK_TX_HASHES {
        return Err("too many tx_hashes");
    }
    let mut parsed_tx_hashes = Vec::with_capacity(block.tx_hashes.len());
    for tx_hash in &block.tx_hashes {
        let parsed = UInt256::from_bytes(tx_hash).map_err(|_| "tx_hash must be 32 bytes")?;
        parsed_tx_hashes.push(parsed);
    }
    let expected_merkle_root =
        MerkleTree::compute_root(&parsed_tx_hashes).unwrap_or_else(UInt256::zero);
    if header.merkle_root.as_slice() != expected_merkle_root.as_bytes() {
        return Err("header merkle_root does not match tx_hashes");
    }

    if header.state_root_enabled && header.prev_state_root.len() != 32 {
        return Err("prev_state_root must be 32 bytes when state_root_enabled is true");
    }

    let mut buf = Vec::with_capacity(if header.state_root_enabled { 141 } else { 109 });
    buf.extend_from_slice(&header.version.to_le_bytes());
    buf.extend_from_slice(&header.prev_hash);
    buf.extend_from_slice(&header.merkle_root);
    buf.extend_from_slice(&header.timestamp.to_le_bytes());
    buf.extend_from_slice(&header.nonce.to_le_bytes());
    buf.extend_from_slice(&header.index.to_le_bytes());
    buf.push(primary_index);
    buf.extend_from_slice(&header.next_consensus);
    if header.state_root_enabled {
        buf.extend_from_slice(&header.prev_state_root);
    }
    Ok((header.index, buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Secp256r1Crypto;
    use proto::servicepb::secure_sign_client::SecureSignClient;
    use proto::signpb::{BlockHeader, ExtensiblePayload, TrimmedBlock};
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread")]
    async fn signclient_grpc_roundtrip_verifies_block_and_extensible_signatures() {
        const NETWORK: u32 = 860_833_102;
        let dir = tempfile::tempdir().expect("tempdir");
        let key = Arc::new(
            SealedSigningKey::load_or_generate(
                dir.path(),
                &dir.path().join("key.sealed"),
                "signclient-test",
            )
            .expect("sealed key"),
        );
        let pubkey = key.public_key().to_vec();
        let backend = Arc::new(SealedKeySignClientBackend::new(Arc::clone(&key), NETWORK));
        let sender = backend.script_hash().to_vec();
        let service = SignClientGrpcService::new(backend);

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = std_listener.local_addr().expect("addr");
        drop(std_listener);

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service.into_server())
                .serve_with_shutdown(addr, async move {
                    let _ = rx.await;
                })
                .await
                .expect("grpc server");
        });

        let endpoint = format!("http://{addr}");
        let mut client = {
            let mut last_err = None;
            let mut connected = None;
            for _ in 0..40 {
                match SecureSignClient::connect(endpoint.clone()).await {
                    Ok(c) => {
                        connected = Some(c);
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            }
            connected.unwrap_or_else(|| panic!("failed to connect: {last_err:?}"))
        };

        // 1) GetAccountStatus
        let status_resp = client
            .get_account_status(GetAccountStatusRequest {
                public_key: pubkey.clone(),
            })
            .await
            .expect("status")
            .into_inner();
        assert_eq!(status_resp.status, AccountStatus::Single as i32);

        let unknown_resp = client
            .get_account_status(GetAccountStatusRequest {
                public_key: vec![0x02; 33],
            })
            .await
            .expect("unknown status")
            .into_inner();
        assert_eq!(unknown_resp.status, AccountStatus::NoSuchAccount as i32);

        // 2) SignBlock
        let block = TrimmedBlock {
            header: Some(BlockHeader {
                version: 0,
                prev_hash: vec![0x11; 32],
                merkle_root: vec![0x44; 32],
                timestamp: 1_700_000_000_000,
                nonce: 42,
                index: 99,
                primary_index: 1,
                next_consensus: vec![0x33; 20],
                prev_state_root: Vec::new(),
                state_root_enabled: false,
            }),
            tx_hashes: vec![vec![0x44; 32]],
        };
        let block_sig = client
            .sign_block(SignBlockRequest {
                block: Some(block.clone()),
                public_key: pubkey.clone(),
                network: NETWORK,
            })
            .await
            .expect("sign_block")
            .into_inner()
            .signature;
        let (_, unsigned_header) = encode_unsigned_trimmed_block(&block).expect("encode header");
        let block_sign_data = neo_sign_data(NETWORK, &unsigned_header);
        let block_sig_arr: [u8; 64] = block_sig.try_into().expect("64-byte sig");
        assert!(Secp256r1Crypto::verify(&block_sign_data, &block_sig_arr, &pubkey).unwrap());

        // 3) SignExtensiblePayload (valid StateRoot payload)
        let payload = ExtensiblePayload {
            category: "StateService".to_string(),
            valid_block_start: 10,
            valid_block_end: 20,
            sender: sender.clone(),
            data: vec![0x01, 0x00, 0x0a, 0x00, 0x00, 0x00],
        };
        let ext_resp = client
            .sign_extensible_payload(SignExtensiblePayloadRequest {
                payload: Some(payload.clone()),
                script_hashes: vec![sender.clone(), vec![0x99; 20]],
                network: NETWORK,
            })
            .await
            .expect("sign_extensible_payload")
            .into_inner();
        assert_eq!(ext_resp.signs.len(), 2);
        assert_eq!(ext_resp.signs[0].status, AccountStatus::Single as i32);
        assert_eq!(
            ext_resp.signs[1].status,
            AccountStatus::NoSuchAccount as i32
        );
        let ext_sig: [u8; 64] = ext_resp.signs[0].signs[0]
            .signature
            .clone()
            .try_into()
            .expect("64-byte sig");
        let unsigned_ext = encode_unsigned_extensible_payload(&payload).expect("encode ext");
        let ext_sign_data = neo_sign_data(NETWORK, &unsigned_ext);
        assert_eq!(
            ext_sign_data,
            crate::securesign::extensible_sign_data(NETWORK, &unsigned_ext),
            "SignClient gRPC sign_data must use Neo N3 single-SHA256"
        );
        assert!(Secp256r1Crypto::verify(&ext_sign_data, &ext_sig, &pubkey).unwrap());

        // 4) Wrong network fails closed with PermissionDenied
        let err = client
            .sign_block(SignBlockRequest {
                block: Some(block),
                public_key: pubkey,
                network: NETWORK + 1,
            })
            .await
            .expect_err("wrong network rejected");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);

        let _ = tx.send(());
        server_task.await.expect("server shutdown");
    }

    #[tokio::test]
    async fn signclient_block_guard_replays_idempotently_and_survives_restart() {
        const NETWORK: u32 = 860_833_102;
        let dir = tempfile::tempdir().expect("tempdir");
        let key = Arc::new(
            SealedSigningKey::load_or_generate(
                dir.path(),
                &dir.path().join("key.sealed"),
                "signclient-guard-test",
            )
            .expect("sealed key"),
        );
        let pubkey = key.public_key().to_vec();
        let backend = SealedKeySignClientBackend::new(Arc::clone(&key), NETWORK)
            .with_block_guard(dir.path())
            .expect("block guard");

        let sign_data_a = [0xaa; 36];
        let sign_data_b = [0xbb; 36];

        let sig1 = backend
            .sign_block_data(&pubkey, 42, sign_data_a, NETWORK)
            .await
            .expect("first sign");
        // Idempotent retry replays the exact same signature bytes.
        let sig2 = backend
            .sign_block_data(&pubkey, 42, sign_data_a, NETWORK)
            .await
            .expect("idempotent replay");
        assert_eq!(sig1, sig2);

        // Conflicting payload at the same height is refused.
        let conflict = backend
            .sign_block_data(&pubkey, 42, sign_data_b, NETWORK)
            .await
            .expect_err("equivocation refused");
        assert_eq!(conflict.code(), tonic::Code::FailedPrecondition);

        // Drop and reopen: protection persists across restarts.
        drop(backend);
        let reopened = SealedKeySignClientBackend::new(Arc::clone(&key), NETWORK)
            .with_block_guard(dir.path())
            .expect("reopened guard");
        let sig3 = reopened
            .sign_block_data(&pubkey, 42, sign_data_a, NETWORK)
            .await
            .expect("replayed after restart");
        assert_eq!(sig1, sig3);
        let conflict_after_restart = reopened
            .sign_block_data(&pubkey, 42, sign_data_b, NETWORK)
            .await
            .expect_err("equivocation still refused after restart");
        assert_eq!(
            conflict_after_restart.code(),
            tonic::Code::FailedPrecondition
        );

        // Purpose flags fail closed when disabled.
        let denied = SealedKeySignClientBackend::new(key, NETWORK).with_purpose_flags(false, false);
        assert_eq!(
            denied
                .sign_block_data(&pubkey, 43, sign_data_a, NETWORK)
                .await
                .expect_err("block sign disabled")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            denied
                .sign_extensible_payload(&[], sign_data_a, NETWORK)
                .await
                .expect_err("extensible sign disabled")
                .code(),
            tonic::Code::PermissionDenied
        );
    }

    #[test]
    fn build_signclient_tls_config_loads_valid_mtls_pems_and_rejects_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cert_path = dir.path().join("server.pem");
        let key_path = dir.path().join("server.key");
        let ca_path = dir.path().join("ca.pem");
        let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("generate cert");
        let cert_pem = generated.serialize_pem().expect("cert pem");
        let key_pem = generated.serialize_private_key_pem();
        std::fs::write(&cert_path, &cert_pem).expect("write cert");
        std::fs::write(&key_path, &key_pem).expect("write key");
        std::fs::write(&ca_path, &cert_pem).expect("write ca");

        let tls = crate::signer_server::config::TlsPaths {
            server_certificate_path: cert_path.clone(),
            server_private_key_path: key_path,
            ca_certificate_path: ca_path,
        };
        assert!(build_signclient_tls_config(&tls).is_ok());

        std::fs::write(&cert_path, b"").expect("truncate cert");
        assert!(build_signclient_tls_config(&tls).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signclient_grpc_client_wrapper_roundtrips_and_validates_tls_and_lengths() {
        const NETWORK: u32 = 860_833_102;
        let dir = tempfile::tempdir().expect("tempdir");
        let key = Arc::new(
            SealedSigningKey::load_or_generate(
                dir.path(),
                &dir.path().join("key.sealed"),
                "signclient-client-test",
            )
            .expect("sealed key"),
        );
        let pubkey = key.public_key().to_vec();
        let backend = Arc::new(SealedKeySignClientBackend::new(Arc::clone(&key), NETWORK));
        let sender = *backend.script_hash();
        let service = SignClientGrpcService::new(backend);

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = std_listener.local_addr().expect("addr");
        drop(std_listener);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service.into_server())
                .serve_with_shutdown(addr, async move {
                    let _ = rx.await;
                })
                .await
                .expect("grpc server");
        });

        let endpoint = format!("http://{addr}");
        let client = {
            let mut connected = None;
            for _ in 0..40 {
                if let Ok(c) = SignClientGrpcClient::connect_plaintext(&endpoint).await {
                    connected = Some(c);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            connected.expect("connect SignClientGrpcClient")
        };

        assert_eq!(
            client.get_account_status(&pubkey).await.expect("status"),
            AccountStatus::Single
        );
        assert!(client.get_account_status(&[0x02; 16]).await.is_err());

        let block = TrimmedBlock {
            header: Some(BlockHeader {
                version: 0,
                prev_hash: vec![0x11; 32],
                merkle_root: vec![0x00; 32],
                timestamp: 1_700_000_000_000,
                nonce: 7,
                index: 101,
                primary_index: 0,
                next_consensus: vec![0x33; 20],
                prev_state_root: Vec::new(),
                state_root_enabled: false,
            }),
            tx_hashes: Vec::new(),
        };
        let sig = client
            .sign_block(block.clone(), &pubkey, NETWORK)
            .await
            .expect("sign_block");
        let (_, unsigned_header) = encode_unsigned_trimmed_block(&block).expect("encode header");
        assert!(
            Secp256r1Crypto::verify(&neo_sign_data(NETWORK, &unsigned_header), &sig, &pubkey)
                .unwrap()
        );

        let payload = ExtensiblePayload {
            category: "StateService".to_string(),
            valid_block_start: 1,
            valid_block_end: 50,
            sender: sender.to_vec(),
            data: vec![0x01, 0x00, 0x05, 0x00, 0x00, 0x00],
        };
        let signs = client
            .sign_extensible_payload(payload, &[sender, [0x99; 20]], NETWORK)
            .await
            .expect("sign_extensible_payload");
        assert_eq!(signs.len(), 2);
        assert_eq!(signs[0].status, AccountStatus::Single as i32);
        assert_eq!(signs[1].status, AccountStatus::NoSuchAccount as i32);

        let _ = tx.send(());
        server_task.await.expect("server shutdown");

        // Verify client mTLS PEM loader accepts valid PEMs and rejects empty domain_name.
        let cert_path = dir.path().join("client.pem");
        let key_path = dir.path().join("client.key");
        let ca_path = dir.path().join("ca.pem");
        let generated = rcgen::generate_simple_self_signed(vec!["signer.local".to_string()])
            .expect("generate cert");
        let cert_pem = generated.serialize_pem().expect("cert pem");
        std::fs::write(&cert_path, &cert_pem).expect("write cert");
        std::fs::write(&key_path, generated.serialize_private_key_pem()).expect("write key");
        std::fs::write(&ca_path, &cert_pem).expect("write ca");
        let mut tls = ClientTlsPaths {
            ca_certificate_path: ca_path,
            client_certificate_path: cert_path,
            client_private_key_path: key_path,
            domain_name: "signer.local".to_string(),
        };
        assert!(build_signclient_client_tls_config(&tls).is_ok());
        tls.domain_name = "  ".to_string();
        assert!(build_signclient_client_tls_config(&tls).is_err());
    }

    #[test]
    fn extensible_guard_blocks_conflicting_stateservice_votes_and_roots_across_restart() {
        let mut vote = vec![0x00];
        vote.extend_from_slice(&2i32.to_le_bytes());
        vote.extend_from_slice(&123u32.to_le_bytes());
        assert_eq!(
            extract_stateservice_slot("StateService", &vote),
            Some(("vote", 123))
        );
        let mut sr = vec![0x01, 0x00];
        sr.extend_from_slice(&456u32.to_le_bytes());
        assert_eq!(
            extract_stateservice_slot("StateService", &sr),
            Some(("state-root", 456))
        );
        assert_eq!(extract_stateservice_slot("dBFT", &vote), None);
        assert_eq!(extract_stateservice_slot("StateService", &[0x00, 1]), None);

        // dBFT Commit (0x30) is strictly height-only (view pinned to 0) to
        // prevent cross-view commit equivocation; PrepareRequest/PrepareResponse
        // keep `(height, view)`; ChangeView (0x00) and Recovery* (0x40/0x41) stay exempt.
        let mut commit = vec![0x30];
        commit.extend_from_slice(&789u32.to_le_bytes());
        commit.push(1); // validator_index
        commit.push(2); // view_number
        assert_eq!(
            extract_extensible_slot("dBFT", &commit),
            Some(("dbft-commit", 789, 0))
        );
        let mut prep_req = commit.clone();
        prep_req[0] = 0x20;
        assert_eq!(
            extract_extensible_slot("dBFT", &prep_req),
            Some(("dbft-prepare-request", 789, 2))
        );
        let mut change_view = commit.clone();
        change_view[0] = 0x00;
        assert_eq!(
            classify_extensible_slot("dBFT", &change_view),
            ExtensibleSlotClassification::ExemptLiveness
        );
        assert_eq!(extract_extensible_slot("dBFT", &change_view), None);
        let mut recovery = commit.clone();
        recovery[0] = 0x41;
        assert_eq!(
            classify_extensible_slot("dBFT", &recovery),
            ExtensibleSlotClassification::ExemptLiveness
        );
        assert_eq!(extract_extensible_slot("dBFT", &recovery), None);
        // Malformed/unknown tags must fail closed instead of being silently exempted.
        assert!(matches!(
            classify_extensible_slot("StateService", &[0xaa, 0xbb, 0xcc]),
            ExtensibleSlotClassification::Malformed(_)
        ));
        assert!(matches!(
            classify_extensible_slot("dBFT", &[0x99, 1, 0, 0, 0, 0, 0]),
            ExtensibleSlotClassification::Malformed(_)
        ));

        let dir = tempfile::tempdir().expect("tempdir");
        let sd_a = [0xAA; 36];
        let sd_b = [0xBB; 36];
        let mut guard = ExtensibleSignGuard::open(dir.path()).expect("open guard");
        guard
            .check_and_record(860_833_102, "vote", 123, 0, sd_a)
            .expect("first vote");
        guard
            .check_and_record(860_833_102, "vote", 123, 0, sd_a)
            .expect("idempotent vote");
        assert!(
            guard
                .check_and_record(860_833_102, "vote", 123, 0, sd_b)
                .is_err()
        );
        guard
            .check_and_record(860_833_102, "dbft-commit", 789, 0, sd_a)
            .expect("first commit");
        // Conflicting commit at same height is refused (height-only slot).
        assert!(
            guard
                .check_and_record(860_833_102, "dbft-commit", 789, 0, sd_b)
                .is_err()
        );
        // PrepareRequest allows distinct views at the same height for view-change liveness.
        guard
            .check_and_record(860_833_102, "dbft-prepare-request", 789, 2, sd_a)
            .expect("first prep v2");
        guard
            .check_and_record(860_833_102, "dbft-prepare-request", 789, 3, sd_b)
            .expect("prep v3");
        drop(guard);

        let mut reopened = ExtensibleSignGuard::open(dir.path()).expect("reopen guard");
        assert!(
            reopened
                .check_and_record(860_833_102, "vote", 123, 0, sd_a)
                .is_ok()
        );
        assert!(
            reopened
                .check_and_record(860_833_102, "vote", 123, 0, sd_b)
                .is_err()
        );
        assert!(
            reopened
                .check_and_record(860_833_102, "dbft-commit", 789, 0, sd_b)
                .is_err()
        );
        assert!(
            reopened
                .check_and_record(860_833_102, "state-root", 123, 0, sd_b)
                .is_ok()
        );
        // Heights strictly below the durable monotonic watermark must fail closed
        // (even when never recorded or after FIFO eviction).
        assert!(
            reopened
                .check_and_record(860_833_102, "vote", 122, 0, sd_b)
                .is_err()
        );
        assert!(
            reopened
                .check_and_record(860_833_102, "dbft-commit", 788, 0, sd_b)
                .is_err()
        );
        // Distinct views at the current watermark height stay permitted for PrepareRequest.
        assert!(
            reopened
                .check_and_record(860_833_102, "dbft-prepare-request", 789, 4, sd_b)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn invalid_extensible_request_does_not_advance_watermark_and_splits_categories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key = Arc::new(
            SealedSigningKey::load_or_generate(
                dir.path(),
                &dir.path().join("signer.key"),
                "test-label",
            )
            .expect("generate sealed key"),
        );
        // Authorize StateService only — dBFT MUST be rejected.
        let backend = Arc::new(
            SealedKeySignClientBackend::new(key, 860_833_102)
                .with_split_purpose_flags(false, false, true),
        );
        let svc = SignClientGrpcService::new(Arc::clone(&backend))
            .with_extensible_guard(dir.path())
            .expect("guard");

        // Send a malicious u32::MAX height Vote payload with wrong script_hashes.
        let mut vote = vec![0x00];
        vote.extend_from_slice(&0i32.to_le_bytes());
        vote.extend_from_slice(&u32::MAX.to_le_bytes());
        let bad_req = SignExtensiblePayloadRequest {
            payload: Some(ExtensiblePayload {
                category: "StateService".to_string(),
                valid_block_start: 0,
                valid_block_end: 100,
                sender: vec![0x11; 20],
                data: vote.clone(),
            }),
            script_hashes: vec![vec![0x99; 20]],
            network: 860_833_102,
        };
        assert!(
            svc.sign_extensible_payload(Request::new(bad_req))
                .await
                .is_err(),
            "wrong script_hash must fail"
        );

        // dBFT payload must be denied when only StateService is authorized.
        let mut commit = vec![0x30];
        commit.extend_from_slice(&5u32.to_le_bytes());
        commit.push(0);
        commit.push(0);
        let dbft_req = SignExtensiblePayloadRequest {
            payload: Some(ExtensiblePayload {
                category: "dBFT".to_string(),
                valid_block_start: 0,
                valid_block_end: 100,
                sender: vec![0x11; 20],
                data: commit,
            }),
            script_hashes: vec![backend.script_hash().to_vec()],
            network: 860_833_102,
        };
        assert!(
            svc.sign_extensible_payload(Request::new(dbft_req))
                .await
                .is_err(),
            "dBFT must be denied when only StateService is allowed"
        );

        // Valid StateService vote at height 10 MUST still succeed (watermark was NOT poisoned to u32::MAX!).
        let mut valid_vote = vec![0x00];
        valid_vote.extend_from_slice(&0i32.to_le_bytes());
        valid_vote.extend_from_slice(&10u32.to_le_bytes());
        let ok_req = SignExtensiblePayloadRequest {
            payload: Some(ExtensiblePayload {
                category: "StateService".to_string(),
                valid_block_start: 0,
                valid_block_end: 100,
                sender: vec![0x11; 20],
                data: valid_vote,
            }),
            script_hashes: vec![backend.script_hash().to_vec()],
            network: 860_833_102,
        };
        let resp = svc
            .sign_extensible_payload(Request::new(ok_req))
            .await
            .expect("valid vote at height 10 must succeed")
            .into_inner();
        assert_eq!(resp.signs.len(), 1);

        // Malformed StateService payload must fail closed with InvalidArgument.
        let malformed_req = SignExtensiblePayloadRequest {
            payload: Some(ExtensiblePayload {
                category: "StateService".to_string(),
                valid_block_start: 0,
                valid_block_end: 100,
                sender: vec![0x11; 20],
                data: vec![0xaa, 0xbb, 0xcc],
            }),
            script_hashes: vec![backend.script_hash().to_vec()],
            network: 860_833_102,
        };
        let err = svc
            .sign_extensible_payload(Request::new(malformed_req))
            .await
            .expect_err("malformed StateService payload must fail closed");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);

        // Mismatched TrimmedBlock merkle_root must fail closed.
        let bad_merkle_block = TrimmedBlock {
            header: Some(BlockHeader {
                version: 0,
                prev_hash: vec![0x11; 32],
                merkle_root: vec![0x22; 32],
                timestamp: 1_700_000_000_000,
                nonce: 1,
                index: 1,
                primary_index: 0,
                next_consensus: vec![0x33; 20],
                prev_state_root: Vec::new(),
                state_root_enabled: false,
            }),
            tx_hashes: vec![vec![0x44; 32]],
        };
        assert_eq!(
            encode_unsigned_trimmed_block(&bad_merkle_block),
            Err("header merkle_root does not match tx_hashes")
        );
    }

    #[tokio::test]
    async fn state_root_announcement_uses_distinct_watermark_slot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wm_path = dir.path().join("wm.jsonl");
        let guard = Arc::new(crate::signing::DoubleSignGuard::open(&wm_path).expect("wm"));
        let net = 860_833_102u32;
        let key = Arc::new(
            SealedSigningKey::load_or_generate(
                dir.path(),
                &dir.path().join("signer.key"),
                "test-label",
            )
            .expect("generate sealed key"),
        );
        let backend = Arc::new(
            SealedKeySignClientBackend::new(key, net).with_split_purpose_flags(false, false, true),
        );
        let svc = SignClientGrpcService::new(Arc::clone(&backend))
            .with_double_sign_guard(Arc::clone(&guard));

        let idx = 42u32;
        guard
            .check_and_record(WatermarkSlot::state_root(net, idx), [0xAA; 32])
            .expect("inner root");

        let mut ann = vec![0x01u8];
        ann.push(0x00); // version
        ann.extend_from_slice(&idx.to_le_bytes());
        ann.extend_from_slice(&[0xBB; 32]); // root hash
        ann.push(0x00); // witnesses count
        let req = SignExtensiblePayloadRequest {
            payload: Some(ExtensiblePayload {
                category: "StateService".to_string(),
                valid_block_start: 0,
                valid_block_end: 100,
                sender: vec![0x11; 20],
                data: ann,
            }),
            script_hashes: vec![backend.script_hash().to_vec()],
            network: net,
        };
        let resp = svc
            .sign_extensible_payload(Request::new(req))
            .await
            .expect("announcement must not collide with inner state root")
            .into_inner();
        assert_eq!(resp.signs.len(), 1);
    }
}
