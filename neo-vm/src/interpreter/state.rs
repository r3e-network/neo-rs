mod call_frame;
mod call_stack;
mod try_frame;
mod try_stack;

use super::runtime_types::{
    StackValue, compound_id, propagate_aliases_from_sources, propagate_update,
};
pub(super) use call_stack::CallStack;
pub(super) use try_frame::{TryFrame, TryState};
pub(super) use try_stack::TryStack;

use alloc::{string::String, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};

pub(super) type PendingException = crate::runtime::PendingException<StackValue>;

pub(super) static LAST_INTERPRETER_IP: AtomicU32 = AtomicU32::new(u32::MAX);
pub(super) static LAST_RESULT_STAGE: AtomicU32 = AtomicU32::new(0);
pub(super) static LAST_RESULT_STACK_LEN: AtomicU32 = AtomicU32::new(0);
pub(super) static LAST_RESULT_LIMIT: AtomicU32 = AtomicU32::new(u32::MAX);

#[inline]
pub(super) fn record_interpreter_ip(ip: usize) {
    let value = if ip <= u32::MAX as usize {
        ip as u32
    } else {
        u32::MAX
    };
    LAST_INTERPRETER_IP.store(value, Ordering::Relaxed);
}

/// Returns the most recently recorded interpreter instruction pointer.
pub fn last_interpreter_ip() -> u32 {
    LAST_INTERPRETER_IP.load(Ordering::Relaxed)
}

/// Returns the most recently recorded result stage.
pub fn last_result_stage() -> u32 {
    LAST_RESULT_STAGE.load(Ordering::Relaxed)
}

/// Returns the most recently recorded result stack length.
pub fn last_result_stack_len() -> u32 {
    LAST_RESULT_STACK_LEN.load(Ordering::Relaxed)
}

/// Returns the most recently recorded result stack limit.
pub fn last_result_limit() -> u32 {
    LAST_RESULT_LIMIT.load(Ordering::Relaxed)
}

pub(super) fn propagate_active_aliases_into_saved_frame(
    saved_locals: &mut [StackValue],
    saved_args: &mut [StackValue],
    stack: &[StackValue],
    locals: &[StackValue],
    args: &[StackValue],
    static_fields: &[StackValue],
    consumed_mutations: &[StackValue],
) -> Result<(), String> {
    for targets in [saved_locals, saved_args] {
        // Replay closed-over mutations first in chronological last-write order,
        // then overwrite with any still-live containers in the callee state.
        propagate_aliases_from_sources(targets, consumed_mutations)?;
        propagate_aliases_from_sources(targets, stack)?;
        propagate_aliases_from_sources(targets, locals)?;
        propagate_aliases_from_sources(targets, args)?;
        propagate_aliases_from_sources(targets, static_fields)?;
    }
    Ok(())
}

pub(super) fn remember_consumed_mutation(
    consumed_mutations: &mut Vec<StackValue>,
    updated: &StackValue,
) {
    let Some(id) = compound_id(updated) else {
        return;
    };

    if let Some(pos) = consumed_mutations
        .iter()
        .position(|value| compound_id(value) == Some(id))
    {
        consumed_mutations.remove(pos);
    }
    consumed_mutations.push(updated.clone());
}

/// Records `updated` as the new content of its collection and rewrites every
/// alias of that collection in the active state.
#[inline]
pub(super) fn commit_collection_update(
    updated: &StackValue,
    stack: &mut [StackValue],
    locals: &mut [StackValue],
    args: &mut [StackValue],
    static_fields: &mut [StackValue],
    consumed_mutations: &mut Vec<StackValue>,
) -> Result<(), String> {
    remember_consumed_mutation(consumed_mutations, updated);
    propagate_update(updated, stack, locals, args, static_fields)
}

#[inline]
pub(super) fn reset_consumed_mutations(consumed_mutations: &mut Vec<StackValue>) {
    if cfg!(target_arch = "riscv32") {
        // Avoid walking and dropping potentially large alias-tracking values on
        // the PolkaVM/riscv32 path. The guest allocator is reset per execution.
        unsafe {
            core::ptr::write(consumed_mutations, Vec::new());
        }
    } else {
        consumed_mutations.clear();
    }
}

/// Fixed-capacity stack for TryFrames — avoids heap allocation to prevent
/// PolkaVM bump allocator corruption during host_call round-trips.
pub(super) const MAX_STACK_SIZE: usize = 2048;
pub(super) const MAX_TRY_NESTING: usize = 16;
#[cfg(target_arch = "riscv32")]
pub(super) const MAX_CALL_DEPTH: usize = 64;
#[cfg(not(target_arch = "riscv32"))]
pub(super) const MAX_CALL_DEPTH: usize = 1023;
