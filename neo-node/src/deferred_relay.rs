//! Persistent `DeferredRelay` escrow for future-dated (`NotValidBefore > tip`) transactions.
//!
//! Matches official Neo `v3.11.3` `DeferredRelay` plugin semantics:
//! - Accepts transactions whose `NotValidBefore` attribute is strictly ahead of
//!   the current chain height, persists them durably via `JsonlJournal`,
//!   deduplicates by transaction hash, and enforces a bounded escrow cap.
//! - On each new committed block height `tip`, drains every mature transaction
//!   with `not_valid_before <= tip` for mempool injection & P2P relay.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use neo_cryptography::Base64;
use neo_primitives::UInt256;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::contains_transaction_type::ContainsTransactionType;
use neo_primitives::durable_fs::{JournalLease, JsonlJournal, OpenError, write_file_durable};
use neo_protocol::payloads::Block as ExecutionBlock;
use neo_protocol::payloads::{Transaction, TransactionAttribute};
use neo_rpc_server::{RpcHandler, RpcMethodDescriptor, RpcServer, ServerRpcError};
use neo_system::NeoSystem;
use neo_system::events::handlers::CommittedHandler;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tracing::warn;

/// Default maximum future transactions retained in the deferred relay escrow.
pub(crate) const DEFAULT_MAX_DEFERRED_TXS: usize = 10_000;
/// Default maximum escrowed transactions per sender (matches C# `MaxTransactionsPerSender`).
pub(crate) const DEFAULT_MAX_DEFERRED_TXS_PER_SENDER: usize = 256;
/// Default maximum mature transactions drained per block commit (matches C# `DefaultMaxRelayPerCycle`).
pub(crate) const DEFAULT_MAX_RELAY_PER_CYCLE: usize = 256;

#[derive(Debug, Error)]
pub(crate) enum DeferredRelayError {
    #[error("transaction has no NotValidBefore attribute")]
    MissingNotValidBefore,
    #[error("transaction has no sender signer")]
    MissingSender,
    #[error("transaction is already valid at tip {tip} (not_valid_before={height})")]
    AlreadyMature { tip: u32, height: u32 },
    #[error("transaction is already expired at tip {tip} (valid_until_block={valid_until_block})")]
    AlreadyExpired { tip: u32, valid_until_block: u32 },
    #[error(
        "transaction validity window is empty (not_valid_before={not_valid_before}, valid_until_block={valid_until_block})"
    )]
    InvalidWindow {
        not_valid_before: u32,
        valid_until_block: u32,
    },
    #[error("transaction already exists in mempool or ledger")]
    AlreadyKnown,
    #[error("deferred relay escrow is full (cap={cap})")]
    Full { cap: usize },
    #[error("deferred relay per-sender limit reached for {sender} (cap={cap})")]
    SenderLimitExceeded { sender: String, cap: usize },
    #[error("deferred relay journal error: {0}")]
    Journal(String),
}

mod hex_or_bytes {
    use neo_cryptography::Hex;
    use serde::de::{self, SeqAccess, Visitor};
    use serde::{Deserializer, Serializer};
    use std::fmt;

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&Hex::encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        struct HexOrBytes;
        impl<'de> Visitor<'de> for HexOrBytes {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a hex string or byte array")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Vec<u8>, E> {
                Hex::try_decode(v).map_err(de::Error::custom)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
                let mut out = Vec::new();
                while let Some(b) = seq.next_element::<u8>()? {
                    out.push(b);
                }
                Ok(out)
            }
        }
        deserializer.deserialize_any(HexOrBytes)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum DeferredJournalEntry {
    Add {
        tx_hash: [u8; 32],
        not_valid_before: u32,
        #[serde(default)]
        sender: Option<[u8; 20]>,
        #[serde(with = "hex_or_bytes")]
        tx_bytes: Vec<u8>,
    },
    Remove {
        tx_hash: [u8; 32],
    },
}

#[derive(Debug, Clone)]
struct EscrowItem {
    not_valid_before: u32,
    sender: Option<[u8; 20]>,
    tx_bytes: Vec<u8>,
}

#[derive(Debug, Default)]
struct EscrowState {
    items: BTreeMap<[u8; 32], EscrowItem>,
    sender_counts: BTreeMap<[u8; 20], usize>,
}

impl EscrowState {
    fn dec_sender(&mut self, sender: [u8; 20]) {
        if let Some(count) = self.sender_counts.get_mut(&sender) {
            if *count <= 1 {
                self.sender_counts.remove(&sender);
            } else {
                *count -= 1;
            }
        }
    }

    fn apply(&mut self, entry: DeferredJournalEntry) {
        match entry {
            DeferredJournalEntry::Add {
                tx_hash,
                not_valid_before,
                sender,
                tx_bytes,
            } => {
                let resolved_sender = sender.or_else(|| {
                    let mut reader = MemoryReader::new(&tx_bytes);
                    <Transaction as Serializable>::deserialize(&mut reader)
                        .ok()
                        .and_then(|tx| tx.sender().map(|s| s.as_bytes()))
                });
                if let Some(prev) = self.items.insert(
                    tx_hash,
                    EscrowItem {
                        not_valid_before,
                        sender: resolved_sender,
                        tx_bytes,
                    },
                ) && let Some(prev_sender) = prev.sender
                {
                    self.dec_sender(prev_sender);
                }
                if let Some(s) = resolved_sender {
                    *self.sender_counts.entry(s).or_insert(0) += 1;
                }
            }
            DeferredJournalEntry::Remove { tx_hash } => {
                if let Some(removed) = self.items.remove(&tx_hash)
                    && let Some(s) = removed.sender
                {
                    self.dec_sender(s);
                }
            }
        }
    }
}

const COMPACT_MIN_LINES: usize = 256;

struct PoolInner {
    journal: JsonlJournal,
    state: EscrowState,
    journal_lines: usize,
    last_committed_height: Option<u32>,
}

/// Durable future-transaction escrow queue.
pub(crate) struct DeferredRelayPool {
    path: PathBuf,
    _lease: JournalLease,
    max_items: usize,
    max_per_sender: usize,
    max_relay_per_cycle: usize,
    inner: Mutex<PoolInner>,
}

impl std::fmt::Debug for DeferredRelayPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeferredRelayPool")
            .field("path", &self.path)
            .field("max_items", &self.max_items)
            .field("max_per_sender", &self.max_per_sender)
            .field("max_relay_per_cycle", &self.max_relay_per_cycle)
            .field("len", &self.inner.lock().state.items.len())
            .finish()
    }
}

impl DeferredRelayPool {
    /// Opens (or creates) the durable escrow journal at `path`.
    pub(crate) fn open(path: &Path, max_items: usize) -> Result<Self, DeferredRelayError> {
        let max_per_sender = if max_items > DEFAULT_MAX_DEFERRED_TXS_PER_SENDER {
            DEFAULT_MAX_DEFERRED_TXS_PER_SENDER
        } else {
            0
        };
        Self::open_with_limits(
            path,
            max_items,
            max_per_sender,
            max_items.min(DEFAULT_MAX_RELAY_PER_CYCLE),
        )
    }

    /// Opens (or creates) the durable escrow journal with explicit queue caps.
    pub(crate) fn open_with_limits(
        path: &Path,
        max_items: usize,
        max_per_sender: usize,
        max_relay_per_cycle: usize,
    ) -> Result<Self, DeferredRelayError> {
        let mut lease = JournalLease::acquire(path)
            .map_err(|e| DeferredRelayError::Journal(format!("lease {}: {e}", path.display())))?;
        let mut state = EscrowState::default();
        let mut journal_lines = 0usize;
        let journal = JsonlJournal::open(path, |entry: DeferredJournalEntry| {
            journal_lines = journal_lines.saturating_add(1);
            state.apply(entry);
            Ok::<(), std::convert::Infallible>(())
        })
        .map_err(|e: OpenError<std::convert::Infallible>| {
            DeferredRelayError::Journal(format!("open {}: {e}", path.display()))
        })?;
        lease.mark_initialized().map_err(|e| {
            DeferredRelayError::Journal(format!("init lease {}: {e}", path.display()))
        })?;
        // Match C# `DeferredRelaySettings.Validate`: when non-zero, per-sender cap
        // stays strictly below `max_items` so one sender cannot monopolize the pool.
        let effective_per_sender = if max_per_sender == 0 || max_items == 0 {
            0
        } else {
            max_per_sender.min(max_items.saturating_sub(1))
        };
        let effective_relay_cap = max_relay_per_cycle.max(1).min(max_items.max(1));
        let pool = Self {
            path: path.to_path_buf(),
            _lease: lease,
            max_items,
            max_per_sender: effective_per_sender,
            max_relay_per_cycle: effective_relay_cap,
            inner: Mutex::new(PoolInner {
                journal,
                state,
                journal_lines,
                last_committed_height: None,
            }),
        };
        {
            let mut guard = pool.inner.lock();
            if guard.journal_lines > guard.state.items.len() {
                pool.compact_locked(&mut guard)?;
            }
        }
        Ok(pool)
    }

    fn compact_locked(&self, guard: &mut PoolInner) -> Result<(), DeferredRelayError> {
        let mut buf = Vec::new();
        for (&tx_hash, item) in &guard.state.items {
            let entry = DeferredJournalEntry::Add {
                tx_hash,
                not_valid_before: item.not_valid_before,
                sender: item.sender,
                tx_bytes: item.tx_bytes.clone(),
            };
            let line = serde_json::to_vec(&entry)
                .map_err(|e| DeferredRelayError::Journal(e.to_string()))?;
            buf.extend_from_slice(&line);
            buf.push(b'\n');
        }
        guard.journal.close();
        let write_res = write_file_durable(&self.path, &buf);
        let reopen_res = guard.journal.reopen();
        write_res.map_err(|e| DeferredRelayError::Journal(format!("compact write: {e}")))?;
        reopen_res.map_err(|e| DeferredRelayError::Journal(format!("compact reopen: {e}")))?;
        guard.journal_lines = guard.state.items.len();
        Ok(())
    }

    fn maybe_compact_locked(&self, guard: &mut PoolInner) -> Result<(), DeferredRelayError> {
        if guard.journal_lines >= COMPACT_MIN_LINES
            && guard.journal_lines >= guard.state.items.len().saturating_mul(2)
        {
            self.compact_locked(guard)?;
        }
        Ok(())
    }

    /// Escrows `tx` if it carries a valid future window (`current_tip < NotValidBefore < ValidUntilBlock`).
    /// Returns `Ok(true)` if newly added, `Ok(false)` if already present.
    pub(crate) fn escrow(
        &self,
        tx: &Transaction,
        current_tip: u32,
    ) -> Result<bool, DeferredRelayError> {
        let sender = tx.sender().ok_or(DeferredRelayError::MissingSender)?;
        let not_valid_before = tx
            .attributes()
            .iter()
            .find_map(|attr| match attr {
                TransactionAttribute::NotValidBefore(nvb) => Some(nvb.height),
                _ => None,
            })
            .ok_or(DeferredRelayError::MissingNotValidBefore)?;
        let valid_until_block = tx.valid_until_block();
        if valid_until_block <= current_tip {
            return Err(DeferredRelayError::AlreadyExpired {
                tip: current_tip,
                valid_until_block,
            });
        }
        if not_valid_before <= current_tip {
            return Err(DeferredRelayError::AlreadyMature {
                tip: current_tip,
                height: not_valid_before,
            });
        }
        if valid_until_block <= not_valid_before {
            return Err(DeferredRelayError::InvalidWindow {
                not_valid_before,
                valid_until_block,
            });
        }
        let tx_hash: [u8; 32] = tx.hash().to_array();
        let sender_bytes = sender.as_bytes();
        let tx_bytes = tx.to_bytes();
        let mut guard = self.inner.lock();
        let effective_tip = current_tip.max(guard.last_committed_height.unwrap_or(0));
        if valid_until_block <= effective_tip {
            return Err(DeferredRelayError::AlreadyExpired {
                tip: effective_tip,
                valid_until_block,
            });
        }
        if not_valid_before <= effective_tip {
            return Err(DeferredRelayError::AlreadyMature {
                tip: effective_tip,
                height: not_valid_before,
            });
        }
        if guard.state.items.contains_key(&tx_hash) {
            return Ok(false);
        }
        if guard.state.items.len() >= self.max_items {
            return Err(DeferredRelayError::Full {
                cap: self.max_items,
            });
        }
        if self.max_per_sender > 0
            && guard
                .state
                .sender_counts
                .get(&sender_bytes)
                .copied()
                .unwrap_or(0)
                >= self.max_per_sender
        {
            return Err(DeferredRelayError::SenderLimitExceeded {
                sender: sender.to_string(),
                cap: self.max_per_sender,
            });
        }
        let entry = DeferredJournalEntry::Add {
            tx_hash,
            not_valid_before,
            sender: Some(sender_bytes),
            tx_bytes,
        };
        guard
            .journal
            .append(&entry)
            .map_err(|e| DeferredRelayError::Journal(e.to_string()))?;
        guard.journal_lines = guard.journal_lines.saturating_add(1);
        guard.state.apply(entry);
        Ok(true)
    }

    /// Returns up to `max_relay_per_cycle` mature, unexpired transactions without
    /// removing them from the durable journal. Expired or corrupt records are
    /// removed immediately. Call [`Self::ack_relayed`] once handoff succeeds.
    pub(crate) fn peek_mature(
        &self,
        current_tip: u32,
    ) -> Result<Vec<(UInt256, Transaction)>, DeferredRelayError> {
        let mut guard = self.inner.lock();
        guard.last_committed_height = Some(
            guard
                .last_committed_height
                .map_or(current_tip, |prev| prev.max(current_tip)),
        );
        let due_hashes: Vec<[u8; 32]> = guard
            .state
            .items
            .iter()
            .filter_map(|(hash, item)| (item.not_valid_before <= current_tip).then_some(*hash))
            .collect();
        let mut out = Vec::with_capacity(due_hashes.len().min(self.max_relay_per_cycle));
        for tx_hash in due_hashes {
            let Some(item) = guard.state.items.get(&tx_hash) else {
                continue;
            };
            let mut reader = MemoryReader::new(&item.tx_bytes);
            let decoded: Result<Transaction, String> =
                <Transaction as Serializable>::deserialize(&mut reader)
                    .map_err(|e| e.to_string())
                    .and_then(|tx| {
                        if reader.position() != item.tx_bytes.len() {
                            return Err(
                                "trailing bytes in deferred relay journal transaction".to_string()
                            );
                        }
                        if tx.hash().to_array() != tx_hash {
                            return Err(
                                "deferred relay journal transaction hash mismatch".to_string()
                            );
                        }
                        Ok(tx)
                    });
            match decoded {
                Ok(tx) if tx.valid_until_block() <= current_tip => {
                    let remove_entry = DeferredJournalEntry::Remove { tx_hash };
                    guard
                        .journal
                        .append(&remove_entry)
                        .map_err(|e| DeferredRelayError::Journal(e.to_string()))?;
                    guard.journal_lines = guard.journal_lines.saturating_add(1);
                    guard.state.apply(remove_entry);
                }
                Ok(tx) => {
                    if out.len() >= self.max_relay_per_cycle {
                        continue;
                    }
                    out.push((UInt256::from(tx_hash), tx));
                }
                Err(err) => {
                    warn!(
                        target: "neo::deferred_relay",
                        tx = %UInt256::from(tx_hash),
                        error = %err,
                        "dropping corrupt transaction from deferred relay journal"
                    );
                    let remove_entry = DeferredJournalEntry::Remove { tx_hash };
                    guard
                        .journal
                        .append(&remove_entry)
                        .map_err(|e| DeferredRelayError::Journal(e.to_string()))?;
                    guard.journal_lines = guard.journal_lines.saturating_add(1);
                    guard.state.apply(remove_entry);
                }
            }
        }
        self.maybe_compact_locked(&mut guard)?;
        Ok(out)
    }

    /// Removes a transaction from escrow after successful handoff to preverification.
    pub(crate) fn ack_relayed(&self, tx_hash: &UInt256) -> Result<(), DeferredRelayError> {
        let key = tx_hash.to_array();
        let mut guard = self.inner.lock();
        if !guard.state.items.contains_key(&key) {
            return Ok(());
        }
        let remove_entry = DeferredJournalEntry::Remove { tx_hash: key };
        guard
            .journal
            .append(&remove_entry)
            .map_err(|e| DeferredRelayError::Journal(e.to_string()))?;
        guard.journal_lines = guard.journal_lines.saturating_add(1);
        guard.state.apply(remove_entry);
        self.maybe_compact_locked(&mut guard)?;
        Ok(())
    }

    /// Drains mature, unexpired transactions (`not_valid_before <= current_tip < valid_until_block`)
    /// up to `max_relay_per_cycle`, while removing expired or corrupt entries from the journal.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn drain_mature(
        &self,
        current_tip: u32,
    ) -> Result<Vec<(UInt256, Transaction)>, DeferredRelayError> {
        let mature = self.peek_mature(current_tip)?;
        for (hash, _) in &mature {
            self.ack_relayed(hash)?;
        }
        Ok(mature)
    }

    /// Returns the number of escrowed transactions currently waiting.
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().state.items.len()
    }
}

/// Live service bridging [`DeferredRelayPool`] with committed-block drainage
/// and RPC submission (`senddeferredtransaction` / `getdeferredtransactioncount`).
#[derive(Debug)]
pub(crate) struct DeferredRelayService {
    pool: Arc<DeferredRelayPool>,
    system: Arc<NeoSystem>,
}

impl DeferredRelayService {
    /// Opens the deferred relay journal and wraps it for block-commit drainage.
    pub(crate) fn open(
        path: &Path,
        system: Arc<NeoSystem>,
    ) -> Result<Arc<Self>, DeferredRelayError> {
        let pool = Arc::new(DeferredRelayPool::open(path, DEFAULT_MAX_DEFERRED_TXS)?);
        Ok(Arc::new(Self { pool, system }))
    }

    /// Escrows a future-dated transaction against the current ledger height.
    pub(crate) fn escrow(&self, tx: &Transaction) -> Result<bool, DeferredRelayError> {
        if self.system.context().contains_transaction(&tx.hash())
            != ContainsTransactionType::NotExist
        {
            return Err(DeferredRelayError::AlreadyKnown);
        }
        self.pool.escrow(tx, self.system.current_block_index())
    }

    /// Number of escrowed transactions awaiting maturity.
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.pool.len()
    }
}

impl CommittedHandler for DeferredRelayService {
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        false
    }

    fn blockchain_committed_handler(&self, _system: Option<&NeoSystem>, block: &ExecutionBlock) {
        let height = block.index();
        match self.pool.peek_mature(height) {
            Ok(mature) => {
                for (hash, tx) in mature {
                    match self
                        .system
                        .tx_router_actor()
                        .try_enqueue_preverify_from(tx, true, None)
                    {
                        Ok(()) => {
                            if let Err(err) = self.pool.ack_relayed(&hash) {
                                warn!(
                                    target: "neo::deferred_relay",
                                    tx = %hash,
                                    height,
                                    error = %err,
                                    "failed to acknowledge relayed deferred transaction"
                                );
                            }
                        }
                        Err(err) => {
                            warn!(
                                target: "neo::deferred_relay",
                                tx = %hash,
                                height,
                                error = %err,
                                "failed to enqueue mature deferred transaction for relay; keeping in escrow"
                            );
                        }
                    }
                }
            }
            Err(err) => {
                warn!(
                    target: "neo::deferred_relay",
                    height,
                    error = %err,
                    "failed to drain mature deferred transactions"
                );
            }
        }
    }
}

/// RPC handlers exposing the `DeferredRelay` escrow pool.
pub(crate) struct RpcServerDeferredRelay;

impl RpcServerDeferredRelay {
    pub(crate) fn register_handlers() -> Vec<RpcHandler> {
        vec![
            RpcHandler::new(
                RpcMethodDescriptor::new("getdeferredtransactioncount"),
                Arc::new(Self::get_count),
            ),
            // Protected until pre-escrow witness/balance validation is attached, so
            // unauthenticated callers cannot fill the durable escrow cap.
            RpcHandler::new(
                RpcMethodDescriptor::new_protected("senddeferredtransaction"),
                Arc::new(Self::send_deferred),
            ),
        ]
    }

    fn service(server: &RpcServer) -> Result<Arc<DeferredRelayService>, ServerRpcError> {
        server
            .system()
            .get_service::<DeferredRelayService>()
            .map_err(|e| ServerRpcError::internal_server_error().with_data(e.to_string()))?
            .ok_or_else(|| {
                ServerRpcError::invalid_params().with_data("DeferredRelay service not enabled")
            })
    }

    fn get_count(server: &RpcServer, _params: &[Value]) -> Result<Value, ServerRpcError> {
        let svc = Self::service(server)?;
        Ok(json!(svc.len()))
    }

    fn send_deferred(server: &RpcServer, params: &[Value]) -> Result<Value, ServerRpcError> {
        let svc = Self::service(server)?;
        let Some(raw_b64) = params.first().and_then(Value::as_str) else {
            return Err(ServerRpcError::invalid_params()
                .with_data("senddeferredtransaction expects base64 transaction string"));
        };
        if raw_b64.len() > neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE * 2 {
            return Err(ServerRpcError::invalid_size()
                .with_data("deferred transaction payload exceeds maximum allowed size"));
        }
        let bytes = Base64::decode(raw_b64).map_err(|e| {
            ServerRpcError::invalid_params().with_data(format!("invalid base64: {e}"))
        })?;
        if bytes.len() > neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE {
            return Err(ServerRpcError::invalid_size()
                .with_data("deferred transaction exceeds maximum allowed size"));
        }
        let mut reader = MemoryReader::new(&bytes);
        let tx = <Transaction as Serializable>::deserialize(&mut reader).map_err(|e| {
            ServerRpcError::invalid_params().with_data(format!("invalid transaction: {e}"))
        })?;
        if reader.position() != bytes.len() {
            return Err(ServerRpcError::invalid_params()
                .with_data("trailing bytes in deferred transaction payload"));
        }
        let added = svc
            .escrow(&tx)
            .map_err(|e| ServerRpcError::invalid_params().with_data(e.to_string()))?;
        Ok(json!({ "hash": tx.hash().to_string(), "added": added }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::UInt160;
    use neo_primitives::WitnessScope;
    use neo_protocol::payloads::NotValidBefore;
    use neo_protocol::payloads::Signer;
    use neo_protocol::witness::Witness;

    fn make_nvb_tx_with(nonce: u32, sender: UInt160, nvb: u32, valid_until: u32) -> Transaction {
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_valid_until_block(valid_until);
        tx.set_signers(vec![Signer::new(sender, WitnessScope::NONE)]);
        tx.set_witnesses(vec![Witness::new()]);
        tx.set_attributes(vec![TransactionAttribute::NotValidBefore(NotValidBefore {
            height: nvb,
        })]);
        tx.set_script(vec![0x40]); // RET
        tx
    }

    fn make_nvb_tx(nonce: u32, nvb: u32) -> Transaction {
        make_nvb_tx_with(nonce, UInt160::zero(), nvb, nvb + 100)
    }

    #[test]
    fn deferred_relay_enforces_window_per_sender_expiry_and_cycle_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("deferred-limits.log");
        let sender_a = UInt160::from([0x01; 20]);
        let sender_b = UInt160::from([0x02; 20]);

        let pool = DeferredRelayPool::open_with_limits(&path, 5, 2, 2).expect("open");

        // Rejects empty/inverted validity window and already-expired txs.
        assert!(matches!(
            pool.escrow(&make_nvb_tx_with(1, sender_a, 50, 50), 10),
            Err(DeferredRelayError::InvalidWindow { .. })
        ));
        assert!(matches!(
            pool.escrow(&make_nvb_tx_with(2, sender_a, 50, 8), 10),
            Err(DeferredRelayError::AlreadyExpired { .. })
        ));
        let mut no_signer = make_nvb_tx(3, 50);
        no_signer.set_signers(Vec::new());
        assert!(matches!(
            pool.escrow(&no_signer, 10),
            Err(DeferredRelayError::MissingSender)
        ));

        // Enforces per-sender cap of 2 while allowing a second sender.
        let tx_a1 = make_nvb_tx_with(10, sender_a, 40, 100);
        let tx_a2 = make_nvb_tx_with(11, sender_a, 40, 55); // expires before drain at 60
        let tx_a3 = make_nvb_tx_with(12, sender_a, 40, 100);
        let tx_b1 = make_nvb_tx_with(13, sender_b, 40, 100);
        let tx_b2 = make_nvb_tx_with(14, sender_b, 40, 100);
        assert!(pool.escrow(&tx_a1, 10).expect("a1"));
        assert!(pool.escrow(&tx_a2, 10).expect("a2"));
        assert!(matches!(
            pool.escrow(&tx_a3, 10),
            Err(DeferredRelayError::SenderLimitExceeded { .. })
        ));
        assert!(pool.escrow(&tx_b1, 10).expect("b1"));
        assert!(pool.escrow(&tx_b2, 10).expect("b2"));
        assert_eq!(pool.len(), 4);

        // Drain at 60 drops expired `tx_a2`, relays only 2 live txs (cycle cap), leaves 1.
        let first = pool.drain_mature(60).expect("first drain");
        assert_eq!(first.len(), 2);
        assert!(first.iter().all(|(h, _)| *h != tx_a2.hash()));
        assert_eq!(pool.len(), 1);

        // Next commit drains the final surviving tx and frees sender counts cleanly.
        let second = pool.drain_mature(61).expect("second drain");
        assert_eq!(second.len(), 1);
        assert_eq!(pool.len(), 0);
        let tx_a4 = make_nvb_tx_with(15, sender_a, 80, 120);
        assert!(pool.escrow(&tx_a4, 61).expect("sender slot released"));
    }

    #[test]
    fn deferred_relay_persists_across_restarts_and_drains_mature_transactions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("deferred-relay.log");
        let tx_early = make_nvb_tx(1, 50);
        let tx_late = make_nvb_tx(2, 100);
        let early_hash = tx_early.hash();

        {
            let pool = DeferredRelayPool::open(&path, DEFAULT_MAX_DEFERRED_TXS).expect("open");
            assert!(pool.escrow(&tx_early, 10).expect("escrow early"));
            assert!(!pool.escrow(&tx_early, 10).expect("dedup early"));
            assert!(pool.escrow(&tx_late, 10).expect("escrow late"));
            assert!(pool.escrow(&make_nvb_tx(3, 5), 10).is_err());
            assert_eq!(pool.len(), 2);
        }

        let reopened = DeferredRelayPool::open(&path, DEFAULT_MAX_DEFERRED_TXS).expect("reopen");
        assert_eq!(reopened.len(), 2);
        assert!(reopened.drain_mature(49).expect("drain 49").is_empty());
        let mature = reopened.drain_mature(50).expect("drain 50");
        assert_eq!(mature.len(), 1);
        assert_eq!(mature[0].0, early_hash);
        assert_eq!(reopened.len(), 1);
    }

    #[test]
    fn rpc_deferred_relay_protects_escrow_write_endpoint() {
        let handlers = RpcServerDeferredRelay::register_handlers();
        assert_eq!(handlers.len(), 2);
        assert!(!handlers[0].descriptor().requires_auth());
        assert_eq!(handlers[0].descriptor().name, "getdeferredtransactioncount");
        assert!(handlers[1].descriptor().requires_auth());
        assert_eq!(handlers[1].descriptor().name, "senddeferredtransaction");
    }

    #[test]
    fn test_peek_and_ack_preserves_unrelayed_tx() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("peek-ack.jsonl");
        let tx = make_nvb_tx(7, 50);
        let hash = tx.hash();
        let pool = DeferredRelayPool::open(&path, 16).expect("open");
        assert!(pool.escrow(&tx, 10).expect("escrow"));

        let mature = pool.peek_mature(50).expect("peek");
        assert_eq!(mature.len(), 1);
        assert_eq!(mature[0].0, hash);
        // Unacknowledged tx must stay in escrow and survive reopen.
        assert_eq!(pool.len(), 1);
        drop(pool);

        let reopened = DeferredRelayPool::open(&path, 16).expect("reopen");
        assert_eq!(reopened.len(), 1);
        let again = reopened.peek_mature(51).expect("peek again");
        assert_eq!(again.len(), 1);
        reopened.ack_relayed(&hash).expect("ack");
        assert_eq!(reopened.len(), 0);
        assert!(reopened.peek_mature(52).expect("empty").is_empty());
    }

    #[test]
    fn test_deferred_journal_compacts_dead_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("compact.jsonl");
        let pool = DeferredRelayPool::open_with_limits(&path, 512, 512, 16).expect("open");
        for i in 0..128u32 {
            let tx = make_nvb_tx(i, 50);
            assert!(pool.escrow(&tx, 10).expect("escrow"));
            pool.ack_relayed(&tx.hash()).expect("ack");
        }
        assert_eq!(pool.len(), 0);
        assert_eq!(std::fs::metadata(&path).expect("meta").len(), 0);
    }

    #[test]
    fn test_deferred_relay_h_plus_1_toctou_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("toctou.jsonl");
        let tx = make_nvb_tx(9, 11);
        let pool = DeferredRelayPool::open(&path, 16).expect("open");
        // Block 11 committed before escrow locked `inner` with stale tip 10.
        assert!(pool.peek_mature(11).expect("peek").is_empty());
        let err = pool
            .escrow(&tx, 10)
            .expect_err("stale tip 10 must see committed height 11");
        assert!(matches!(
            err,
            DeferredRelayError::AlreadyMature {
                tip: 11,
                height: 11
            }
        ));
    }
}
