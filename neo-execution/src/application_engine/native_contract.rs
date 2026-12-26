//! Base native contract trait and types owned by the execution interface.

use super::hardfork_activable::HardforkActivable;
use crate::application_engine::ApplicationEngine;
use crate::contract_state::{ContractState, NefFile};
use crate::error::CoreError as Error;
use crate::error::CoreResult as Result;
use crate::manifest::ContractManifest;
use crate::manifest::{
    ContractAbi, ContractEventDescriptor, ContractMethodDescriptor, ContractParameterDefinition,
};
use neo_primitives::ContractParameterType;
use neo_primitives::UInt160;
use neo_protocol::Hardfork;
use neo_protocol::ProtocolSettings;
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use serde::{Deserialize, Serialize};
use std::any::Any;

pub use super::native_contract_cache::{NativeContractsCache, NativeContractsCacheEntry};

/// Trait for native contract implementations.
pub trait NativeContract: Any + Send + Sync {
    /// Gets the unique identifier of the native contract.
    fn id(&self) -> i32;

    /// Gets the hash of the native contract.
    fn hash(&self) -> UInt160;

    /// Gets the name of the native contract.
    fn name(&self) -> &str;

    /// Hardfork that activates this contract (matches C# `NativeContract.ActiveIn`).
    fn active_in(&self) -> Option<Hardfork> {
        None
    }

    /// Gets the supported methods of the native contract.
    fn methods(&self) -> &[NativeMethod];

    /// Determines whether the native contract is active under `hf_checker`.
    fn is_active_with(
        &self,
        hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        block_height: u32,
    ) -> bool {
        self.active_in()
            .is_none_or(|hardfork| hf_checker(hardfork, block_height))
    }

    /// Determines whether the native contract is active under the given settings.
    fn is_active(&self, settings: &ProtocolSettings, block_height: u32) -> bool {
        self.is_active_with(&|hf, h| settings.is_hardfork_enabled(hf, h), block_height)
    }

    /// Returns hardforks that should trigger a contract manifest refresh.
    ///
    /// This mirrors C# `NativeContract.Activations` for manifest-only updates
    /// such as supported standards changes.
    fn activations(&self) -> Vec<Hardfork> {
        Vec::new()
    }

    /// Returns the hardforks that affect this contract (methods/activations).
    ///
    /// Mirrors C# NativeContract `_usedHardforks` (excluding event attributes).
    fn used_hardforks(&self) -> Vec<Hardfork> {
        let mut hardforks = Vec::new();

        if let Some(hardfork) = self.active_in() {
            hardforks.push(hardfork);
        }

        for method in self.methods() {
            if let Some(hardfork) = method.active_in {
                hardforks.push(hardfork);
            }
            if let Some(hardfork) = method.deprecated_in {
                hardforks.push(hardfork);
            }
        }

        hardforks.extend(self.activations());
        hardforks.sort_unstable();
        hardforks.dedup();
        hardforks
    }

    /// Returns whether this block should initialize/refresh the native contract,
    /// resolving hardfork activation heights through `activation_height`.
    ///
    /// Matches C# `NativeContract.IsInitializeBlock` semantics including post-Huyao
    /// Policy-managed hardfork activations.
    fn is_initialize_block_with(
        &self,
        activation_height: &dyn Fn(Hardfork) -> Option<u32>,
        index: u32,
    ) -> (bool, Vec<Hardfork>) {
        let is_hit = |hardfork: Hardfork| activation_height(hardfork) == Some(index);
        let mut any_hit = self.active_in().is_some_and(is_hit);
        if !any_hit {
            for method in self.methods() {
                if method.active_in.is_some_and(is_hit) || method.deprecated_in.is_some_and(is_hit)
                {
                    any_hit = true;
                    break;
                }
            }
        }
        if !any_hit {
            any_hit = self.activations().into_iter().any(is_hit);
        }

        if any_hit {
            let mut hits = Vec::new();
            for hardfork in self.used_hardforks() {
                if is_hit(hardfork) {
                    hits.push(hardfork);
                }
            }
            if !hits.is_empty() {
                return (true, hits);
            }
        }

        if index == 0 && self.active_in().is_none() {
            return (true, Vec::new());
        }

        (false, Vec::new())
    }

    /// Returns whether this block should initialize/refresh the native contract.
    ///
    /// Matches C# `NativeContract.IsInitializeBlock` semantics.
    fn is_initialize_block(
        &self,
        settings: &ProtocolSettings,
        index: u32,
    ) -> (bool, Vec<Hardfork>) {
        self.is_initialize_block_with(&|hf| settings.hardforks.get(&hf).copied(), index)
    }

    /// Returns `true` when this native contract's generated `ContractState`
    /// depends exclusively on its concrete Rust type, `(hash, id)`, and the
    /// active hardfork bitmask (safe for process-wide `Arc<ContractState>` caching).
    fn has_static_contract_state(&self) -> bool {
        false
    }

    /// Returns the contract state metadata using `hf_checker` for hardfork checks.
    fn contract_state_with(
        &self,
        hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        block_height: u32,
    ) -> Option<ContractState> {
        if !self.is_active_with(hf_checker, block_height) {
            return None;
        }
        Some(build_native_contract_state_with(
            self,
            hf_checker,
            block_height,
        ))
    }

    /// Returns the contract state metadata if available.
    fn contract_state(
        &self,
        settings: &ProtocolSettings,
        block_height: u32,
    ) -> Option<ContractState> {
        self.contract_state_with(&|hf, h| settings.is_hardfork_enabled(hf, h), block_height)
    }

    /// Returns supported standards for the contract manifest using `hf_checker`.
    fn supported_standards_with(
        &self,
        _hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        _block_height: u32,
    ) -> Vec<String> {
        Vec::new()
    }

    /// Returns supported standards for the contract manifest.
    fn supported_standards(&self, settings: &ProtocolSettings, block_height: u32) -> Vec<String> {
        self.supported_standards_with(&|hf, h| settings.is_hardfork_enabled(hf, h), block_height)
    }

    /// Returns event descriptors for the contract manifest ABI using `hf_checker`.
    fn events_with(
        &self,
        _hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        _block_height: u32,
    ) -> Vec<ContractEventDescriptor> {
        Vec::new()
    }

    /// Returns event descriptors for the contract manifest ABI.
    fn events(
        &self,
        settings: &ProtocolSettings,
        block_height: u32,
    ) -> Vec<ContractEventDescriptor> {
        self.events_with(&|hf, h| settings.is_hardfork_enabled(hf, h), block_height)
    }

    /// Invokes a method on the native contract.
    fn invoke(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>>;

    /// Invokes a method on the native contract with access to the active
    /// scoped [`neo_vm::ExecutionEngine`] borrowed by `execute_with_host`.
    ///
    /// Contracts that perform synchronous nested contract calls or touch the
    /// live evaluation stack override this method; all other contracts inherit
    /// the default delegation to [`Self::invoke`].
    fn invoke_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        _vm: &mut neo_vm::ExecutionEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        self.invoke(engine, method, args)
    }

    /// Optional zero-marshaling dispatch directly on VM [`neo_vm::StackItem`] arguments.
    ///
    /// Called by `System.Contract.CallNative` only after contract activation,
    /// method existence, `RequiredCallFlags`, and upfront `CpuFee`/`StorageFee`
    /// checks have already succeeded. Returning `None` before mutating state
    /// falls back cleanly to canonical byte-array marshaling and [`Self::invoke`].
    fn try_invoke_stack_items(
        &self,
        _engine: &mut ApplicationEngine,
        _method: &str,
        _args: &[neo_vm::StackItem],
        _huyao_enabled: bool,
    ) -> Option<Result<neo_vm::StackItem>> {
        None
    }

    /// Variant of [`Self::try_invoke_stack_items`] with access to the active
    /// scoped [`neo_vm::ExecutionEngine`] borrowed by `execute_with_host`.
    fn try_invoke_stack_items_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        _vm: &mut neo_vm::ExecutionEngine,
        method: &str,
        args: &[neo_vm::StackItem],
        huyao_enabled: bool,
    ) -> Option<Result<neo_vm::StackItem>> {
        self.try_invoke_stack_items(engine, method, args, huyao_enabled)
    }

    /// Executes a plain-account NEP-17 transfer directly in Rust without
    /// spawning VM frames or allocating `BigInt`/`Vec` buffers when eligible.
    ///
    /// Returns `Ok(Some(true))` on completion, `Ok(None)` when any precondition
    /// requires canonical dispatch before mutating state, and `Err(...)` only if
    /// storage/notification emission fails.
    fn try_direct_transfer_plain_i128(
        &self,
        _engine: &mut ApplicationEngine,
        _from: &UInt160,
        _to: &UInt160,
        _amount: i128,
    ) -> Result<Option<bool>> {
        Ok(None)
    }

    /// Variant of [`Self::try_direct_transfer_plain_i128`] used by the prepared
    /// deferred path, which has already verified that `from`'s entry witness
    /// authorizes this contract at the current transaction's entry scope.
    fn try_direct_transfer_plain_i128_preauthorized(
        &self,
        engine: &mut ApplicationEngine,
        from: &UInt160,
        to: &UInt160,
        amount: i128,
    ) -> Result<Option<bool>> {
        self.try_direct_transfer_plain_i128(engine, from, to, amount)
    }

    /// Reads the Policy execution fee factor and storage price directly from
    /// storage for engine initialization, bypassing canonical method dispatch.
    ///
    /// Each `Option<u32>` mirrors whether the corresponding getter would return
    /// a non-empty encoded value: `Some(value)` assigns the engine field and
    /// `None` leaves it untouched. Returning `None` from the hook falls back to
    /// canonical method invocation. Implementations must observe the reads
    /// through the engine storage access path so read-write tracking is kept.
    fn direct_policy_fee_settings(
        &self,
        _engine: &ApplicationEngine,
        _faun_enabled: bool,
        _on_persist_transition: bool,
    ) -> Option<(Option<i64>, Option<u32>)> {
        None
    }

    /// Computes the committee witness address when this contract provides it.
    fn committee_address(
        &self,
        _settings: &ProtocolSettings,
        _snapshot: &neo_storage::persistence::PersistenceDataCache,
    ) -> Option<UInt160> {
        None
    }

    /// Called when the contract is initialized (genesis or hardfork activation).
    fn initialize(&self, _engine: &mut ApplicationEngine) -> Result<()> {
        Ok(())
    }

    /// Called when the contract is initialized for a specific activating hardfork
    /// (`None` at genesis when `active_in().is_none()`, or `Some(hf)` once per
    /// hardfork activating at the current block — matching C# `InitializeAsync(engine, hf)`).
    fn initialize_for_hardfork(
        &self,
        engine: &mut ApplicationEngine,
        hardfork: Option<Hardfork>,
    ) -> Result<()> {
        if hardfork == self.active_in() {
            self.initialize(engine)?;
        }
        Ok(())
    }

    /// Called on each block persistence.
    fn on_persist(&self, _engine: &mut ApplicationEngine) -> Result<()> {
        Ok(())
    }

    /// Called after block persistence.
    fn post_persist(&self, _engine: &mut ApplicationEngine) -> Result<()> {
        Ok(())
    }

    /// Returns a reference to self as `Any` for downcasting.
    fn as_any(&self) -> &dyn Any;
}

/// Represents a method in a native contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeMethod {
    /// The name of the method.
    pub name: String,

    /// The CPU fee for the method (in execution units, multiplied by `ExecFeeFactor`).
    #[serde(alias = "gas_cost")]
    pub cpu_fee: i64,

    /// The storage fee for the method (in storage units, multiplied by `StoragePrice`).
    #[serde(default)]
    pub storage_fee: i64,

    /// Whether the method is safe (read-only).
    pub safe: bool,

    /// The required call flags for this method.
    pub required_call_flags: u8,

    /// Parameter types for the method (used for native manifest ABI).
    pub parameters: Vec<ContractParameterType>,

    /// Parameter names for the method (used for native manifest ABI).
    ///
    /// When omitted or when the length does not match `parameters`, the ABI
    /// builder falls back to `arg{index}` names.
    #[serde(default)]
    pub parameter_names: Vec<String>,

    /// Hardfork that activates this method (matches C# `ContractMethodAttribute.ActiveIn`).
    #[serde(default)]
    pub active_in: Option<Hardfork>,

    /// Hardfork that deprecates this method (matches C# `ContractMethodAttribute.DeprecatedIn`).
    #[serde(default)]
    pub deprecated_in: Option<Hardfork>,

    /// Whether the method returns a nullable value.
    ///
    /// C# expresses this as a nullable return type (e.g. `BigInteger?`) while
    /// the ABI keeps the underlying `Integer` type. When set, an empty native
    /// result is pushed as a null stack item instead of being decoded as `0`.
    #[serde(default)]
    pub nullable: bool,

    /// Whether the method requires committee witness verification before argument
    /// conversion (`Neo v3.11.6`, PR #4868 `ContractMethodAttribute.CommitteeOnly`).
    #[serde(default)]
    pub committee_only: bool,

    /// Return type for the method (used for native manifest ABI).
    pub return_type: ContractParameterType,
}

impl NativeMethod {
    /// Creates a new native method.
    pub fn new(
        name: String,
        cpu_fee: i64,
        safe: bool,
        required_call_flags: u8,
        parameters: Vec<ContractParameterType>,
        return_type: ContractParameterType,
    ) -> Self {
        Self {
            name,
            cpu_fee,
            storage_fee: 0,
            safe,
            required_call_flags,
            parameters,
            parameter_names: Vec::new(),
            active_in: None,
            deprecated_in: None,
            nullable: false,
            committee_only: false,
            return_type,
        }
    }

    /// Marks the method as returning a nullable value (e.g. C# `BigInteger?`).
    pub fn with_nullable(mut self, nullable: bool) -> Self {
        self.nullable = nullable;
        self
    }

    /// Marks the method as requiring committee authorization before argument conversion.
    pub fn with_committee_only(mut self, committee_only: bool) -> Self {
        self.committee_only = committee_only;
        self
    }

    /// Marks the method as active starting from the given hardfork (inclusive).
    pub fn with_active_in(mut self, hardfork: Hardfork) -> Self {
        self.active_in = Some(hardfork);
        self
    }

    /// Marks the method as deprecated starting from the given hardfork (inclusive).
    pub fn with_deprecated_in(mut self, hardfork: Hardfork) -> Self {
        self.deprecated_in = Some(hardfork);
        self
    }

    /// Overrides the required call flags for this method.
    pub fn with_required_call_flags(mut self, flags: neo_primitives::CallFlags) -> Self {
        self.required_call_flags = flags.bits();
        self
    }

    /// Sets parameter names used in the generated native manifest ABI.
    pub fn with_parameter_names(mut self, parameter_names: Vec<String>) -> Self {
        self.parameter_names = parameter_names;
        self
    }

    /// Sets the storage fee for this method (multiplied by `StoragePrice`).
    pub fn with_storage_fee(mut self, storage_fee: i64) -> Self {
        self.storage_fee = storage_fee;
        self
    }

    /// Returns true if this method is active under `hf_checker` at the given height.
    pub fn is_active_with<F: Fn(Hardfork, u32) -> bool>(
        &self,
        hf_checker: F,
        block_height: u32,
    ) -> bool {
        is_active_for(self, hf_checker, block_height)
    }

    /// Returns true if this method is active at the given height.
    pub fn is_active(&self, settings: &ProtocolSettings, block_height: u32) -> bool {
        self.is_active_with(|hf, h| settings.is_hardfork_enabled(hf, h), block_height)
    }

    /// Creates a new safe (read-only) method.
    pub fn safe(
        name: String,
        gas_cost: i64,
        parameters: Vec<ContractParameterType>,
        return_type: ContractParameterType,
    ) -> Self {
        Self::new(name, gas_cost, true, 0, parameters, return_type)
    }

    /// Creates a new unsafe (state-changing) method.
    pub fn unsafe_method(
        name: String,
        gas_cost: i64,
        required_call_flags: u8,
        parameters: Vec<ContractParameterType>,
        return_type: ContractParameterType,
    ) -> Self {
        Self::new(
            name,
            gas_cost,
            false,
            required_call_flags,
            parameters,
            return_type,
        )
    }
}

impl HardforkActivable for NativeMethod {
    fn active_in(&self) -> Option<Hardfork> {
        self.active_in
    }

    fn deprecated_in(&self) -> Option<Hardfork> {
        self.deprecated_in
    }
}

/// Checks whether a hardfork-activable item is active.
///
/// Mirrors C# `NativeContract.IsActive(...)` hardfork activation semantics.
pub fn is_active_for<T: HardforkActivable>(
    item: &T,
    hf_checker: impl Fn(Hardfork, u32) -> bool,
    block_height: u32,
) -> bool {
    // Interval semantics matching C# [ContractMethod(activeSince, deprecatedSince)]:
    // active from `active_in` (inclusive) until `deprecated_in` (exclusive).
    let activated = item
        .active_in()
        .is_none_or(|hardfork| hf_checker(hardfork, block_height));
    let retired = item
        .deprecated_in()
        .is_some_and(|hardfork| hf_checker(hardfork, block_height));
    activated && !retired
}

/// Base implementation for native contracts.
#[derive(Debug)]
pub struct BaseNativeContract {
    /// The hash of the contract.
    pub hash: UInt160,

    /// The name of the contract.
    pub name: String,

    /// The supported methods.
    pub methods: Vec<NativeMethod>,
}

impl BaseNativeContract {
    /// Creates a new base native contract.
    pub fn new(hash: UInt160, name: String, methods: Vec<NativeMethod>) -> Self {
        Self {
            hash,
            name,
            methods,
        }
    }

    /// Finds a method by name.
    pub fn find_method(&self, name: &str) -> Option<&NativeMethod> {
        self.methods.iter().find(|m| m.name == name)
    }

    /// Validates that a method exists and can be called.
    pub fn validate_method_call(&self, method: &str) -> Result<&NativeMethod> {
        self.find_method(method)
            .ok_or_else(|| Error::native_contract(format!("Method not found: {method}")))
    }
}

/// Macro to generate boilerplate `NativeContract` method bodies.
///
/// Place this inside an `impl NativeContract for YourType { ... }` block.
/// It expands to definitions for `hash()`, `name()`, `methods()`, `invoke()`
/// (delegating to `self.invoke_method`), and `as_any()`.
///
/// # Forms
///
/// - **Field hash**: `impl_native_contract!(hash_field, "Name", methods_field);`
///   The hash is read from `self.hash_field`.
/// - **Expr hash**: `impl_native_contract!(expr, "Name", methods_field);`
///   The hash is the given expression.
/// - **Metadata only**: `impl_native_contract!(metadata_only: hash_field, "Name", methods_field);`
///   Generates everything except `invoke()`, for contracts whose dispatch does
///   not follow the `self.invoke_method(engine, method, args)` convention and
///   therefore keeps a hand-written `invoke()`.
///
/// Any form may end with `, events = descriptor_fn` to forward the trait's
/// `events()` to `Self::descriptor_fn(settings, block_height)`.
#[macro_export]
macro_rules! impl_native_contract {
    // Shared `hash` body reading a struct field — the macro is expanded
    // inside an impl block, so binder and use live in the same expansion.
    (@hash_field $hash_field:ident) => {
        fn hash(&self) -> ::neo_primitives::UInt160 {
            self.$hash_field
        }
    };
    // ...and for an arbitrary hash expression.
    (@hash_expr $hash:expr_2021) => {
        fn hash(&self) -> ::neo_primitives::UInt160 {
            $hash
        }
    };
    // The `invoke` following the `self.invoke_method` convention.
    (@invoke) => {
        fn invoke(
            &self,
            engine: &mut $crate::application_engine::ApplicationEngine,
            method: &str,
            args: &[::std::vec::Vec<u8>],
        ) -> $crate::error::CoreResult<::std::vec::Vec<u8>> {
            self.invoke_method(engine, method, args)
        }
    };
    // The metadata methods every form shares.
    (@rest $name:expr_2021, $methods_field:ident $(, events = $events:ident)?) => {
        fn name(&self) -> &str {
            $name
        }

        fn methods(&self) -> &[$crate::application_engine::NativeMethod] {
            &self.$methods_field
        }

        fn as_any(&self) -> &dyn ::std::any::Any {
            self
        }

        fn has_static_contract_state(&self) -> bool {
            true
        }

        $(fn events_with(
            &self,
            hf_checker: &dyn Fn(::neo_protocol::Hardfork, u32) -> bool,
            block_height: u32,
        ) -> ::std::vec::Vec<$crate::manifest::ContractEventDescriptor> {
            Self::$events(hf_checker, block_height)
        })?
    };
    // Arm 1: hash is a struct field (ident) — generates `self.$hash_field`
    ($hash_field:ident, $name:expr_2021, $methods_field:ident $(, events = $events:ident)?) => {
        impl_native_contract!(@hash_field $hash_field);
        impl_native_contract!(@rest $name, $methods_field $(, events = $events)?);
        impl_native_contract!(@invoke);
    };
    // Arm 2: metadata only (hash is a struct field), hand-written `invoke`
    (metadata_only: $hash_field:ident, $name:expr_2021, $methods_field:ident $(, events = $events:ident)?) => {
        impl_native_contract!(@hash_field $hash_field);
        impl_native_contract!(@rest $name, $methods_field $(, events = $events)?);
    };
    // Arm 3: hash is an arbitrary expression
    ($hash:expr_2021, $name:expr_2021, $methods_field:ident $(, events = $events:ident)?) => {
        impl_native_contract!(@hash_expr $hash);
        impl_native_contract!(@rest $name, $methods_field $(, events = $events)?);
        impl_native_contract!(@invoke);
    };
}

fn build_native_contract_state_with<T: NativeContract + ?Sized>(
    contract: &T,
    hf_checker: &dyn Fn(Hardfork, u32) -> bool,
    block_height: u32,
) -> ContractState {
    let syscall_hash = neo_vm::interop_hash("System.Contract.CallNative");

    // Native contract state generation: include a method if either:
    // 1. It has no ActiveIn (always present), OR
    // 2. Its ActiveIn hardfork activation height has been reached, OR
    // 3. Its ActiveIn hardfork activation height is 0 (part of genesis config)
    //
    // In C#, native contracts are UPDATED at each hardfork activation height.
    // Methods added in later hardforks (e.g., HfEchidna) are only included
    // once that hardfork height is reached. This matches the C# behavior where
    // the method simply didn't exist in the source code until that release.
    let mut methods: Vec<&NativeMethod> = contract
        .methods()
        .iter()
        .filter(|method| method.is_active_with(hf_checker, block_height))
        .collect();
    methods.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then(a.parameters.len().cmp(&b.parameters.len()))
    });

    let mut builder = ScriptBuilder::new();
    let mut abi_methods = Vec::with_capacity(methods.len());

    for method in methods {
        let offset = builder.len() as i32;
        // C# pushes 0 (the version number, not the method index):
        //   sb.EmitPush(0);  // version
        //   sb.EmitSysCall(ApplicationEngine.System_Contract_CallNative);
        //   sb.Emit(OpCode.RET);
        // The method is resolved by the instruction pointer offset, not this value.
        builder.emit_push_int(0);
        builder.emit_syscall_hash(syscall_hash);
        builder.emit_opcode(OpCode::RET);

        let has_names = method.parameter_names.len() == method.parameters.len();
        let parameters = method
            .parameters
            .iter()
            .enumerate()
            .map(|(index, param_type)| {
                let name = if has_names {
                    method.parameter_names[index].clone()
                } else {
                    format!("arg{index}")
                };
                ContractParameterDefinition::new(name, *param_type)
                    .expect("native parameter definition")
            })
            .collect();

        let descriptor = ContractMethodDescriptor::new(
            method.name.clone(),
            parameters,
            method.return_type,
            offset,
            method.safe,
        )
        .expect("native method descriptor");
        abi_methods.push(descriptor);
    }

    let nef = NefFile::new("neo-core-v3.0".to_string(), builder.to_array());

    let mut manifest = ContractManifest::new_native(contract.name().to_string());
    manifest.supported_standards = contract.supported_standards_with(hf_checker, block_height);
    manifest.abi = ContractAbi::new(abi_methods, contract.events_with(hf_checker, block_height));

    ContractState::new(contract.id(), contract.hash(), nef, manifest)
}
