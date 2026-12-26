//! Application engine core implementation aligned with Neo C# version.
//! This module implements the Neo N3 smart contract execution engine, providing
//! the runtime environment for executing NeoVM scripts with blockchain context.
//!
//! # Architecture
//!
//! ```text
//! +-------------------------------------------------------------+
//! |                    ApplicationEngine                         |
//! |  +---------------------------------------------------------+|
//! |  |                   ExecutionEngine (VM)                   ||
//! |  |  +----------+  +----------+  +----------------------+  ||
//! |  |  | Script   |  | Stack    |  | Execution Contexts   |  ||
//! |  |  | Loader   |  | Manager  |  | (call stack)         |  ||
//! |  |  +----------+  +----------+  +----------------------+  ||
//! |  +---------------------------------------------------------+|
//! |  +---------------------------------------------------------+|
//! |  |                  Interop Services                        ||
//! |  |  +----------+  +----------+  +----------+  +---------+ ||
//! |  |  | Runtime  |  | Storage  |  | Crypto   |  | Contract| ||
//! |  |  | Interops |  | Interops |  | Interops |  | Interops| ||
//! |  |  +----------+  +----------+  +----------+  +---------+ ||
//! |  +---------------------------------------------------------+|
//! |  +---------------------------------------------------------+|
//! |  |                  Blockchain Context                      ||
//! |  |  +----------+  +----------+  +----------------------+  ||
//! |  |  | PersistenceDataCache|  | Settings |  | Native Contracts     |  ||
//! |  |  | (state)  |  | (proto)  |  | (NEO, GAS, Policy)   |  ||
//! |  |  +----------+  +----------+  +----------------------+  ||
//! |  +---------------------------------------------------------+|
//! +-------------------------------------------------------------+
//! ```
//!
//! # Key Components
//!
//! - [`ApplicationEngine`]: Main execution engine wrapping the NeoVM
//! - [`TriggerType`]: Execution trigger (OnPersist, Application, PostPersist, Verification)
//! - [`CallFlags`]: Permission flags for contract calls
//! - [`NotifyEventArgs`]: Smart contract notification events
//! - [`LogEventArgs`]: Smart contract log events
//!
//! # Interop Services
//!
//! The engine provides system call (interop) services organized by category:
//! - **Runtime**: Block/transaction info, notifications, logging, gas management
//! - **Storage**: Contract storage read/write/delete/find operations
//! - **Crypto**: Hash functions, signature verification
//! - **Contract**: Contract deployment, updates, calls, native contract access
//! - **Iterator**: Storage iterator traversal
//!
//! # Execution Flow
//!
//! 1. Create engine with trigger type and blockchain snapshot
//! 2. Load script and set entry point
//! 3. Execute until completion or fault
//! 4. Collect notifications, logs, and gas consumption
//! 5. Commit or rollback state changes based on result
//!
//! # Gas Metering
//!
//! All operations consume GAS based on computational cost. The engine tracks:
//! - `gas_consumed`: Total GAS used during execution
//! - `fee_per_byte`: Network fee per transaction byte
//! - Execution limits prevent infinite loops and resource exhaustion
//!
//! The `ApplicationEngine` implementation is split across multiple files in this
//! directory to keep individual methods readable while preserving a single Rust
//! module boundary (matching the C# layout).
pub mod contract;
pub mod crypto;
pub mod helper;
pub mod iterator;
pub mod op_code_prices;
pub mod op_code_prices_v1;
pub mod runtime;
pub mod storage;
use crate::error::{CoreError as Error, Result};
use neo_cryptography::{Crypto, murmur128};
use neo_primitives::constants::HASH_SIZE;
use neo_protocol::Hardfork;
use neo_protocol::block::Block;
use neo_vm::evaluation_stack::EvaluationStack;
use neo_vm::execution_context::ExecutionContext;
use neo_vm::interop_service::{InteropHost, InteropService};
use neo_vm::jump_table::JumpTable;
use neo_vm::script::Script;
// InteropInterface trait removed - StackValue::Interop(u64) is used instead
// VerifiableInterop is now stored via the interop host registry, not inline in the VM stack
use self::contract::register_contract_interops;
use self::crypto::register_crypto_interops;
use self::iterator::register_iterator_interops;
use self::runtime::register_runtime_interops;
use self::storage::register_storage_interops;
use self::storage_context::StorageContext;
use crate::contract_state::ContractState;
use crate::diagnostic::Diagnostic;
use crate::execution_context_state::ExecutionContextState;
use crate::helper::Helper;
use crate::iterators::StorageIterator;
use crate::iterators::iterator::StorageIterator as _;
use crate::log_event_args::LogEventArgs;
use crate::manifest::ContractMethodDescriptor;
pub use contract_metadata_cache::{
    CONTRACT_METADATA_CACHE_CAPACITY, ContractMetadataCache, ContractMetadataCacheStatsSnapshot,
    ContractMetadataKey, contract_metadata_cache_stats, invalidate_global_contract_metadata_cache,
};
pub use contract_script_cache::{
    CONTRACT_SCRIPT_CACHE_CAPACITY, CONTRACT_SCRIPT_CACHE_MAX_BYTES,
    ContractScriptCacheStatsSnapshot, contract_script_cache_stats,
};
pub use direct_nep17::{
    DirectTransferDeclineReason, NATIVE_METHOD_ENTRY_INSTRUCTIONS, compute_nep17_transfer_femto,
    compute_relaxed_nep17_transfer_femto, compute_trivial_ret_femto,
};
pub use execution_state::{LedgerTransactionStates, PersistedTransactionState};
pub use execution_strategy::{
    CanonicalVerificationSource, ExecutionFingerprint, ExecutionMode, ExecutionReport,
    ExecutionRequest, ExecutionStrategy, ExecutionStrategyObserver, RelaxedTransferParams,
    TransferParams, TransferTail, TrivialRetParams, execute_application_script,
    parse_fast_path_candidate, parse_relaxed_fast_path_candidate, parse_trivial_ret_script,
};
pub use fast_path::Nep17Parser;
pub use hardfork_activable::HardforkActivable;
pub use native_contract::{
    NativeContract, NativeContractsCache, NativeContractsCacheEntry, NativeMethod,
};
pub use native_services::{
    EngineEventObserver, EngineNativeServices, NativeChainQueries, NativeRegistry,
    NativeStateReader, WitnessHashResolver,
};
use neo_primitives::Verifiable;
use neo_primitives::{CallFlags, ContractParameterType, FindOptions, TriggerType};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::transaction::Transaction;
use neo_protocol::transaction_attribute::TransactionAttribute;
use neo_protocol::witness_condition::WitnessCondition;
use neo_protocol::witness_rule_action::WitnessRuleAction;
use neo_storage::SeekDirection;
use neo_storage::persistence::PersistenceDataCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::ExecutionEngineLimits;
use neo_vm::Instruction;
use neo_vm::NotifyEventArgs;
use neo_vm::OpCode;
use neo_vm::RwSetTracker;
use neo_vm::VmState as VMState;
use neo_vm::{ExecutionEngine, StackItem, VmError, VmResult};
use num_traits::ToPrimitive;
use parking_lot::Mutex;
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Opt-in wall-clock observation for host syscalls. Implementations must not
/// mutate execution state; nested calls are included in their caller's elapsed time.
pub trait ApplicationEngineProfiler: Send + Sync {
    /// Records the elapsed wall-clock duration of a host syscall identified by `hash`.
    fn record_syscall(&self, hash: u32, elapsed: Duration);

    /// Counts executed opcodes without adding clock reads or allocation to the
    /// instruction loop. The callback is only reached with a profiler attached.
    fn record_opcode(&self, _opcode: u8) {}

    /// Counts instructions actually executed by the fast interpreter rather
    /// than merely contexts that were eligible for it.
    fn record_external_instruction(&self) {}

    /// Records one inclusive dynamic contract-call boundary. Implementations
    /// receive the raw hash and borrow the method name so the production path
    /// performs no formatting; this callback is only reached with a profiler.
    fn record_contract_call(
        &self,
        _contract_hash: UInt160,
        _method: &str,
        _argument_count: usize,
        _elapsed: Duration,
    ) {
    }
}

/// Maximum GAS (in datoshi) available to an engine created for testing/invoke
/// (C# `ApplicationEngine.TestModeGas = 20_00000000` = 20 GAS).
pub const TEST_MODE_GAS: i64 = 2_000_000_000;
/// Largest datoshi budget whose femtoGAS value fits in a `u64`:
/// `1,844,674,407,370` datoshi (`18,446.74407370 GAS`, C# `ApplicationEngine.MaxGas`, PR #4915).
pub const MAX_GAS: i64 = (u64::MAX / (10_000u64 * 1_000u64)) as i64;
/// Maximum length (in bytes) of an event name.
pub const MAX_EVENT_NAME: usize = 32;
/// Maximum serialized size (in bytes) of a single notification.
pub const MAX_NOTIFICATION_SIZE: usize = 1024;
/// Maximum number of notifications a single execution may emit (C# `MaxNotificationCounter`).
pub const MAX_NOTIFICATION_COUNT: usize = 512;
/// Fee units charged to verify one signature (C# `CheckSigPrice`).
pub const CHECK_SIG_PRICE: i64 = 1 << 15;
/// Scaling factor between raw internal fee counters and datoshi GAS amounts.
pub const FEE_FACTOR: i64 = 10000;
/// Scaling factor between picoGAS and the femtoGAS unit the fee counters use
/// since neo v3.11.2 (C# `ApplicationEngine.OpcodePriceMultiplier`).
///
/// 1 femtoGAS = 1e-15 GAS, so one datoshi is `FEE_FACTOR * OPCODE_PRICE_MULTIPLIER`
/// femtoGAS and one picoGAS is `OPCODE_PRICE_MULTIPLIER` femtoGAS.
pub const OPCODE_PRICE_MULTIPLIER: i64 = 1000;

/// Number of femtoGAS units in one datoshi (`FEE_FACTOR * OPCODE_PRICE_MULTIPLIER`).
pub const FEMTO_PER_DATOSHI: i128 = (FEE_FACTOR as i128) * (OPCODE_PRICE_MULTIPLIER as i128);

/// Converts a femtoGAS fee counter into datoshi, rounding up to the nearest
/// integer datoshi (matching C# `ApplicationEngine.FeeConsumed` scaling).
#[inline]
#[must_use]
pub fn femto_to_datoshi_ceil(femto: i128) -> i64 {
    let consumed = femto.saturating_add(FEMTO_PER_DATOSHI - 1) / FEMTO_PER_DATOSHI;
    consumed.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_femto_to_datoshi_ceil_extremes() {
        assert_eq!(femto_to_datoshi_ceil(0), 0);
        assert_eq!(femto_to_datoshi_ceil(1), 1);
        assert_eq!(femto_to_datoshi_ceil(FEMTO_PER_DATOSHI - 1), 1);
        assert_eq!(femto_to_datoshi_ceil(FEMTO_PER_DATOSHI), 1);
        assert_eq!(femto_to_datoshi_ceil(FEMTO_PER_DATOSHI + 1), 2);
        assert_eq!(femto_to_datoshi_ceil(-1), 0);
        assert_eq!(femto_to_datoshi_ceil(-FEMTO_PER_DATOSHI), 0);
        assert_eq!(femto_to_datoshi_ceil(-FEMTO_PER_DATOSHI - 1), 0);
        assert_eq!(femto_to_datoshi_ceil(i128::MAX), i64::MAX);
        assert_eq!(femto_to_datoshi_ceil(i128::MIN), i64::MIN);
    }

    #[kani::proof]
    fn prove_femto_to_datoshi_ceil_exact_non_negative_step() {
        // Test full symbolic remainder across [0, FEMTO_PER_DATOSHI) for a
        // representative 8-bit datoshi quotient (covers 0, 1, ..., 255).
        let q: u8 = kani::any();
        let rem: u32 = kani::any();
        kani::assume(i128::from(rem) < FEMTO_PER_DATOSHI);
        let femto = i128::from(q) * FEMTO_PER_DATOSHI + i128::from(rem);
        let expected = if rem > 0 {
            i64::from(q) + 1
        } else {
            i64::from(q)
        };
        assert_eq!(femto_to_datoshi_ceil(femto), expected);
    }

    #[kani::proof]
    fn prove_femto_to_datoshi_ceil_local_monotonic() {
        let x: u32 = kani::any();
        let lo = femto_to_datoshi_ceil(i128::from(x));
        let hi = femto_to_datoshi_ceil(i128::from(x) + 1);
        assert!(lo <= hi);
        assert!(hi - lo <= 1);
    }
}
pub(crate) type InteropHandler = fn(&mut ApplicationEngine, &mut ExecutionEngine) -> VmResult<()>;
type StdResult<T> = std::result::Result<T, String>;
#[derive(Clone, Copy)]
struct HostInteropHandler {
    price: i64,
    /// Fixed price in 1e-11 GAS units once `HF_Huyao` is active
    /// (C# `InteropPriceAttribute.Coefficient`), if the service has one.
    huyao_price: Option<i64>,
    required_call_flags: CallFlags,
    handler: InteropHandler,
}
fn map_core_error_to_vm_error(error: Error) -> VmError {
    match error {
        Error::InsufficientGas {
            required,
            available,
        } => VmError::gas_exhausted(required, available),
        other => VmError::invalid_operation_msg(other.to_string()),
    }
}
/// VM fault raised by a failed interop syscall, attributed to `service`.
fn interop_service_error(service: &str, error: String) -> VmError {
    VmError::InteropService {
        service: service.to_string(),
        error,
    }
}
/// Maps the result of an engine method serving the interop `service`.
fn interop_service_result(service: &str, result: StdResult<()>) -> VmResult<()> {
    result.map_err(|error| interop_service_error(service, error))
}
const INTEROP_TABLE_BITS: u32 = 8;
const INTEROP_TABLE_SIZE: usize = 1 << INTEROP_TABLE_BITS;
const INTEROP_TABLE_MASK: usize = INTEROP_TABLE_SIZE - 1;
const INTEROP_TABLE_MAX_INLINE: usize = 192;

fn noop_interop_handler(_: &mut ApplicationEngine, _: &mut ExecutionEngine) -> VmResult<()> {
    Ok(())
}

#[derive(Clone, Copy)]
struct InteropSlot {
    hash: u32,
    occupied: bool,
    has_huyao_price: bool,
    required_call_flags: CallFlags,
    price: i64,
    huyao_price: i64,
    handler: InteropHandler,
}

impl InteropSlot {
    const EMPTY: Self = Self {
        hash: 0,
        occupied: false,
        has_huyao_price: false,
        required_call_flags: CallFlags::NONE,
        price: 0,
        huyao_price: 0,
        handler: noop_interop_handler,
    };

    #[inline(always)]
    fn from_entry(hash: u32, entry: HostInteropHandler) -> Self {
        Self {
            hash,
            occupied: true,
            has_huyao_price: entry.huyao_price.is_some(),
            required_call_flags: entry.required_call_flags,
            price: entry.price,
            huyao_price: entry.huyao_price.unwrap_or(0),
            handler: entry.handler,
        }
    }

    #[inline(always)]
    fn into_entry(self) -> HostInteropHandler {
        HostInteropHandler {
            price: self.price,
            huyao_price: self.has_huyao_price.then_some(self.huyao_price),
            required_call_flags: self.required_call_flags,
            handler: self.handler,
        }
    }
}

/// Flat L1-cache-resident open-addressed table mapping pre-hashed 32-bit
/// Neo syscall IDs directly to [`HostInteropHandler`] descriptors.
#[derive(Clone)]
struct InteropHandlerTable {
    slots: [InteropSlot; INTEROP_TABLE_SIZE],
    len: usize,
    overflow: Vec<(u32, HostInteropHandler)>,
}

impl InteropHandlerTable {
    const EMPTY: Self = Self {
        slots: [InteropSlot::EMPTY; INTEROP_TABLE_SIZE],
        len: 0,
        overflow: Vec::new(),
    };

    #[inline(always)]
    fn start_index(hash: u32) -> usize {
        (hash.wrapping_mul(0x9E37_79B9) >> (32 - INTEROP_TABLE_BITS)) as usize
    }

    #[inline(always)]
    fn get(&self, hash: u32) -> Option<HostInteropHandler> {
        let mut idx = Self::start_index(hash);
        loop {
            let slot = &self.slots[idx];
            if !slot.occupied {
                break;
            }
            if slot.hash == hash {
                return Some(slot.into_entry());
            }
            idx = (idx + 1) & INTEROP_TABLE_MASK;
        }
        if !self.overflow.is_empty() {
            return self
                .overflow
                .iter()
                .find(|(h, _)| *h == hash)
                .map(|(_, entry)| *entry);
        }
        None
    }

    fn insert(&mut self, hash: u32, entry: HostInteropHandler) {
        let mut idx = Self::start_index(hash);
        loop {
            let slot = &mut self.slots[idx];
            if !slot.occupied {
                if self.len < INTEROP_TABLE_MAX_INLINE {
                    *slot = InteropSlot::from_entry(hash, entry);
                    self.len += 1;
                    return;
                }
                break;
            }
            if slot.hash == hash {
                *slot = InteropSlot::from_entry(hash, entry);
                return;
            }
            idx = (idx + 1) & INTEROP_TABLE_MASK;
        }
        if let Some((_, existing)) = self.overflow.iter_mut().find(|(h, _)| *h == hash) {
            *existing = entry;
        } else {
            self.overflow.push((hash, entry));
            self.len += 1;
        }
    }
}

impl Default for InteropHandlerTable {
    fn default() -> Self {
        Self::EMPTY
    }
}

struct VmEngineHost {
    engine: Option<ExecutionEngine>,
}
impl VmEngineHost {
    fn new(engine: ExecutionEngine) -> Self {
        Self {
            engine: Some(engine),
        }
    }
    fn take(&mut self) -> ExecutionEngine {
        self.engine
            .take()
            .expect("ExecutionEngine is already borrowed by an active execute_with_host frame")
    }
    fn restore(&mut self, engine: ExecutionEngine) {
        self.engine = Some(engine);
    }
    fn engine(&self) -> &ExecutionEngine {
        self.engine
            .as_ref()
            .expect("ExecutionEngine is currently borrowed by an active execute_with_host frame")
    }
    fn engine_mut(&mut self) -> &mut ExecutionEngine {
        self.engine
            .as_mut()
            .expect("ExecutionEngine is currently borrowed by an active execute_with_host frame")
    }
    fn try_engine(&self) -> Option<&ExecutionEngine> {
        self.engine.as_ref()
    }
    fn try_engine_mut(&mut self) -> Option<&mut ExecutionEngine> {
        self.engine.as_mut()
    }
    fn current_context(&self) -> Option<&ExecutionContext> {
        self.engine().current_context()
    }
}
/// Represents a contract call queued by a native contract.
///
/// Native contracts sometimes need to invoke a user contract (e.g., NEP-17
/// `onNEP17Payment`) but cannot safely switch the current VM context while the
/// native syscall is still executing. Instead, we queue the call and let the
/// `System.Contract.CallNative` handler load it after the native method has
/// returned its value.
#[derive(Clone, Debug)]
struct PendingNativeCall {
    calling_script_hash: UInt160,
    contract_hash: UInt160,
    method: String,
    has_return_value: bool,
    args: Vec<StackItem>,
}
/// Deferred argument cleanup and return-value push for a native contract call
/// that loaded one or more VM callbacks (C# `NativeContract.Invoke` pops args
/// and pushes the return value after `await task` resolves).
#[derive(Clone, Debug)]
struct PendingNativeCompletion {
    native_frame_depth: usize,
    arg_count: usize,
    return_item: Option<StackItem>,
}
/// Immutable shared map of preloaded contract states (typically native contracts)
/// passed into per-transaction engines with O(1) atomic clone instead of cloning
/// a `HashMap`.
pub type SharedContractMap = Arc<rustc_hash::FxHashMap<UInt160, Arc<ContractState>>>;

/// Two-level copy-on-write contract state table: shares the immutable seeded
/// native-contract map across transactions and allocates the small `FxHashMap`
/// overlay lazily on first mutation or user-contract load.
#[derive(Clone, Default)]
pub(super) struct ContractCache {
    base: Option<SharedContractMap>,
    overlay: rustc_hash::FxHashMap<UInt160, Option<Arc<ContractState>>>,
    base_cleared: bool,
}

impl ContractCache {
    #[inline]
    pub(super) fn from_shared_base(base: SharedContractMap) -> Self {
        Self {
            base: (!base.is_empty()).then_some(base),
            overlay: rustc_hash::FxHashMap::default(),
            base_cleared: false,
        }
    }

    #[inline]
    pub(super) fn get(&self, hash: &UInt160) -> Option<&Arc<ContractState>> {
        if !self.overlay.is_empty()
            && let Some(entry) = self.overlay.get(hash)
        {
            return entry.as_ref();
        }
        if self.base_cleared {
            return None;
        }
        self.base.as_ref()?.get(hash)
    }

    #[inline]
    pub(super) fn contains_key(&self, hash: &UInt160) -> bool {
        self.get(hash).is_some()
    }

    #[inline]
    pub(super) fn insert(&mut self, hash: UInt160, state: Arc<ContractState>) {
        self.overlay.insert(hash, Some(state));
    }

    #[inline]
    pub(super) fn remove(&mut self, hash: &UInt160) {
        if self.base_cleared {
            self.overlay.remove(hash);
        } else {
            self.overlay.insert(*hash, None);
        }
    }

    #[inline]
    pub(super) fn clear(&mut self) {
        self.overlay.clear();
        self.base_cleared = true;
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&UInt160) -> bool) {
        self.overlay.retain(|hash, entry| match entry {
            Some(_) => keep(hash),
            None => !self.base_cleared,
        });
        if !self.base_cleared
            && let Some(base) = self.base.as_ref()
        {
            for hash in base.keys() {
                if !keep(hash) {
                    self.overlay.insert(*hash, None);
                }
            }
        }
    }

    #[inline]
    pub(super) fn reset_to_seeded(&mut self, seeded: &SharedContractMap) {
        self.overlay.clear();
        self.base_cleared = false;
        self.base = (!seeded.is_empty()).then(|| Arc::clone(seeded));
    }

    #[inline]
    pub(super) fn base_matches(&self, seeded: &SharedContractMap) -> bool {
        !self.base_cleared
            && match (&self.base, seeded.is_empty()) {
                (None, true) => true,
                (Some(base), false) => Arc::ptr_eq(base, seeded),
                _ => false,
            }
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn len(&self) -> usize {
        if self.base_cleared {
            return self.overlay.values().filter(|v| v.is_some()).count();
        }
        let Some(base) = self.base.as_ref() else {
            return self.overlay.values().filter(|v| v.is_some()).count();
        };
        if self.overlay.is_empty() {
            return base.len();
        }
        let mut count = base.len();
        for (hash, entry) in &self.overlay {
            match (base.contains_key(hash), entry.is_some()) {
                (false, true) => count += 1,
                (true, false) => count = count.saturating_sub(1),
                _ => {}
            }
        }
        count
    }

    pub(super) fn to_cloned_state_map(&self) -> HashMap<UInt160, ContractState> {
        let mut out = HashMap::with_capacity(self.len());
        if !self.base_cleared
            && let Some(base) = self.base.as_ref()
        {
            for (hash, state) in base.iter() {
                out.insert(*hash, (**state).clone());
            }
        }
        for (hash, entry) in &self.overlay {
            match entry {
                Some(state) => {
                    out.insert(*hash, (**state).clone());
                }
                None => {
                    out.remove(hash);
                }
            }
        }
        out
    }

    pub(super) fn to_shared_hash_map(&self) -> HashMap<UInt160, Arc<ContractState>> {
        let mut out = HashMap::with_capacity(self.len());
        if !self.base_cleared
            && let Some(base) = self.base.as_ref()
        {
            for (hash, state) in base.iter() {
                out.insert(*hash, Arc::clone(state));
            }
        }
        for (hash, entry) in &self.overlay {
            match entry {
                Some(state) => {
                    out.insert(*hash, Arc::clone(state));
                }
                None => {
                    out.remove(hash);
                }
            }
        }
        out
    }
}

/// The Neo N3 application engine: executes smart contracts on the VM,
/// charging GAS for syscalls and collecting notifications and logs.
pub struct ApplicationEngine {
    trigger: TriggerType,
    script_container: Option<Arc<dyn Verifiable>>,
    persisting_block: Option<Arc<Block>>,
    protocol_settings: Arc<ProtocolSettings>,
    gas_limit: i64,
    gas_consumed: i128,
    fee_amount: i128,
    fee_consumed: i128,
    exec_fee_factor: i64,
    /// Per-opcode dynamic price calculators used since `HF_Huyao`
    /// (C# `ApplicationEngine.DynamicPriceTable`).
    dynamic_price_table: &'static op_code_prices_v1::DynamicPriceTable,
    /// `true` once `HF_Huyao` is active at the persisting index: instruction
    /// prices are then charged after execution from the opcode's `RunStats`
    /// (C# `_postExecuteInstruction`) instead of up front from the static
    /// table (C# `_preExecuteInstruction`).
    use_dynamic_pricing: bool,
    /// Per-engine fast-path cache for the static 256-entry femtoGAS opcode table.
    fast_gas_cache: Option<((i64, bool), &'static [u64; 256])>,
    storage_price: u32,
    call_flags: CallFlags,
    vm_engine: VmEngineHost,
    interop_handlers: std::borrow::Cow<'static, InteropHandlerTable>,
    snapshot_cache: Arc<PersistenceDataCache>,
    original_snapshot_cache: Arc<PersistenceDataCache>,
    /// Recycled empty child overlay caches reused across nested `WRITE_STATES`
    /// cross-contract calls to avoid allocating a fresh `Arc<SharedCacheState>`
    /// and `Arc<PersistenceDataCache>` on every call.
    recycled_overlays: Vec<Arc<PersistenceDataCache>>,
    notifications: Vec<NotifyEventArgs>,
    logs: Vec<LogEventArgs>,
    native_registry: NativeRegistry,
    native_state_reader: Arc<dyn NativeStateReader>,
    witness_hash_resolver: Arc<dyn WitnessHashResolver>,
    chain_queries: Option<Arc<dyn NativeChainQueries>>,
    policy_hash: UInt160,
    /// Storage contract id of the Policy native contract (normally `-7`),
    /// resolved once from the registry to make write invalidation a cheap compare.
    policy_contract_id: i32,
    /// Hardfork activation heights from `ProtocolSettings`, indexed by
    /// [`Hardfork::index`], precomputed once to avoid repeated settings map
    /// lookups on every hardfork resolution and activation scan.
    configured_hardfork_heights: [Option<u32>; Hardfork::COUNT],
    /// On-chain Policy hardfork activation heights, indexed by
    /// [`Hardfork::index`] and resolved at most once per engine.
    ///
    /// The table is only built when a hardfork check actually needs Policy
    /// storage (i.e. from the block that enables `LastConfigManagedHardfork`
    /// onwards, or for later Policy-only hardforks), so pre-Huyao execution
    /// pays nothing for it.
    policy_hardfork_heights: OnceLock<[Option<u32>; Hardfork::COUNT]>,
    /// Bitmask of active hardforks for `persisting_index()` when `persisting_block`
    /// is fixed, reducing `is_hardfork_enabled` to a single bit test.
    cached_hardfork_mask: OnceLock<u32>,
    /// Active `(HfFaun, HfHuyao, cfg_HfHuyao, HfIara)` tuple matching the installed VM jump
    /// table, limits, and default interop registry, used to validate safe cross-block pooling.
    configured_hardfork_surface: (bool, bool, bool, bool),
    native_contract_cache: Arc<Mutex<NativeContractsCache>>,
    /// Copy-on-write contract states sharing the immutable seeded native map via
    /// `Arc<FxHashMap>`. Mutations allocate only in the per-engine overlay.
    contracts: ContractCache,
    /// Tracks whether `contracts` has been mutated since the last seeded reset,
    /// avoiding repeated per-transaction key verification scans.
    contracts_dirty: bool,
    /// Set by persistence hosts when execution receipts, event streams, and
    /// verification are all inactive, allowing terminal native paths (where no
    /// subsequent VM code can inspect notifications) to skip allocating unused
    /// `NotifyEventArgs` payloads.
    suppress_unobserved_notifications: bool,
    /// Serialized ContractManagement.getContract results for this transaction.
    /// Bytes are immutable, so repeated calls never share mutable VM arrays.
    contract_query_results: rustc_hash::FxHashMap<UInt160, Option<Vec<u8>>>,
    /// Faun native-fee decisions for this transaction, including negative results.
    /// The outer key avoids allocating a method string on every cache hit.
    native_fee_whitelist: rustc_hash::FxHashMap<(UInt160, u32), HashMap<String, Option<i64>>>,
    /// Per-transaction blocked-account decisions populated once policy state mutates.
    native_blocked_accounts: rustc_hash::FxHashMap<UInt160, bool>,
    /// Per-transaction readiness, precomputed femtoGAS fee table, and inline
    /// invocation counters for in-burst stateless native calls (`StdLib` / `CryptoLib`).
    stateless_burst: interop_host::StatelessBurstCache,
    /// Once contract or policy state changes, this engine must not publish
    /// speculative contract metadata or fee decisions into the block-wide cache.
    native_fee_cache_dirty: bool,
    /// Exact last successful femtoGAS total for the parsed NEP-17 entry template,
    /// reused only while every pricing, fee, and hardfork input matches.
    direct_transfer_fee_cache: Option<direct_nep17::DirectTransferFeeCache>,
    /// Per-transaction parsed script cache preserving `Arc<Script>` reference
    /// identity per `(contract_hash, caller_context_scope)`: pre-`HF_Huyao`,
    /// calls from the same caller context share one `Arc<Script>` while nested
    /// calls receive distinct `Arc<Script>` wrappers (matching C# `ClonedCache`
    /// + `IInteroperable.Clone()`). Post-`HF_Huyao`, scope `0` is shared.
    parsed_contract_scripts:
        rustc_hash::FxHashMap<(UInt160, u64), (std::sync::Weak<ContractState>, Arc<Script>)>,
    /// Tracks per-overlay (`Arc::as_ptr(&snapshot_cache) as usize`) whether any
    /// `Storage.Find` / iterator syscall has run on that overlay. While absent,
    /// `Storage.Get` uses lock-free `snapshot_cache.get` and records `(overlay_ptr, key)`
    /// in `read_keys_before_find` so ONLY keys read on that overlay are promoted via
    /// `get_tracked` if an iterator is later opened on the same overlay (preserving
    /// C# `DataCache` / `ClonedCache` live-cell aliasing across nested write calls).
    overlays_with_iterator: std::cell::RefCell<Vec<usize>>,
    read_keys_before_find: std::cell::RefCell<Vec<(usize, StorageKey)>>,
    storage_iterators: rustc_hash::FxHashMap<u32, StorageIterator>,
    iterator_tokens: rustc_hash::FxHashMap<u32, std::sync::Weak<()>>,
    next_iterator_id: u32,
    current_script_hash: Option<UInt160>,
    calling_script_hash: Option<UInt160>,
    /// Cached `WitnessCondition::CalledByEntry` truth for the active execution context.
    current_called_by_entry: bool,
    /// Explicitly set calling script hash override that persists across
    /// `refresh_context_tracking` when no execution context exists.
    native_calling_override: Option<UInt160>,
    entry_script_hash: Option<UInt160>,
    invocation_counter: rustc_hash::FxHashMap<UInt160, u32>,
    pending_native_calls: Vec<PendingNativeCall>,
    /// Native call completions deferred until all queued callbacks return to `native_frame_depth`.
    pending_native_completions: Vec<PendingNativeCompletion>,
    /// Stack depths (caller depth after pop) of active `CallFromNativeContract*` frames
    /// (mirrors C# `ApplicationEngine.contractTasks` keyed by loaded context).
    native_callback_depths: Vec<usize>,
    nonce_data: [u8; 16],
    random_times: u32,
    diagnostic: Option<Box<dyn Diagnostic>>,
    fault_exception: Option<String>,
    /// Set only when the native dispatch itself raised the unknown-hardfork
    /// error (C# v3.11.2 `UnknownHardforkException`). Contract `THROW` text
    /// never reaches it, so a random contract cannot forge the node-halt
    /// signal the ledger derives from this field.
    unknown_hardfork_fault: Option<String>,
    states: rustc_hash::FxHashMap<TypeId, Box<dyn Any + Send + Sync>>,
    event_observer: Option<Arc<dyn EngineEventObserver>>,
    profiler: Option<Arc<dyn ApplicationEngineProfiler>>,
    /// Opt-in read/write set recording for speculative parallel execution.
    ///
    /// `None` (the default) means instrumentation is off and storage access
    /// performs no allocation and no bookkeeping at all. The mutex is only
    /// needed because read-only storage paths must record too; it is never
    /// contended, since one engine is owned by one execution thread.
    rw_set_tracker: Option<Arc<Mutex<Option<RwSetTracker>>>>,
    /// Lock-free gate every recording site checks before touching
    /// `rw_set_tracker`, so the disabled path costs one relaxed load and never
    /// enters the mutex. It mirrors `rw_set_tracker.is_some()`, is only written
    /// by the engine's owning thread, and is therefore `Relaxed`.
    rw_set_tracking: AtomicBool,
    /// Opt-in dev/fork-sandbox witness override (`None` on every production/consensus engine).
    witness_override: Option<Arc<dyn Fn(&UInt160) -> bool + Send + Sync>>,
    /// Cached copy of VM limits readable while `vm_engine` is temporarily extracted.
    cached_limits: neo_vm::ExecutionEngineLimits,
    /// Cached invocation-stack depth synced on context load/unload/reset.
    cached_invocation_depth: usize,
    /// Cached presence of an active execution context while `vm_engine` is extracted.
    has_current_context: bool,
    /// Cached `ExecutionContextState` handle for the active execution context.
    active_context_state: Option<Arc<Mutex<ExecutionContextState>>>,
    /// Cached `Arc`-backed reference counter handle for deserialization during native calls.
    cached_ref_counter: neo_vm::ReferenceCounter,
}

impl std::fmt::Debug for ApplicationEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApplicationEngine")
            .field("trigger", &self.trigger)
            .field("gas_limit", &self.gas_limit)
            .field("gas_consumed", &self.gas_consumed)
            .field("fee_amount", &self.fee_amount)
            .field("fee_consumed", &self.fee_consumed)
            .field("exec_fee_factor", &self.exec_fee_factor)
            .field("storage_price", &self.storage_price)
            .field("call_flags", &self.call_flags)
            .field("use_dynamic_pricing", &self.use_dynamic_pricing)
            .field("current_script_hash", &self.current_script_hash)
            .field("calling_script_hash", &self.calling_script_hash)
            .field("entry_script_hash", &self.entry_script_hash)
            .field("contracts_loaded", &self.contracts.len())
            .field("notifications_count", &self.notifications.len())
            .field("logs_count", &self.logs.len())
            .field("fault_exception", &self.fault_exception)
            .field(
                "rw_set_tracking",
                &self.rw_set_tracking.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}
mod contract_metadata_cache;
mod contract_script_cache;
mod contracts;
mod direct_nep17;
mod drop;
pub mod execution_state;
pub mod execution_strategy;
mod fast_gas;
pub mod fast_path;
mod fees_events_native;
mod hardfork_activable;
mod interop_host;
mod load_execute_storage;
pub mod native_contract;
mod native_contract_cache;
pub mod native_interop;
pub mod native_services;
mod rw_set_instrumentation;
mod state;
pub mod storage_context;
mod storage_low_level;
mod witness_and_misc;
