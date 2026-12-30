use super::registration::default_interops;
use super::*;

impl ApplicationEngine {
    /// Creates a new application engine for the given trigger and script container.
    pub fn new(
        trigger: TriggerType,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot_cache: Arc<PersistenceDataCache>,
        persisting_block: Option<Block>,
        protocol_settings: impl Into<Arc<ProtocolSettings>>,
        gas_limit: i64,
        diagnostic: Option<Box<dyn Diagnostic>>,
        native_services: EngineNativeServices,
    ) -> CoreResult<Self> {
        Self::new_with_shared_block(
            trigger,
            script_container,
            snapshot_cache,
            persisting_block.map(Arc::new),
            protocol_settings,
            gas_limit,
            diagnostic,
            native_services,
        )
    }
    /// Creates a new application engine, sharing the persisting block as an `Arc`
    /// and a pre-existing [`NativeContractsCache`] handle so initialization hits
    /// cached policy fees immediately.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_shared_block_and_cache(
        trigger: TriggerType,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot_cache: Arc<PersistenceDataCache>,
        persisting_block: Option<Arc<Block>>,
        protocol_settings: impl Into<Arc<ProtocolSettings>>,
        gas_limit: i64,
        native_contract_cache: Arc<Mutex<NativeContractsCache>>,
        diagnostic: Option<Box<dyn Diagnostic>>,
        native_services: EngineNativeServices,
    ) -> CoreResult<Self> {
        Self::with_state(
            trigger,
            script_container,
            snapshot_cache,
            persisting_block,
            protocol_settings.into(),
            gas_limit,
            SharedContractMap::default(),
            native_contract_cache,
            diagnostic,
            native_services,
            true,
        )
    }

    /// Creates a new application engine, sharing the persisting block as an `Arc`.
    pub fn new_with_shared_block(
        trigger: TriggerType,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot_cache: Arc<PersistenceDataCache>,
        persisting_block: Option<Arc<Block>>,
        protocol_settings: impl Into<Arc<ProtocolSettings>>,
        gas_limit: i64,
        diagnostic: Option<Box<dyn Diagnostic>>,
        native_services: EngineNativeServices,
    ) -> CoreResult<Self> {
        Self::new_with_shared_block_and_cache(
            trigger,
            script_container,
            snapshot_cache,
            persisting_block,
            protocol_settings,
            gas_limit,
            Arc::new(Mutex::new(NativeContractsCache::default())),
            diagnostic,
            native_services,
        )
    }

    /// Shared constructor body.
    ///
    /// `contracts` and `native_contract_cache` are supplied by the caller. The
    /// default constructors pass empty containers with `register_natives` set so
    /// the native contracts are installed; the preloaded variants receive state
    /// that already contains them.
    fn with_state(
        trigger: TriggerType,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot_cache: Arc<PersistenceDataCache>,
        persisting_block: Option<Arc<Block>>,
        protocol_settings: Arc<ProtocolSettings>,
        gas_limit: i64,
        contracts: SharedContractMap,
        native_contract_cache: Arc<Mutex<NativeContractsCache>>,
        diagnostic: Option<Box<dyn Diagnostic>>,
        native_services: EngineNativeServices,
        register_natives: bool,
    ) -> CoreResult<Self> {
        let nonce_data =
            Self::initialize_nonce_data(script_container.as_ref(), persisting_block.as_deref());
        let original_snapshot_cache = Arc::clone(&snapshot_cache);
        let (current_block_idx, persisting_idx) = match persisting_block.as_deref() {
            Some(block) => {
                let idx = block.header.index();
                (idx, idx)
            }
            None => {
                let cur = native_services
                    .state_reader
                    .current_index(snapshot_cache.as_ref())
                    .unwrap_or(0);
                (cur, cur.saturating_add(1))
            }
        };
        let jump_table = if protocol_settings.is_hardfork_enabled(Hardfork::HfHuyao, persisting_idx)
        {
            JumpTable::static_default()
        } else {
            JumpTable::static_not_huyao()
        };
        static EMPTY_INTEROP_TABLE: InteropHandlerTable = InteropHandlerTable::EMPTY;
        let engine = ExecutionEngine::new_without_interops_static(jump_table);
        let policy_contract_id = native_services
            .registry
            .get(&native_services.policy_hash)
            .map_or(-7, |policy| policy.id());
        let mut configured_hardfork_heights = [None; Hardfork::COUNT];
        for hardfork in Hardfork::ALL {
            configured_hardfork_heights[usize::from(hardfork.index())] =
                protocol_settings.hardforks.get(&hardfork).copied();
        }
        let mut app = Self {
            trigger,
            script_container,
            persisting_block,
            protocol_settings,
            gas_limit,
            gas_consumed: 0,
            fee_amount: i128::from(gas_limit)
                * i128::from(FEE_FACTOR)
                * i128::from(OPCODE_PRICE_MULTIPLIER),
            fee_consumed: 0,
            exec_fee_factor: i64::from(native_services.default_exec_fee_factor) * FEE_FACTOR,
            dynamic_price_table: &super::op_code_prices_v1::DEFAULT_DYNAMIC_PRICE_TABLE,
            use_dynamic_pricing: false,
            fast_gas_cache: None,
            direct_transfer_fee_cache: None,
            storage_price: native_services.default_storage_price,
            call_flags: CallFlags::ALL,
            cached_limits: *engine.limits(),
            cached_invocation_depth: engine.invocation_stack().len(),
            has_current_context: engine.current_context().is_some(),
            active_context_state: None,
            cached_ref_counter: engine.reference_counter().clone(),
            vm_engine: VmEngineHost::new(engine),
            interop_handlers: std::borrow::Cow::Borrowed(&EMPTY_INTEROP_TABLE),
            snapshot_cache,
            original_snapshot_cache,
            recycled_overlays: Vec::new(),
            notifications: Vec::new(),
            logs: Vec::new(),
            native_registry: native_services.registry,
            native_state_reader: native_services.state_reader,
            witness_hash_resolver: native_services.witness_hash_resolver,
            chain_queries: None,
            policy_hash: native_services.policy_hash,
            policy_contract_id,
            configured_hardfork_heights,
            policy_hardfork_heights: OnceLock::new(),
            cached_hardfork_mask: OnceLock::new(),
            configured_hardfork_surface: (false, false, false, false),
            native_contract_cache,
            contracts: ContractCache::from_shared_base(contracts),
            contracts_dirty: false,
            suppress_unobserved_notifications: false,
            contract_query_results: rustc_hash::FxHashMap::default(),
            native_blocked_accounts: rustc_hash::FxHashMap::default(),
            stateless_burst: interop_host::StatelessBurstCache::new(),
            native_fee_cache_dirty: false,
            parsed_contract_scripts: rustc_hash::FxHashMap::default(),
            storage_iterators: rustc_hash::FxHashMap::default(),
            overlays_with_iterator: std::cell::RefCell::new(Vec::new()),
            read_keys_before_find: std::cell::RefCell::new(Vec::new()),
            iterator_tokens: rustc_hash::FxHashMap::default(),
            next_iterator_id: 1,
            current_script_hash: None,
            current_contract_id_cache: std::cell::Cell::new(None),
            calling_script_hash: None,
            current_called_by_entry: true,
            native_calling_override: None,
            entry_script_hash: None,
            invocation_counter: rustc_hash::FxHashMap::default(),
            pending_native_calls: Vec::new(),
            pending_native_completions: Vec::new(),
            native_callback_depths: Vec::new(),
            nonce_data,
            random_times: 0,
            diagnostic,
            fault_exception: None,
            unknown_hardfork_fault: None,
            states: rustc_hash::FxHashMap::default(),
            event_observer: None,
            profiler: None,
            rw_set_tracker: None,
            rw_set_tracking: AtomicBool::new(false),
            witness_override: None,
        };
        let persisting_hf_mask = app.compute_hardfork_mask(persisting_idx);
        if app.persisting_block.is_some() {
            let _ = app.cached_hardfork_mask.set(persisting_hf_mask);
        }
        let faun_enabled = (persisting_hf_mask & (1u32 << Hardfork::HfFaun.index())) != 0;
        let huyao_enabled = (persisting_hf_mask & (1u32 << Hardfork::HfHuyao.index())) != 0;
        let iara_enabled = (persisting_hf_mask & (1u32 << Hardfork::HfIara.index())) != 0;
        if iara_enabled && app.gas_limit > MAX_GAS {
            app.gas_limit = MAX_GAS;
            app.fee_amount =
                i128::from(MAX_GAS) * i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
        }
        app.select_hardfork_vm_semantics_with(persisting_idx, persisting_hf_mask);
        app.configured_hardfork_surface = (
            faun_enabled,
            huyao_enabled,
            app.use_dynamic_pricing,
            iara_enabled,
        );

        // No host pointer is stored inside `ExecutionEngine`: execution passes
        // `&mut self` directly into `execute_with_host` (zero self-references).
        if register_natives {
            let block_hf_mask = (current_block_idx == persisting_idx).then_some(persisting_hf_mask);
            app.register_native_contracts_at(current_block_idx, block_hf_mask);
        }
        app.refresh_policy_settings_at(persisting_idx, faun_enabled);
        app.install_default_interops_for(faun_enabled, huyao_enabled)?;
        // Ignore any fees incurred during engine initialization (native contract setup, policy reads).
        app.fee_consumed = 0;
        app.gas_consumed = 0;
        if let Some(mut diagnostic) = app.diagnostic.take() {
            diagnostic.initialized(&mut app);
            app.diagnostic = Some(diagnostic);
        }
        Ok(app)
    }
    /// Creates a new application engine with preloaded contract states and a
    /// shared native-contract cache (used by hosts/tests that seed state).
    pub fn new_with_preloaded_native(
        trigger: TriggerType,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot_cache: Arc<PersistenceDataCache>,
        persisting_block: Option<Arc<Block>>,
        protocol_settings: impl Into<Arc<ProtocolSettings>>,
        gas_limit: i64,
        contracts: HashMap<UInt160, ContractState>,
        native_contract_cache: Arc<Mutex<NativeContractsCache>>,
        diagnostic: Option<Box<dyn Diagnostic>>,
        native_services: EngineNativeServices,
    ) -> CoreResult<Self> {
        let contracts: rustc_hash::FxHashMap<UInt160, Arc<ContractState>> = contracts
            .into_iter()
            .map(|(hash, state)| (hash, Arc::new(state)))
            .collect();
        Self::new_with_preloaded_native_shared(
            trigger,
            script_container,
            snapshot_cache,
            persisting_block,
            protocol_settings,
            gas_limit,
            Arc::new(contracts),
            native_contract_cache,
            diagnostic,
            native_services,
        )
    }

    /// Shared-contract-state variant used by the block persistence pipeline.
    ///
    /// Cloning the map only bumps `Arc` references; the NEF scripts and
    /// manifests are not copied per transaction.
    pub fn new_with_preloaded_native_shared(
        trigger: TriggerType,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot_cache: Arc<PersistenceDataCache>,
        persisting_block: Option<Arc<Block>>,
        protocol_settings: impl Into<Arc<ProtocolSettings>>,
        gas_limit: i64,
        contracts: SharedContractMap,
        native_contract_cache: Arc<Mutex<NativeContractsCache>>,
        diagnostic: Option<Box<dyn Diagnostic>>,
        native_services: EngineNativeServices,
    ) -> CoreResult<Self> {
        Self::with_state(
            trigger,
            script_container,
            snapshot_cache,
            persisting_block,
            protocol_settings.into(),
            gas_limit,
            contracts,
            native_contract_cache,
            diagnostic,
            native_services,
            false,
        )
    }
    /// Collects shared `Arc<ContractState>` handles for registered native contracts into
    /// an immutable `Arc<FxHashMap>` so child transactions seed in O(1).
    pub fn seeded_native_contracts_snapshot(&self) -> SharedContractMap {
        if self.contracts.is_empty() {
            return SharedContractMap::default();
        }
        let mut seeded = rustc_hash::FxHashMap::with_capacity_and_hasher(
            self.native_registry.len(),
            Default::default(),
        );
        for hash in self.native_registry.hashes_iter() {
            if let Some(state) = self.contracts.get(hash) {
                seeded.insert(*hash, Arc::clone(state));
            }
        }
        Arc::new(seeded)
    }

    #[allow(clippy::too_many_arguments)]
    fn reset_reusable_execution_fields(
        &mut self,
        trigger: TriggerType,
        script_container: Option<Arc<dyn Verifiable>>,
        gas_limit: i64,
        seeded: &SharedContractMap,
        keep_transaction_states: bool,
        clear_profiler: bool,
        keep_contracts_and_policy: bool,
    ) {
        self.vm_engine.engine_mut().reset_for_reuse();
        self.apply_vm_limits_for_iara(self.configured_hardfork_surface.3);
        self.cached_invocation_depth = 0;
        self.has_current_context = false;
        self.active_context_state = None;
        self.cached_ref_counter = self.vm_engine.engine().reference_counter().clone();

        self.trigger = trigger;
        self.nonce_data = Self::initialize_nonce_data(
            script_container.as_ref(),
            self.persisting_block.as_deref(),
        );
        self.script_container = script_container;
        let effective_gas_limit = if self.configured_hardfork_surface.3 && gas_limit > MAX_GAS {
            MAX_GAS
        } else {
            gas_limit
        };
        self.gas_limit = effective_gas_limit;
        self.fee_amount = i128::from(effective_gas_limit)
            * i128::from(FEE_FACTOR)
            * i128::from(OPCODE_PRICE_MULTIPLIER);
        self.gas_consumed = 0;
        self.fee_consumed = 0;
        self.fast_gas_cache = None;
        self.call_flags = CallFlags::ALL;
        self.notifications.clear();
        self.logs.clear();
        self.chain_queries = None;
        if keep_contracts_and_policy {
            if !self.parsed_contract_scripts.is_empty() {
                self.parsed_contract_scripts
                    .retain(|(_, scope), _| *scope == 0);
            }
            self.stateless_burst.reset_invocations();
        } else {
            self.contracts.reset_to_seeded(seeded);
            self.contracts_dirty = false;
            self.contract_query_results.clear();
            self.native_blocked_accounts.clear();
            self.native_fee_cache_dirty = false;
            if !self.parsed_contract_scripts.is_empty() {
                // Only keep Huyao+ shared entries (`scope == 0`) for seeded native contracts.
                // Pre-Huyao per-context-id entries (`scope != 0`) belong to completed executions
                // whose monotonic context IDs will never recur, so retaining them leaks memory
                // unboundedly across pooled engine reuses.
                self.parsed_contract_scripts
                    .retain(|(hash, scope), _| *scope == 0 && seeded.contains_key(hash));
            }
            self.stateless_burst.reset_all();
        }
        self.overlays_with_iterator.borrow_mut().clear();
        self.read_keys_before_find.borrow_mut().clear();
        self.storage_iterators.clear();
        self.iterator_tokens.clear();
        self.next_iterator_id = 1;
        self.current_script_hash = None;
        self.current_contract_id_cache.set(None);
        self.calling_script_hash = None;
        self.current_called_by_entry = true;
        self.native_calling_override = None;
        self.witness_override = None;
        self.entry_script_hash = None;
        self.invocation_counter.clear();
        self.pending_native_calls.clear();
        self.pending_native_completions.clear();
        self.native_callback_depths.clear();
        self.random_times = 0;
        self.fault_exception = None;
        self.unknown_hardfork_fault = None;
        if keep_transaction_states {
            let states_tid = std::any::TypeId::of::<super::LedgerTransactionStates>();
            if self.states.len() != 1 || !self.states.contains_key(&states_tid) {
                if let Some(tx_states) = self.states.remove(&states_tid) {
                    self.states.clear();
                    self.states.insert(states_tid, tx_states);
                } else {
                    self.states.clear();
                }
            }
        } else {
            self.states.clear();
        }
        self.event_observer = None;
        if clear_profiler {
            self.profiler = None;
        }
        if self
            .rw_set_tracking
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.rw_set_tracking
                .store(false, std::sync::atomic::Ordering::Relaxed);
            if let Some(slot) = &self.rw_set_tracker {
                *slot.lock() = None;
            }
        }
    }

    /// Resets a pooled engine for a preloaded `Application` or `PostPersist` execution
    /// with a fresh VM `ExecutionEngine` while reusing native registries, handler maps,
    /// and scratch allocations. Returns `false` if hardfork semantics changed or diagnostics
    /// are attached.
    #[allow(clippy::too_many_arguments)]
    pub fn try_reset_for_next_execution(
        &mut self,
        trigger: TriggerType,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot_cache: Arc<PersistenceDataCache>,
        persisting_block: Arc<Block>,
        gas_limit: i64,
        seeded: &SharedContractMap,
        cache: Arc<Mutex<NativeContractsCache>>,
    ) -> bool {
        if !self.can_reuse_for_next_block() {
            return false;
        }
        let (prev_faun, prev_huyao, prev_cfg_huyao, prev_iara) = self.configured_hardfork_surface;

        self.snapshot_cache = Arc::clone(&snapshot_cache);
        self.original_snapshot_cache = snapshot_cache;
        self.persisting_block = Some(persisting_block);
        self.native_contract_cache = cache;
        self.policy_hardfork_heights = OnceLock::new();
        self.cached_hardfork_mask = OnceLock::new();

        let new_faun = self.is_hardfork_enabled(Hardfork::HfFaun);
        let new_huyao = self.is_hardfork_enabled(Hardfork::HfHuyao);
        let new_cfg_huyao = self
            .protocol_settings
            .is_hardfork_enabled(Hardfork::HfHuyao, self.persisting_index());
        let new_iara = self.is_hardfork_enabled(Hardfork::HfIara);
        if new_faun != prev_faun
            || new_huyao != prev_huyao
            || new_cfg_huyao != prev_cfg_huyao
            || new_iara != prev_iara
        {
            return false;
        }
        self.configured_hardfork_surface = (new_faun, new_huyao, new_cfg_huyao, new_iara);

        self.suppress_unobserved_notifications = false;
        self.reset_reusable_execution_fields(
            trigger,
            script_container,
            gas_limit,
            seeded,
            false,
            true,
            false,
        );

        self.select_hardfork_vm_semantics();
        self.refresh_policy_settings();
        self.fee_consumed = 0;
        self.gas_consumed = 0;
        true
    }

    /// Resets an `Application` engine in-place for the next transaction in the same persisting
    /// block, retaining its snapshot overlay, hardfork surface, policy fees (unless dirty), and
    /// carried `LedgerTransactionStates`.
    pub fn try_reset_for_next_transaction_in_block(
        &mut self,
        script_container: Option<Arc<dyn Verifiable>>,
        gas_limit: i64,
        seeded: &SharedContractMap,
    ) -> bool {
        if !self.can_reuse_for_next_block() || self.trigger != TriggerType::Application {
            return false;
        }
        let policy_dirty = self.native_fee_cache_dirty
            || self
                .policy_contract()
                .is_none_or(|p| self.snapshot_cache.has_pending_contract_writes(p.id()));
        let cm_dirty = self.native_fee_cache_dirty
            || self
                .snapshot_cache
                .has_pending_contract_writes(Self::CONTRACT_MANAGEMENT_ID);
        if policy_dirty {
            let (prev_faun, prev_huyao, prev_cfg_huyao, prev_iara) =
                self.configured_hardfork_surface;
            self.policy_hardfork_heights = OnceLock::new();
            self.cached_hardfork_mask = OnceLock::new();

            let new_faun = self.is_hardfork_enabled(Hardfork::HfFaun);
            let new_huyao = self.is_hardfork_enabled(Hardfork::HfHuyao);
            let new_cfg_huyao = self
                .protocol_settings
                .is_hardfork_enabled(Hardfork::HfHuyao, self.persisting_index());
            let new_iara = self.is_hardfork_enabled(Hardfork::HfIara);
            if new_faun != prev_faun
                || new_huyao != prev_huyao
                || new_cfg_huyao != prev_cfg_huyao
                || new_iara != prev_iara
            {
                return false;
            }
            self.configured_hardfork_surface = (new_faun, new_huyao, new_cfg_huyao, new_iara);
        }

        let keep_contracts_and_policy = !policy_dirty
            && !cm_dirty
            && !self.snapshot_cache.is_observing_reads()
            && !self
                .rw_set_tracking
                .load(std::sync::atomic::Ordering::Relaxed)
            && self.contracts.base_matches(seeded);
        self.reset_reusable_execution_fields(
            TriggerType::Application,
            script_container,
            gas_limit,
            seeded,
            true,
            false,
            keep_contracts_and_policy,
        );

        if policy_dirty {
            self.select_hardfork_vm_semantics();
            self.refresh_policy_settings();
            self.fee_consumed = 0;
            self.gas_consumed = 0;
        }
        true
    }

    /// Resets a worker-local `Application` engine in-place for the next speculative
    /// transaction in the same wave of the same persisting block.
    ///
    /// Retains the block hardfork surface, policy pricing, and compiled native method
    /// cache while swapping to the new transaction's isolated `snapshot_cache` overlay
    /// and clearing mutable cache maps. Returns `false` if the previous transaction
    /// dirtied contract/policy state or cannot be reused safely.
    pub fn try_reset_for_next_speculation(
        &mut self,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot_cache: Arc<PersistenceDataCache>,
        gas_limit: i64,
        seeded: &SharedContractMap,
    ) -> bool {
        self.try_reset_for_next_speculation_inner(
            script_container,
            snapshot_cache,
            gas_limit,
            seeded,
            None,
        )
    }

    /// Variant of [`Self::try_reset_for_next_speculation`] that also rebinds
    /// `native_contract_cache` to `cache` so a worker reusing one engine across
    /// distinct Block-STM components preserves strict per-component cache isolation.
    pub fn try_reset_for_next_speculation_with_cache(
        &mut self,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot_cache: Arc<PersistenceDataCache>,
        gas_limit: i64,
        seeded: &SharedContractMap,
        cache: Arc<Mutex<NativeContractsCache>>,
    ) -> bool {
        self.try_reset_for_next_speculation_inner(
            script_container,
            snapshot_cache,
            gas_limit,
            seeded,
            Some(cache),
        )
    }

    fn try_reset_for_next_speculation_inner(
        &mut self,
        script_container: Option<Arc<dyn Verifiable>>,
        snapshot_cache: Arc<PersistenceDataCache>,
        gas_limit: i64,
        seeded: &SharedContractMap,
        next_cache: Option<Arc<Mutex<NativeContractsCache>>>,
    ) -> bool {
        if !self.can_reuse_for_next_block()
            || self.trigger != TriggerType::Application
            || self.native_fee_cache_dirty
            || self
                .original_snapshot_cache
                .has_pending_contract_writes(Self::CONTRACT_MANAGEMENT_ID)
            || self
                .original_snapshot_cache
                .has_pending_contract_writes(self.policy_contract_id)
        {
            return false;
        }
        let clear_ephemeral =
            snapshot_cache.has_pending_contract_writes(Self::CONTRACT_MANAGEMENT_ID);
        self.snapshot_cache = Arc::clone(&snapshot_cache);
        self.original_snapshot_cache = snapshot_cache;
        if let Some(cache) = next_cache {
            self.native_contract_cache = cache;
        }
        if clear_ephemeral {
            self.native_contract_cache
                .lock()
                .clear_wave_ephemeral_entries();
        }
        self.reset_reusable_execution_fields(
            TriggerType::Application,
            script_container,
            gas_limit,
            seeded,
            false,
            false,
            false,
        );
        true
    }

    fn install_default_interops_for(
        &mut self,
        faun_enabled: bool,
        huyao_enabled: bool,
    ) -> Result<()> {
        let shared = default_interops(faun_enabled, huyao_enabled)?;
        self.vm_engine
            .engine_mut()
            .set_interop_service(shared.service.clone());
        self.interop_handlers = std::borrow::Cow::Borrowed(&shared.handlers);
        Ok(())
    }
    pub(super) fn map_vm_error(context: &str, error: VmError) -> Error {
        Error::invalid_operation(format!("{context} interop failed: {error}"))
    }
    pub(crate) fn register_host_service(
        &mut self,
        name: &str,
        price: i64,
        call_flags: CallFlags,
        handler: InteropHandler,
    ) -> VmResult<()> {
        self.register_host_service_with_huyao_price(name, price, None, call_flags, handler)
    }
    /// Registers a host service whose `HF_Huyao` fixed price (1e-11 GAS units,
    /// C# `InteropPriceAttribute.Coefficient`) replaces the base price once
    /// `IsHardforkEnabled(HF_Huyao)` holds at the execution height.
    pub(crate) fn register_host_service_huyao(
        &mut self,
        name: &str,
        price: i64,
        huyao_price: i64,
        call_flags: CallFlags,
        handler: InteropHandler,
    ) -> VmResult<()> {
        self.register_host_service_with_huyao_price(
            name,
            price,
            Some(huyao_price),
            call_flags,
            handler,
        )
    }
    /// Registers a host service descriptor and its handler; `huyao_price`
    /// replaces `price` once `HF_Huyao` is active.
    fn register_host_service_with_huyao_price(
        &mut self,
        name: &str,
        price: i64,
        huyao_price: Option<i64>,
        call_flags: CallFlags,
        handler: InteropHandler,
    ) -> VmResult<()> {
        let interop_service = self
            .vm_engine
            .engine_mut()
            .interop_service_mut()
            .ok_or_else(|| VmError::invalid_operation_msg("Interop service not configured"))?;
        let hash = interop_service.register_host_descriptor(name, price, call_flags)?;
        self.interop_handlers.to_mut().insert(
            hash,
            HostInteropHandler {
                price,
                huyao_price,
                required_call_flags: call_flags,
                handler,
            },
        );
        Ok(())
    }
}

#[cfg(test)]
mod reset_pool_tests {
    use super::*;
    use crate::ContractState;
    use crate::application_engine::{
        EngineNativeServices, NativeRegistry, NativeStateReader, WitnessHashResolver,
    };
    use crate::contract_state::NefFile;
    use crate::manifest::ContractManifest;
    use neo_vm::OpCode;

    struct NoopReader;
    impl NativeStateReader for NoopReader {
        fn contract(
            &self,
            _snapshot: &PersistenceDataCache,
            _hash: &UInt160,
        ) -> CoreResult<Option<ContractState>> {
            Ok(None)
        }
        fn current_index(&self, _snapshot: &PersistenceDataCache) -> CoreResult<u32> {
            Ok(0)
        }
        fn is_blocked(
            &self,
            _snapshot: &PersistenceDataCache,
            _hash: &UInt160,
        ) -> CoreResult<bool> {
            Ok(false)
        }
        fn whitelisted_fee(
            &self,
            _snapshot: &PersistenceDataCache,
            _hash: &UInt160,
            _method: &str,
            _param_count: u32,
        ) -> CoreResult<Option<i64>> {
            Ok(None)
        }
        fn oracle_original_signers(
            &self,
            _snapshot: &PersistenceDataCache,
            _id: u64,
        ) -> CoreResult<Option<Vec<neo_protocol::payloads::Signer>>> {
            Ok(None)
        }
    }

    struct NoopResolver;
    impl WitnessHashResolver for NoopResolver {
        fn resolve(
            &self,
            _verifiable: &dyn neo_primitives::Verifiable,
            _snapshot: &PersistenceDataCache,
        ) -> Vec<UInt160> {
            Vec::new()
        }
    }

    fn test_native_services() -> EngineNativeServices {
        EngineNativeServices {
            registry: NativeRegistry::empty(),
            state_reader: Arc::new(NoopReader),
            witness_hash_resolver: Arc::new(NoopResolver),
            policy_hash: UInt160::zero(),
            default_exec_fee_factor: 30,
            default_storage_price: 100_000,
        }
    }

    fn dummy_contract(id: i32, name: &str) -> (UInt160, Arc<ContractState>) {
        let hash = UInt160::from([u8::try_from(id.abs()).unwrap_or(1); 20]);
        let nef = NefFile::new("test".to_string(), vec![OpCode::RET.byte()]);
        let manifest = ContractManifest::new(name.to_string());
        (hash, Arc::new(ContractState::new(id, hash, nef, manifest)))
    }

    #[test]
    fn explicit_hardfork_queries_use_the_requested_height_across_huyao() {
        use crate::native::{PolicyContract, composition::default_native_services};

        let mut settings = ProtocolSettings::default();
        settings.hardforks.insert(Hardfork::HfHuyao, 1);
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        for (fork, activation) in [(Hardfork::HfHuyao, 1), (Hardfork::HfIara, 3)] {
            snapshot.add(
                StorageKey::from_prefix_and_suffix(
                    PolicyContract::ID,
                    PolicyContract::PREFIX_HARDFORK,
                    fork.raw_name().as_bytes(),
                ),
                StorageItem::from_bytes(vec![activation]),
            );
        }
        let engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::clone(&snapshot),
            None,
            settings.clone(),
            1_000_000_000,
            None,
            default_native_services(),
        )
        .unwrap();
        assert_eq!(engine.persisting_index(), 1);
        for height in [0, 1, 2, 3, 1] {
            for fork in Hardfork::ALL {
                let expected = PolicyContract::try_get_activation_height(
                    &settings,
                    snapshot.as_ref(),
                    fork,
                    height,
                );
                assert_eq!(
                    engine.hardfork_activation_height_at(fork, height),
                    expected,
                    "{fork:?} at {height}"
                );
                assert_eq!(
                    engine.is_hardfork_enabled_at(fork, height),
                    expected.is_some_and(|h| height >= h),
                    "{fork:?} at {height}"
                );
            }
        }
    }

    fn engine_for_view(
        snapshot: Arc<dyn neo_storage::persistence::StoreSnapshot>,
        shared: &Arc<Mutex<NativeContractsCache>>,
    ) -> ApplicationEngine {
        let cache = neo_storage::persistence::StoreCache::new_from_snapshot(snapshot);
        ApplicationEngine::new_with_shared_block_and_cache(
            TriggerType::Application,
            None,
            cache.data_cache_arc(),
            None,
            ProtocolSettings::default_settings(),
            1_000_000_000,
            Arc::clone(shared),
            None,
            crate::native::composition::default_native_services(),
        )
        .unwrap()
    }

    #[test]
    fn shared_policy_cache_respects_the_pinned_view_when_wrapped_after_commit() {
        use crate::native::PolicyContract;
        use neo_storage::persistence::{Store, StoreCache, providers::MemoryStore};

        let store = MemoryStore::new();
        let commit = |price: u32, activation: u32| {
            let mut writer = StoreCache::new_from_snapshot(store.snapshot());
            writer.update(
                StorageKey::create(PolicyContract::ID, PolicyContract::PREFIX_STORAGE_PRICE),
                StorageItem::from_bytes(num_bigint::BigInt::from(price).to_signed_bytes_le()),
            );
            writer.update(
                StorageKey::from_prefix_and_suffix(
                    PolicyContract::ID,
                    PolicyContract::PREFIX_HARDFORK,
                    Hardfork::HfIara.raw_name().as_bytes(),
                ),
                StorageItem::from_bytes(num_bigint::BigInt::from(activation).to_signed_bytes_le()),
            );
            writer.try_commit().unwrap();
            store.snapshot()
        };
        let old = commit(12_345, 30);
        let new = commit(54_321, 60);
        let shared = Arc::new(Mutex::new(NativeContractsCache::default()));
        let read = |view| {
            let engine = engine_for_view(view, &shared);
            (
                engine.storage_price(),
                engine.hardfork_activation_height(Hardfork::HfIara),
            )
        };
        assert_eq!(read(Arc::clone(&new)), (54_321, Some(60)));
        assert_eq!(read(old), (12_345, Some(30)));
        assert_eq!(read(new), (54_321, Some(60)));
    }

    #[test]
    fn shared_native_lookups_keep_interleaved_engines_on_their_own_views() {
        use crate::native::{
            ContractManagement, PolicyContract, contract_management::PREFIX_CONTRACT,
        };
        use neo_storage::persistence::{Store, StoreCache, providers::MemoryStore};

        let store = MemoryStore::new();
        let mut writer = StoreCache::new_from_snapshot(store.snapshot());
        writer.update(StorageKey::create(10, 1), StorageItem::from_bytes(vec![1]));
        writer.try_commit().unwrap();
        let shared = Arc::new(Mutex::new(NativeContractsCache::default()));
        let mut old = engine_for_view(store.snapshot(), &shared);
        let (hash, contract) = dummy_contract(7, "pinned");
        let mut writer = StoreCache::new_from_snapshot(store.snapshot());
        writer.update(
            StorageKey::create_with_uint160(
                PolicyContract::ID,
                PolicyContract::PREFIX_BLOCKED_ACCOUNT,
                &hash,
            ),
            StorageItem::from_bytes(vec![]),
        );
        writer.update(
            StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, &hash),
            StorageItem::from_bytes(
                contract
                    .serialize_binary_stack_value(&Default::default())
                    .unwrap(),
            ),
        );
        writer.try_commit().unwrap();
        let mut new = engine_for_view(store.snapshot(), &shared);
        let read = |engine: &mut ApplicationEngine| {
            (
                engine.is_account_blocked_cached(&hash).unwrap(),
                engine.is_deployed_contract_cached(&hash).unwrap(),
                engine.fetch_contract(&hash).is_ok(),
            )
        };
        assert_eq!(read(&mut new), (true, true, true));
        assert_eq!(read(&mut old), (false, false, false));
        assert_eq!(read(&mut new), (true, true, true));
    }

    #[test]
    fn reset_reusable_execution_fields_replaces_stale_seeded_contracts_by_pointer() {
        let settings = ProtocolSettings::default_settings();
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            snapshot,
            None,
            settings,
            1_000_000_000,
            None,
            test_native_services(),
        )
        .expect("engine");

        let (h1, c1_v0) = dummy_contract(-1, "v0");
        let seeded_v0: SharedContractMap =
            Arc::new(rustc_hash::FxHashMap::from_iter([(h1, Arc::clone(&c1_v0))]));
        engine.reset_reusable_execution_fields(
            TriggerType::Application,
            None,
            1_000_000_000,
            &seeded_v0,
            false,
            true,
            false,
        );
        assert!(Arc::ptr_eq(engine.contracts.get(&h1).unwrap(), &c1_v0));

        // Same keys & map len, but new post-hardfork Arc<ContractState>:
        // must refresh even when contracts_dirty is false AND when true.
        let (_, c1_v1) = dummy_contract(-1, "v1");
        let seeded_v1: SharedContractMap =
            Arc::new(rustc_hash::FxHashMap::from_iter([(h1, Arc::clone(&c1_v1))]));
        engine.contracts_dirty = false;
        engine.reset_reusable_execution_fields(
            TriggerType::Application,
            None,
            1_000_000_000,
            &seeded_v1,
            false,
            true,
            false,
        );
        assert!(Arc::ptr_eq(engine.contracts.get(&h1).unwrap(), &c1_v1));

        let (_, c1_v2) = dummy_contract(-1, "v2");
        let seeded_v2: SharedContractMap =
            Arc::new(rustc_hash::FxHashMap::from_iter([(h1, Arc::clone(&c1_v2))]));
        engine.contracts_dirty = true;
        engine.reset_reusable_execution_fields(
            TriggerType::Application,
            None,
            1_000_000_000,
            &seeded_v2,
            false,
            true,
            false,
        );
        assert!(Arc::ptr_eq(engine.contracts.get(&h1).unwrap(), &c1_v2));
        assert!(!engine.contracts_dirty);
    }

    #[test]
    fn reuse_resets_cached_vm_fields_and_witness_override() {
        let settings = ProtocolSettings::default_settings();
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let block = Arc::new(neo_protocol::payloads::block::Block::default());
        let mut engine = ApplicationEngine::new(
            TriggerType::OnPersist,
            None,
            Arc::clone(&snapshot),
            Some((*block).clone()),
            settings.clone(),
            1_000_000_000,
            None,
            test_native_services(),
        )
        .expect("engine");

        let pre_rc = engine.cached_ref_counter.clone();
        engine.cached_invocation_depth = 3;
        engine.has_current_context = true;
        engine.active_context_state = None;
        assert!(engine.try_reset_for_next_on_persist(Arc::clone(&snapshot), block));
        assert_eq!(engine.cached_invocation_depth, 0);
        assert!(!engine.has_current_context);
        assert!(engine.active_context_state.is_none());
        let live_rc = engine.vm_engine.engine().reference_counter().clone();
        pre_rc.inc(1);
        assert_eq!(live_rc.count(), 0);
        engine.cached_ref_counter.inc(1);
        assert_eq!(live_rc.count(), 1);

        engine.set_witness_override(Some(Arc::new(|_| true)));
        assert!(!engine.can_reuse_for_next_block());
        let empty: SharedContractMap = Arc::new(rustc_hash::FxHashMap::default());
        engine.reset_reusable_execution_fields(
            TriggerType::Application,
            None,
            1_000_000_000,
            &empty,
            false,
            true,
            false,
        );
        assert!(engine.witness_override.is_none());
        assert!(engine.can_reuse_for_next_block());
    }

    #[test]
    fn reuse_preserves_pre_iara_limits() {
        let mut settings = ProtocolSettings::default_settings();
        settings.hardforks.insert(Hardfork::HfIara, 100);
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let block = neo_protocol::payloads::block::Block::default();
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::clone(&snapshot),
            Some(block),
            settings,
            1_000_000_000,
            None,
            test_native_services(),
        )
        .expect("engine");
        assert!(!engine.configured_hardfork_surface.3);
        assert_eq!(
            engine.cached_limits.max_invocation_stack_size,
            neo_vm::MAX_INVOCATION_DEPTH_BEFORE_IARA as u32
        );
        assert_eq!(
            engine.cached_limits.exception_message_format,
            neo_vm::ExceptionMessageFormat::Debug
        );

        let empty: SharedContractMap = Arc::new(rustc_hash::FxHashMap::default());
        assert!(engine.try_reset_for_next_transaction_in_block(None, 1_000_000_000, &empty));
        assert_eq!(
            engine.vm_engine.engine().limits().max_invocation_stack_size,
            neo_vm::MAX_INVOCATION_DEPTH_BEFORE_IARA as u32
        );
        assert_eq!(
            engine.vm_engine.engine().limits().exception_message_format,
            neo_vm::ExceptionMessageFormat::Debug
        );
        assert_eq!(engine.cached_limits, *engine.vm_engine.engine().limits());

        assert!(engine.try_reset_for_next_speculation(
            None,
            Arc::clone(&snapshot),
            1_000_000_000,
            &empty
        ));
        assert_eq!(
            engine.vm_engine.engine().limits().max_invocation_stack_size,
            neo_vm::MAX_INVOCATION_DEPTH_BEFORE_IARA as u32
        );
        assert_eq!(
            engine.vm_engine.engine().limits().exception_message_format,
            neo_vm::ExceptionMessageFormat::Debug
        );
        assert_eq!(engine.cached_limits, *engine.vm_engine.engine().limits());
    }
}
