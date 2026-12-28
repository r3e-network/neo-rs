//! NotifyEventArgs - matches C# Neo.SmartContract.NotifyEventArgs exactly

use crate::StackItem;
use crate::interoperable::Interoperable;
use neo_primitives::{UInt160, Verifiable};
use std::borrow::Cow;
use std::fmt;
use std::sync::{Arc, OnceLock};

/// The EventArgs of ApplicationEngine.Notify (matches C# NotifyEventArgs)
pub struct NotifyEventArgs {
    /// The container that containing the executed script.
    /// This can be None when the contract is invoked by system (e.g., OnPersist/PostPersist).
    pub script_container: Option<Arc<dyn Verifiable>>,

    /// The script hash of the contract that sends the log
    pub script_hash: UInt160,

    /// The name of the event
    pub event_name: Cow<'static, str>,

    /// The arguments of the event
    pub state: Vec<StackItem>,

    /// Whether the event state was emitted as a `Struct` rather than an `Array`.
    pub is_struct: bool,

    /// Lazily initialized read-only `Array`/`Struct` handle mirroring C# `NotifyEventArgs.State`
    /// so pre-`HF_Domovoi` `GetNotifications` calls observe identical `State` reference identity.
    state_array: OnceLock<StackItem>,
}

impl Clone for NotifyEventArgs {
    fn clone(&self) -> Self {
        let state_array = OnceLock::new();
        if let Some(existing) = self.state_array.get() {
            let _ = state_array.set(existing.clone());
        }
        Self {
            script_container: self.script_container.clone(),
            script_hash: self.script_hash,
            event_name: self.event_name.clone(),
            state: self.state.clone(),
            is_struct: self.is_struct,
            state_array,
        }
    }
}

impl NotifyEventArgs {
    /// Initializes a new instance with a container
    pub fn new(
        container: Arc<dyn Verifiable>,
        script_hash: UInt160,
        event_name: impl Into<Cow<'static, str>>,
        state: Vec<StackItem>,
    ) -> Self {
        Self {
            script_container: Some(container),
            script_hash,
            event_name: event_name.into(),
            state,
            is_struct: false,
            state_array: OnceLock::new(),
        }
    }

    /// Initializes a new instance with an optional container (for system invocations)
    pub fn new_with_optional_container(
        container: Option<Arc<dyn Verifiable>>,
        script_hash: UInt160,
        event_name: impl Into<Cow<'static, str>>,
        state: Vec<StackItem>,
    ) -> Self {
        Self {
            script_container: container,
            script_hash,
            event_name: event_name.into(),
            state,
            is_struct: false,
            state_array: OnceLock::new(),
        }
    }

    /// Initializes a new instance preserving whether `state` was a `Struct`.
    pub fn new_with_container_kind(
        container: Option<Arc<dyn Verifiable>>,
        script_hash: UInt160,
        event_name: impl Into<Cow<'static, str>>,
        state: Vec<StackItem>,
        is_struct: bool,
    ) -> Self {
        Self {
            script_container: container,
            script_hash,
            event_name: event_name.into(),
            state,
            is_struct,
            state_array: OnceLock::new(),
        }
    }

    /// Returns the lazily initialized read-only `StackItem::Array` or `StackItem::Struct`
    /// representing `State`.
    ///
    /// Repeated calls return clones pointing to the same underlying container handle,
    /// matching C# `NotifyEventArgs.State` identity prior to `HF_Domovoi`.
    #[must_use]
    pub fn shared_state_array(&self) -> StackItem {
        self.state_array
            .get_or_init(|| {
                if self.is_struct {
                    let state_struct = StackItem::from_struct(self.state.clone());
                    if let StackItem::Struct(st) = &state_struct {
                        st.set_read_only(true);
                    }
                    state_struct
                } else {
                    let state_array = StackItem::from_array(self.state.clone());
                    if let StackItem::Array(arr) = &state_array {
                        arr.set_read_only(true);
                    }
                    state_array
                }
            })
            .clone()
    }
}

impl fmt::Debug for NotifyEventArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NotifyEventArgs")
            .field("script_hash", &self.script_hash)
            .field("event_name", &self.event_name)
            .field("state_len", &self.state.len())
            .finish()
    }
}

impl Interoperable for NotifyEventArgs {
    fn from_stack_item(&mut self, _stack_item: StackItem) -> Result<(), crate::VmError> {
        // Not supported in C# implementation (throws NotSupportedException)
        Err(crate::VmError::invalid_operation_msg(
            "FromStackItem is not supported for NotifyEventArgs",
        ))
    }

    fn to_stack_item(&self) -> Result<StackItem, crate::VmError> {
        // Matches C# v3.11.6 `NotifyEventArgs.ToStackItem()`: returns `[ScriptHash, EventName, State.DeepCopy()]`.
        Ok(StackItem::from_array(vec![
            StackItem::from_byte_string(self.script_hash.as_byte_slice().as_slice()),
            StackItem::from_byte_string(self.event_name.as_bytes()),
            self.shared_state_array().deep_clone_with_read_only(true),
        ]))
    }

    fn clone_box(&self) -> Box<dyn Interoperable> {
        Box::new(self.clone())
    }
}
