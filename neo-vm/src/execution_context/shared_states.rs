// Copyright (c) 2024 R3E Network

//! Shared states for execution contexts that can be cloned and shared.
//! This matches the C# implementation's `SharedStates` class exactly.

use crate::evaluation_stack::EvaluationStack;
use crate::reference_counter::ReferenceCounter;
use crate::script::Script;
use crate::slot::Slot;
use crate::stack_item::StackItem;
use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use std::any::{Any, TypeId};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

struct SharedStatesInner {
    /// Script being executed
    script: Arc<Script>,
    /// Evaluation stack for this context (shared across CALL clones)
    evaluation_stack: Mutex<EvaluationStack>,
    /// Static fields shared across all clones
    static_fields: Mutex<Option<Slot>>,
    /// Reference counter for garbage collection
    reference_counter: ReferenceCounter,
    /// Lock-free inline slot for the primary per-context state (e.g. `ExecutionContextState`),
    /// avoiding `HashMap`, `RwLock`, and `Box` allocations on every contract call.
    primary_state: OnceLock<(TypeId, Arc<dyn Any + Send + Sync>)>,
    /// Set if `set_state` ever overrides a type so `get_state_with_factory` checks `extra_states` first.
    has_override_states: AtomicBool,
    /// Fallback state map for additional types or `set_state` overrides (allocated lazily).
    extra_states: OnceLock<RwLock<FxHashMap<TypeId, Arc<dyn Any + Send + Sync>>>>,
}

/// Shared states for execution contexts that can be cloned and shared.
/// This matches the C# implementation's `SharedStates` class exactly.
///
/// All shared fields reside in a single `Arc<SharedStatesInner>`, cutting
/// per-context heap allocations from 6 down to 1 while preserving `Send + Sync`
/// and `CALL` stack/static-field aliasing semantics.
#[derive(Clone)]
pub struct SharedStates {
    inner: Arc<SharedStatesInner>,
}

impl std::fmt::Debug for SharedStates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedStates")
            .field("script", &"<Script>")
            .field("evaluation_stack", &"<SharedEvaluationStack>")
            .field("static_fields", &"<SharedStaticFields>")
            .finish()
    }
}

impl SharedStates {
    /// Creates a new shared states instance.
    #[must_use]
    pub fn new(script: Script, reference_counter: ReferenceCounter) -> Self {
        Self::new_with_stack_buffer(script, reference_counter, None)
    }

    /// Creates a new shared states instance, optionally reusing a recycled
    /// evaluation-stack backing allocation.
    ///
    /// `stack_buffer` is the storage the new evaluation stack starts with; when
    /// it is `None` a fresh allocation is made. Callers only pass a buffer that
    /// [`Self::take_exclusive_stack_buffer`] produced, so it is empty and no
    /// surrounding state has ever observed it.
    #[must_use]
    pub fn new_with_stack_buffer(
        script: Script,
        reference_counter: ReferenceCounter,
        stack_buffer: Option<Vec<StackItem>>,
    ) -> Self {
        Self::new_with_shared_script_and_stack_buffer(
            Arc::new(script),
            reference_counter,
            stack_buffer,
        )
    }

    /// Creates a new shared states instance bound to an existing `Arc<Script>`,
    /// preserving script reference identity across invocations of the same
    /// contract (matches C# `ContractState.Script` reuse).
    #[must_use]
    pub fn new_with_shared_script_and_stack_buffer(
        script: Arc<Script>,
        reference_counter: ReferenceCounter,
        stack_buffer: Option<Vec<StackItem>>,
    ) -> Self {
        let evaluation_stack = match stack_buffer {
            Some(buffer) => EvaluationStack::with_backing_buffer(reference_counter.clone(), buffer),
            None => EvaluationStack::new(reference_counter.clone()),
        };
        Self {
            inner: Arc::new(SharedStatesInner {
                script,
                evaluation_stack: Mutex::new(evaluation_stack),
                static_fields: Mutex::new(None),
                reference_counter,
                primary_state: OnceLock::new(),
                has_override_states: AtomicBool::new(false),
                extra_states: OnceLock::new(),
            }),
        }
    }

    /// Returns the reference counter for this context.
    #[must_use]
    pub fn reference_counter(&self) -> &ReferenceCounter {
        &self.inner.reference_counter
    }

    /// Returns the script being executed.
    #[must_use]
    pub fn script(&self) -> &Script {
        self.inner.script.as_ref()
    }

    /// Returns the script as an `Arc` for cloning.
    #[must_use]
    pub fn script_arc(&self) -> Arc<Script> {
        Arc::clone(&self.inner.script)
    }

    /// Returns the evaluation stack.
    pub fn evaluation_stack(&self) -> parking_lot::MutexGuard<'_, EvaluationStack> {
        self.inner.evaluation_stack.lock()
    }

    /// Returns a mutable reference to the evaluation stack.
    pub fn evaluation_stack_mut(&self) -> parking_lot::MutexGuard<'_, EvaluationStack> {
        self.inner.evaluation_stack.lock()
    }

    /// Returns true when static fields are initialized.
    #[must_use]
    pub fn has_static_fields(&self) -> bool {
        self.inner.static_fields.lock().is_some()
    }

    /// Detaches the evaluation stack's backing allocation when, and only when,
    /// this instance is its exclusive owner.
    ///
    /// `Arc::get_mut` succeeds only with a strong count of 1 and no weak
    /// handles. `ExecutionContext::clone_with_position` - the CALL path -
    /// upgrades this handle into a second `Arc`, so while a caller, a callee or
    /// any other shared context still aliases the stack this returns `None` and
    /// the allocation stays where it is. The evaluation stack itself is left in
    /// place and simply starts without storage.
    pub fn take_exclusive_stack_buffer(&mut self) -> Option<Vec<StackItem>> {
        let inner = Arc::get_mut(&mut self.inner)?;
        Some(inner.evaluation_stack.get_mut().take_backing_buffer())
    }

    /// Executes a closure with mutable access to the shared static fields.
    pub fn with_static_fields_mut<R, F>(&self, f: F) -> R
    where
        F: FnOnce(&mut Option<Slot>) -> R,
    {
        let mut guard = self.inner.static_fields.lock();
        f(&mut guard)
    }

    /// Attempts to lock the shared static fields without blocking (used lazily by `fast_loop`).
    #[inline(always)]
    pub(crate) fn try_lock_static_fields(
        &self,
    ) -> Option<parking_lot::MutexGuard<'_, Option<Slot>>> {
        self.inner.static_fields.try_lock()
    }

    /// Checks whether two shared state instances point to the same evaluation stack.
    #[must_use]
    pub fn evaluation_stack_ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Checks whether two shared state instances point to the same static field slot.
    #[must_use]
    pub fn static_fields_ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Sets the static fields.
    pub fn set_static_fields(&mut self, static_fields: Option<Slot>) {
        *self.inner.static_fields.lock() = static_fields;
    }

    /// Gets custom data of the specified type. If the data does not exist, create a new one.
    /// Mirrors the C# SharedStates.GetState\<T>() behaviour by caching instances per type.
    pub fn get_state<T>(&self) -> Arc<Mutex<T>>
    where
        T: 'static + Default + Send + Sync,
    {
        self.get_state_with_factory(T::default)
    }

    /// Gets custom data of the specified type, creating it with the provided factory if it doesn't exist.
    /// Mirrors the C# SharedStates.GetState\<T>(Func\<T>) API.
    pub fn get_state_with_factory<T, F>(&self, factory: F) -> Arc<Mutex<T>>
    where
        T: 'static + Send + Sync,
        F: FnOnce() -> T,
    {
        let type_id = TypeId::of::<T>();

        if self.inner.has_override_states.load(Ordering::Acquire)
            && let Some(map) = self.inner.extra_states.get()
            && let Some(existing) = map.read().get(&type_id)
            && let Some(arc) = Arc::clone(existing).downcast::<Mutex<T>>().ok()
        {
            return arc;
        }

        if let Some((primary_id, primary)) = self.inner.primary_state.get() {
            if *primary_id == type_id
                && let Ok(arc) = Arc::clone(primary).downcast::<Mutex<T>>()
            {
                return arc;
            }
        } else {
            let new_state = Arc::new(Mutex::new(factory()));
            let erased: Arc<dyn Any + Send + Sync> = Arc::clone(&new_state) as _;
            match self.inner.primary_state.set((type_id, erased)) {
                Ok(()) => return new_state,
                Err(_) => {
                    if let Some((primary_id, primary)) = self.inner.primary_state.get()
                        && *primary_id == type_id
                        && let Ok(arc) = Arc::clone(primary).downcast::<Mutex<T>>()
                    {
                        return arc;
                    }
                    let map = self
                        .inner
                        .extra_states
                        .get_or_init(|| RwLock::new(FxHashMap::default()));
                    let mut states = map.write();
                    if let Some(existing) = states.get(&type_id)
                        && let Ok(arc) = Arc::clone(existing).downcast::<Mutex<T>>()
                    {
                        return arc;
                    }
                    states.insert(
                        type_id,
                        Arc::clone(&new_state) as Arc<dyn Any + Send + Sync>,
                    );
                    return new_state;
                }
            }
        }

        let map = self
            .inner
            .extra_states
            .get_or_init(|| RwLock::new(FxHashMap::default()));
        if let Some(existing) = map.read().get(&type_id)
            && let Ok(arc) = Arc::clone(existing).downcast::<Mutex<T>>()
        {
            return arc;
        }

        let mut states = map.write();
        if let Some(existing) = states.get(&type_id)
            && let Ok(arc) = Arc::clone(existing).downcast::<Mutex<T>>()
        {
            return arc;
        }

        let new_state = Arc::new(Mutex::new(factory()));
        states.insert(
            type_id,
            Arc::clone(&new_state) as Arc<dyn Any + Send + Sync>,
        );
        new_state
    }

    /// Sets a state value by type.
    /// This matches the C# implementation's state setting behavior.
    pub fn set_state<T>(&self, value: T)
    where
        T: 'static + Send + Sync,
    {
        let type_id = TypeId::of::<T>();
        let state: Arc<dyn Any + Send + Sync> = Arc::new(Mutex::new(value));

        let map = self
            .inner
            .extra_states
            .get_or_init(|| RwLock::new(FxHashMap::default()));
        map.write().insert(type_id, state);
        self.inner
            .has_override_states
            .store(true, Ordering::Release);
    }
}
