use super::*;
use crate::application_engine::helper::{vm_pop_bytes, vm_pop_integer, vm_push};
/// Pops and validates the `FindOptions` argument of a storage find syscall.
fn pop_find_options(engine: &mut ExecutionEngine, method: &str) -> VmResult<FindOptions> {
    let options_bits = vm_pop_integer(engine).map_err(|e| interop_service_error(method, e))?;
    let invalid_options =
        || interop_service_error(method, format!("Invalid FindOptions value: {options_bits}"));
    // The stack value is an Integer: anything outside u8 must fault, not wrap.
    let options_bits = u8::try_from(options_bits).map_err(|_| invalid_options())?;
    let options = FindOptions::from_bits(options_bits).ok_or_else(invalid_options)?;
    options
        .validate()
        .map_err(|e| interop_service_error(method, e))?;
    Ok(options)
}
/// Registers a storage iterator and pushes it on the evaluation stack.
fn push_storage_iterator(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
    method: &str,
    iterator: StorageIterator,
) -> VmResult<()> {
    let iterator_id = app
        .store_storage_iterator(iterator)
        .map_err(|e| interop_service_error(method, e))?;
    let interop = IteratorInterop::new(iterator_id);
    app.track_iterator_token(iterator_id, interop.weak_token());
    vm_push(engine, StackItem::from_interface(interop))
        .map_err(|e| interop_service_error(method, e))
}
pub(super) fn storage_find_local_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    // FindLocal(prefix, options) follows the same declaration-order popping
    // convention as Find(context, prefix, options).
    const METHOD: &str = "System.Storage.Local.Find";
    let prefix = vm_pop_bytes(engine).map_err(|e| interop_service_error(METHOD, e))?;
    let options = pop_find_options(engine, METHOD)?;
    let iterator = app
        .storage_find_local(prefix, options)
        .map_err(|e| interop_service_error(METHOD, e))?;
    push_storage_iterator(app, engine, METHOD, iterator)
}
pub(super) fn storage_find_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    const METHOD: &str = "System.Storage.Find";
    let context = pop_storage_context(engine, METHOD)?;
    let prefix = vm_pop_bytes(engine).map_err(|e| interop_service_error(METHOD, e))?;
    let options = pop_find_options(engine, METHOD)?;
    let iterator = app
        .storage_find(context, prefix, options)
        .map_err(|e| interop_service_error(METHOD, e))?;
    push_storage_iterator(app, engine, METHOD, iterator)
}
pub(super) fn storage_find_with_start_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    // FindWithStart(context, prefix, start, options) pops in declaration order.
    const METHOD: &str = "System.Storage.FindWithStart";
    let context = pop_storage_context(engine, METHOD)?;
    let prefix = vm_pop_bytes(engine).map_err(|e| interop_service_error(METHOD, e))?;
    let start = vm_pop_bytes(engine).map_err(|e| interop_service_error(METHOD, e))?;
    let options = pop_find_options(engine, METHOD)?;
    let iterator = app
        .storage_find_with_start(context, prefix, start, options)
        .map_err(|e| interop_service_error(METHOD, e))?;
    push_storage_iterator(app, engine, METHOD, iterator)
}
pub(super) fn storage_find_local_with_start_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    // FindLocalWithStart(prefix, start, options) follows the same
    // declaration-order popping convention as FindWithStart.
    const METHOD: &str = "System.Storage.Local.FindWithStart";
    let prefix = vm_pop_bytes(engine).map_err(|e| interop_service_error(METHOD, e))?;
    let start = vm_pop_bytes(engine).map_err(|e| interop_service_error(METHOD, e))?;
    let options = pop_find_options(engine, METHOD)?;
    let iterator = app
        .storage_find_local_with_start(prefix, start, options)
        .map_err(|e| interop_service_error(METHOD, e))?;
    push_storage_iterator(app, engine, METHOD, iterator)
}
