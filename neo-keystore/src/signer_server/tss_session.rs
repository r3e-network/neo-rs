//! Distributed single-share-per-process DKLs23 P-256 MPC-TSS session layer
//! over mutual TLS (`signer-server` + `tss`).
//!
//! Each [`TssPartyService`] instance holds **exactly one** secret key share
//! ([`Party`]); no single process or coordinator ever collects multiple shares
//! or reconstructs the full private key. An external coordinator drives `t`
//! isolated party servers over mTLS HTTPS through four bounded phases:
//!
//! - `POST /v1/tss/sign/phase1` — start ceremony, emit pairwise P1->P2 shares
//! - `POST /v1/tss/sign/phase2` — consume P1->P2, emit pairwise P2->P3 shares
//! - `POST /v1/tss/sign/phase3` — consume P2->P3, emit `Broadcast3to4`
//! - `POST /v1/tss/sign/phase4` — consume all `t` broadcasts, output `(r, s)`
//!
//! Replay protection enforces single-use `sign_id` values per party server,
//! concurrency is capped at [`MAX_TSS_SESSIONS`], and idle sessions expire
//! after [`TSS_SESSION_TIMEOUT`].

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use dkls23_secp256r1::protocols::PartyIndex;
use dkls23_secp256r1::protocols::signing::{
    Broadcast3to4, SignData, TransmitPhase1to2, TransmitPhase2to3,
};
use dkls23_secp256r1::{Party, SignSession};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use p256::NistP256;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

use crate::signer_server::config::TlsPaths;
use crate::signer_server::http::{
    DEFAULT_MAX_CONCURRENT_CONNECTIONS, DEFAULT_REQUEST_READ_TIMEOUT,
    DEFAULT_TLS_HANDSHAKE_TIMEOUT, Reply, build_tls_server_config, error_response, forbidden,
    json_response, peer_identity, read_body,
};
use crate::signer_server::identity::ClientIdentity;
use crate::signer_server::journal::{
    CONSENSUS_POSITION_BYTES, STATE_ROOT_ENCODING_PREFIX, STATE_ROOT_POSITION_BYTES,
    consensus_phase,
};
use crate::signing::{DoubleSignGuard, SignPayload, SignPurpose, WatermarkSlot, now_unix_ms};
use crate::tss::TssError;
use neo_cryptography::Crypto;

/// Maximum concurrent in-flight TSS signing ceremonies held by one party node.
pub const MAX_TSS_SESSIONS: usize = 64;

/// Maximum lifetime of an incomplete TSS signing session before automatic abort.
pub const TSS_SESSION_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum live `sign_id` replay entries retained inside the freshness window.
const MAX_USED_SIGN_IDS: usize = 4096;

/// Maximum accepted age of an epoch-prefixed `sign_id` (`5` minutes). Older
/// IDs are rejected permanently by timestamp check even after cache pruning.
pub const MAX_SIGN_ID_AGE_MS: u64 = 300_000;

/// Maximum accepted forward clock skew for an epoch-prefixed `sign_id` (`60` seconds).
pub const MAX_SIGN_ID_FUTURE_SKEW_MS: u64 = 60_000;

/// Constructs a replay-safe `sign_id` prefixed with the current 8-byte
/// big-endian Unix millisecond epoch (`[epoch_ms_be: 8B || nonce]`).
#[must_use]
pub fn make_tss_sign_id(nonce: &[u8]) -> Vec<u8> {
    let now_ms = now_unix_ms().max(0) as u64;
    let mut id = Vec::with_capacity(8 + nonce.len());
    id.extend_from_slice(&now_ms.to_be_bytes());
    id.extend_from_slice(nonce);
    id
}

fn parse_sign_id_epoch_ms(sign_id: &[u8]) -> Result<u64, String> {
    if sign_id.len() < 12 || sign_id.len() > 128 {
        return Err("sign_id must be 12..=128 bytes ([epoch_ms_be: 8B || nonce])".to_string());
    }
    let epoch_ms = u64::from_be_bytes(sign_id[0..8].try_into().expect("8-byte prefix"));
    let now_ms = now_unix_ms().max(0) as u64;
    if epoch_ms > now_ms.saturating_add(MAX_SIGN_ID_FUTURE_SKEW_MS) {
        return Err("sign_id epoch is too far in the future".to_string());
    }
    if now_ms.saturating_sub(epoch_ms) > MAX_SIGN_ID_AGE_MS {
        return Err("sign_id epoch has expired (replay window closed)".to_string());
    }
    Ok(epoch_ms)
}

fn parse_tss_payload_and_slot(
    network_id: u32,
    purpose: &SignPurpose,
    payload: &SignPayload,
) -> Result<([u8; 32], Option<WatermarkSlot>), String> {
    let SignPayload::Canonical { encoding, bytes } = payload else {
        return Err(
            "TSS party refuses blind SignPayload::Digest; supply canonical raw payload".to_string(),
        );
    };
    if bytes.is_empty() {
        return Err("TSS canonical payload must not be empty".to_string());
    }
    let digest = Crypto::sha256(bytes);
    match purpose {
        SignPurpose::Consensus => {
            let phase = consensus_phase(encoding).ok_or_else(|| {
                format!("invalid consensus canonical encoding '{encoding}' for TSS watermark check")
            })?;
            if bytes.len() < CONSENSUS_POSITION_BYTES {
                return Err("consensus payload too short to decode height/view slot".to_string());
            }
            let block_height = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let view_number = bytes[4];
            Ok((
                digest,
                Some(WatermarkSlot::consensus(
                    network_id,
                    block_height,
                    view_number,
                    &phase,
                )),
            ))
        }
        SignPurpose::StateRoot => {
            let mut parts = encoding.split('/');
            if parts.next() != Some(STATE_ROOT_ENCODING_PREFIX)
                || parts.next() != Some("v1")
                || parts.next().is_some()
            {
                return Err(format!(
                    "invalid state-root canonical encoding '{encoding}' for TSS watermark check"
                ));
            }
            if bytes.len() < STATE_ROOT_POSITION_BYTES {
                return Err("state-root payload too short to decode root_index slot".to_string());
            }
            let root_index = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            Ok((
                digest,
                Some(WatermarkSlot::state_root(network_id, root_index)),
            ))
        }
        _ => Ok((digest, None)),
    }
}

/// Phase 1 request initiating one party's local DKLs23 signing session.
///
/// Carries the **canonical raw payload** (never a bare blind hash) so every
/// independent TSS party server parses its own [`WatermarkSlot`] and commits
/// locally to its durable [`DoubleSignGuard`] before entering phase 1.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TssPhase1Request {
    /// Epoch-prefixed unique session identifier (`[epoch_ms_be: 8B || nonce]`).
    pub sign_id: Vec<u8>,
    /// Co-signing party indices (excluding self).
    pub counterparties: Vec<u8>,
    /// Neo network magic identifier bound to the payload.
    pub network_id: u32,
    /// Protocol signing purpose enforced by the party server.
    pub purpose: SignPurpose,
    /// Raw canonical sign payload (`SignPayload::Digest` is unconditionally refused).
    pub payload: SignPayload,
}

/// Phase 1 response carrying pairwise messages addressed to each counterparty.
#[derive(Clone, Serialize, Deserialize)]
pub struct TssPhase1Response {
    /// Responding party index (`1..=n`).
    pub party_index: u8,
    /// Outbound P1->P2 messages routed by receiver index.
    pub outbound: Vec<TransmitPhase1to2>,
}

impl std::fmt::Debug for TssPhase1Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TssPhase1Response")
            .field("party_index", &self.party_index)
            .field("outbound_count", &self.outbound.len())
            .finish()
    }
}

/// Phase 2 request carrying all inbound P1->P2 messages addressed to this party.
#[derive(Clone, Serialize, Deserialize)]
pub struct TssPhase2Request {
    /// Unique session identifier.
    pub sign_id: Vec<u8>,
    /// Inbound P1->P2 messages for this party.
    pub inbound: Vec<TransmitPhase1to2>,
}

impl std::fmt::Debug for TssPhase2Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TssPhase2Request")
            .field("sign_id_len", &self.sign_id.len())
            .field("inbound_count", &self.inbound.len())
            .finish()
    }
}

/// Phase 2 response carrying pairwise P2->P3 messages.
#[derive(Clone, Serialize, Deserialize)]
pub struct TssPhase2Response {
    /// Responding party index (`1..=n`).
    pub party_index: u8,
    /// Outbound P2->P3 messages routed by receiver index.
    pub outbound: Vec<TransmitPhase2to3<NistP256>>,
}

impl std::fmt::Debug for TssPhase2Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TssPhase2Response")
            .field("party_index", &self.party_index)
            .field("outbound_count", &self.outbound.len())
            .finish()
    }
}

/// Phase 3 request carrying all inbound P2->P3 messages addressed to this party.
#[derive(Clone, Serialize, Deserialize)]
pub struct TssPhase3Request {
    /// Unique session identifier.
    pub sign_id: Vec<u8>,
    /// Inbound P2->P3 messages for this party.
    pub inbound: Vec<TransmitPhase2to3<NistP256>>,
}

impl std::fmt::Debug for TssPhase3Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TssPhase3Request")
            .field("sign_id_len", &self.sign_id.len())
            .field("inbound_count", &self.inbound.len())
            .finish()
    }
}

/// Phase 3 response carrying this party's `Broadcast3to4`.
#[derive(Clone, Serialize, Deserialize)]
pub struct TssPhase3Response {
    /// Responding party index (`1..=n`).
    pub party_index: u8,
    /// Broadcast message needed by every participating signer in phase 4.
    pub broadcast: Broadcast3to4<NistP256>,
}

impl std::fmt::Debug for TssPhase3Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TssPhase3Response")
            .field("party_index", &self.party_index)
            .finish_non_exhaustive()
    }
}

/// Phase 4 request carrying the complete quorum's `Broadcast3to4` set (including self).
#[derive(Clone, Serialize, Deserialize)]
pub struct TssPhase4Request {
    /// Unique session identifier.
    pub sign_id: Vec<u8>,
    /// All participating signers' phase-3 broadcasts.
    pub broadcasts: Vec<Broadcast3to4<NistP256>>,
    /// Whether to normalize `s` to the lower half of the curve order.
    pub normalize_low_s: bool,
}

impl std::fmt::Debug for TssPhase4Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TssPhase4Request")
            .field("sign_id_len", &self.sign_id.len())
            .field("broadcast_count", &self.broadcasts.len())
            .field("normalize_low_s", &self.normalize_low_s)
            .finish()
    }
}

/// Phase 4 response carrying the finalized 64-byte `(r || s)` ECDSA P-256 signature.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TssPhase4Response {
    /// Responding party index (`1..=n`).
    pub party_index: u8,
    /// Raw 64-byte `(r, s)` signature matching Neo N3 `CheckSig`.
    pub signature: Vec<u8>,
}

enum SessionCommand {
    Phase2 {
        inbound: Vec<TransmitPhase1to2>,
        reply: oneshot::Sender<Result<Vec<TransmitPhase2to3<NistP256>>, String>>,
    },
    Phase3 {
        inbound: Vec<TransmitPhase2to3<NistP256>>,
        reply: oneshot::Sender<Result<Broadcast3to4<NistP256>, String>>,
    },
    Phase4 {
        broadcasts: Vec<Broadcast3to4<NistP256>>,
        normalize_low_s: bool,
        reply: oneshot::Sender<Result<Vec<u8>, String>>,
    },
}

struct ActiveTssSession {
    sender: mpsc::Sender<SessionCommand>,
    owner_cn: Option<String>,
}

struct SessionsState {
    active: BTreeMap<Vec<u8>, ActiveTssSession>,
    /// Number of phase-1 requests currently reserving a slot across durable watermark I/O.
    reserved: usize,
    used_set: BTreeSet<Vec<u8>>,
    used_by_epoch: BTreeSet<(u64, Vec<u8>)>,
}

impl SessionsState {
    fn prune_expired(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(MAX_SIGN_ID_AGE_MS);
        while let Some(&(epoch_ms, _)) = self.used_by_epoch.first() {
            if epoch_ms < cutoff {
                if let Some((_, expired)) = self.used_by_epoch.pop_first() {
                    self.used_set.remove(&expired);
                }
            } else {
                break;
            }
        }
    }

    fn record_used(&mut self, epoch_ms: u64, sign_id: Vec<u8>) -> Result<(), String> {
        let now_ms = now_unix_ms().max(0) as u64;
        self.prune_expired(now_ms);
        if self.used_set.contains(&sign_id) || self.active.contains_key(&sign_id) {
            return Err("sign_id already used or active on this party".to_string());
        }
        if self.used_set.len() >= MAX_USED_SIGN_IDS {
            return Err(
                "TSS party replay cache saturated inside active epoch window (refusing eviction)"
                    .to_string(),
            );
        }
        self.used_by_epoch.insert((epoch_ms, sign_id.clone()));
        self.used_set.insert(sign_id);
        Ok(())
    }
    fn unrecord_used(&mut self, epoch_ms: u64, sign_id: &[u8]) {
        self.used_set.remove(sign_id);
        self.used_by_epoch.remove(&(epoch_ms, sign_id.to_vec()));
    }
}

/// Single-share remote TSS signing participant service.
///
/// Holds exactly one [`Party`] secret share, requires canonical raw payloads
/// (never blind hashes), records every consensus / state-root slot locally in
/// its durable [`DoubleSignGuard`], and enforces epoch-bounded single-use
/// `sign_id` replay protection.
pub struct TssPartyService {
    party: Arc<Party>,
    allowed_clients: BTreeSet<String>,
    allowed_purposes: BTreeSet<SignPurpose>,
    expected_network: Option<u32>,
    watermark: Arc<DoubleSignGuard>,
    sessions: Arc<Mutex<SessionsState>>,
}

impl std::fmt::Debug for TssPartyService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TssPartyService")
            .field("party_index", &self.party.party_index.as_u8())
            .field("threshold", &self.party.parameters.threshold)
            .field("share_count", &self.party.parameters.share_count)
            .field("allowed_purposes", &self.allowed_purposes)
            .field("expected_network", &self.expected_network)
            .field("active_sessions", &self.sessions.lock().active.len())
            .field("tracked_watermark_slots", &self.watermark.tracked_slots())
            .finish_non_exhaustive()
    }
}

impl TssPartyService {
    /// Creates a new participant service holding only `party`, admitting mTLS
    /// clients whose certificate CN appears in `allowed_clients`, and enforcing
    /// independent local anti-equivocation via `watermark`.
    #[must_use]
    pub fn new(
        party: Party,
        allowed_clients: BTreeSet<String>,
        watermark: Arc<DoubleSignGuard>,
    ) -> Self {
        let mut allowed_purposes = BTreeSet::new();
        allowed_purposes.insert(SignPurpose::Consensus);
        allowed_purposes.insert(SignPurpose::StateRoot);
        Self {
            party: Arc::new(party),
            allowed_clients,
            allowed_purposes,
            expected_network: None,
            watermark,
            sessions: Arc::new(Mutex::new(SessionsState {
                active: BTreeMap::new(),
                reserved: 0,
                used_set: BTreeSet::new(),
                used_by_epoch: BTreeSet::new(),
            })),
        }
    }

    /// Overrides the allowed [`SignPurpose`] set (defaults to `{Consensus, StateRoot}`).
    #[must_use]
    pub fn with_allowed_purposes(mut self, purposes: BTreeSet<SignPurpose>) -> Self {
        self.allowed_purposes = purposes;
        self
    }

    /// Pins the Neo network magic this TSS party is permitted to sign for.
    #[must_use]
    pub const fn with_expected_network(mut self, network_id: u32) -> Self {
        self.expected_network = Some(network_id);
        self
    }

    /// Returns this server's `1..=n` participant index.
    #[must_use]
    pub fn party_index(&self) -> u8 {
        self.party.party_index.as_u8()
    }

    /// Verifies mTLS client CN authorization for TSS ceremony endpoints.
    pub fn authorize(&self, identity: Option<&ClientIdentity>) -> Result<(), String> {
        let Some(id) = identity else {
            return Err("missing mTLS client certificate common name".to_string());
        };
        if !self.allowed_clients.contains(id.common_name()) {
            return Err(format!(
                "client '{}' is not authorized for TSS party {}",
                id.common_name(),
                self.party_index()
            ));
        }
        Ok(())
    }

    /// Starts a fresh isolated signing session for `req.sign_id` after verifying
    /// purpose/network policy, capacity/replay limits, the raw canonical payload,
    /// and the party-local [`DoubleSignGuard`].
    pub async fn phase1(&self, req: TssPhase1Request) -> Result<TssPhase1Response, String> {
        self.phase1_for_client(req, None).await
    }

    /// Client-bound variant of [`Self::phase1`] pinning phases 2–4 to `owner_cn`.
    pub async fn phase1_for_client(
        &self,
        req: TssPhase1Request,
        owner_cn: Option<String>,
    ) -> Result<TssPhase1Response, String> {
        if !self.allowed_purposes.contains(&req.purpose) {
            return Err(format!(
                "TSS party {} refused disallowed purpose {:?}",
                self.party_index(),
                req.purpose
            ));
        }
        if let Some(expected) = self.expected_network
            && req.network_id != expected
        {
            return Err(format!(
                "TSS party {} refused network magic mismatch (got {}, expected {})",
                self.party_index(),
                req.network_id,
                expected
            ));
        }
        let epoch_ms = parse_sign_id_epoch_ms(&req.sign_id)?;
        if req.counterparties.is_empty() {
            return Err("counterparties must not be empty".to_string());
        }
        let mut counterparties = Vec::with_capacity(req.counterparties.len());
        let mut seen_parties = BTreeSet::new();
        for idx in req.counterparties {
            let parsed = PartyIndex::new(idx)
                .map_err(|_| format!("invalid counterparty party index {idx}"))?;
            if idx > self.party.parameters.share_count {
                return Err(format!(
                    "counterparty party index {idx} exceeds share count {}",
                    self.party.parameters.share_count
                ));
            }
            if parsed == self.party.party_index {
                return Err("counterparties must not contain self".to_string());
            }
            if !seen_parties.insert(idx) {
                return Err(format!("duplicate counterparty party index {idx}"));
            }
            counterparties.push(parsed);
        }
        if counterparties.len().saturating_add(1) != usize::from(self.party.parameters.threshold) {
            return Err(format!(
                "expected {} counterparties for threshold {}, got {}",
                self.party.parameters.threshold.saturating_sub(1),
                self.party.parameters.threshold,
                counterparties.len()
            ));
        }

        let (message_hash, watermark_slot) =
            parse_tss_payload_and_slot(req.network_id, &req.purpose, &req.payload)?;

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(4);
        let (init_tx, init_rx) = oneshot::channel::<Result<Vec<TransmitPhase1to2>, String>>();
        // Reserve capacity and `sign_id` replay slot BEFORE mutating the durable
        // watermark so concurrent requests cannot overshoot `MAX_TSS_SESSIONS`
        // across disk `fsync` or advance the watermark when over-capacity.
        {
            let mut state = self.sessions.lock();
            if state.active.len().saturating_add(state.reserved) >= MAX_TSS_SESSIONS {
                return Err("TSS party session capacity exceeded".to_string());
            }
            state.record_used(epoch_ms, req.sign_id.clone())?;
            state.reserved = state.reserved.saturating_add(1);
        }

        // Enforce durable local anti-equivocation on every party machine before
        // allocating a DKLs23 session (blocks compromised-coordinator double-signing).
        if let Some(slot) = watermark_slot
            && let Err(err) = self.watermark.check_and_record(slot, message_hash)
        {
            let mut state = self.sessions.lock();
            state.reserved = state.reserved.saturating_sub(1);
            state.unrecord_used(epoch_ms, &req.sign_id);
            return Err(err.to_string());
        }

        {
            let mut state = self.sessions.lock();
            state.reserved = state.reserved.saturating_sub(1);
            state.active.insert(
                req.sign_id.clone(),
                ActiveTssSession {
                    sender: cmd_tx,
                    owner_cn,
                },
            );
        }

        let party = Arc::clone(&self.party);
        let sessions_ref = Arc::clone(&self.sessions);
        let sign_id = req.sign_id.clone();

        tokio::spawn(async move {
            let data = SignData {
                sign_id: sign_id.clone(),
                counterparties,
                message_hash,
            };
            let (mut session, outbound) = match SignSession::<NistP256>::new(&party, data) {
                Ok(pair) => pair,
                Err(abort) => {
                    sessions_ref.lock().active.remove(&sign_id);
                    let _ = init_tx.send(Err(TssError::from(abort).to_string()));
                    return;
                }
            };
            let _ = init_tx.send(Ok(outbound));

            // Phase 2
            let Ok(Some(SessionCommand::Phase2 { inbound, reply })) =
                tokio::time::timeout(TSS_SESSION_TIMEOUT, cmd_rx.recv()).await
            else {
                sessions_ref.lock().active.remove(&sign_id);
                return;
            };
            let out2 = match session.phase2(&inbound) {
                Ok(msgs) => msgs,
                Err(abort) => {
                    sessions_ref.lock().active.remove(&sign_id);
                    let _ = reply.send(Err(TssError::from(abort).to_string()));
                    return;
                }
            };
            let _ = reply.send(Ok(out2));

            // Phase 3
            let Ok(Some(SessionCommand::Phase3 { inbound, reply })) =
                tokio::time::timeout(TSS_SESSION_TIMEOUT, cmd_rx.recv()).await
            else {
                sessions_ref.lock().active.remove(&sign_id);
                return;
            };
            let broadcast = match session.phase3(&inbound) {
                Ok(b) => b,
                Err(abort) => {
                    sessions_ref.lock().active.remove(&sign_id);
                    let _ = reply.send(Err(TssError::from(abort).to_string()));
                    return;
                }
            };
            let _ = reply.send(Ok(broadcast));

            // Phase 4
            let Ok(Some(SessionCommand::Phase4 {
                broadcasts,
                normalize_low_s,
                reply,
            })) = tokio::time::timeout(TSS_SESSION_TIMEOUT, cmd_rx.recv()).await
            else {
                sessions_ref.lock().active.remove(&sign_id);
                return;
            };
            sessions_ref.lock().active.remove(&sign_id);
            match session.phase4(&broadcasts, normalize_low_s) {
                Ok(sig) => {
                    let _ = reply.send(Ok(sig.to_bytes().to_vec()));
                }
                Err(abort) => {
                    let _ = reply.send(Err(TssError::from(abort).to_string()));
                }
            }
        });

        let outbound = init_rx
            .await
            .map_err(|_| "TSS session task terminated during phase 1".to_string())??;
        Ok(TssPhase1Response {
            party_index: self.party_index(),
            outbound,
        })
    }

    fn session_sender(
        &self,
        sign_id: &[u8],
        caller_cn: Option<&str>,
    ) -> Result<mpsc::Sender<SessionCommand>, String> {
        let guard = self.sessions.lock();
        let session = guard
            .active
            .get(sign_id)
            .ok_or_else(|| "unknown, expired, or completed TSS sign_id".to_string())?;
        if let Some(expected_cn) = session.owner_cn.as_deref()
            && caller_cn != Some(expected_cn)
        {
            return Err("TSS session belongs to a different mTLS client identity".to_string());
        }
        Ok(session.sender.clone())
    }

    /// Advances `req.sign_id` through phase 2.
    pub async fn phase2(&self, req: TssPhase2Request) -> Result<TssPhase2Response, String> {
        self.phase2_for_client(req, None).await
    }

    /// Client-bound variant of [`Self::phase2`].
    pub async fn phase2_for_client(
        &self,
        req: TssPhase2Request,
        caller_cn: Option<&str>,
    ) -> Result<TssPhase2Response, String> {
        let sender = self.session_sender(&req.sign_id, caller_cn)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        sender
            .send(SessionCommand::Phase2 {
                inbound: req.inbound,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "TSS session closed before phase 2".to_string())?;
        let outbound = reply_rx
            .await
            .map_err(|_| "TSS session aborted during phase 2".to_string())??;
        Ok(TssPhase2Response {
            party_index: self.party_index(),
            outbound,
        })
    }

    /// Advances `req.sign_id` through phase 3.
    pub async fn phase3(&self, req: TssPhase3Request) -> Result<TssPhase3Response, String> {
        self.phase3_for_client(req, None).await
    }

    /// Client-bound variant of [`Self::phase3`].
    pub async fn phase3_for_client(
        &self,
        req: TssPhase3Request,
        caller_cn: Option<&str>,
    ) -> Result<TssPhase3Response, String> {
        let sender = self.session_sender(&req.sign_id, caller_cn)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        sender
            .send(SessionCommand::Phase3 {
                inbound: req.inbound,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "TSS session closed before phase 3".to_string())?;
        let broadcast = reply_rx
            .await
            .map_err(|_| "TSS session aborted during phase 3".to_string())??;
        Ok(TssPhase3Response {
            party_index: self.party_index(),
            broadcast,
        })
    }

    /// Finalizes `req.sign_id` through phase 4 and consumes the session.
    pub async fn phase4(&self, req: TssPhase4Request) -> Result<TssPhase4Response, String> {
        self.phase4_for_client(req, None).await
    }

    /// Client-bound variant of [`Self::phase4`].
    pub async fn phase4_for_client(
        &self,
        req: TssPhase4Request,
        caller_cn: Option<&str>,
    ) -> Result<TssPhase4Response, String> {
        let sender = self.session_sender(&req.sign_id, caller_cn)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        sender
            .send(SessionCommand::Phase4 {
                broadcasts: req.broadcasts,
                normalize_low_s: req.normalize_low_s,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "TSS session closed before phase 4".to_string())?;
        let signature = reply_rx
            .await
            .map_err(|_| "TSS session aborted during phase 4".to_string())??;
        Ok(TssPhase4Response {
            party_index: self.party_index(),
            signature,
        })
    }
}

/// Handle to a running mTLS single-share TSS party server.
#[derive(Debug)]
pub struct TssPartyServerHandle {
    local_addr: SocketAddr,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl TssPartyServerHandle {
    /// Bound socket address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Gracefully stops the listener task.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.handle.await;
    }
}

/// Starts a dedicated mTLS HTTPS server exposing `/v1/tss/sign/phase{1,2,3,4}`
/// for exactly one [`Party`] secret share.
pub async fn spawn_tss_party_server_mtls(
    bind_addr: SocketAddr,
    tls_paths: &TlsPaths,
    service: Arc<TssPartyService>,
) -> Result<TssPartyServerHandle> {
    let tls = build_tls_server_config(tls_paths)?;
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind TSS party listener on {bind_addr}"))?;
    let local_addr = listener.local_addr()?;
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let tls_acceptor = TlsAcceptor::from(Arc::new(tls));
    let connections = Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_CONNECTIONS));

    let handle = tokio::spawn(async move {
        loop {
            let permit = tokio::select! {
                _ = shutdown_rx.changed() => break,
                permit = Arc::clone(&connections).acquire_owned() => match permit {
                    Ok(p) => p,
                    Err(_) => break,
                },
            };
            let accepted = tokio::select! {
                _ = shutdown_rx.changed() => break,
                accepted = listener.accept() => accepted,
            };
            let (socket, peer) = match accepted {
                Ok(pair) => pair,
                Err(error) => {
                    warn!("TSS party accept failed: {error}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let acceptor = tls_acceptor.clone();
            let service = Arc::clone(&service);
            tokio::spawn(async move {
                let _permit = permit;
                let Ok(Ok(tls_stream)) =
                    tokio::time::timeout(DEFAULT_TLS_HANDSHAKE_TIMEOUT, acceptor.accept(socket))
                        .await
                else {
                    return;
                };
                let identity = peer_identity(&tls_stream);
                debug!(?peer, "accepted mTLS TSS connection");
                let mut http = hyper::server::conn::http1::Builder::new();
                http.timer(hyper_util::rt::TokioTimer::new());
                http.header_read_timeout(DEFAULT_REQUEST_READ_TIMEOUT);
                let handler = service_fn(move |req| {
                    let svc = Arc::clone(&service);
                    let id = identity.clone();
                    async move { Ok::<_, !>(route_tss_request(svc, id, req).await) }
                });
                let _ = http
                    .serve_connection(TokioIo::new(tls_stream), handler)
                    .await;
            });
        }
    });

    Ok(TssPartyServerHandle {
        local_addr,
        shutdown_tx,
        handle,
    })
}

/// Routes one authenticated mTLS HTTP request to `/v1/tss/sign/phase{1,2,3,4}`.
pub async fn route_tss_request(
    service: Arc<TssPartyService>,
    identity: Option<ClientIdentity>,
    request: Request<hyper::body::Incoming>,
) -> Response<Reply> {
    if request.method() != Method::POST {
        return error_response(StatusCode::METHOD_NOT_ALLOWED, "only POST is supported");
    }
    if let Err(err) = service.authorize(identity.as_ref()) {
        return forbidden(err);
    }
    let path = request.uri().path().to_string();
    let body = match read_body(request).await {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };
    let caller_cn = identity
        .as_ref()
        .map(super::identity::ClientIdentity::common_name);
    match path.as_str() {
        "/v1/tss/sign/phase1" => match serde_json::from_slice::<TssPhase1Request>(&body) {
            Ok(req) => match service
                .phase1_for_client(req, caller_cn.map(str::to_string))
                .await
            {
                Ok(resp) => json_response(StatusCode::OK, &resp),
                Err(msg) => error_response(StatusCode::BAD_REQUEST, msg),
            },
            Err(e) => error_response(StatusCode::BAD_REQUEST, format!("invalid phase1 body: {e}")),
        },
        "/v1/tss/sign/phase2" => match serde_json::from_slice::<TssPhase2Request>(&body) {
            Ok(req) => match service.phase2_for_client(req, caller_cn).await {
                Ok(resp) => json_response(StatusCode::OK, &resp),
                Err(msg) => error_response(StatusCode::BAD_REQUEST, msg),
            },
            Err(e) => error_response(StatusCode::BAD_REQUEST, format!("invalid phase2 body: {e}")),
        },
        "/v1/tss/sign/phase3" => match serde_json::from_slice::<TssPhase3Request>(&body) {
            Ok(req) => match service.phase3_for_client(req, caller_cn).await {
                Ok(resp) => json_response(StatusCode::OK, &resp),
                Err(msg) => error_response(StatusCode::BAD_REQUEST, msg),
            },
            Err(e) => error_response(StatusCode::BAD_REQUEST, format!("invalid phase3 body: {e}")),
        },
        "/v1/tss/sign/phase4" => match serde_json::from_slice::<TssPhase4Request>(&body) {
            Ok(req) => match service.phase4_for_client(req, caller_cn).await {
                Ok(resp) => json_response(StatusCode::OK, &resp),
                Err(msg) => error_response(StatusCode::BAD_REQUEST, msg),
            },
            Err(e) => error_response(StatusCode::BAD_REQUEST, format!("invalid phase4 body: {e}")),
        },
        _ => error_response(StatusCode::NOT_FOUND, format!("unknown TSS path '{path}'")),
    }
}

/// Coordinates a remote `t-of-n` threshold signature across independent mTLS
/// party URLs without ever accessing any secret share.
#[cfg(feature = "remote")]
pub async fn coordinate_remote_tss_sign(
    client: &reqwest::Client,
    party_endpoints: &[(u8, String)],
    sign_id: &[u8],
    network_id: u32,
    purpose: SignPurpose,
    payload: SignPayload,
    normalize_low_s: bool,
) -> Result<[u8; 64]> {
    if party_endpoints.is_empty() {
        bail!("no TSS party endpoints supplied");
    }
    let mut url_by_idx: BTreeMap<u8, &str> = BTreeMap::new();
    for (idx, url) in party_endpoints {
        if url_by_idx.insert(*idx, url.as_str()).is_some() {
            bail!("duplicate TSS party index {idx}");
        }
    }

    async fn post_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
        client: &reqwest::Client,
        base_url: &str,
        path: &str,
        req: &Req,
    ) -> Result<Resp> {
        let url = format!("{}{path}", base_url.trim_end_matches('/'));
        let resp = client
            .post(&url)
            .json(req)
            .send()
            .await
            .with_context(|| format!("TSS POST {url} failed"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("TSS POST {url} returned HTTP {status}: {text}");
        }
        resp.json::<Resp>()
            .await
            .with_context(|| format!("invalid JSON from TSS POST {url}"))
    }

    // Phase 1
    let mut p1_in: BTreeMap<u8, Vec<TransmitPhase1to2>> = BTreeMap::new();
    for &(idx, ref url) in party_endpoints {
        let counterparties: Vec<u8> = party_endpoints
            .iter()
            .filter(|(other, _)| *other != idx)
            .map(|(other, _)| *other)
            .collect();
        let req = TssPhase1Request {
            sign_id: sign_id.to_vec(),
            counterparties,
            network_id,
            purpose: purpose.clone(),
            payload: payload.clone(),
        };
        let resp: TssPhase1Response = post_json(client, url, "/v1/tss/sign/phase1", &req).await?;
        for msg in resp.outbound {
            p1_in
                .entry(msg.parties.receiver.as_u8())
                .or_default()
                .push(msg);
        }
    }

    // Phase 2
    let mut p2_in: BTreeMap<u8, Vec<TransmitPhase2to3<NistP256>>> = BTreeMap::new();
    for &(idx, ref url) in party_endpoints {
        let req = TssPhase2Request {
            sign_id: sign_id.to_vec(),
            inbound: p1_in.remove(&idx).unwrap_or_default(),
        };
        let resp: TssPhase2Response = post_json(client, url, "/v1/tss/sign/phase2", &req).await?;
        for msg in resp.outbound {
            p2_in
                .entry(msg.parties.receiver.as_u8())
                .or_default()
                .push(msg);
        }
    }

    // Phase 3
    let mut broadcasts = Vec::with_capacity(party_endpoints.len());
    for &(idx, ref url) in party_endpoints {
        let req = TssPhase3Request {
            sign_id: sign_id.to_vec(),
            inbound: p2_in.remove(&idx).unwrap_or_default(),
        };
        let resp: TssPhase3Response = post_json(client, url, "/v1/tss/sign/phase3", &req).await?;
        broadcasts.push(resp.broadcast);
    }

    // Phase 4: require identical 64-byte `(r, s)` across all participating parties.
    let mut final_sig: Option<[u8; 64]> = None;
    for &(_idx, ref url) in party_endpoints {
        let req = TssPhase4Request {
            sign_id: sign_id.to_vec(),
            broadcasts: broadcasts.clone(),
            normalize_low_s,
        };
        let resp: TssPhase4Response = post_json(client, url, "/v1/tss/sign/phase4", &req).await?;
        let sig: [u8; 64] = resp
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("TSS party returned invalid signature length"))?;
        if let Some(prev) = final_sig {
            if prev != sig {
                bail!("TSS parties diverged on final threshold signature");
            }
        } else {
            final_sig = Some(sig);
        }
    }

    final_sig.ok_or_else(|| anyhow::anyhow!("no TSS signature produced"))
}

#[cfg(all(test, feature = "remote"))]
mod tests {
    use super::*;
    use neo_cryptography::{Crypto, Secp256r1Crypto};
    use rcgen::{
        BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType, IsCa,
    };

    fn write_test_mtls_materials(
        dir: &std::path::Path,
        client_cn: &str,
    ) -> (TlsPaths, Vec<u8>, Vec<u8>) {
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let mut ca_dn = DistinguishedName::new();
        ca_dn.push(DnType::CommonName, "neo-tss-test-ca");
        ca_params.distinguished_name = ca_dn;
        let ca_cert = Certificate::from_params(ca_params).expect("ca");
        let ca_pem = ca_cert.serialize_pem().expect("ca pem");

        let mut srv_params =
            CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()]);
        let mut srv_dn = DistinguishedName::new();
        srv_dn.push(DnType::CommonName, "neo-tss-party");
        srv_params.distinguished_name = srv_dn;
        let srv_cert = Certificate::from_params(srv_params).expect("srv");
        let srv_pem = srv_cert
            .serialize_pem_with_signer(&ca_cert)
            .expect("srv pem");
        let srv_key_pem = srv_cert.serialize_private_key_pem();

        let mut cli_params = CertificateParams::default();
        let mut cli_dn = DistinguishedName::new();
        cli_dn.push(DnType::CommonName, client_cn);
        cli_params.distinguished_name = cli_dn;
        let cli_cert = Certificate::from_params(cli_params).expect("cli");
        let cli_pem = cli_cert
            .serialize_pem_with_signer(&ca_cert)
            .expect("cli pem");
        let cli_key_pem = cli_cert.serialize_private_key_pem();

        let ca_path = dir.join("ca.pem");
        let srv_cert_path = dir.join("server.pem");
        let srv_key_path = dir.join("server.key");
        std::fs::write(&ca_path, ca_pem.as_bytes()).unwrap();
        std::fs::write(&srv_cert_path, srv_pem.as_bytes()).unwrap();
        std::fs::write(&srv_key_path, srv_key_pem.as_bytes()).unwrap();

        let mut cli_bundle = cli_pem.into_bytes();
        cli_bundle.push(b'\n');
        cli_bundle.extend_from_slice(cli_key_pem.as_bytes());
        (
            TlsPaths {
                ca_certificate_path: ca_path,
                server_certificate_path: srv_cert_path,
                server_private_key_path: srv_key_path,
            },
            ca_pem.into_bytes(),
            cli_bundle,
        )
    }

    #[tokio::test]
    async fn remote_mtls_two_of_three_tss_parties_sign_and_verify() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tls_paths, ca_pem, cli_bundle) =
            write_test_mtls_materials(dir.path(), "neo-tss-coordinator");

        let dkg = crate::tss::run_local_dkg(2, 3, b"neo-rs-mtls-tss-dkg").expect("2-of-3 DKG");
        let mut parties = dkg.parties.into_iter();
        let p1 = parties.next().unwrap();
        let _p2 = parties.next().unwrap();
        let p3 = parties.next().unwrap();
        let p1_idx = p1.party_index.as_u8();
        let p3_idx = p3.party_index.as_u8();

        let mut allowed = BTreeSet::new();
        allowed.insert("neo-tss-coordinator".to_string());

        let wm1 =
            Arc::new(DoubleSignGuard::open(&dir.path().join("p1.watermark.jsonl")).expect("p1 wm"));
        let wm3 =
            Arc::new(DoubleSignGuard::open(&dir.path().join("p3.watermark.jsonl")).expect("p3 wm"));
        let svc1 = Arc::new(TssPartyService::new(p1, allowed.clone(), wm1));
        let svc3 = Arc::new(TssPartyService::new(p3, allowed, wm3));
        let h1 = spawn_tss_party_server_mtls("127.0.0.1:0".parse().unwrap(), &tls_paths, svc1)
            .await
            .expect("spawn party 1");
        let h3 = spawn_tss_party_server_mtls("127.0.0.1:0".parse().unwrap(), &tls_paths, svc3)
            .await
            .expect("spawn party 3");

        let ca_cert = reqwest::Certificate::from_pem(&ca_pem).expect("ca cert");
        let identity = reqwest::Identity::from_pem(&cli_bundle).expect("client identity");
        let client = reqwest::Client::builder()
            .no_proxy()
            .use_rustls_tls()
            .add_root_certificate(ca_cert)
            .identity(identity)
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest mtls client");

        // Canonical consensus payload: [height_be=100u32, view=0u8, body...]
        let mut msg1 = vec![0, 0, 0, 100, 0];
        msg1.extend_from_slice(b"neo-rs distributed mTLS MPC-TSS commit block 100");
        let payload1 = SignPayload::Canonical {
            encoding: "neo-consensus/v1/commit".to_string(),
            bytes: msg1.clone(),
        };
        let sign_id1 = make_tss_sign_id(b"ceremony-1");
        let endpoints = vec![
            (
                p1_idx,
                format!("https://127.0.0.1:{}", h1.local_addr().port()),
            ),
            (
                p3_idx,
                format!("https://127.0.0.1:{}", h3.local_addr().port()),
            ),
        ];
        let net = 860_833_102u32;
        let sig = coordinate_remote_tss_sign(
            &client,
            &endpoints,
            &sign_id1,
            net,
            SignPurpose::Consensus,
            payload1.clone(),
            true,
        )
        .await
        .expect("distributed mTLS threshold sign");

        assert!(Secp256r1Crypto::verify(&msg1, &sig, &dkg.compressed_pubkey).expect("verify sig"));

        // Replaying the same `sign_id` MUST fail closed.
        assert!(
            coordinate_remote_tss_sign(
                &client,
                &endpoints,
                &sign_id1,
                net,
                SignPurpose::Consensus,
                payload1,
                true,
            )
            .await
            .is_err()
        );

        // RemoteTssSigningProvider with all 3 endpoints configured for a 2-of-3 quorum
        // selects a 2-party subset and falls back past an unreachable party.
        use crate::signing::{
            AuthenticatedContext, DefaultSignerService, IdempotencyInfo, InMemorySigningStore,
            KeyRef, PolicyLimits, ProtocolContext, SIGNING_SCHEMA_VERSION, SecurityLevel,
            SignRequest, SignerService, SigningKeyBinding, SigningKeyResolver, SigningPolicy,
        };
        use crate::tss_provider::{RemoteTssProviderConfig, RemoteTssSigningProvider};

        let dead_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let key_ref = KeyRef::new("tss", "group-1", 1);
        let cfg = |party_endpoints: Vec<(u8, String)>| RemoteTssProviderConfig {
            key_ref: key_ref.clone(),
            network: net,
            threshold: 2,
            share_count: 3,
            compressed_public_key: dkg.compressed_pubkey,
            purposes: BTreeSet::from([SignPurpose::Consensus]),
            canonical_encodings: BTreeSet::from(["neo-consensus/v1/commit".to_string()]),
            party_endpoints,
            normalize_low_s: true,
        };
        assert!(
            RemoteTssSigningProvider::new(
                cfg(vec![
                    (1, format!("https://127.0.0.1:{dead_port}")),
                    (1, format!("https://127.0.0.1:{}", h1.local_addr().port())),
                ]),
                client.clone(),
            )
            .is_err()
        );
        assert!(
            RemoteTssSigningProvider::new(
                cfg(vec![
                    (0, format!("https://127.0.0.1:{dead_port}")),
                    (4, format!("https://127.0.0.1:{}", h1.local_addr().port())),
                ]),
                client.clone(),
            )
            .is_err()
        );
        let provider = Arc::new(
            RemoteTssSigningProvider::new(
                cfg(vec![
                    (
                        p1_idx,
                        format!("https://127.0.0.1:{}", h1.local_addr().port()),
                    ),
                    (2, format!("https://127.0.0.1:{dead_port}")),
                    (
                        p3_idx,
                        format!("https://127.0.0.1:{}", h3.local_addr().port()),
                    ),
                ]),
                client.clone(),
            )
            .expect("2-of-3 provider"),
        );
        let key_resolver = SigningKeyResolver::new([SigningKeyBinding {
            account: "consensus-a".to_string(),
            purpose: SignPurpose::Consensus,
            key_ref: key_ref.clone(),
            public_key: dkg.compressed_pubkey.to_vec(),
        }])
        .expect("resolver");
        let mut policy = SigningPolicy {
            version: "tss-v1".to_string(),
            key_resolver,
            limits: PolicyLimits {
                max_fee_units: 100,
                quota_limit_units: 10,
                quota_window_ms: 60_000,
            },
            ..SigningPolicy::default()
        };
        policy.principals.allow.insert("caller".to_string());
        policy.tenants.allow.insert("tenant".to_string());
        policy.keys.allow.insert(key_ref.selector());
        policy.networks.allow.insert(net);
        policy.purposes.allow.insert(SignPurpose::Consensus);
        policy.security_levels.allow.insert(SecurityLevel::Software);
        policy.accounts.allow.insert("consensus-a".to_string());
        policy.targets.allow.insert("block-101".to_string());
        policy
            .authorizations
            .allow
            .insert(SigningPolicy::authorization_selector(
                "caller",
                "tenant",
                &key_ref,
                net,
                &SignPurpose::Consensus,
                "sign:consensus",
            ));
        let svc = DefaultSignerService::new(
            provider,
            Arc::new(InMemorySigningStore::default()),
            Arc::new(policy),
        );
        let mut msg2 = vec![0, 0, 0, 101, 0];
        msg2.extend_from_slice(b"neo-rs remote provider 2-of-3 fallback commit 101");
        let now_ms = chrono::Utc::now().timestamp_millis();
        let req = SignRequest {
            schema_version: SIGNING_SCHEMA_VERSION,
            request_id: "tss-req-101".to_string(),
            network: net,
            purpose: SignPurpose::Consensus,
            key_ref,
            payload: SignPayload::Canonical {
                encoding: "neo-consensus/v1/commit".to_string(),
                bytes: msg2.clone(),
            },
            protocol_context: ProtocolContext {
                schema_version: SIGNING_SCHEMA_VERSION,
                protocol: "neo-consensus".to_string(),
                protocol_version: "1".to_string(),
                fields: BTreeMap::new(),
            },
            policy_version: "tss-v1".to_string(),
            deadline_unix_ms: now_ms + 30_000,
            idempotency: IdempotencyInfo {
                schema_version: SIGNING_SCHEMA_VERSION,
                key: "tss-idem-101".to_string(),
                replay_nonce: "tss-nonce-101".to_string(),
            },
            fee_units: 0,
            quota_units: 1,
            account: Some("consensus-a".to_string()),
            targets: BTreeSet::from(["block-101".to_string()]),
        };
        let ctx = AuthenticatedContext {
            schema_version: SIGNING_SCHEMA_VERSION,
            principal: "caller".to_string(),
            tenant: "tenant".to_string(),
            authentication_method: "mtls".to_string(),
            scopes: BTreeSet::from(["sign:consensus".to_string()]),
            claims: BTreeMap::new(),
        };
        let resp = svc
            .sign(req, ctx)
            .await
            .expect("2-of-3 provider signs via fallback quorum");
        let sig64: [u8; 64] = resp
            .signature
            .as_slice()
            .try_into()
            .expect("64-byte signature");
        assert!(
            Secp256r1Crypto::verify(&msg2, &sig64, &dkg.compressed_pubkey)
                .expect("verify provider sig")
        );

        // Equivocating on the same (network, height=100, view=0, commit) with a fresh
        // sign_id MUST fail closed at every party's local DoubleSignGuard.
        let mut conflicting_msg = vec![0, 0, 0, 100, 0];
        conflicting_msg.extend_from_slice(b"evil-forked-commit-block-100");
        let conflicting_payload = SignPayload::Canonical {
            encoding: "neo-consensus/v1/commit".to_string(),
            bytes: conflicting_msg,
        };
        let sign_id2 = make_tss_sign_id(b"ceremony-2");
        assert!(
            coordinate_remote_tss_sign(
                &client,
                &endpoints,
                &sign_id2,
                net,
                SignPurpose::Consensus,
                conflicting_payload,
                true,
            )
            .await
            .is_err()
        );

        // Blind SignPayload::Digest MUST be rejected unconditionally.
        let sign_id3 = make_tss_sign_id(b"ceremony-3");
        let blind = SignPayload::Digest {
            algorithm: crate::signing::DigestAlgorithm::Sha256,
            digest: Crypto::sha256(&msg1),
        };
        assert!(
            coordinate_remote_tss_sign(
                &client,
                &endpoints,
                &sign_id3,
                net,
                SignPurpose::Consensus,
                blind,
                true,
            )
            .await
            .is_err()
        );

        // Expired-epoch sign_id MUST be rejected even though it was never used.
        let mut expired_id = 1_000_000_000_000u64.to_be_bytes().to_vec();
        expired_id.extend_from_slice(b"old-nonce");
        let mut msg2 = vec![0, 0, 0, 101, 0];
        msg2.extend_from_slice(b"commit-101");
        assert!(
            coordinate_remote_tss_sign(
                &client,
                &endpoints,
                &expired_id,
                net,
                SignPurpose::Consensus,
                SignPayload::Canonical {
                    encoding: "neo-consensus/v1/commit".to_string(),
                    bytes: msg2,
                },
                true,
            )
            .await
            .is_err()
        );

        h1.shutdown().await;
        h3.shutdown().await;
    }

    #[tokio::test]
    async fn tss_party_rejects_transaction_purpose_wrong_network_and_mismatched_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wm =
            Arc::new(DoubleSignGuard::open(&dir.path().join("wm.jsonl")).expect("open watermark"));
        let dkg = crate::tss::run_local_dkg(2, 3, b"neo-rs-tss-sec-test").expect("keygen");
        let svc = TssPartyService::new(
            dkg.parties[0].clone(),
            BTreeSet::from(["alice".to_string(), "mallory".to_string()]),
            Arc::clone(&wm),
        )
        .with_expected_network(860_833_102);

        let sign_id = make_tss_sign_id(b"sec-test-1");
        let tx_req = TssPhase1Request {
            sign_id: sign_id.clone(),
            counterparties: vec![2],
            network_id: 860_833_102,
            purpose: SignPurpose::Transaction,
            payload: SignPayload::Canonical {
                encoding: "neo-n3-sign-data-v1".to_string(),
                bytes: vec![1, 2, 3, 4],
            },
        };
        assert!(
            svc.phase1_for_client(tx_req, Some("alice".to_string()))
                .await
                .is_err(),
            "Transaction purpose must be denied by default"
        );

        let mut consensus_bytes = vec![0, 0, 0, 50, 0];
        consensus_bytes.extend_from_slice(b"prepare-50");
        let wrong_net = TssPhase1Request {
            sign_id: sign_id.clone(),
            counterparties: vec![2],
            network_id: 999,
            purpose: SignPurpose::Consensus,
            payload: SignPayload::Canonical {
                encoding: "neo-consensus/v1/commit".to_string(),
                bytes: consensus_bytes.clone(),
            },
        };
        assert!(
            svc.phase1_for_client(wrong_net, Some("alice".to_string()))
                .await
                .is_err(),
            "wrong network must be rejected"
        );
        assert_eq!(
            wm.tracked_slots(),
            0,
            "denied calls must not touch watermark"
        );

        // Start valid session owned by "alice".
        let ok_req = TssPhase1Request {
            sign_id: sign_id.clone(),
            counterparties: vec![2],
            network_id: 860_833_102,
            purpose: SignPurpose::Consensus,
            payload: SignPayload::Canonical {
                encoding: "neo-consensus/v1/commit".to_string(),
                bytes: consensus_bytes,
            },
        };
        svc.phase1_for_client(ok_req, Some("alice".to_string()))
            .await
            .expect("alice phase1 succeeds");

        // "mallory" must be rejected on phase2 of alice's session.
        let hijack = TssPhase2Request {
            sign_id,
            inbound: Vec::new(),
        };
        assert!(
            svc.phase2_for_client(hijack, Some("mallory"))
                .await
                .is_err(),
            "mismatched mTLS owner CN must be rejected"
        );
    }

    #[test]
    fn test_replay_pruning_not_blocked_by_future_skew() {
        let now_ms = now_unix_ms().max(0) as u64;
        let future_epoch = now_ms.saturating_add(30_000);
        let expired_epoch = now_ms.saturating_sub(MAX_SIGN_ID_AGE_MS + 1_000);
        let mut future_id = future_epoch.to_be_bytes().to_vec();
        future_id.extend_from_slice(&[1, 2, 3, 4]);
        let mut expired_id = expired_epoch.to_be_bytes().to_vec();
        expired_id.extend_from_slice(&[5, 6, 7, 8]);
        let mut state = SessionsState {
            active: BTreeMap::new(),
            reserved: 0,
            used_set: BTreeSet::new(),
            used_by_epoch: BTreeSet::new(),
        };
        state.used_set.insert(future_id.clone());
        state
            .used_by_epoch
            .insert((future_epoch, future_id.clone()));
        state.used_set.insert(expired_id.clone());
        state
            .used_by_epoch
            .insert((expired_epoch, expired_id.clone()));
        state.prune_expired(now_ms);
        assert!(state.used_set.contains(&future_id));
        assert!(!state.used_set.contains(&expired_id));
    }

    #[tokio::test]
    async fn test_invalid_counterparties_do_not_burn_watermark() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dkg = crate::tss::run_local_dkg(2, 3, b"neo-rs-tss-cp-check").expect("2-of-3 DKG");
        let p1 = dkg.parties.into_iter().next().unwrap();
        let wm = Arc::new(DoubleSignGuard::open(&dir.path().join("wm.jsonl")).expect("wm"));
        let svc = TssPartyService::new(p1, BTreeSet::new(), Arc::clone(&wm));
        let mut msg = vec![0, 0, 0, 50, 0];
        msg.extend_from_slice(b"counterparty check");
        for bad in [vec![2, 2], vec![9], vec![2, 3]] {
            let req = TssPhase1Request {
                sign_id: make_tss_sign_id(b"bad-cp"),
                counterparties: bad,
                network_id: 860_833_102,
                purpose: SignPurpose::Consensus,
                payload: SignPayload::Canonical {
                    encoding: "neo-consensus/v1/commit".to_string(),
                    bytes: msg.clone(),
                },
            };
            assert!(svc.phase1(req).await.is_err());
        }
        assert_eq!(wm.tracked_slots(), 0);
    }
}
