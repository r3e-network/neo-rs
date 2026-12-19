//! RPC invocation sessions mirroring `Neo.Plugins.RpcServer.Session`.

use parking_lot::{Mutex, MutexGuard};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use neo_execution::application_engine::ApplicationEngine;
use neo_execution::iterators::iterator::StorageIterator as _;
use neo_execution::iterators::{IteratorInterop, StorageIterator};
use neo_execution::native::ledger_contract::LedgerContract;
use neo_primitives::CallFlags;
use neo_primitives::TriggerType;
use neo_primitives::UInt160;
use neo_primitives::Verifiable;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::block::Block;
use neo_protocol::payloads::header::Header;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::witness::Witness;
use neo_storage::persistence::StoreCache;
use neo_system::NeoSystem;
use neo_vm::StackItem;
use neo_vm::stack_item::InteropInterface as VmInteropInterface;
use uuid::Uuid;

use crate::diagnostic::Diagnostic;

/// Default wall-clock budget for non-replay RPC VM trial execution (`invoke*`, `/mcp`, `debugtrace`).
pub(crate) const DEFAULT_RPC_VM_TIMEOUT: Duration = Duration::from_millis(200);

/// Trait representing an iterator stored within an RPC session.
pub(crate) trait SessionIterator: Send {
    fn next(&mut self) -> bool;
    fn value(&self) -> StackItem;
    fn dispose(&mut self);
}

/// Wrapper storing iterator instances with automatic disposal.
struct IteratorEntry {
    inner: Box<dyn SessionIterator>,
}

impl IteratorEntry {
    fn next(&mut self) -> bool {
        self.inner.next()
    }

    fn value(&self) -> StackItem {
        self.inner.value()
    }

    fn dispose(&mut self) {
        self.inner.dispose();
    }
}

impl Drop for IteratorEntry {
    fn drop(&mut self) {
        self.dispose();
    }
}

/// Represents an invocation session that can retain iterators between RPC calls.
pub struct Session {
    script: Vec<u8>,
    snapshot: StoreCache,
    engine: Mutex<ApplicationEngine>,
    diagnostic: Mutex<Option<Diagnostic>>,
    iterators: Mutex<HashMap<Uuid, IteratorEntry>>,
    iterator_lookup: Mutex<HashMap<u32, Uuid>>,
    drained_iterators: Mutex<HashSet<u32>>,
    /// Last activity instant used for the idle timeout.
    idle_since: Mutex<Instant>,
    /// Creation instant used for the absolute lifetime cap that activity can
    /// never extend.
    created_at: Instant,
    /// Identity of the client that created the session (peer address or
    /// connection key), used to enforce per-client session quotas.
    client_key: Option<String>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("script_len", &self.script.len())
            .field("created_at", &self.created_at)
            .field("client_key", &self.client_key)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct StorageSessionIterator {
    iterator: StorageIterator,
}

impl StorageSessionIterator {
    const fn new(iterator: StorageIterator) -> Self {
        Self { iterator }
    }
}

impl SessionIterator for StorageSessionIterator {
    fn next(&mut self) -> bool {
        self.iterator.next()
    }

    fn value(&self) -> StackItem {
        self.iterator.value()
    }

    fn dispose(&mut self) {
        self.iterator.dispose();
    }
}

impl Session {
    /// Executes `script` inside a stateful VM session and retains any resulting iterators.
    pub fn new(
        system: Arc<NeoSystem>,
        script: Vec<u8>,
        signers: Option<Vec<Signer>>,
        witnesses: Option<Vec<Witness>>,
        gas_limit: i64,
        diagnostic: Option<Diagnostic>,
    ) -> Result<Self, crate::rpc_error::RpcError> {
        let store_cache = system.store_cache();
        let ledger = LedgerContract::new();
        let settings = system.settings();
        let current_index = ledger.current_index(&store_cache).unwrap_or(0);

        // C# RpcServer.GetApplicationEngine always supplies a Transaction container
        // (even without explicit signers) and a dummy persisting block.
        let mut tx = Transaction::new();
        tx.set_version(0);
        tx.set_nonce(neo_primitives::random::random_u32());
        let valid_until = current_index.saturating_add(system.max_valid_until_block_increment());
        tx.set_valid_until_block(valid_until);
        tx.set_attributes(Vec::<TransactionAttribute>::new());
        tx.set_script(script.clone());
        if let Some(signer_list) = &signers {
            tx.set_signers(signer_list.clone());
            if let Some(ws) = &witnesses {
                tx.set_witnesses(ws.clone());
            } else {
                tx.set_witnesses(vec![Witness::new(); signer_list.len()]);
            }
        } else {
            tx.set_signers(vec![Signer::new(
                UInt160::zero(),
                neo_primitives::WitnessScope::NONE,
            )]);
            tx.set_witnesses(witnesses.unwrap_or_default());
        }
        let tx_container = Some(Arc::new(tx) as Arc<dyn Verifiable>);

        let dummy_block = {
            let mut header = Header::new();
            header.set_nonce(0);
            header.set_next_consensus(UInt160::zero());
            header.set_primary_index(0);
            header.witness = Witness::empty();
            if let Ok(prev_hash) = ledger.current_hash(store_cache.data_cache())
                && let Ok(Some(prev_block)) =
                    ledger.get_trimmed_block(store_cache.data_cache(), &prev_hash)
            {
                header.set_index(prev_block.header.index().saturating_add(1));
                header.set_prev_hash(prev_hash);
                header.set_timestamp(
                    prev_block
                        .header
                        .timestamp()
                        .saturating_add(u64::from(settings.milliseconds_per_block)),
                );
            } else {
                header.set_index(current_index.saturating_add(1));
            }
            let mut block = Block::new();
            block.header = header;
            Some(block)
        };

        Self::new_inner(
            system,
            store_cache,
            script,
            tx_container,
            dummy_block,
            gas_limit,
            diagnostic,
        )
    }

    /// Executes an existing on-chain transaction preserving its real hash,
    /// attributes, signers, witnesses, and persisting block header for replay tracing.
    pub fn new_for_transaction_replay(
        system: Arc<NeoSystem>,
        tx: Transaction,
        persisting_block: Option<Block>,
        gas_limit: i64,
        diagnostic: Option<Diagnostic>,
    ) -> Result<Self, crate::rpc_error::RpcError> {
        let store_cache = system.store_cache();
        let script = tx.script().to_vec();
        let tx_container = Some(Arc::new(tx) as Arc<dyn Verifiable>);
        Self::new_inner(
            system,
            store_cache,
            script,
            tx_container,
            persisting_block,
            gas_limit,
            diagnostic,
        )
    }

    fn new_inner(
        system: Arc<NeoSystem>,
        store_cache: StoreCache,
        script: Vec<u8>,
        tx_container: Option<Arc<dyn Verifiable>>,
        persisting_block: Option<Block>,
        gas_limit: i64,
        diagnostic: Option<Diagnostic>,
    ) -> Result<Self, crate::rpc_error::RpcError> {
        let snapshot_cache = Arc::new(store_cache.data_cache().clone());
        let diagnostic_box = diagnostic
            .clone()
            .map(|diag| Box::new(diag) as Box<dyn neo_execution::diagnostic::Diagnostic>);

        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            tx_container,
            Arc::clone(&snapshot_cache),
            persisting_block,
            system.settings().clone(),
            gas_limit,
            diagnostic_box,
            neo_execution::native::composition::default_native_services(),
        )
        .map_err(|err| {
            crate::rpc_error::RpcError::internal_server_error().with_data(err.to_string())
        })?;

        engine
            .load_script(script.clone(), CallFlags::ALL, None)
            .map_err(|err| {
                crate::rpc_error::RpcError::internal_server_error().with_data(err.to_string())
            })?;
        // Non-replay RPC trial execution cap: never applied to block persistence.
        engine.set_execution_deadline(Some(Instant::now() + DEFAULT_RPC_VM_TIMEOUT));
        engine.execute_allow_fault();

        Ok(Self {
            script,
            snapshot: store_cache,
            engine: Mutex::new(engine),
            diagnostic: Mutex::new(diagnostic),
            iterators: Mutex::new(HashMap::new()),
            iterator_lookup: Mutex::new(HashMap::new()),
            drained_iterators: Mutex::new(HashSet::new()),
            idle_since: Mutex::new(Instant::now()),
            created_at: Instant::now(),
            client_key: None,
        })
    }

    /// Returns the script executed by this session.
    pub fn script(&self) -> &[u8] {
        &self.script
    }

    /// Locks and returns the session's [`ApplicationEngine`].
    pub fn engine(&self) -> MutexGuard<'_, ApplicationEngine> {
        self.engine.lock()
    }

    /// Drops retained diagnostic trace state so long-lived iterator sessions do
    /// not pin invocation trace trees in memory.
    pub fn clear_diagnostic(&self) {
        *self.diagnostic.lock() = None;
    }

    /// Locks and returns mutable access to the session's [`ApplicationEngine`].
    pub fn engine_mut(&self) -> MutexGuard<'_, ApplicationEngine> {
        self.engine()
    }

    /// Returns a clone of the optional execution diagnostic attached to this session.
    pub fn diagnostic(&self) -> Option<Diagnostic> {
        self.diagnostic.lock().clone()
    }

    /// Returns the snapshot cache backing this session.
    pub const fn snapshot(&self) -> &StoreCache {
        &self.snapshot
    }

    /// Returns `true` if the session currently retains any registered iterators.
    pub fn has_iterators(&self) -> bool {
        !self.iterators.lock().is_empty()
    }

    /// Registers a VM iterator interop handle and returns its session-scoped UUID.
    pub fn register_iterator_interface(
        &self,
        interface: &Arc<dyn VmInteropInterface>,
    ) -> Option<Uuid> {
        let iterator_interop = interface.as_any().downcast_ref::<IteratorInterop>()?;
        let iterator_id = iterator_interop.id();

        if let Some(existing) = self.iterator_lookup.lock().get(&iterator_id).copied() {
            return Some(existing);
        }

        let iterator = {
            let mut engine_guard = self.engine.lock();
            engine_guard.take_storage_iterator(iterator_id)?
        };

        let uuid = Uuid::new_v4();
        self.iterators.lock().insert(
            uuid,
            IteratorEntry {
                inner: Box::new(StorageSessionIterator::new(iterator)),
            },
        );
        self.iterator_lookup.lock().insert(iterator_id, uuid);

        Some(uuid)
    }

    /// Drains up to `max_items` values from a VM iterator interop handle and reports whether
    /// additional items remain (`truncated`), disposing the iterator immediately afterwards.
    pub fn drain_iterator_interface(
        &self,
        interface: &Arc<dyn VmInteropInterface>,
        max_items: usize,
    ) -> Option<(Vec<StackItem>, bool)> {
        let iterator_interop = interface.as_any().downcast_ref::<IteratorInterop>()?;
        let iterator_id = iterator_interop.id();

        let existing_uuid = self.iterator_lookup.lock().remove(&iterator_id);
        let mut entry = if let Some(uuid) = existing_uuid {
            self.iterators.lock().remove(&uuid)?
        } else {
            let taken = {
                let mut engine_guard = self.engine.lock();
                engine_guard.take_storage_iterator(iterator_id)
            };
            if let Some(iterator) = taken {
                IteratorEntry {
                    inner: Box::new(StorageSessionIterator::new(iterator)),
                }
            } else if self.drained_iterators.lock().contains(&iterator_id) {
                return Some((Vec::new(), false));
            } else {
                return None;
            }
        };
        self.drained_iterators.lock().insert(iterator_id);

        let mut items = Vec::with_capacity(max_items.min(1024));
        while items.len() < max_items && entry.next() {
            items.push(entry.value());
        }
        let truncated = entry.next();
        Some((items, truncated))
    }

    /// Advances the iterator identified by `iterator_id` up to `count` items and returns them.
    pub fn traverse_iterator(
        &self,
        iterator_id: &Uuid,
        count: usize,
    ) -> Result<Vec<StackItem>, crate::rpc_error::RpcError> {
        let mut iterators = self.iterators.lock();
        let Some(entry) = iterators.get_mut(iterator_id) else {
            return Err(crate::rpc_error::RpcError::unknown_iterator());
        };

        let mut remaining = count;
        let mut values = Vec::new();
        while remaining > 0 && entry.next() {
            values.push(entry.value());
            remaining -= 1;
        }
        Ok(values)
    }

    /// Records successful activity, extending the idle timeout only.
    ///
    /// The absolute lifetime cap (`created_at`) is deliberately untouched.
    pub fn touch_idle(&self) {
        let mut idle_since = self.idle_since.lock();
        *idle_since = Instant::now();
    }

    /// Binds the creating client's identity to this session.
    pub fn set_client_key(&mut self, client_key: impl Into<String>) {
        self.client_key = Some(client_key.into());
    }

    /// Returns the client identity bound at creation time.
    #[must_use]
    pub fn client_key(&self) -> Option<&str> {
        self.client_key.as_deref()
    }

    /// Whether the session exceeded either the idle timeout or the absolute
    /// lifetime cap.
    #[must_use]
    pub fn is_expired(&self, idle_timeout: Duration, max_lifetime: Duration) -> bool {
        self.created_at.elapsed() >= max_lifetime
            || self.idle_since.lock().elapsed() >= idle_timeout
    }

    /// Releases the session snapshot's pinned MVCC read-only transaction if it
    /// has been held at least `max_age` (prevents `MDBX_MAP_FULL` freelist bloat
    /// from idle RPC sessions).
    pub fn release_stale_read_pin(&self, max_age: Duration) -> bool {
        self.snapshot.release_read_pin_if_older_than(max_age)
    }
}

// THREAD SAFETY
//
// `ApplicationEngine` owns its `ExecutionEngine` by value without self-referential
// host pointers (scoped `execute_with_host` borrows the host only for the duration
// of execution), so both types are naturally `Send` with zero `unsafe`. All mutable
// state in `Session` is guarded by `parking_lot::Mutex`, so `Session` is naturally
// `Send + Sync` without manual unsafe impls.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_system;
    use neo_primitives::FindOptions;
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::OpCode;

    #[tokio::test(flavor = "multi_thread")]
    async fn session_registers_and_traverses_storage_iterator() {
        let system = test_system();
        let session = Session::new(
            system,
            vec![OpCode::RET.byte()],
            None,
            None,
            100_000_000,
            None,
        )
        .expect("session");

        let entries = vec![
            (
                StorageKey::new(1, vec![0x01]),
                StorageItem::from_bytes(vec![0xAA]),
            ),
            (
                StorageKey::new(1, vec![0x02]),
                StorageItem::from_bytes(vec![0xBB]),
            ),
        ];
        let iterator = StorageIterator::new(entries, 0, FindOptions::None);
        let iterator_id = {
            let mut engine = session.engine_mut();
            engine
                .store_storage_iterator(iterator)
                .expect("store iterator")
        };

        let interop = Arc::new(IteratorInterop::new(iterator_id)) as Arc<dyn VmInteropInterface>;
        let uuid_first = session
            .register_iterator_interface(&interop)
            .expect("iterator registered");
        let uuid_second = session
            .register_iterator_interface(&interop)
            .expect("iterator re-registered");
        assert_eq!(uuid_first, uuid_second);
        assert!(session.has_iterators());

        let values = session
            .traverse_iterator(&uuid_first, 10)
            .expect("traverse iterator");
        assert_eq!(values.len(), 2);
        assert!(matches!(values[0], StackItem::Struct(_)));

        let tail = session
            .traverse_iterator(&uuid_first, 10)
            .expect("traverse iterator exhausted");
        assert!(tail.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn absolute_lifetime_cannot_be_extended_by_activity() {
        let system = test_system();
        let mut session = Session::new(
            system,
            vec![OpCode::RET.byte()],
            None,
            None,
            100_000_000,
            None,
        )
        .expect("session");

        let idle = Duration::from_secs(60);
        let max_lifetime = Duration::from_secs(300);
        assert!(!session.is_expired(idle, max_lifetime));
        session.touch_idle();
        assert!(!session.is_expired(idle, max_lifetime));

        // R-7(b): activity refreshes the idle timeout but must never extend
        // the absolute lifetime measured from creation.
        session.created_at = Instant::now() - Duration::from_secs(301);
        assert!(session.is_expired(idle, max_lifetime));
        session.touch_idle();
        assert!(
            session.is_expired(idle, max_lifetime),
            "idle refresh must not extend the absolute lifetime"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_without_signers_provides_dummy_tx_and_persisting_block() {
        let system = test_system();
        let ledger = neo_execution::native::ledger_contract::LedgerContract::new();
        let store_cache = system.store_cache();
        let tip_index = ledger.current_index(&store_cache).unwrap_or(0);

        let mut sb = neo_vm::ScriptBuilder::new();
        sb.emit_syscall("System.Runtime.GetScriptContainer")
            .unwrap();
        sb.emit_syscall("System.Runtime.GetTime").unwrap();
        sb.emit_opcode(OpCode::RET);

        let session = Session::new(system, sb.to_array(), None, None, 100_000_000, None)
            .expect("session with default container and dummy persisting block");

        let engine = session.engine();
        assert_eq!(engine.state(), neo_vm::VmState::HALT);
        assert_eq!(engine.result_stack().len(), 2);
        let dummy_time = engine.result_stack().peek(0).unwrap().as_int().unwrap();
        assert!(dummy_time >= num_bigint::BigInt::from(0u8));
        let container_arr = engine.result_stack().peek(1).unwrap().as_array().unwrap();
        assert!(!container_arr.is_empty());
        assert_eq!(
            engine
                .persisting_block()
                .expect("dummy persisting block")
                .header
                .index(),
            tip_index + 1
        );
    }
}
