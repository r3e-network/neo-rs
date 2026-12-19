#![allow(unsafe_code)]
use super::*;

fn stabilize_allocator_after_host_call() {
    if cfg!(target_arch = "riscv32") {
        let _scratch = Vec::<u8>::with_capacity(4096);
    }
}

/// Settles a successful host call and vets what the host handed back.
///
/// A value that nests deeper than the interpreter allows turns the call into
/// a failure before anything is imported, so the caller's error path restores
/// the state and releases the values without recursing.
fn accept_host_values(
    outcome: Result<(), String>,
    values: &[crate::StackValue],
) -> Result<(), String> {
    outcome?;
    stabilize_allocator_after_host_call();
    ensure_abi_nesting(values)
}

#[derive(Clone, Copy)]
struct RetainedHostState {
    stack: Option<usize>,
    locals: Option<usize>,
    args: Option<usize>,
    static_fields: Option<usize>,
    consumed_mutations: Option<usize>,
}

impl RetainedHostState {
    fn capture(
        stack: &[StackValue],
        args: &[StackValue],
        locals: &[StackValue],
        static_fields: &[StackValue],
        consumed_mutations: &[StackValue],
    ) -> Result<Self, String> {
        Ok(Self {
            stack: retain_values(stack, &RETAINED_STACK_BUF, true)?,
            locals: retain_values(locals, &RETAINED_LOCALS_BUF, false)?,
            args: retain_values(args, &RETAINED_ARGS_BUF, false)?,
            static_fields: retain_values(static_fields, &RETAINED_STATIC_FIELDS_BUF, false)?,
            consumed_mutations: retain_values(
                consumed_mutations,
                &RETAINED_CONSUMED_MUTATIONS_BUF,
                false,
            )?,
        })
    }

    fn has_stack(self) -> bool {
        self.stack.is_some()
    }

    fn restore_non_stack(
        self,
        consumed_mutations: &mut Vec<StackValue>,
        locals: &mut Vec<StackValue>,
        args: &mut Vec<StackValue>,
        static_fields: &mut Vec<StackValue>,
    ) -> Result<(), String> {
        restore_retained_values(
            consumed_mutations,
            self.consumed_mutations,
            &RETAINED_CONSUMED_MUTATIONS_BUF,
            POST_SYSCALL_STACK_HEADROOM,
        )?;
        restore_retained_values(
            locals,
            self.locals,
            &RETAINED_LOCALS_BUF,
            POST_SYSCALL_STACK_HEADROOM,
        )?;
        restore_retained_values(
            args,
            self.args,
            &RETAINED_ARGS_BUF,
            POST_SYSCALL_STACK_HEADROOM,
        )?;
        restore_retained_values(
            static_fields,
            self.static_fields,
            &RETAINED_STATIC_FIELDS_BUF,
            POST_SYSCALL_STACK_HEADROOM,
        )?;
        Ok(())
    }

    /// Best-effort restore of every retained area (non-stack first, then the
    /// stack); used on error paths where the original error must win.
    fn restore_best_effort(
        self,
        stack: &mut Vec<StackValue>,
        consumed_mutations: &mut Vec<StackValue>,
        locals: &mut Vec<StackValue>,
        args: &mut Vec<StackValue>,
        static_fields: &mut Vec<StackValue>,
    ) {
        let _ = self.restore_non_stack(consumed_mutations, locals, args, static_fields);
        self.restore_stack_best_effort(stack, stack.len().max(POST_SYSCALL_STACK_HEADROOM));
    }

    fn restore_stack(self, stack: &mut Vec<StackValue>, min_capacity: usize) -> Result<(), String> {
        restore_retained_values(stack, self.stack, &RETAINED_STACK_BUF, min_capacity)
    }

    fn restore_stack_best_effort(self, stack: &mut Vec<StackValue>, min_capacity: usize) {
        let _ = self.restore_stack(stack, min_capacity);
    }
}

fn retain_values(
    values: &[StackValue],
    buf: &RetainedPrefixBuffer,
    retain_empty: bool,
) -> Result<Option<usize>, String> {
    if cfg!(target_arch = "riscv32") && (retain_empty || !values.is_empty()) {
        // SAFETY: guarded by `cfg!(target_arch = "riscv32")`, where execution
        // is single-threaded and each `RetainedPrefixBuffer` is borrowed
        // exclusively during its own encode call.
        let buf = unsafe { buf.as_mut_slice() };
        encode_retained_prefix_to_slice(values, buf).map(Some)
    } else {
        let _ = (values, buf);
        Ok(None)
    }
}

pub(crate) fn invoke_syscall<H: SyscallProvider>(
    host: &mut H,
    api: u32,
    ip: usize,
    stack: &mut Vec<StackValue>,
    args: &mut Vec<StackValue>,
    locals: &mut Vec<StackValue>,
    static_fields: &mut Vec<StackValue>,
    consumed_mutations: &mut Vec<StackValue>,
    ids: &mut CompoundIds,
) -> Result<(), String> {
    let arg_count = crate::syscall_arg_count(api).min(stack.len());
    if host.needs_full_stack() {
        return invoke_full_stack_syscall(
            host,
            api,
            ip,
            stack,
            args,
            locals,
            static_fields,
            consumed_mutations,
            ids,
            arg_count,
        );
    }
    let keep = stack.len() - arg_count;

    let mut abi_args: Vec<crate::StackValue> = Vec::with_capacity(arg_count.min(64));
    for item in &stack[keep..] {
        abi_args.push(to_abi_value(item));
    }

    let retained =
        RetainedHostState::capture(stack, args, locals, static_fields, consumed_mutations)?;
    let outcome = host.syscall(api, ip, &mut abi_args);
    match accept_host_values(outcome, &abi_args) {
        Ok(()) => {
            if retained.has_stack() {
                retained.restore_non_stack(consumed_mutations, locals, args, static_fields)?;
                retained.restore_stack(
                    stack,
                    keep.saturating_add(abi_args.len())
                        .max(POST_SYSCALL_STACK_HEADROOM),
                )?;
                stack.truncate(keep);
                stack.reserve(abi_args.len());
                for item in abi_args {
                    stack.push(ids.import_abi(item));
                }
                return Ok(());
            }

            stack.truncate(keep);
            stack.reserve(abi_args.len());
            for item in abi_args {
                stack.push(ids.import_abi(item));
            }
            Ok(())
        }
        Err(e) => {
            if retained.has_stack() {
                retained.restore_best_effort(
                    stack,
                    consumed_mutations,
                    locals,
                    args,
                    static_fields,
                );
            }
            discard_abi_values(abi_args);
            Err(e)
        }
    }
}

fn invoke_full_stack_syscall<H: SyscallProvider>(
    host: &mut H,
    api: u32,
    ip: usize,
    stack: &mut Vec<StackValue>,
    args: &mut Vec<StackValue>,
    locals: &mut Vec<StackValue>,
    static_fields: &mut Vec<StackValue>,
    consumed_mutations: &mut Vec<StackValue>,
    ids: &mut CompoundIds,
    argument_count: usize,
) -> Result<(), String> {
    invoke_with_full_stack(
        host,
        stack,
        args,
        locals,
        static_fields,
        consumed_mutations,
        ids,
        |host, abi_stack| host.syscall_with_full_stack(api, ip, abi_stack, argument_count),
    )
}

/// Shared body of the host calls that see the whole stack (`SYSCALL` on a host
/// with `needs_full_stack`, and `CALLT`): `call` hands the exported ABI stack to
/// the host, which rewrites it in place, and the result is imported back over
/// the interpreter's retained state.
fn invoke_with_full_stack<H>(
    host: &mut H,
    stack: &mut Vec<StackValue>,
    args: &mut Vec<StackValue>,
    locals: &mut Vec<StackValue>,
    static_fields: &mut Vec<StackValue>,
    consumed_mutations: &mut Vec<StackValue>,
    ids: &mut CompoundIds,
    call: impl FnOnce(&mut H, &mut Vec<crate::StackValue>) -> Result<(), String>,
) -> Result<(), String> {
    let mut abi_stack = to_abi_stack(stack);
    let retained =
        RetainedHostState::capture(stack, args, locals, static_fields, consumed_mutations)?;
    match accept_host_values(call(host, &mut abi_stack), &abi_stack) {
        Ok(()) => {
            if retained.has_stack() {
                retained.restore_non_stack(consumed_mutations, locals, args, static_fields)?;
                retained.restore_stack(stack, stack.len().max(POST_SYSCALL_STACK_HEADROOM))?;
            }

            replace_stack_keeping_shared_prefix(stack, import_abi_stack(ids, abi_stack));
            Ok(())
        }
        Err(e) => {
            if retained.has_stack() {
                retained.restore_best_effort(
                    stack,
                    consumed_mutations,
                    locals,
                    args,
                    static_fields,
                );
            }
            discard_abi_values(abi_stack);
            Err(e)
        }
    }
}

pub(crate) fn complete_initializer_retaining_state<H: SyscallProvider>(
    host: &mut H,
    ip: usize,
    method_initial_stack: &mut Vec<StackValue>,
    static_fields: &mut Vec<StackValue>,
) -> Result<(), String> {
    let retained_method_stack_len =
        retain_values(method_initial_stack, &RETAINED_STACK_BUF, false)?;
    let retained_static_fields_len =
        retain_values(static_fields, &RETAINED_STATIC_FIELDS_BUF, false)?;

    let result = host.initializer_complete(ip);
    if result.is_ok() {
        stabilize_allocator_after_host_call();
    }

    if retained_method_stack_len.is_some() || retained_static_fields_len.is_some() {
        let method_restore = restore_retained_values(
            method_initial_stack,
            retained_method_stack_len,
            &RETAINED_STACK_BUF,
            method_initial_stack.len().max(POST_SYSCALL_STACK_HEADROOM),
        );
        let static_restore = restore_retained_values(
            static_fields,
            retained_static_fields_len,
            &RETAINED_STATIC_FIELDS_BUF,
            static_fields.len().max(POST_SYSCALL_STACK_HEADROOM),
        );

        if let Err(error) = result {
            let _ = method_restore;
            let _ = static_restore;
            return Err(error);
        }

        method_restore?;
        static_restore?;
        return Ok(());
    }

    result
}

pub(crate) fn retain_initializer_method_stack(
    method_initial_stack: &[StackValue],
) -> Result<Option<usize>, String> {
    #[cfg(target_arch = "riscv32")]
    {
        if method_initial_stack.is_empty() {
            return Ok(None);
        }
        // SAFETY: only compiled on the single-threaded riscv32 guest and no
        // other borrow of `RETAINED_INITIAL_STACK_BUF` is active.
        let buf = unsafe { RETAINED_INITIAL_STACK_BUF.as_mut_slice() };
        return encode_retained_prefix_to_slice(method_initial_stack, buf).map(Some);
    }
    #[cfg(not(target_arch = "riscv32"))]
    {
        let _ = method_initial_stack;
        Ok(None)
    }
}

pub(crate) fn restore_initializer_method_stack(
    method_initial_stack: &mut Vec<StackValue>,
    retained_len: Option<usize>,
) -> Result<(), String> {
    #[cfg(target_arch = "riscv32")]
    {
        restore_retained_values(
            method_initial_stack,
            retained_len,
            &RETAINED_INITIAL_STACK_BUF,
            method_initial_stack.len().max(POST_SYSCALL_STACK_HEADROOM),
        )
    }
    #[cfg(not(target_arch = "riscv32"))]
    {
        let _ = (method_initial_stack, retained_len);
        Ok(())
    }
}

fn restore_retained_values(
    values: &mut Vec<StackValue>,
    retained_len: Option<usize>,
    buf: &RetainedPrefixBuffer,
    min_capacity: usize,
) -> Result<(), String> {
    match retained_len {
        Some(retained_len) => {
            // Only the riscv32 guest retains state across host calls, so only
            // it reaches this branch; the values are abandoned there.
            discard_values(core::mem::take(values));

            let mut restored = Vec::with_capacity(min_capacity);
            // SAFETY: only reached on the single-threaded riscv32 guest with
            // `retained_len` previously returned by `encode_retained_prefix_to_slice`.
            decode_retained_prefix_into(unsafe { buf.as_slice(retained_len) }, &mut restored)?;
            *values = restored;
            Ok(())
        }
        None => Ok(()),
    }
}

pub(crate) fn invoke_callt<H: SyscallProvider>(
    host: &mut H,
    token: u16,
    ip: usize,
    stack: &mut Vec<StackValue>,
    args: &mut Vec<StackValue>,
    locals: &mut Vec<StackValue>,
    static_fields: &mut Vec<StackValue>,
    consumed_mutations: &mut Vec<StackValue>,
    ids: &mut CompoundIds,
) -> Result<(), String> {
    invoke_with_full_stack(
        host,
        stack,
        args,
        locals,
        static_fields,
        consumed_mutations,
        ids,
        |host, abi_stack| host.callt(token, ip, abi_stack),
    )
}

/// Imports the ABI values the host handed back. On riscv32 each imported
/// compound value is deep-cloned before it is stored.
fn import_abi_stack(ids: &mut CompoundIds, abi_stack: Vec<crate::StackValue>) -> Vec<StackValue> {
    let mut imported_stack = Vec::with_capacity(abi_stack.len().max(POST_SYSCALL_STACK_HEADROOM));
    for item in abi_stack {
        let imported = ids.import_abi(item);
        let stabilized = if cfg!(target_arch = "riscv32")
            && matches!(
                imported,
                StackValue::Array(..)
                    | StackValue::Struct(..)
                    | StackValue::Map(..)
                    | StackValue::Buffer(..)
            ) {
            ids.deep_clone(&imported)
        } else {
            imported
        };
        imported_stack.push(stabilized);
    }
    imported_stack
}

/// Replaces `stack` with `imported_stack`. The shared structurally-equal prefix
/// keeps the values the interpreter already held.
fn replace_stack_keeping_shared_prefix(
    stack: &mut Vec<StackValue>,
    mut imported_stack: Vec<StackValue>,
) {
    let shared_prefix = stack
        .iter()
        .zip(imported_stack.iter())
        .take_while(|(left, right)| structurally_equal(left, right))
        .count();
    #[cfg(target_arch = "riscv32")]
    {
        let mut preserved_stack = core::mem::take(stack);
        let mut next_stack =
            Vec::with_capacity(imported_stack.len().max(POST_SYSCALL_STACK_HEADROOM));

        if shared_prefix > 0 {
            let discarded_preserved = preserved_stack.split_off(shared_prefix);
            next_stack.append(&mut preserved_stack);
            core::mem::forget(discarded_preserved);
        } else {
            core::mem::forget(preserved_stack);
        }

        let mut imported_suffix = imported_stack.split_off(shared_prefix);
        next_stack.append(&mut imported_suffix);
        core::mem::forget(imported_stack);
        *stack = next_stack;
    }
    #[cfg(not(target_arch = "riscv32"))]
    {
        imported_stack[..shared_prefix].clone_from_slice(&stack[..shared_prefix]);
        *stack = imported_stack;
    }
}
