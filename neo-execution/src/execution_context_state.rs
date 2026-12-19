//! ExecutionContextState - matches C# Neo.SmartContract.ExecutionContextState exactly

use crate::contract_state::ContractState;
use neo_primitives::{CallFlags, ContractParameterType, UInt160};
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::ExecutionContext;
use std::sync::Arc;

/// State associated with an execution context (matches C# ExecutionContextState)
#[derive(Clone)]
pub struct ExecutionContextState {
    /// The script hash being executed
    pub script_hash: Option<UInt160>,

    /// The calling script hash (matches C# CallingContext hash resolution)
    pub calling_script_hash: Option<UInt160>,

    /// The calling execution context (matches C# CallingContext property)
    pub calling_context: Option<ExecutionContext>,

    /// The native calling script hash (set by native contracts)
    pub native_calling_script_hash: Option<UInt160>,

    /// The contract being executed.
    ///
    /// Shared via `Arc`: the same `ContractState` (NEF script + manifest) is
    /// referenced by the engine's contract cache and by every context that
    /// executes it, so loading a context must not deep-clone it.
    pub contract: Option<Arc<ContractState>>,

    /// The call flags for this context
    pub call_flags: CallFlags,

    /// Cloned snapshot cache for the context
    pub snapshot_cache: Option<Arc<PersistenceDataCache>>,

    /// Whether this context owns a writable overlay cache that must commit/drain on unload.
    pub owns_snapshot_overlay: bool,

    /// Notification count emitted by this context
    pub notification_count: usize,

    /// Indicates whether this context was produced by a dynamic call
    pub is_dynamic_call: bool,

    /// Indicates whether this context is whitelisted for fixed fees
    pub whitelisted: bool,

    /// Cached `WitnessCondition::CalledByEntry` truth for this context:
    /// `true` for entry contexts (`calling_context.is_none()`) and direct
    /// callees of an entry context.
    pub called_by_entry: bool,

    /// Name of the method currently executing
    pub method_name: Option<String>,

    /// Zero-allocation index into `self.contract.manifest.abi.methods` for native
    /// calls so `load_contract_context` avoids cloning `method_name` and `parameter_types`.
    pub native_method_index: Option<usize>,

    /// Number of arguments supplied to the method
    pub argument_count: usize,

    /// Return type of the executing method
    pub return_type: Option<ContractParameterType>,

    /// Parameter types for the executing method
    pub parameter_types: Vec<ContractParameterType>,
}

impl std::fmt::Debug for ExecutionContextState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionContextState")
            .field("script_hash", &self.script_hash)
            .field("calling_script_hash", &self.calling_script_hash)
            .field("has_calling_context", &self.calling_context.is_some())
            .field(
                "native_calling_script_hash",
                &self.native_calling_script_hash,
            )
            .field("has_contract", &self.contract.is_some())
            .field("call_flags", &self.call_flags)
            .field("has_snapshot_cache", &self.snapshot_cache.is_some())
            .field("notification_count", &self.notification_count)
            .field("is_dynamic_call", &self.is_dynamic_call)
            .field("whitelisted", &self.whitelisted)
            .field("method_name", &self.method_name)
            .field("native_method_index", &self.native_method_index)
            .field("argument_count", &self.argument_count)
            .field("return_type", &self.return_type)
            .field("parameter_types", &self.parameter_types)
            .finish_non_exhaustive()
    }
}

impl ExecutionContextState {
    /// Creates a new execution context state
    pub fn new() -> Self {
        Self {
            script_hash: None,
            calling_script_hash: None,
            calling_context: None,
            native_calling_script_hash: None,
            contract: None,
            call_flags: CallFlags::ALL,
            snapshot_cache: None,
            owns_snapshot_overlay: true,
            notification_count: 0,
            is_dynamic_call: false,
            whitelisted: false,
            called_by_entry: true,
            method_name: None,
            native_method_index: None,
            argument_count: 0,
            return_type: None,
            parameter_types: Vec::new(),
        }
    }
}

impl Default for ExecutionContextState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_creates_default_state() {
        let state = ExecutionContextState::new();
        assert!(state.script_hash.is_none());
        assert!(state.calling_script_hash.is_none());
        assert!(state.calling_context.is_none());
        assert!(state.native_calling_script_hash.is_none());
        assert!(state.contract.is_none());
        assert_eq!(state.call_flags, CallFlags::ALL);
        assert!(state.snapshot_cache.is_none());
        assert_eq!(state.notification_count, 0);
        assert!(!state.is_dynamic_call);
        assert!(!state.whitelisted);
        assert!(state.method_name.is_none());
        assert_eq!(state.argument_count, 0);
        assert!(state.return_type.is_none());
        assert!(state.parameter_types.is_empty());
    }

    #[test]
    fn default_matches_new() {
        let state1 = ExecutionContextState::new();
        let state2 = ExecutionContextState::default();

        assert_eq!(state1.call_flags, state2.call_flags);
        assert_eq!(state1.notification_count, state2.notification_count);
        assert_eq!(state1.is_dynamic_call, state2.is_dynamic_call);
        assert_eq!(state1.whitelisted, state2.whitelisted);
    }

    #[test]
    fn can_set_script_hash() {
        let mut state = ExecutionContextState::new();
        let hash = UInt160::from_bytes(&[0x01; 20]).expect("hash");
        state.script_hash = Some(hash);
        assert_eq!(state.script_hash, Some(hash));
    }

    #[test]
    fn can_set_calling_script_hash() {
        let mut state = ExecutionContextState::new();
        let hash = UInt160::from_bytes(&[0x02; 20]).expect("hash");
        state.calling_script_hash = Some(hash);
        assert_eq!(state.calling_script_hash, Some(hash));
    }

    #[test]
    fn can_set_native_calling_script_hash() {
        let mut state = ExecutionContextState::new();
        let hash = UInt160::from_bytes(&[0x03; 20]).expect("hash");
        state.native_calling_script_hash = Some(hash);
        assert_eq!(state.native_calling_script_hash, Some(hash));
    }

    #[test]
    fn can_set_call_flags() {
        let mut state = ExecutionContextState::new();
        state.call_flags = CallFlags::READ_ONLY;
        assert_eq!(state.call_flags, CallFlags::READ_ONLY);
    }

    #[test]
    fn can_increment_notification_count() {
        let mut state = ExecutionContextState::new();
        state.notification_count = 5;
        assert_eq!(state.notification_count, 5);
    }

    #[test]
    fn can_set_dynamic_call_flag() {
        let mut state = ExecutionContextState::new();
        state.is_dynamic_call = true;
        assert!(state.is_dynamic_call);
    }

    #[test]
    fn can_set_whitelisted_flag() {
        let mut state = ExecutionContextState::new();
        state.whitelisted = true;
        assert!(state.whitelisted);
    }

    #[test]
    fn can_set_method_name() {
        let mut state = ExecutionContextState::new();
        state.method_name = Some("transfer".to_string());
        assert_eq!(state.method_name, Some("transfer".to_string()));
    }

    #[test]
    fn can_set_argument_count() {
        let mut state = ExecutionContextState::new();
        state.argument_count = 3;
        assert_eq!(state.argument_count, 3);
    }

    #[test]
    fn can_set_return_type() {
        let mut state = ExecutionContextState::new();
        state.return_type = Some(ContractParameterType::Boolean);
        assert_eq!(state.return_type, Some(ContractParameterType::Boolean));
    }

    #[test]
    fn can_set_parameter_types() {
        let mut state = ExecutionContextState::new();
        state.parameter_types = vec![
            ContractParameterType::Hash160,
            ContractParameterType::Integer,
        ];
        assert_eq!(state.parameter_types.len(), 2);
    }

    #[test]
    fn state_is_cloneable() {
        let mut state = ExecutionContextState::new();
        state.notification_count = 5;
        state.is_dynamic_call = true;

        let cloned = state.clone();
        assert_eq!(cloned.notification_count, 5);
        assert!(cloned.is_dynamic_call);
    }

    #[test]
    fn snapshot_cache_is_arc() {
        let mut state = ExecutionContextState::new();
        let cache = Arc::new(PersistenceDataCache::new(false));
        state.snapshot_cache = Some(Arc::clone(&cache));

        assert!(Arc::ptr_eq(state.snapshot_cache.as_ref().unwrap(), &cache));
    }
}
