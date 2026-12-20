//! ApplicationEngine.Iterator - matches C# Neo.SmartContract.ApplicationEngine.Iterator.cs
use super::*;
use crate::application_engine::helper::{vm_pop, vm_push, vm_push_boolean};
use crate::iterators::IteratorInterop;
fn pop_iterator_id_from_vm(engine: &mut ExecutionEngine) -> Result<u32, String> {
    let item = vm_pop(engine)?;
    item.as_interface::<IteratorInterop>()
        .map(super::super::iterators::iterator_interop::IteratorInterop::id)
        .map_err(|_| "Expected Iterator InteropInterface".to_string())
}
fn iterator_next_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let iterator_id = pop_iterator_id_from_vm(engine)
        .map_err(|e| interop_service_error("System.Iterator.Next", e))?;
    let has_next = app
        .iterator_next_internal(iterator_id)
        .map_err(|e| interop_service_error("System.Iterator.Next", e))?;
    vm_push_boolean(engine, has_next)
        .map_err(|e| interop_service_error("System.Iterator.Next", e))?;
    Ok(())
}
fn iterator_value_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let iterator_id = pop_iterator_id_from_vm(engine)
        .map_err(|e| interop_service_error("System.Iterator.Value", e))?;
    let (value, bytes_deserialized) = app
        .iterator_value_with_bytes(iterator_id)
        .map_err(|e| interop_service_error("System.Iterator.Value", e))?;
    // C# v3.11.2 `IteratorValue`: the reference count is captured after the
    // value is produced and before it is pushed.
    let refs_before = engine.reference_counter().signed_count() as i64;
    vm_push(engine, value).map_err(|e| interop_service_error("System.Iterator.Value", e))?;
    if app.is_hardfork_enabled(Hardfork::HfHuyao) {
        let refs_delta = engine.reference_counter().signed_count() as i64 - refs_before;
        let price = op_code_prices_v1::ITERATOR_VALUE_PRICE_PER_REF
            .checked_mul(refs_delta)
            .and_then(|value| {
                value.checked_add(
                    op_code_prices_v1::ITERATOR_VALUE_PRICE_PER_BYTE
                        .checked_mul(bytes_deserialized)?,
                )
            })
            .and_then(|value| value.checked_mul(i64::from(app.exec_fee_factor)))
            .ok_or_else(|| {
                interop_service_error("System.Iterator.Value", "Iterator fee overflow".to_string())
            })?;
        app.add_femto_gas(price, true)
            .map_err(|e| interop_service_error("System.Iterator.Value", e.to_string()))?;
    }
    Ok(())
}
pub(crate) fn register_iterator_interops(
    engine: &mut dyn super::state::InteropRegistration,
) -> VmResult<()> {
    engine.register_host_service_huyao(
        "System.Iterator.Next",
        1 << 15,
        op_code_prices_v1::ITERATOR_NEXT_PRICE,
        CallFlags::NONE,
        iterator_next_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Iterator.Value",
        1 << 4,
        op_code_prices_v1::ITERATOR_VALUE_BASE_PRICE,
        CallFlags::NONE,
        iterator_value_handler,
    )?;
    Ok(())
}
