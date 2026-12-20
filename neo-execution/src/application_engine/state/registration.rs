use super::*;
/// Registration surface shared by an application engine and the immutable
/// default-registry builder. Keeping hardfork selection explicit prevents a
/// Faun-only descriptor from leaking into pre-Faun engines.
pub(crate) trait InteropRegistration {
    fn register_host_service(
        &mut self,
        name: &str,
        price: i64,
        call_flags: CallFlags,
        handler: InteropHandler,
    ) -> VmResult<()>;

    /// Registers a host service that also carries an `HF_Huyao` fixed price in
    /// 1e-11 GAS units (C# `InteropPriceAttribute.Coefficient`).
    fn register_host_service_huyao(
        &mut self,
        name: &str,
        price: i64,
        huyao_price: i64,
        call_flags: CallFlags,
        handler: InteropHandler,
    ) -> VmResult<()>;

    fn is_hardfork_enabled(&self, hardfork: Hardfork) -> bool;
}

pub(super) struct DefaultInterops {
    pub(super) service: InteropService,
    pub(super) handlers: InteropHandlerTable,
}

struct DefaultInteropBuilder {
    service: InteropService,
    handlers: InteropHandlerTable,
    faun_enabled: bool,
    huyao_enabled: bool,
}

impl InteropRegistration for DefaultInteropBuilder {
    fn register_host_service(
        &mut self,
        name: &str,
        price: i64,
        call_flags: CallFlags,
        handler: InteropHandler,
    ) -> VmResult<()> {
        let hash = self
            .service
            .register_host_descriptor(name, price, call_flags)?;
        self.handlers.insert(
            hash,
            HostInteropHandler {
                price,
                huyao_price: None,
                required_call_flags: call_flags,
                handler,
            },
        );
        Ok(())
    }

    fn register_host_service_huyao(
        &mut self,
        name: &str,
        price: i64,
        huyao_price: i64,
        call_flags: CallFlags,
        handler: InteropHandler,
    ) -> VmResult<()> {
        let hash = self
            .service
            .register_host_descriptor(name, price, call_flags)?;
        self.handlers.insert(
            hash,
            HostInteropHandler {
                price,
                huyao_price: Some(huyao_price),
                required_call_flags: call_flags,
                handler,
            },
        );
        Ok(())
    }

    fn is_hardfork_enabled(&self, hardfork: Hardfork) -> bool {
        match hardfork {
            Hardfork::HfFaun => self.faun_enabled,
            Hardfork::HfHuyao => self.huyao_enabled,
            _ => false,
        }
    }
}

impl InteropRegistration for ApplicationEngine {
    fn register_host_service(
        &mut self,
        name: &str,
        price: i64,
        call_flags: CallFlags,
        handler: InteropHandler,
    ) -> VmResult<()> {
        ApplicationEngine::register_host_service(self, name, price, call_flags, handler)
    }

    fn register_host_service_huyao(
        &mut self,
        name: &str,
        price: i64,
        huyao_price: i64,
        call_flags: CallFlags,
        handler: InteropHandler,
    ) -> VmResult<()> {
        ApplicationEngine::register_host_service_huyao(
            self,
            name,
            price,
            huyao_price,
            call_flags,
            handler,
        )
    }

    fn is_hardfork_enabled(&self, hardfork: Hardfork) -> bool {
        ApplicationEngine::is_hardfork_enabled(self, hardfork)
    }
}

/// The default registry is cached per `(Faun, Huyao)` hardfork pair: those are
/// the two hardforks that change the *registered syscall surface* (Faun adds
/// `System.Storage.Local.*`, Huyao adds `System.Storage.FindWithStart` and
/// `System.Storage.Local.FindWithStart`). Price-only hardforks stay out of the
/// key on purpose, because their Huyao prices switch per invocation.
static DEFAULT_INTEROPS: [OnceLock<Result<&'static DefaultInterops>>; 4] = [
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
];

pub(super) fn default_interops(
    faun_enabled: bool,
    huyao_enabled: bool,
) -> Result<&'static DefaultInterops> {
    DEFAULT_INTEROPS[usize::from(faun_enabled) + 2 * usize::from(huyao_enabled)]
        .get_or_init(|| build_default_interops(faun_enabled, huyao_enabled))
        .clone()
}

fn build_default_interops(
    faun_enabled: bool,
    huyao_enabled: bool,
) -> Result<&'static DefaultInterops> {
    let mut builder = DefaultInteropBuilder {
        service: InteropService::new(),
        handlers: InteropHandlerTable::EMPTY,
        faun_enabled,
        huyao_enabled,
    };
    register_default_interops(&mut builder)?;
    Ok(Box::leak(Box::new(DefaultInterops {
        service: builder.service,
        handlers: builder.handlers,
    })))
}

fn register_default_interops(registry: &mut dyn InteropRegistration) -> Result<()> {
    register_contract_interops(registry)
        .map_err(|err| ApplicationEngine::map_vm_error("System.Contract", err))?;
    register_runtime_interops(registry)
        .map_err(|err| ApplicationEngine::map_vm_error("System.Runtime", err))?;
    register_storage_interops(registry)
        .map_err(|err| ApplicationEngine::map_vm_error("System.Storage", err))?;
    register_iterator_interops(registry)
        .map_err(|err| ApplicationEngine::map_vm_error("System.Iterator", err))?;
    register_crypto_interops(registry)
        .map_err(|err| ApplicationEngine::map_vm_error("System.Crypto", err))?;
    Ok(())
}

#[cfg(test)]
mod interop_table_tests {
    use super::*;

    #[test]
    fn default_interop_tables_resolve_every_syscall_and_cow_override() {
        for faun in [false, true] {
            for huyao in [false, true] {
                let table = default_interops(faun, huyao).expect("default interops");
                assert!(table.handlers.len > 30);
                for name in [
                    "System.Contract.Call",
                    "System.Contract.CallNative",
                    "System.Runtime.GetTime",
                    "System.Storage.Get",
                    "System.Storage.Put",
                    "System.Crypto.CheckSig",
                    "System.Iterator.Next",
                ] {
                    let hash = neo_vm::interop_hash(name);
                    assert!(
                        table.handlers.get(hash).is_some(),
                        "missing {name} for faun={faun} huyao={huyao}"
                    );
                }
                let local_get = neo_vm::interop_hash("System.Storage.Local.Get");
                assert_eq!(table.handlers.get(local_get).is_some(), faun);
                let find_with_start = neo_vm::interop_hash("System.Storage.FindWithStart");
                assert_eq!(table.handlers.get(find_with_start).is_some(), huyao);

                let mut owned = std::borrow::Cow::Borrowed(&table.handlers);
                let custom_hash = 0xDEAD_BEEF;
                assert!(owned.get(custom_hash).is_none());
                owned.to_mut().insert(
                    custom_hash,
                    HostInteropHandler {
                        price: 42,
                        huyao_price: Some(99),
                        required_call_flags: CallFlags::READ_STATES,
                        handler: noop_interop_handler,
                    },
                );
                let entry = owned.get(custom_hash).expect("custom entry");
                assert_eq!(entry.price, 42);
                assert_eq!(entry.huyao_price, Some(99));
                assert!(table.handlers.get(custom_hash).is_none());
            }
        }
    }
}
