//! Shared data model: server configuration, injectable sources, and the
//! JSON-shaped reports the console API serves.
//!
//! The crate is deliberately node-agnostic: every node-specific value is
//! injected by the embedder (neo-node) through [`AdminSources`], so the
//! console never links against node internals in the wrong direction.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;
use zeroize::Zeroizing;

// Re-exported for the action type below so embedders need no direct serde_json import.
pub use serde_json::Value as JsonValue;

/// How old the dynamic snapshot may be before the API reports it stale.
pub const SNAPSHOT_STALE_AFTER_SECS: u64 = 10;

/// Configuration for one console instance.
#[derive(Clone)]
pub struct AdminServerConfig {
    /// Address to bind. Loopback by default; non-loopback binds require a token.
    pub bind: std::net::IpAddr,
    /// Port to bind. The console is opt-in: the embedder decides whether to
    /// start it at all.
    pub port: u16,
    /// Primary login credential, also usable for automation when permitted.
    ///
    /// `None` is only allowed together with a loopback bind (an ephemeral
    /// token is then generated at server construction and must be surfaced to
    /// the operator by the embedder).
    pub token: Option<Zeroizing<String>>,
    /// Reverse proxy every request must come through. `None` trusts the TCP
    /// peer address.
    ///
    /// Set this when a TLS terminating proxy fronts the console: otherwise
    /// all of its clients share one throttling window and a single attacker
    /// can hold the operator out of it.
    pub trusted_proxy: Option<std::net::IpAddr>,
}

impl std::fmt::Debug for AdminServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminServerConfig")
            .field("bind", &self.bind)
            .field("port", &self.port)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("trusted_proxy", &self.trusted_proxy)
            .finish()
    }
}

/// Static token requirements enforced by [`validate_admin_config`].
pub const MIN_STATIC_TOKEN_LEN: usize = 16;

pub(super) fn validate_trusted_proxy(proxy: std::net::IpAddr) -> Result<(), super::AdminError> {
    if proxy.is_unspecified() {
        return Err(super::AdminError::InsecureConfiguration(
            "trusted proxy must be a single address, not an unspecified one".to_string(),
        ));
    }
    Ok(())
}

/// Validates the console configuration.
///
/// Non-loopback binds without a static token are rejected (fail closed), and
/// static tokens must be usable as a single HTTP header value. Generate random
/// credentials, as length alone does not guarantee sufficient entropy.
///
/// # Errors
///
/// Returns [`crate::admin::AdminError::InsecureConfiguration`] describing the violation.
pub fn validate_admin_config(config: &AdminServerConfig) -> Result<(), crate::admin::AdminError> {
    if !config.bind.is_loopback() && config.token.is_none() {
        return Err(crate::admin::AdminError::InsecureConfiguration(
            "remote admin bind requires NEO_ADMIN_TOKEN".to_string(),
        ));
    }
    if let Some(proxy) = config.trusted_proxy {
        validate_trusted_proxy(proxy)?;
    }
    if let Some(token) = config.token.as_deref()
        && (!(MIN_STATIC_TOKEN_LEN..=4096).contains(&token.len())
            || token.trim() != token.as_str()
            || !token.bytes().all(|b| b.is_ascii_graphic() || b == b' '))
    {
        return Err(crate::admin::AdminError::InsecureConfiguration(format!(
            "admin token must be {MIN_STATIC_TOKEN_LEN} to 4096 printable ASCII characters without outer whitespace"
        )));
    }
    Ok(())
}

/// Validates that a candidate TOML document is a loadable node profile.
///
/// The embedder injects this (parse + cross-field validation with the same
/// loader the node uses at boot). `None` disables pre-write validation, which
/// the embedder should avoid in production.
pub type ConfigValidator = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Read-only key and wallet status, refreshed on every request.
pub type KeysSource = Arc<dyn Fn() -> KeysReport + Send + Sync>;

/// Node log tail, refreshed on every request.
pub type LogsSource = Arc<dyn Fn() -> LogsReport + Send + Sync>;

/// Prometheus exposition passthrough, refreshed on every request.
pub type MetricsSource = Arc<dyn Fn() -> String + Send + Sync>;

/// Embedder-shaped JSON report (node roles, monitoring, AI agent), refreshed
/// on every request. The console stays node-agnostic: it only renders what
/// the embedder serializes here.
pub type JsonSource = Arc<dyn Fn() -> JsonValue + Send + Sync>;

/// One write-capable operator action invoked over HTTP.
///
/// Receives the request body as JSON and returns action-specific JSON data or
/// a user-facing error string (rendered as HTTP 400). Actions run on the
/// blocking pool; the embedder owns every node-specific side effect.
pub type AdminAction = Arc<dyn Fn(JsonValue) -> Result<JsonValue, String> + Send + Sync>;

/// The approval stage is selected only by the authenticated HTTP handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningStage {
    /// Inspect a pending transaction without signing it.
    Preview,
    /// Sign only if the fresh review still has the approved effects.
    Approve {
        /// Digest of the server-side review, independent of the block number and hash.
        review: [u8; 32],
    },
}

impl SigningStage {
    /// Bind the locally computed preview to the approval. The HTTP layer
    /// stores this internally alongside the immutable request. Neither value
    /// is supplied by the browser at approval time.
    ///
    /// Advancing a block alone must not invalidate a review (especially on
    /// fast private networks). Expiry, the live tip and VM effects are checked
    /// separately. All other fields, including exact fees, eligibility,
    /// contract recipients and committee policy values, must still match.
    #[must_use]
    pub fn approved(preview: &JsonValue) -> Self {
        use sha2::{Digest, Sha256};

        let mut stable = preview.clone();
        if let Some(fields) = stable.as_object_mut() {
            fields.remove("height");
            fields.remove("block_height");
            fields.remove("block_hash");
            // The earliest possible designation advances with the reviewed
            // block. Normalize only a correctly derived H+2. The actual keys,
            // scheduled handoff and service thresholds stay in the approval.
            if preview["kind"] == "council"
                && let Some(earliest) = preview["block_height"]
                    .as_u64()
                    .and_then(|height| u32::try_from(height).ok()?.checked_add(2))
                && let Some(calls) = fields.get_mut("calls").and_then(JsonValue::as_array_mut)
            {
                for call in calls {
                    if call["method"] == "designateAsRole"
                        && let Some(value) = call.pointer_mut("/handover/earliest_height")
                        && *value == earliest
                    {
                        *value = JsonValue::from("H+2");
                    }
                }
            }
        }
        Self::Approve {
            review: Sha256::digest(stable.to_string().as_bytes()).into(),
        }
    }

    pub(crate) fn require_unchanged(self, current: &JsonValue) -> Result<(), String> {
        if self == Self::approved(current) {
            Ok(())
        } else {
            Err("transaction details or policy changed. Review the transaction again".into())
        }
    }
}

/// Operator transaction review and signing. Never broadcasts a transaction.
pub type AdminSigning =
    Arc<dyn Fn(SigningStage, &JsonValue, Option<&str>) -> Result<JsonValue, String> + Send + Sync>;

/// Write-capable operator actions the embedder may expose. Every entry is
/// optional: an embedder that does not support an action leaves it `None` and
/// the corresponding endpoint answers 503 instead of fabricating success.
#[derive(Clone, Default)]
pub struct AdminActions {
    /// Local transaction inspection and pre-consensus operator actions.
    pub mempool: Option<super::AdminMempool>,
    /// Optional, explicitly enabled role-specific signing service.
    pub transaction_signing: Option<AdminSigning>,
    /// Council only. Fetch Neo3Scan proposals or submit a one-use ticket.
    /// Local Council transaction review and approval use `transaction_signing`.
    pub council: Option<AdminAction>,
    /// Create a NEP-6 wallet file with a freshly generated key:
    /// `{ "path", "password", "name"? }`.
    pub create_wallet: Option<AdminAction>,
    /// Open an existing wallet and list its accounts (password check):
    /// `{ "path", "password" }`.
    pub open_wallet: Option<AdminAction>,
    /// Point `[unlock_wallet]` in the profile at a wallet file:
    /// `{ "path" }`. Never writes a password.
    pub attach_node_wallet: Option<AdminAction>,
    /// Generate fresh RPC credentials into `rpc.rpc_user` / `rpc.rpc_pass`
    /// (and enable `rpc.auth_enabled`): `{}`. Returns the new credentials once.
    pub rotate_rpc_credentials: Option<AdminAction>,
    /// Generate a `[signer_service]` section bound to a wallet account:
    /// `{ "path", "password", "purposes": [..], "state_path"? }`.
    pub configure_signer_service: Option<AdminAction>,
    /// Write one node role's fields into the matching TOML section:
    /// `{ "role": "oracle" | "consensus" | "state_service" | "rpc" |
    /// "signer_service" | "ai_agent", ...fields }`.
    pub configure_role: Option<AdminAction>,
    /// Write `[telemetry.metrics]`: `{ "metrics": {...} }`.
    pub configure_telemetry: Option<AdminAction>,
    /// Run one deterministic on-demand AI diagnosis: `{}`. Returns the
    /// report; no restart is required.
    pub diagnose_ai_agent: Option<AdminAction>,
    /// Copy every open store into a consistent backup directory:
    /// `{ "target" }`. Returns the state of the backup job; the copy itself
    /// runs in the background and `GET /api/backup` reports its progress.
    pub start_backup: Option<AdminAction>,
    /// Measure how much every table of every store holds: `{}`. Returns the
    /// state of the measurement job; the scan itself reads every entry of
    /// every store in the background and `GET /api/storage` reports its result.
    pub measure_storage: Option<AdminAction>,
    /// Add or remove an operator ban, as Bitcoin Core's `setban`:
    /// `{ "ip", "command": "add" | "remove", "bantime"?: seconds, "reason"? }`.
    /// Returns the bans in force. An added ban also drops the address's live
    /// connections.
    pub set_peer_ban: Option<AdminAction>,
}

impl std::fmt::Debug for AdminActions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminActions")
            .field("mempool", &self.mempool.is_some())
            .field("transaction_signing", &self.transaction_signing.is_some())
            .field("council", &self.council.is_some())
            .field("create_wallet", &self.create_wallet.is_some())
            .field("open_wallet", &self.open_wallet.is_some())
            .field("attach_node_wallet", &self.attach_node_wallet.is_some())
            .field(
                "rotate_rpc_credentials",
                &self.rotate_rpc_credentials.is_some(),
            )
            .field(
                "configure_signer_service",
                &self.configure_signer_service.is_some(),
            )
            .field("configure_role", &self.configure_role.is_some())
            .field("configure_telemetry", &self.configure_telemetry.is_some())
            .field("diagnose_ai_agent", &self.diagnose_ai_agent.is_some())
            .field("start_backup", &self.start_backup.is_some())
            .field("measure_storage", &self.measure_storage.is_some())
            .field("set_peer_ban", &self.set_peer_ban.is_some())
            .finish()
    }
}

/// Where the console reads the profile file it edits.
#[derive(Clone)]
pub struct ConfigSource {
    /// Path of the TOML profile the node booted from.
    pub path: PathBuf,
    /// Optional full-document validation applied before any write.
    pub validator: Option<ConfigValidator>,
}

impl std::fmt::Debug for ConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigSource")
            .field("path", &self.path)
            .field("has_validator", &self.validator.is_some())
            .finish()
    }
}

/// Everything the console needs from the embedder.
pub struct AdminSources {
    /// Shared node snapshot, refreshed by the embedder's status pump.
    pub snapshot: NodeSnapshotStore,
    /// TOML profile location and validator.
    pub config: ConfigSource,
    /// Live wallet / key material status (read-only).
    pub keys: KeysSource,
    /// Signer service topology, immutable after startup.
    pub signers: SignersReport,
    /// TEE posture, immutable after startup.
    pub tee: TeeReport,
    /// Optional live peer table and ban list, refreshed by the status pump.
    pub peers: Option<PeerTableStore>,
    /// Optional node log tail.
    pub logs: Option<LogsSource>,
    /// Optional Prometheus exposition.
    pub metrics: Option<MetricsSource>,
    /// Optional node roles report (per-role live + configured state).
    pub roles: Option<JsonSource>,
    /// Optional monitoring report (telemetry metrics + Better Stack status).
    pub monitoring: Option<JsonSource>,
    /// Optional AI agent report (status snapshot, config, audit tail).
    pub ai_agent: Option<JsonSource>,
    /// Optional storage backup report (state of the last or running backup).
    pub backup: Option<JsonSource>,
    /// Optional store sizes report (state of the last or running measurement,
    /// and its per-table result).
    pub storage: Option<JsonSource>,
    /// Write-capable operator actions (wallet management, credential
    /// rotation, signer service configuration).
    pub actions: AdminActions,
}

impl std::fmt::Debug for AdminSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminSources")
            .field("snapshot", &self.snapshot)
            .field("config", &self.config)
            .field("has_peers", &self.peers.is_some())
            .field("has_logs", &self.logs.is_some())
            .field("has_metrics", &self.metrics.is_some())
            .field("has_roles", &self.roles.is_some())
            .field("has_monitoring", &self.monitoring.is_some())
            .field("has_ai_agent", &self.ai_agent.is_some())
            .field("has_backup", &self.backup.is_some())
            .field("has_storage", &self.storage.is_some())
            .field("actions", &self.actions)
            .finish_non_exhaustive()
    }
}

/// Shared, lock-protected snapshot the embedder updates once per second.
#[derive(Clone)]
pub struct NodeSnapshotStore {
    current: Arc<RwLock<(NodeSnapshot, Option<JsonValue>)>>,
    history: Arc<parking_lot::Mutex<History>>,
    pub(crate) role: Option<String>,
    pub(crate) explorer_port: Option<u16>,
}

impl std::fmt::Debug for NodeSnapshotStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeSnapshotStore")
            .field("role", &self.role)
            .field("explorer_port", &self.explorer_port)
            .finish_non_exhaustive()
    }
}

// At most 721 observations in each of four rings. Retain actual timestamps
// and values, including when no progress is made. Never interpolate a gap.
const WINDOWS: [u32; 4] = [1, 6, 24, 168];
const POINTS: usize = 720;

#[derive(Default, Debug)]
struct History([std::collections::VecDeque<Observation>; WINDOWS.len()]);

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct Observation {
    at: u64,
    blocks: u32,
    headers: u32,
    peers: u32,
    pool: u32,
}

impl History {
    fn push(&mut self, s: &NodeSnapshot) {
        let at = s.updated_at_unix;
        if at == 0 || self.0[0].back().is_some_and(|last| last.at > at) {
            return;
        }
        let observation = Observation {
            at,
            blocks: s.block_height,
            headers: s.header_height,
            peers: s.peer_count,
            pool: s.mempool_total,
        };
        for (hours, samples) in WINDOWS.into_iter().zip(&mut self.0) {
            let width = u64::from(hours) * 3600;
            let bucket = width / POINTS as u64;
            if samples
                .back()
                .is_some_and(|last| last.at / bucket == at / bucket)
            {
                samples.pop_back();
            }
            while samples
                .front()
                .is_some_and(|first| first.at < at.saturating_sub(width))
            {
                samples.pop_front();
            }
            samples.push_back(observation);
        }
    }

    fn series(&self, hours: u32, now: u64) -> Option<(u64, Vec<Observation>)> {
        let index = WINDOWS.iter().position(|h| *h == hours)?;
        let since = now.saturating_sub(u64::from(hours) * 3600);
        // A recently booted node can still use the finest available resolution.
        let first = self.0[index].front().map_or(now, |s| s.at).max(since);
        let best = (0..index)
            .find(|i| self.0[*i].front().is_some_and(|s| s.at <= first))
            .unwrap_or(index);
        let bucket = u64::from(WINDOWS[best]) * 3600 / POINTS as u64;
        let data = self.0[best]
            .iter()
            .copied()
            .filter(|s| (since..=now).contains(&s.at))
            .collect();
        Some((bucket, data))
    }
}

impl NodeSnapshotStore {
    /// Creates the store with the initial (mostly static) snapshot.
    pub fn new(initial: NodeSnapshot) -> Self {
        let mut history = History::default();
        history.push(&initial);
        Self {
            current: Arc::new(RwLock::new((initial, None))),
            history: Arc::new(parking_lot::Mutex::new(history)),
            role: None,
            explorer_port: None,
        }
    }

    /// Labels the *running* deployment independently of pending profile edits.
    #[must_use]
    pub fn with_role(mut self, role: Option<String>) -> Self {
        self.role = role;
        self
    }

    /// Advertise only the independent local explorer enabled for this run.
    #[must_use]
    pub fn with_explorer_port(mut self, port: Option<u16>) -> Self {
        self.explorer_port = port.filter(|p| *p > 0);
        self
    }

    pub(crate) fn series(&self, hours: u32, now: u64) -> Option<(u64, Vec<Observation>)> {
        self.history.lock().series(hours, now)
    }

    /// Replaces the dynamic fields and stamps `updated_at_unix`.
    ///
    /// The disk figures are optional: the embedder samples them on a slower
    /// cadence than the one-second sync fields and carries the last known
    /// values forward between samples.
    pub async fn update_dynamic(&self, dynamic: DynamicStatus) {
        self.update_dynamic_at(dynamic, unix_now()).await;
    }

    /// Publishes a sample with the time collection began, before any waits for
    /// node services, slow disks or the snapshot lock.
    pub async fn update_dynamic_at(&self, dynamic: DynamicStatus, sampled_at_unix: u64) {
        self.update_with_progress_at(dynamic, sampled_at_unix, None)
            .await;
    }

    /// Publish progress with the corresponding height and peer observation.
    /// Passing `None` clears any progress from an earlier sample.
    pub async fn update_with_progress_at(
        &self,
        dynamic: DynamicStatus,
        sampled_at_unix: u64,
        progress: Option<JsonValue>,
    ) {
        let mut current = self.current.write().await;
        let (snapshot, sync_progress) = &mut *current;
        snapshot.block_height = dynamic.block_height;
        snapshot.header_height = dynamic.header_height;
        snapshot.header_lag = dynamic.header_height.saturating_sub(dynamic.block_height);
        snapshot.peer_count = dynamic.peer_count;
        snapshot.mempool_verified = dynamic.mempool_verified;
        snapshot.mempool_unverified = dynamic.mempool_unverified;
        snapshot.mempool_total = dynamic
            .mempool_verified
            .saturating_add(dynamic.mempool_unverified);
        snapshot.is_syncing = dynamic.is_syncing;
        snapshot.fast_sync = dynamic.fast_sync;
        snapshot.peer_lag = dynamic.peer_lag;
        snapshot.state_local_root_index = dynamic.state_local_root_index;
        snapshot.state_validated_root_index = dynamic.state_validated_root_index;
        snapshot.state_lag = dynamic
            .state_local_root_index
            .zip(dynamic.state_validated_root_index)
            .and_then(|(local, validated)| local.checked_sub(validated));
        snapshot.deferred_relay_count = dynamic.deferred_relay_count;
        if let Some(free) = dynamic.disk_free_gb {
            snapshot.disk_free_gb = Some(free);
        }
        if let Some(total) = dynamic.disk_total_gb {
            snapshot.disk_total_gb = Some(total);
        }
        snapshot.updated_at_unix = sampled_at_unix;
        *sync_progress = progress;
        self.history.lock().push(snapshot);
    }

    /// Clones the current snapshot.
    pub async fn read(&self) -> NodeSnapshot {
        self.current.read().await.0.clone()
    }

    /// Read the snapshot and its optional progress from the same publication.
    pub async fn read_with_progress(&self) -> (NodeSnapshot, Option<JsonValue>) {
        self.current.read().await.clone()
    }
}

/// The per-tick dynamic observation the embedder's status pump delivers.
#[derive(Debug, Clone, Copy, Default)]
pub struct DynamicStatus {
    /// Persisted block index.
    pub block_height: u32,
    /// Highest known header index.
    pub header_height: u32,
    /// Connected peers.
    pub peer_count: u32,
    /// Verified mempool transactions.
    pub mempool_verified: u32,
    /// Unverified mempool transactions.
    pub mempool_unverified: u32,
    /// The node considers itself behind the chain tip.
    pub is_syncing: bool,
    /// Fast-sync (accelerated catch-up) mode is active.
    pub fast_sync: bool,
    /// `max_peer_height - block_height`, from the peer-reported heights.
    pub peer_lag: u32,
    /// Local StateService root index, when enabled.
    pub state_local_root_index: Option<u32>,
    /// Quorum-validated StateService root index, when enabled.
    pub state_validated_root_index: Option<u32>,
    /// Escrowed future-dated transactions awaiting maturity, when DeferredRelay is enabled.
    pub deferred_relay_count: Option<u64>,
    /// Free space on the storage volume (GiB), when sampled.
    pub disk_free_gb: Option<f64>,
    /// Total space on the storage volume (GiB), when sampled.
    pub disk_total_gb: Option<f64>,
}

/// Connected peers and the bans in force, as the embedder last reported them.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PeerTable {
    /// Connected peers.
    pub peers: Vec<PeerInfo>,
    /// Bans in force.
    pub banned: Vec<BanInfo>,
}

/// Shared, lock-protected peer table the embedder updates once per second.
#[derive(Debug, Clone, Default)]
pub struct PeerTableStore(pub(crate) Arc<RwLock<PeerTable>>);

impl PeerTableStore {
    /// Creates the store with the initial (empty) table.
    pub fn new() -> Self {
        Self(Arc::new(RwLock::new(PeerTable::default())))
    }

    /// Replaces the table.
    pub async fn update(&self, table: PeerTable) {
        *self.0.write().await = table;
    }

    /// Clones the current table.
    pub async fn read(&self) -> PeerTable {
        self.0.read().await.clone()
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// One node status observation: static identity plus dynamic sync state.
#[derive(Debug, Clone, serde::Serialize)]
pub struct NodeSnapshot {
    /// Node daemon version.
    pub version: String,
    /// Human-readable network name (`mainnet` / `testnet` / `privatenet`...).
    pub network_name: String,
    /// Network magic formatted as `0x%08x`.
    pub network_magic: String,
    /// Unix second the node booted.
    pub started_at_unix: u64,
    /// Unix second collection of the dynamic fields began, or zero before the first sample.
    pub updated_at_unix: u64,
    /// Persisted block index.
    pub block_height: u32,
    /// Highest known header index.
    pub header_height: u32,
    /// `header_height - block_height`.
    pub header_lag: u32,
    /// `max_peer_height - block_height`, from the peer-reported heights.
    pub peer_lag: u32,
    /// Connected peers.
    pub peer_count: u32,
    /// Verified mempool transactions.
    pub mempool_verified: u32,
    /// Unverified mempool transactions.
    pub mempool_unverified: u32,
    /// Total mempool occupancy.
    pub mempool_total: u32,
    /// The node considers itself behind the chain tip.
    pub is_syncing: bool,
    /// Fast-sync (accelerated catch-up) mode is active.
    pub fast_sync: bool,
    /// Execution mode (`canonical` / `fast-path` / ...).
    pub execution_mode: String,
    /// Storage directory, when persistent storage is configured.
    pub storage_path: Option<String>,
    /// Storage backend name (`memory` / `mdbx`).
    pub storage_backend: String,
    /// Storage opened read-only.
    pub storage_read_only: bool,
    /// RPC server is enabled.
    pub rpc_enabled: bool,
    /// dBFT consensus auto-started.
    pub consensus_enabled: bool,
    /// Oracle service is enabled.
    pub oracle_enabled: bool,
    /// State root service is enabled.
    pub state_service_enabled: bool,
    /// Local StateService root index, when enabled.
    pub state_local_root_index: Option<u32>,
    /// Quorum-validated StateService root index, when enabled.
    pub state_validated_root_index: Option<u32>,
    /// Local minus validated root index when both are present and in order.
    pub state_lag: Option<u32>,
    /// Escrowed future-dated transactions awaiting maturity, when DeferredRelay is enabled.
    pub deferred_relay_count: Option<u64>,
    /// TEE privacy mode is enabled.
    pub privacy_enabled: bool,
    /// A TEE runtime is active.
    pub tee_enabled: bool,
    /// Free space on the storage volume (GiB), when sampled.
    pub disk_free_gb: Option<f64>,
    /// Total space on the storage volume (GiB), when sampled.
    pub disk_total_gb: Option<f64>,
}

/// One connected peer as reported by the local node actor.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PeerInfo {
    /// Remote socket endpoint as seen by the transport.
    pub address: String,
    /// Listener TCP port the peer advertises to the network.
    pub listen_port: u16,
    /// Protocol version negotiated with the peer.
    pub version: u32,
    /// Service bitmask advertised by the peer.
    pub services: u64,
    /// Last block height reported by the peer.
    pub last_block_index: u32,
    /// Unix second the peer record was last refreshed.
    pub last_seen_unix: u64,
}

/// One address the node refuses connections from.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BanInfo {
    /// Banned IP address.
    pub address: String,
    /// Unix second the ban was issued.
    pub banned_at_unix: u64,
    /// Unix second the ban ends.
    pub expires_at_unix: u64,
    /// Why the address was banned.
    pub reason: String,
}

/// Tail of the node log file, as resolved by the embedder.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LogsReport {
    /// Log file the entries came from, when file logging is active.
    pub path: Option<String>,
    /// Entries, newest last. Bounded by the embedder's cap.
    pub entries: Vec<LogEntry>,
    /// The tail was cut at the read budget.
    pub truncated: bool,
}

/// One parsed log line. JSON-formatted logs yield structured fields; other
/// formats surface the raw line as the message.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LogEntry {
    /// Timestamp as printed by the logger, when present.
    pub timestamp: Option<String>,
    /// Log level (`INFO`, `WARN`, ...).
    pub level: String,
    /// Tracing target (`neo`, `neo::admin`, ...).
    pub target: String,
    /// Log message.
    pub message: String,
}

/// Wallet and account status. Read-only: the console never handles key
/// material, only its metadata.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct KeysReport {
    /// Currently active wallet, when one is unlocked or sealed.
    pub wallet: Option<WalletInfo>,
    /// Key protection posture.
    pub key_security: KeySecurity,
}

/// One wallet exposed to the node.
#[derive(Debug, Clone, serde::Serialize)]
pub struct WalletInfo {
    /// Backend kind: `nep6`, `tee`, or `hsm`.
    pub kind: String,
    /// Wallet name.
    pub name: String,
    /// Wallet file path, when file-backed.
    pub path: Option<String>,
    /// Number of accounts (may exceed `accounts.len()` when capped).
    pub account_count: usize,
    /// Accounts (capped; public metadata only).
    pub accounts: Vec<AccountInfo>,
}

/// Public account metadata; no key material crosses this boundary.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountInfo {
    /// Neo N3 address.
    pub address: String,
    /// Optional label.
    pub label: Option<String>,
    /// Account is the wallet default.
    pub is_default: bool,
    /// Key material is currently locked.
    pub is_locked: bool,
    /// The account owns signing material.
    pub has_key: bool,
}

/// Key protection posture surfaced by the embedder.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct KeySecurity {
    /// Signing security level: `software`, `host-sealed`, `hsm`, or `hardware`.
    pub security_level: String,
    /// Human-readable posture notes (advisory, no secrets).
    pub notes: Vec<String>,
}

/// Signer service topology as resolved at startup.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SignersReport {
    /// The unified signer service is active.
    pub enabled: bool,
    /// Provider answering by default.
    pub default_provider: String,
    /// Policy version bound to every request.
    pub policy_version: String,
    /// Provider round-trip budget.
    pub request_timeout_ms: u64,
    /// Signing security level of the active backend.
    pub security_level: String,
    /// Active wallet backend: `nep6`, `tee`, `hsm`, or `none`.
    pub backend: String,
    /// Purposes the default provider must support.
    pub required_purposes: Vec<String>,
    /// Registered providers.
    pub providers: Vec<SignerProviderInfo>,
    /// Node-local principals consuming the service.
    pub principals: Vec<PrincipalInfo>,
}

/// One registered signer provider.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SignerProviderInfo {
    /// Provider name.
    pub name: String,
    /// Provider kind (`local-wallet`, `mtls-remote`, ...).
    pub kind: String,
    /// Remote endpoint, when applicable.
    pub endpoint: Option<String>,
}

/// One node-local principal of the signer service.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PrincipalInfo {
    /// Principal identifier.
    pub name: String,
    /// What it signs (`sign:state-root`, ...).
    pub scope: String,
    /// The consumer is active.
    pub enabled: bool,
}

/// TEE posture as resolved at startup.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TeeReport {
    /// TEE support compiled into the binary.
    pub available: bool,
    /// Runtime mode: `hardware-sgx` (SGX evidence verified at startup),
    /// `host-sealed` (simulated or debug enclave, or no `tee-sgx` build), or
    /// `disabled`.
    pub mode: String,
    /// Privacy mode (encrypted mempool intake) enabled.
    pub privacy_enabled: bool,
    /// Configured encryption mode label.
    pub encryption_mode: String,
    /// Simulation was explicitly allowed.
    pub allow_simulation: bool,
    /// Attestation evidence verified at startup.
    pub attestation_verified: bool,
    /// A TEE-sealed wallet is the active signing backend.
    pub wallet_sealed: bool,
    /// Posture notes (advisory).
    pub notes: Vec<String>,
}
