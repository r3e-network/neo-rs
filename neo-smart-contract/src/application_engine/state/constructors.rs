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
        Self::with_state(
            trigger,
            script_container,
            snapshot_cache,
            persisting_block,
            protocol_settings.into(),
            gas_limit,
            HashMap::new(),
            Arc::new(Mutex::new(NativeContractsCache::default())),
            diagnostic,
            native_services,
            true,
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
        contracts: HashMap<UInt160, Arc<ContractState>>,
        native_contract_cache: Arc<Mutex<NativeContractsCache>>,
        diagnostic: Option<Box<dyn Diagnostic>>,
        native_services: EngineNativeServices,
        register_natives: bool,
    ) -> CoreResult<Self> {
        let nonce_data =
            Self::initialize_nonce_data(script_container.as_ref(), persisting_block.as_deref());
        let original_snapshot_cache = Arc::clone(&snapshot_cache);
        let persisting_idx = persisting_block.as_deref().map_or_else(
            || {
                native_services
                    .state_reader
                    .current_index(snapshot_cache.as_ref())
                    .unwrap_or(0)
                    .saturating_add(1)
            },
            |block| block.header.index(),
        );
        let jump_table = if protocol_settings.is_hardfork_enabled(Hardfork::HfHuyao, persisting_idx)
        {
            JumpTable::static_default()
        } else {
            JumpTable::static_not_huyao()
        };
        static EMPTY_INTEROPS: OnceLock<Arc<InteropHandlerMap>> = OnceLock::new();
        let engine = ExecutionEngine::new_without_interops_static(jump_table);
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
            exec_fee_factor: native_services.default_exec_fee_factor * (FEE_FACTOR as u32),
            dynamic_price_table: &super::op_code_prices_v1::DEFAULT_DYNAMIC_PRICE_TABLE,
            use_dynamic_pricing: false,
            fee_whitelist_context: 0,
            fee_whitelist_flag: false,
            whitelisted: false,
            storage_price: native_services.default_storage_price,
            call_flags: CallFlags::ALL,
            vm_engine: VmEngineHost::new(engine),
            interop_handlers: Arc::clone(
                EMPTY_INTEROPS.get_or_init(|| Arc::new(InteropHandlerMap::default())),
            ),
            snapshot_cache,
            original_snapshot_cache,
            notifications: Vec::new(),
            logs: Vec::new(),
            native_registry: native_services.registry,
            native_state_reader: native_services.state_reader,
            witness_hash_resolver: native_services.witness_hash_resolver,
            chain_queries: None,
            policy_hash: native_services.policy_hash,
            policy_hardfork_heights: OnceLock::new(),
            native_contract_cache,
            contracts,
            contract_query_results: HashMap::new(),
            native_fee_whitelist: HashMap::new(),
            native_blocked_accounts: HashMap::new(),
            native_fee_cache_dirty: false,
            parsed_contract_scripts: HashMap::new(),
            storage_iterators: HashMap::new(),
            next_iterator_id: 1,
            current_script_hash: None,
            calling_script_hash: None,
            native_calling_override: None,
            entry_script_hash: None,
            invocation_counter: HashMap::new(),
            pending_native_calls: Vec::new(),
            pending_native_completions: Vec::new(),
            native_callback_depths: Vec::new(),
            nonce_data,
            random_times: 0,
            diagnostic,
            fault_exception: None,
            unknown_hardfork_fault: None,
            native_arg_null_mask: None,
            native_any_args: None,
            native_stack_item_override: None,
            states: HashMap::new(),
            event_observer: None,
            profiler: None,
            rw_set_tracker: Arc::new(Mutex::new(None)),
            rw_set_tracking: AtomicBool::new(false),
        };
        app.select_hardfork_vm_semantics();

        // No `attach_host` here: the engine is returned by value, so a pointer
        // taken now would dangle the moment the caller receives it. The host
        // pointer is attached at the entry points that actually execute the VM.
        if register_natives {
            app.register_native_contracts();
        }
        app.refresh_policy_settings();
        app.install_default_interops()?;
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
        let contracts = contracts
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
            contracts,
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
        contracts: HashMap<UInt160, Arc<ContractState>>,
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
    /// Points the VM's interop host at this engine, so syscalls dispatch back
    /// into it.
    ///
    /// This stores a self-reference, and a raw pointer does not follow the
    /// struct when it moves -- returning an engine by value invalidates it. The
    /// pointer is therefore attached inside every VM entry point
    /// (`execute_allow_fault`, `execute_until_invocation_stack_depth`,
    /// `load_script_with_state`) and nowhere else, and the constructors leave it
    /// unset so that no stale pointer is ever reachable.
    pub(in crate::application_engine) fn attach_host(&mut self) {
        let host: &mut dyn InteropHost = self;
        let host_ptr = host as *mut dyn InteropHost;
        // SAFETY: `host_ptr` is derived from `&mut self`, so it is valid as long
        // as this engine stays at its current address, and `&mut self` keeps the
        // engine exclusively borrowed until execution returns. Every path that
        // dereferences the pointer runs inside a VM entry point, which calls this
        // method first; nothing may dereference it between a move and the next
        // attach.
        unsafe { self.vm_engine.engine_mut().set_interop_host(host_ptr) };
    }
    fn install_default_interops(&mut self) -> Result<()> {
        let shared = default_interops(
            self.is_hardfork_enabled(Hardfork::HfFaun),
            self.is_hardfork_enabled(Hardfork::HfHuyao),
        )?;
        self.vm_engine
            .engine_mut()
            .set_interop_service(shared.service.clone());
        self.interop_handlers = Arc::clone(&shared.handlers);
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
        Arc::make_mut(&mut self.interop_handlers).insert(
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
