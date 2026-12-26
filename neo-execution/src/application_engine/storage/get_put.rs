use super::*;
use crate::application_engine::helper::{vm_push, vm_push_null};
use neo_cryptography::Hex;
use std::fmt::Write as _;
pub(super) fn storage_get_context_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let context = app
        .storage_get_context()
        .map_err(|e| interop_service_error("System.Storage.GetContext", e))?;
    vm_push(engine, context.to_stack_item())
        .map_err(|e| interop_service_error("System.Storage.GetContext", e))?;
    Ok(())
}
pub(super) fn storage_get_read_only_context_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let context = app
        .storage_get_read_only_context()
        .map_err(|e| interop_service_error("System.Storage.GetReadOnlyContext", e))?;
    vm_push(engine, context.to_stack_item())
        .map_err(|e| interop_service_error("System.Storage.GetReadOnlyContext", e))?;
    Ok(())
}
pub(super) fn storage_as_read_only_handler(
    _app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let context = pop_storage_context(engine, "System.Storage.AsReadOnly")?;
    vm_push(engine, context.as_read_only().to_stack_item())
        .map_err(|e| interop_service_error("System.Storage.AsReadOnly", e))?;
    Ok(())
}
pub(super) fn storage_get_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let context = pop_storage_context(engine, "System.Storage.Get")?;
    let key = pop_storage_bytes_ref(engine, "System.Storage.Get", "key")?;
    let key_slice = key.as_slice();
    let trace_enabled = trace_storage_get();
    let trace_key_preview = if trace_enabled {
        Some(
            key_slice
                .iter()
                .take(24)
                .fold(String::new(), |mut out, byte| {
                    let _ = write!(out, "{byte:02x}");
                    out
                }),
        )
    } else {
        None
    };
    let value = app
        .storage_get_stack_item(&context, key_slice)
        .map_err(|e| interop_service_error("System.Storage.Get", e))?;
    if trace_enabled {
        let value_len = match value.as_ref() {
            Some(StackItem::ByteString(bytes)) => bytes.len(),
            _ => 0,
        };
        eprintln!(
            "trace storage.get: ctx_id={} readonly={} key_len={} key_prefix={} hit={} value_len={value_len}",
            context.id,
            context.is_read_only,
            key_slice.len(),
            trace_key_preview.as_deref().unwrap_or(""),
            value.is_some(),
        );
    }
    match value {
        Some(value) => {
            vm_push(engine, value).map_err(|e| interop_service_error("System.Storage.Get", e))?;
        }
        None => {
            vm_push_null(engine).map_err(|e| interop_service_error("System.Storage.Get", e))?;
        }
    }
    Ok(())
}
pub(super) fn storage_put_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let context = pop_storage_context(engine, "System.Storage.Put")?;
    let key = pop_storage_bytes_ref(engine, "System.Storage.Put", "key")?;
    let value = pop_storage_bytes_ref(engine, "System.Storage.Put", "value")?;
    let key_slice = key.as_slice();
    let value_slice = value.as_slice();
    if trace_storage_put() {
        let key_preview = key_slice
            .iter()
            .take(16)
            .fold(String::new(), |mut out, byte| {
                let _ = write!(out, "{byte:02x}");
                out
            });
        eprintln!(
            "trace storage.put: ctx_id={} readonly={} key_len={} value_len={} key_prefix={key_preview} key={} value={}",
            context.id,
            context.is_read_only,
            key_slice.len(),
            value_slice.len(),
            Hex::encode(key_slice),
            Hex::encode(value_slice),
        );
    }
    app.storage_put_slice(&context, key_slice, value_slice)
        .map_err(|e| interop_service_error("System.Storage.Put", e))?;
    Ok(())
}
pub(super) fn storage_delete_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let context = pop_storage_context(engine, "System.Storage.Delete")?;
    let key = pop_storage_bytes_ref(engine, "System.Storage.Delete", "key")?;
    app.storage_delete_slice(&context, key.as_slice())
        .map_err(|e| interop_service_error("System.Storage.Delete", e))?;
    Ok(())
}
pub(super) fn storage_get_local_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let key = pop_storage_bytes_ref(engine, "System.Storage.Local.Get", "key")?;
    let value = app
        .storage_get_local_stack_item(key.as_slice())
        .map_err(|e| interop_service_error("System.Storage.Local.Get", e))?;
    match value {
        Some(value) => vm_push(engine, value)
            .map_err(|e| interop_service_error("System.Storage.Local.Get", e))?,
        None => vm_push_null(engine)
            .map_err(|e| interop_service_error("System.Storage.Local.Get", e))?,
    }
    Ok(())
}
pub(super) fn storage_put_local_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    // Interop arguments are popped in declaration order: PutLocal(key, value).
    let key = pop_storage_bytes_ref(engine, "System.Storage.Local.Put", "key")?;
    let value = pop_storage_bytes_ref(engine, "System.Storage.Local.Put", "value")?;
    let key_slice = key.as_slice();
    let value_slice = value.as_slice();
    if trace_storage_put() {
        eprintln!(
            "trace storage.local.put: current={:?} key={} value={}",
            app.current_script_hash(),
            Hex::encode(key_slice),
            Hex::encode(value_slice),
        );
    }
    app.storage_put_local_slice(key_slice, value_slice)
        .map_err(|e| interop_service_error("System.Storage.Local.Put", e))?;
    Ok(())
}
pub(super) fn storage_delete_local_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let key = pop_storage_bytes_ref(engine, "System.Storage.Local.Delete", "key")?;
    app.storage_delete_local_slice(key.as_slice())
        .map_err(|e| interop_service_error("System.Storage.Local.Delete", e))?;
    Ok(())
}
