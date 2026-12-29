//! RPC invocation sessions mirroring `Neo.Plugins.RpcServer.Session`.

use parking_lot::{Mutex, MutexGuard};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use neo_execution::application_engine::ApplicationEngine;
use neo_execution::iterators::iterator::StorageIterator as _;
use neo_execution::iterators::{IteratorInterop, StorageIterator};
use neo_execution::native::PolicyContract;
use neo_execution::native::ledger_contract::{LedgerContract, PREFIX_BLOCK, PREFIX_CURRENT_BLOCK};
use neo_primitives::CallFlags;
use neo_primitives::TriggerType;
use neo_primitives::UInt160;
use neo_primitives::UInt256;
use neo_primitives::Verifiable;
use neo_protocol::payloads::block::Block;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::payloads::{Header, Signer};
use neo_protocol::witness::Witness;
use neo_storage::StorageKey;
use neo_storage::persistence::{StoreCache, data_cache::DataCacheConfig};
use neo_system::NeoSystem;
use neo_vm::StackItem;
use neo_vm::stack_item::InteropInterface as VmInteropInterface;
use uuid::Uuid;

use crate::diagnostic::Diagnostic;
use crate::rpc_helpers::internal_error;
use crate::rpc_server_blockchain::RpcServerBlockchain;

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
    // Only repeated top-level invoke results need an alias. The map is
    // populated before publication, and traversal shares the original cursor.
    iterator_aliases: HashMap<Uuid, Uuid>,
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

/// Local projection used by RPC simulations and tracker balance queries.
pub(crate) fn dummy_persisting_block(previous: &Header, hash: UInt256, interval: u32) -> Block {
    let mut block = Block::new();
    block.header.set_index(previous.index().wrapping_add(1));
    block.header.set_prev_hash(hash);
    block
        .header
        .set_timestamp(previous.timestamp().wrapping_add(u64::from(interval)));
    block.header.set_next_consensus(*previous.next_consensus());
    block.header.witness = Witness::empty();
    block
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
        // Read the clock and transaction validity from the very same view the VM
        // executes against. Missing or invalid chain metadata cannot be simulated.
        let snapshot = system.store().try_snapshot().map_err(internal_error)?;
        let tip = StorageKey::create(LedgerContract::ID, PREFIX_CURRENT_BLOCK)
            .with_serialized_bytes(|key| {
                snapshot.with_raw_value(key, LedgerContract::decode_current_block_state)
            })
            .transpose()
            .map_err(internal_error)?
            .ok_or_else(|| internal_error("Ledger current-block pointer is missing"))?;
        let (increment, interval) = PolicyContract::rpc_invocation_parameters_snapshot(
            snapshot.as_ref(),
            system.settings(),
        )
        .map_err(internal_error)?;
        let previous = StorageKey::create_with_uint256(LedgerContract::ID, PREFIX_BLOCK, &tip.hash)
            .with_serialized_bytes(|key| {
                snapshot.with_raw_value(key, RpcServerBlockchain::decode_stored_header)
            })
            .transpose()?
            .ok_or_else(|| internal_error("Ledger current header is missing"))?;
        let store_cache = StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_hot_key_cache: false,
                ..DataCacheConfig::default()
            },
        );

        // C# RpcServer.GetApplicationEngine always supplies a Transaction container
        // (even without explicit signers) and a dummy persisting block.
        let mut tx = Transaction::new();
        tx.set_version(0);
        tx.set_nonce(neo_primitives::random::random_u32());
        // Match v3.11.6 unchecked arithmetic only on these synthetic RPC objects.
        tx.set_valid_until_block(tip.index.wrapping_add(increment));
        tx.set_attributes(Vec::<TransactionAttribute>::new());
        tx.set_script(script.clone());
        if let Some(signer_list) = signers {
            let signer_count = signer_list.len();
            tx.set_signers(signer_list);
            if let Some(ws) = witnesses {
                tx.set_witnesses(ws);
            } else {
                tx.set_witnesses(vec![Witness::new(); signer_count]);
            }
        } else {
            tx.set_signers(vec![Signer::new(
                UInt160::zero(),
                neo_primitives::WitnessScope::NONE,
            )]);
            tx.set_witnesses(witnesses.unwrap_or_default());
        }
        let tx_container = Some(Arc::new(tx) as Arc<dyn Verifiable>);

        let block = dummy_persisting_block(&previous, tip.hash, interval);

        Self::new_inner(
            system,
            store_cache,
            script,
            tx_container,
            Some(block),
            gas_limit,
            diagnostic,
        )
    }

    pub(crate) fn dummy_persisting_block_for_snapshot(
        snapshot: &neo_storage::persistence::StoreCache,
        settings: &neo_protocol::ProtocolSettings,
    ) -> Result<Block, crate::rpc_error::RpcError> {
        let ledger = LedgerContract::new();
        let current_index = ledger.current_index(snapshot).map_err(internal_error)?;
        let current_hash = ledger
            .get_block_hash_by_index(snapshot, current_index)
            .map_err(internal_error)?
            .ok_or_else(|| internal_error("Ledger current-block hash is missing"))?;
        let previous = ledger
            .get_trimmed_block(snapshot, &current_hash)
            .map_err(internal_error)?
            .ok_or_else(|| internal_error("Ledger current header is missing"))?
            .header;
        let interval =
            PolicyContract::rpc_milliseconds_per_block_cache(snapshot.data_cache(), settings)
                .ok_or_else(|| internal_error("Invalid Policy value for milliseconds_per_block"))?;
        Ok(dummy_persisting_block(&previous, current_hash, interval))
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
        let store_cache = system.try_read_snapshot().map_err(internal_error)?;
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
        let snapshot_cache = store_cache.data_cache_arc();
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
            iterator_aliases: HashMap::new(),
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

        self.register_new_iterator(iterator_id)
    }

    /// Neo issues a fresh handle for each top-level occurrence of a cursor.
    pub(crate) fn register_result_iterator(&mut self, iterator_id: u32) -> Option<Uuid> {
        if let Some(&canonical) = self.iterator_lookup.get_mut().get(&iterator_id) {
            let id = Uuid::new_v4();
            self.iterator_aliases.insert(id, canonical);
            return Some(id);
        }
        self.register_new_iterator(iterator_id)
    }

    fn register_new_iterator(&self, iterator_id: u32) -> Option<Uuid> {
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
        if max_items > 0
            && let Err(err) = self.snapshot.try_prepare_read()
        {
            tracing::warn!(
                target: "neo::rpc",
                error = %err,
                "failed to prepare snapshot read for iterator drain"
            );
            return None;
        }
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
        let iterator_id = self
            .iterator_aliases
            .get(iterator_id)
            .unwrap_or(iterator_id);
        let mut iterators = self.iterators.lock();
        let Some(entry) = iterators.get_mut(iterator_id) else {
            return Err(crate::rpc_error::RpcError::unknown_iterator());
        };
        if count > 0 {
            self.snapshot.try_prepare_read().map_err(internal_error)?;
        }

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
    use neo_storage::StorageItem;
    use neo_vm::OpCode;

    #[tokio::test(flavor = "multi_thread")]
    async fn session_registers_and_traverses_storage_iterator() {
        let system = test_system();
        let mut session = Session::new(
            system.clone(),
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

        let alias = session.register_result_iterator(iterator_id).unwrap();
        assert_ne!(uuid_first, alias);
        assert_eq!(
            session.register_iterator_interface(&interop),
            Some(uuid_first)
        );

        let values = session.traverse_iterator(&uuid_first, 1).unwrap();
        assert_eq!(values.len(), 1);
        assert!(matches!(values[0], StackItem::Struct(_)));
        let next = session.traverse_iterator(&alias, 10).unwrap();
        assert_eq!(next.len(), 1);
        assert_ne!(values[0], next[0]);

        let tail = session
            .traverse_iterator(&uuid_first, 10)
            .expect("traverse iterator exhausted");
        assert!(tail.is_empty());

        // Neither an empty request nor a depleted iterator may act as a keepalive.
        let server = crate::rpc_server::RpcServer::new(
            system,
            crate::RpcServerConfig {
                session_enabled: true,
                ..Default::default()
            },
        );
        let handlers = crate::RpcServerSmartContract::register_handlers();
        let traverse = crate::test_support::find_handler(&handlers, "traverseiterator");
        let before = Instant::now() - Duration::from_secs(1);
        *session.idle_since.lock() = before;
        let id = server.store_session(session).unwrap();
        for count in [-1, 0, 1] {
            let args = [
                id.to_string().into(),
                alias.to_string().into(),
                count.into(),
            ];
            assert_eq!(
                (traverse.callback())(&server, &args).unwrap(),
                serde_json::json!([])
            );
            assert_eq!(
                server.with_session_mut(&id, |s| *s.idle_since.lock()),
                Some(before)
            );
        }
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn invocation_clock_and_vm_share_one_policy_view() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let system = test_system();
        let tip = system.context().genesis_block();
        let policy = |prefix| StorageKey::create(PolicyContract::ID, prefix);
        let stage = |ms: u32, increment: u32| {
            let mut state = system.context().store_snapshot_cache();
            for (prefix, value) in [
                (21, ms.to_le_bytes().to_vec()),
                (22, increment.to_le_bytes().to_vec()),
                (23, vec![0xff]), // An unrelated, damaged traceability setting.
            ] {
                let key = policy(prefix);
                let item = StorageItem::from_bytes(value);
                if state.get(&key).is_some() {
                    state.try_update(key, item).unwrap();
                } else {
                    state.try_add(key, item).unwrap();
                }
            }
            state
        };
        stage(7_000, 400).commit();
        let next = Mutex::new(Some(stage(8_000, 500)));
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        system.store().on_new_snapshot(Box::new(move |_, _| {
            observed.fetch_add(1, SeqCst);
            if let Some(mut state) = next.lock().take() {
                state.commit();
            }
        }));

        let mut script = neo_vm::ScriptBuilder::new();
        script.emit_syscall("System.Runtime.GetTime").unwrap();
        script.emit_opcode(OpCode::RET);
        for (ms, increment) in [(7_000_u32, 400), (8_000, 500)] {
            let session = Session::new(
                system.clone(),
                script.to_array(),
                None,
                None,
                100_000_000,
                None,
            )
            .unwrap();
            assert_eq!(count.swap(0, SeqCst), 1);
            let engine = session.engine();
            let block = engine.persisting_block().unwrap();
            let time = tip.header.timestamp() + u64::from(ms);
            assert_eq!(block.header.timestamp(), time);
            assert_eq!(block.header.next_consensus(), tip.header.next_consensus());
            assert_eq!(
                engine.result_stack().peek(0).unwrap().as_int().unwrap(),
                num_bigint::BigInt::from(time)
            );
            let tx = engine
                .script_container()
                .unwrap()
                .as_any()
                .downcast_ref::<Transaction>()
                .unwrap();
            assert_eq!(tx.valid_until_block(), increment);
            assert_eq!(
                session.snapshot().get(&policy(21)).unwrap().value(),
                ms.to_le_bytes()
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn invocation_rejects_bad_policy_or_missing_header_and_recovers() {
        let system = test_system();
        let invoke = || {
            Session::new(
                system.clone(),
                vec![OpCode::RET.byte()],
                None,
                None,
                100_000_000,
                None,
            )
        };
        let tip = system.context().genesis_block();
        let key = StorageKey::create_with_uint256(LedgerContract::ID, PREFIX_BLOCK, &tip.hash());
        let mut state = system.context().store_snapshot_cache();
        let header = state.get(&key).unwrap();
        state.try_delete(key.clone()).unwrap();
        state.commit();
        assert_eq!(invoke().err().unwrap().code(), -32603);
        let mut state = system.context().store_snapshot_cache();
        state.try_add(key, header).unwrap();
        state.commit();
        assert!(invoke().is_ok());
        for prefix in [21, 22] {
            let key = StorageKey::create(PolicyContract::ID, prefix);
            let mut state = system.context().store_snapshot_cache();
            let bad = StorageItem::from_bytes(vec![0xff]);
            if state.get(&key).is_some() {
                state.try_update(key.clone(), bad).unwrap();
            } else {
                state.try_add(key.clone(), bad).unwrap();
            }
            state.commit();
            assert_eq!(invoke().err().unwrap().code(), -32603);
            let mut state = system.context().store_snapshot_cache();
            state.try_delete(key).unwrap();
            state.commit();
            assert!(invoke().is_ok());
        }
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
