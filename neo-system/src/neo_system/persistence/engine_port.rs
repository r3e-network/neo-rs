use super::*;

const MAX_POOLED_ENGINES: usize = 32;
const MAX_POOLED_TX_OVERLAYS: usize = 16;
pub(super) type NativeEnginePool = Arc<Mutex<Vec<ApplicationEngine>>>;
pub(super) type TxOverlayPool = Arc<Mutex<Vec<PersistenceDataCache>>>;

pub(super) struct SystemEngineFactory {
    pub(super) settings: Arc<neo_protocol::ProtocolSettings>,
    pub(super) native_services: EngineNativeServices,
    pub(super) native_method_cache: NativeCacheHandle,
    pub(super) native_engine_pool: Option<NativeEnginePool>,
    pub(super) tx_overlay_pool: Option<TxOverlayPool>,
    pub(super) recorder: Arc<ExecutionRecorder>,
    pub(super) execution_mode: ExecutionMode,
    pub(super) stats: Arc<ExecutionStats>,
    pub(super) hybrid_fast_ctx: std::sync::OnceLock<Option<hybrid_fast_op::HybridBlockFastContext>>,
    pub(super) state_reads_collector: Option<Arc<neo_storage::BlockStateReadsCollector>>,
}

impl SystemEngineFactory {
    fn payload_block(&self, block: &Arc<Block>) -> Arc<Block> {
        Arc::clone(block)
    }

    fn engine_port(
        &self,
        mut engine: ApplicationEngine,
        native_engine_pool: Option<NativeEnginePool>,
    ) -> SystemEnginePort {
        engine.set_suppress_unobserved_notifications(
            !self.recorder.should_materialize_executed()
                && self.execution_mode != ExecutionMode::Verify,
        );
        if self.stats.profiling_enabled.load(Ordering::Relaxed) {
            engine.set_profiler(Some(Arc::clone(&self.stats)
                as Arc<dyn neo_execution::application_engine::ApplicationEngineProfiler>));
        }
        SystemEnginePort {
            engine: Some(engine),
            native_engine_pool,
            recorder: Arc::clone(&self.recorder),
            execution_mode: self.execution_mode,
            stats: Arc::clone(&self.stats),
            script: None,
            script_deferred: false,
            relaxed_transfer: None,
            has_relaxed_transfer: false,
            trivial_ret: None,
            verification: None,
            verification_error: None,
            pending_capture: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn acquire_preloaded_engine(
        &self,
        trigger: TriggerType,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot: Arc<PersistenceDataCache>,
        payload_block: Arc<neo_protocol::payloads::Block>,
        gas_limit: i64,
        seeded: &SeededNativeContracts,
        cache: &NativeCacheHandle,
    ) -> Result<ApplicationEngine, LedgerError> {
        let pooled = self
            .native_engine_pool
            .as_ref()
            .and_then(|pool| pool.lock().pop())
            .and_then(|mut engine| {
                engine
                    .try_reset_for_next_execution(
                        trigger,
                        script_container.clone(),
                        Arc::clone(&snapshot),
                        Arc::clone(&payload_block),
                        gas_limit,
                        seeded,
                        Arc::clone(cache),
                    )
                    .then_some(engine)
            });
        match pooled {
            Some(engine) => Ok(engine),
            None => ApplicationEngine::new_with_preloaded_native_shared(
                trigger,
                script_container,
                snapshot,
                Some(payload_block),
                Arc::clone(&self.settings),
                gas_limit,
                seeded.clone(),
                Arc::clone(cache),
                None,
                self.native_services.clone(),
            )
            .map_err(engine_error),
        }
    }
}

impl EngineFactory for SystemEngineFactory {
    fn open_on_persist(
        &self,
        snapshot: Arc<PersistenceDataCache>,
        block: Arc<Block>,
    ) -> Result<Box<dyn NativeEnginePort>, LedgerError> {
        snapshot.set_state_reads_collector(self.state_reads_collector.clone());
        let payload_block = self.payload_block(&block);
        let pooled = self
            .native_engine_pool
            .as_ref()
            .and_then(|pool| pool.lock().pop())
            .and_then(|mut engine| {
                engine
                    .try_reset_for_next_on_persist(
                        Arc::clone(&snapshot),
                        Arc::clone(&payload_block),
                    )
                    .then_some(engine)
            });
        let engine = match pooled {
            Some(engine) => engine,
            None => ApplicationEngine::new_with_shared_block_and_cache(
                TriggerType::OnPersist,
                None,
                snapshot,
                Some(payload_block),
                Arc::clone(&self.settings),
                TEST_MODE_GAS,
                Arc::clone(&self.native_method_cache),
                None,
                self.native_services.clone(),
            )
            .map_err(engine_error)?,
        };
        Ok(Box::new(
            self.engine_port(engine, self.native_engine_pool.clone()),
        ))
    }

    fn open_application(
        &self,
        container: Arc<dyn Verifiable>,
        snapshot: Arc<PersistenceDataCache>,
        block: Arc<Block>,
        system_fee: i64,
        seeded: &SeededNativeContracts,
        cache: &NativeCacheHandle,
    ) -> Result<Box<dyn ApplicationEnginePort>, LedgerError> {
        snapshot.set_state_reads_collector(self.state_reads_collector.clone());
        let payload_block = self.payload_block(&block);
        // Only `verify` dual-executes, so only it pays for an isolated source.
        let verification =
            self.execution_mode
                .requires_isolated_source()
                .then(|| VerificationContext {
                    container: Arc::clone(&container),
                    snapshot: Arc::clone(&snapshot),
                    payload_block: Arc::clone(&payload_block),
                    system_fee,
                    seeded: seeded.clone(),
                    cache: Arc::clone(cache),
                    settings: Arc::clone(&self.settings),
                    native_services: self.native_services.clone(),
                });
        let engine = self.acquire_preloaded_engine(
            TriggerType::Application,
            Some(container),
            snapshot,
            payload_block,
            system_fee,
            seeded,
            cache,
        )?;
        let pool_for_port = verification
            .is_none()
            .then(|| self.native_engine_pool.clone())
            .flatten();
        let mut port = self.engine_port(engine, pool_for_port);
        port.verification = verification;
        Ok(Box::new(port))
    }

    fn open_post_persist(
        &self,
        snapshot: Arc<PersistenceDataCache>,
        block: Arc<Block>,
        seeded: &SeededNativeContracts,
        cache: &NativeCacheHandle,
    ) -> Result<Box<dyn NativeEnginePort>, LedgerError> {
        snapshot.set_state_reads_collector(self.state_reads_collector.clone());
        let payload_block = self.payload_block(&block);
        let engine = self.acquire_preloaded_engine(
            TriggerType::PostPersist,
            None,
            snapshot,
            payload_block,
            TEST_MODE_GAS,
            seeded,
            cache,
        )?;
        Ok(Box::new(
            self.engine_port(engine, self.native_engine_pool.clone()),
        ))
    }

    fn try_execute_direct_fast_op(
        &self,
        tx: &neo_protocol::payloads::Transaction,
        tx_hash: &UInt256,
        container: &Arc<dyn Verifiable>,
        snapshot: &Arc<PersistenceDataCache>,
        block: &Arc<Block>,
        cache: &NativeCacheHandle,
        detailed: bool,
        defer_publish: bool,
        rw_set: Option<&mut neo_vm::RwSetTracker>,
    ) -> Result<Option<DirectFastOpOutcome>, LedgerError> {
        hybrid_fast_op::try_execute_direct_fast_op(
            self,
            tx,
            tx_hash,
            container,
            snapshot,
            block,
            cache,
            detailed,
            defer_publish,
            rw_set,
        )
    }

    fn acquire_child_overlay(
        &self,
        parent: &Arc<PersistenceDataCache>,
    ) -> Arc<PersistenceDataCache> {
        if let Some(pool) = &self.tx_overlay_pool
            && let Some(mut overlay) = pool.lock().pop()
            && overlay.reset_child_for_reuse(Arc::clone(parent))
        {
            return Arc::new(overlay);
        }
        Arc::new(parent.clone_cache_from_arc())
    }

    fn recycle_child_overlay(&self, overlay: Arc<PersistenceDataCache>) {
        if let Some(pool) = &self.tx_overlay_pool
            && let Ok(mut overlay) = Arc::try_unwrap(overlay)
            && overlay.detach_child_for_reuse()
        {
            let mut guard = pool.lock();
            if guard.len() < MAX_POOLED_TX_OVERLAYS {
                guard.push(overlay);
            }
        }
    }
}

#[derive(Clone)]
struct VerificationContext {
    container: Arc<dyn Verifiable>,
    snapshot: Arc<PersistenceDataCache>,
    payload_block: Arc<neo_protocol::payloads::Block>,
    system_fee: i64,
    seeded: SeededNativeContracts,
    cache: NativeCacheHandle,
    settings: Arc<neo_protocol::ProtocolSettings>,
    native_services: EngineNativeServices,
}

impl CanonicalVerificationSource for VerificationContext {
    fn execute_canonical(&self, script: &[u8]) -> Result<ApplicationEngine, String> {
        let isolated = Arc::new(self.snapshot.fork_isolated());
        let mut engine = ApplicationEngine::new_with_preloaded_native_shared(
            TriggerType::Application,
            Some(Arc::clone(&self.container)),
            isolated,
            Some(Arc::clone(&self.payload_block)),
            Arc::clone(&self.settings),
            self.system_fee,
            self.seeded.clone(),
            Arc::clone(&self.cache),
            None,
            self.native_services.clone(),
        )
        .map_err(|error| error.to_string())?;
        engine
            .load_script(script.to_vec(), CallFlags::ALL, None)
            .map_err(|error| error.to_string())?;
        engine.execute_allow_fault();
        Ok(engine)
    }
}

struct SystemEnginePort {
    engine: Option<ApplicationEngine>,
    native_engine_pool: Option<NativeEnginePool>,
    recorder: Arc<ExecutionRecorder>,
    execution_mode: ExecutionMode,
    stats: Arc<ExecutionStats>,
    script: Option<Vec<u8>>,
    script_deferred: bool,
    relaxed_transfer: Option<Box<neo_execution::application_engine::RelaxedTransferParams>>,
    has_relaxed_transfer: bool,
    trivial_ret: Option<neo_execution::application_engine::TrivialRetParams>,
    verification: Option<VerificationContext>,
    verification_error: Option<String>,
    pending_capture: Option<ApplicationExecuted>,
}

impl Drop for SystemEnginePort {
    fn drop(&mut self) {
        if let Some(pool) = &self.native_engine_pool
            && let Some(mut engine) = self.engine.take()
            && engine.can_reuse_for_next_block()
        {
            engine.detach_persisting_block();
            engine.release_snapshot_caches_for_pool();
            let mut guard = pool.lock();
            if guard.len() < MAX_POOLED_ENGINES {
                guard.push(engine);
            }
        }
    }
}

impl SystemEnginePort {
    fn engine(&self) -> &ApplicationEngine {
        self.engine.as_ref().expect("engine present")
    }

    fn engine_mut(&mut self) -> &mut ApplicationEngine {
        self.engine.as_mut().expect("engine present")
    }

    fn take_transaction_states(&mut self) -> LedgerTransactionStates {
        self.engine_mut()
            .take_state::<LedgerTransactionStates>()
            .unwrap_or_else(|| LedgerTransactionStates::new(Vec::new()))
    }

    fn store_relaxed_transfer_params(
        &mut self,
        params: neo_execution::application_engine::RelaxedTransferParams,
    ) {
        if let Some(slot) = &mut self.relaxed_transfer {
            **slot = params;
        } else {
            self.relaxed_transfer = Some(Box::new(params));
        }
        self.has_relaxed_transfer = true;
    }

    fn load_uncached_script(&mut self, script: Vec<u8>) -> Result<(), LedgerError> {
        self.has_relaxed_transfer = false;
        self.trivial_ret = None;
        self.script = None;
        self.script_deferred = false;
        self.engine_mut()
            .load_script(script, CallFlags::ALL, None)
            .map_err(engine_error)
    }

    fn execute_application(&mut self, borrowed_script: Option<&[u8]>) -> VmState {
        let effective_script = self.script.as_deref().or(borrowed_script);
        let request = ExecutionRequest {
            mode: self.execution_mode,
            transfer: None,
            relaxed_transfer: self
                .has_relaxed_transfer
                .then_some(self.relaxed_transfer.as_deref())
                .flatten(),
            trivial_ret: self.trivial_ret,
            script: effective_script,
            deferred_script: self.script_deferred.then_some(effective_script).flatten(),
            canonical_source: self
                .verification
                .as_ref()
                .map(|source| source as &dyn CanonicalVerificationSource),
            observer: Some(self.stats.as_ref() as &dyn ExecutionStrategyObserver),
        };
        let engine = self.engine.as_mut().expect("engine present");
        let ExecutionReport {
            state,
            strategy,
            verification_error,
        } = execute_application_script(engine, &request);
        self.stats
            .record_strategy_outcome(strategy, state, verification_error.as_deref());
        if let Some(message) = verification_error {
            self.verification_error = Some(message);
        }
        state
    }
}

impl NativeEnginePort for SystemEnginePort {
    fn native_on_persist(&mut self) -> Result<(), LedgerError> {
        self.engine_mut().native_on_persist().map_err(engine_error)
    }

    fn native_post_persist(&mut self) -> Result<(), LedgerError> {
        self.engine_mut()
            .native_post_persist()
            .map_err(engine_error)
    }

    fn record_native_persist_success(&mut self) {
        self.engine_mut().record_native_persist_success();
    }

    fn set_transaction_states(&mut self, states: LedgerTransactionStates) {
        self.engine_mut().set_state(states);
    }

    fn take_transaction_states(&mut self) -> LedgerTransactionStates {
        SystemEnginePort::take_transaction_states(self)
    }

    fn seed_native_contracts(&self) -> SeededNativeContracts {
        self.engine().seeded_native_contracts_snapshot()
    }

    fn native_cache_handle(&self) -> NativeCacheHandle {
        self.engine().native_contract_cache_handle()
    }

    fn execution_receipt(&mut self) -> ExecutionReceipt {
        let engine = self.engine.as_mut().expect("engine present");
        self.recorder.capture(engine)
    }

    fn try_transition_to_post_persist(
        &mut self,
        states: LedgerTransactionStates,
    ) -> Option<LedgerTransactionStates> {
        let engine = self.engine_mut();
        engine.reset_for_post_persist();
        engine.set_state(states);
        None
    }
}

#[inline]
fn is_native_nep17_hash(bytes: &[u8]) -> bool {
    bytes == neo_execution::GasToken::contract_hash().as_bytes()
        || bytes == neo_execution::NeoToken::contract_hash().as_bytes()
}

impl ApplicationEnginePort for SystemEnginePort {
    fn execution_deadline(&mut self) -> Option<std::time::Instant> {
        self.engine_mut().execution_deadline()
    }

    fn load_script(&mut self, script: Vec<u8>) -> Result<(), LedgerError> {
        self.verification_error = None;
        if self.execution_mode != ExecutionMode::Canonical {
            if let Some(params) =
                neo_execution::application_engine::parse_trivial_ret_script(&script)
            {
                self.has_relaxed_transfer = false;
                self.trivial_ret = Some(params);
                self.script = Some(script);
                self.script_deferred = true;
                return Ok(());
            }
            if let Some(params) =
                neo_execution::application_engine::parse_relaxed_fast_path_candidate(&script)
                && is_native_nep17_hash(params.contract_hash_bytes())
            {
                self.store_relaxed_transfer_params(params);
                self.trivial_ret = None;
                self.script = Some(script);
                self.script_deferred = true;
                return Ok(());
            }
        }
        self.load_uncached_script(script)
    }

    fn load_script_ref(&mut self, script: &[u8]) -> Result<(), LedgerError> {
        self.verification_error = None;
        if self.execution_mode != ExecutionMode::Canonical {
            if let Some(params) =
                neo_execution::application_engine::parse_trivial_ret_script(script)
            {
                self.has_relaxed_transfer = false;
                self.trivial_ret = Some(params);
                self.script =
                    (self.execution_mode == ExecutionMode::Verify).then(|| script.to_vec());
                self.script_deferred = true;
                return Ok(());
            }
            if let Some(params) =
                neo_execution::application_engine::parse_relaxed_fast_path_candidate(script)
                && is_native_nep17_hash(params.contract_hash_bytes())
            {
                self.store_relaxed_transfer_params(params);
                self.trivial_ret = None;
                self.script =
                    (self.execution_mode == ExecutionMode::Verify).then(|| script.to_vec());
                self.script_deferred = true;
                return Ok(());
            }
        }
        self.load_uncached_script(script.to_vec())
    }

    fn execute_allow_fault(&mut self) -> VmState {
        self.execute_application(None)
    }

    fn execute_allow_fault_with_script(&mut self, script: &[u8]) -> VmState {
        self.execute_application(Some(script))
    }

    fn verify_execution(&self) -> Result<(), LedgerError> {
        match &self.verification_error {
            Some(message) => Err(LedgerError::Engine {
                message: message.clone(),
            }),
            None => Ok(()),
        }
    }

    fn record_transaction_vm_state(&mut self, transaction_hash: &UInt256, vm_state: VmState) {
        self.engine_mut()
            .record_transaction_vm_state(transaction_hash, vm_state);
    }

    fn record_transaction_vm_state_persisted(
        &mut self,
        transaction_hash: &UInt256,
        vm_state: VmState,
    ) {
        self.engine_mut()
            .record_transaction_vm_state_persisted(transaction_hash, vm_state);
    }

    fn set_transaction_states(&mut self, states: LedgerTransactionStates) {
        self.engine_mut().set_state(states);
    }

    fn take_transaction_states(&mut self) -> LedgerTransactionStates {
        SystemEnginePort::take_transaction_states(self)
    }

    fn try_reset_for_next_transaction(
        &mut self,
        container: Arc<dyn Verifiable>,
        system_fee: i64,
        seeded: &SeededNativeContracts,
    ) -> bool {
        if self.verification.is_some() {
            return false;
        }
        self.script = None;
        self.script_deferred = false;
        self.has_relaxed_transfer = false;
        self.trivial_ret = None;
        self.verification_error = None;
        self.pending_capture = None;
        let profiling = self.stats.profiling_enabled.load(Ordering::Relaxed);
        let profiler = profiling.then(|| {
            Arc::clone(&self.stats)
                as Arc<dyn neo_execution::application_engine::ApplicationEngineProfiler>
        });
        let engine = self.engine_mut();
        engine.set_profiler(profiler);
        engine.try_reset_for_next_transaction_in_block(Some(container), system_fee, seeded)
    }

    fn try_reset_for_next_speculation(
        &mut self,
        container: Arc<dyn Verifiable>,
        snapshot: Arc<PersistenceDataCache>,
        system_fee: i64,
        seeded: &SeededNativeContracts,
    ) -> bool {
        if self.verification.is_some() {
            return false;
        }
        self.script = None;
        self.script_deferred = false;
        self.has_relaxed_transfer = false;
        self.trivial_ret = None;
        self.verification_error = None;
        self.pending_capture = None;
        let profiling = self.stats.profiling_enabled.load(Ordering::Relaxed);
        let profiler = profiling.then(|| {
            Arc::clone(&self.stats)
                as Arc<dyn neo_execution::application_engine::ApplicationEngineProfiler>
        });
        let engine = self.engine_mut();
        engine.set_profiler(profiler);
        engine.try_reset_for_next_speculation(Some(container), snapshot, system_fee, seeded)
    }

    fn try_reset_for_next_speculation_with_cache(
        &mut self,
        container: Arc<dyn Verifiable>,
        snapshot: Arc<PersistenceDataCache>,
        system_fee: i64,
        seeded: &SeededNativeContracts,
        native_cache: &NativeCacheHandle,
    ) -> bool {
        if self.verification.is_some() {
            return false;
        }
        self.script = None;
        self.script_deferred = false;
        self.has_relaxed_transfer = false;
        self.trivial_ret = None;
        self.verification_error = None;
        self.pending_capture = None;
        let profiling = self.stats.profiling_enabled.load(Ordering::Relaxed);
        let profiler = profiling.then(|| {
            Arc::clone(&self.stats)
                as Arc<dyn neo_execution::application_engine::ApplicationEngineProfiler>
        });
        let engine = self.engine_mut();
        engine.set_profiler(profiler);
        engine.try_reset_for_next_speculation_with_cache(
            Some(container),
            snapshot,
            system_fee,
            seeded,
            Arc::clone(native_cache),
        )
    }

    fn is_huyao_enabled(&self) -> bool {
        self.engine()
            .is_hardfork_enabled(neo_protocol::Hardfork::HfHuyao)
    }

    fn fee_consumed(&self) -> i64 {
        self.engine().fee_consumed()
    }

    fn fault_exception(&self) -> Option<String> {
        self.engine().fault_exception().map(str::to_owned)
    }

    fn fault_unknown_hardfork_name(&self) -> Option<String> {
        self.engine()
            .fault_unknown_hardfork_name()
            .map(str::to_owned)
    }

    fn execution_receipt(&mut self) -> ExecutionReceipt {
        let engine = self.engine.as_mut().expect("engine present");
        self.recorder.capture(engine)
    }

    fn execution_receipt_with_persisted_vm_state(&mut self, persisted: bool) -> ExecutionReceipt {
        let engine = self.engine.as_mut().expect("engine present");
        self.recorder.capture_with_persisted(engine, persisted)
    }

    fn enable_rw_set_tracking_at_generation(&mut self, generation: u64) {
        self.engine_mut()
            .enable_rw_set_tracking_at_generation(generation);
    }

    fn enable_rw_set_tracking_conflict_only(&mut self, generation: u64) {
        self.engine_mut()
            .enable_rw_set_tracking_conflict_only(generation);
    }

    fn record_policy_init_reads(&self) {
        self.engine().record_policy_init_reads();
    }

    fn capture_speculative(&mut self, detailed: bool) -> Option<SpeculativeExecution> {
        let rw_set = self.engine_mut().take_rw_set()?;
        let huyao_enabled;
        let unknown_hardfork_fault;
        let receipt = if detailed {
            if self.recorder.should_materialize_executed() {
                let engine = self.engine.as_mut().expect("engine present");
                huyao_enabled = engine.is_hardfork_enabled(neo_protocol::Hardfork::HfHuyao);
                unknown_hardfork_fault = engine.fault_unknown_hardfork_name().map(str::to_owned);
                let (executed, receipt) = self.recorder.project(engine, false);
                self.pending_capture = Some(executed);
                receipt
            } else {
                let engine = self.engine.as_mut().expect("engine present");
                huyao_enabled = engine.is_hardfork_enabled(neo_protocol::Hardfork::HfHuyao);
                unknown_hardfork_fault = engine.fault_unknown_hardfork_name().map(str::to_owned);
                let receipt = ExecutionRecorder::receipt(engine);
                if let Some(hash) = receipt.transaction_hash {
                    let state = engine.state();
                    engine.record_transaction_vm_state(&hash, state);
                }
                receipt
            }
        } else {
            let engine = self.engine.as_mut().expect("engine present");
            huyao_enabled = engine.is_hardfork_enabled(neo_protocol::Hardfork::HfHuyao);
            unknown_hardfork_fault = engine.fault_unknown_hardfork_name().map(str::to_owned);
            ExecutionRecorder::receipt(engine)
        };
        Some(SpeculativeExecution {
            receipt,
            rw_set,
            huyao_enabled,
            unknown_hardfork_fault,
        })
    }

    fn publish_capture(&mut self) {
        if let Some(executed) = self.pending_capture.take() {
            self.recorder.publish(executed);
        }
    }

    fn has_pending_capture(&self) -> bool {
        self.pending_capture.is_some()
    }

    fn take_pending_capture_publisher(&mut self) -> Option<Box<dyn FnOnce() + Send>> {
        let executed = self.pending_capture.take()?;
        let recorder = Arc::clone(&self.recorder);
        Some(Box::new(move || recorder.publish(executed)))
    }
}
