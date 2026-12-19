//!
//! destroy.rs - Contract destruction for ContractManagement
//!
//! Migrated from `neo-core/src/smart_contract/native/contract_management/destroy.rs`.
//! The single inline `crate::hardfork::Hardfork` path becomes `neo_protocol::Hardfork`.
//!

use super::*;

impl ContractManagement {
    /// Destroys a contract
    pub fn destroy(&self, engine: &mut ApplicationEngine) -> Result<()> {
        self.destroy_with_vm(engine, None)
    }

    /// Variant of [`Self::destroy`] accepting the active scoped
    /// [`neo_vm::ExecutionEngine`] when invoked from inside a host syscall.
    pub(super) fn destroy_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        mut vm: Option<&mut neo_vm::ExecutionEngine>,
    ) -> Result<()> {
        // Get calling contract hash
        let contract_hash = engine
            .get_calling_script_hash()
            .ok_or_else(|| Error::invalid_operation("No calling context"))?;

        // Get contract to destroy from the execution snapshot; C# returns early as a no-op if absent.
        let Some(contract) =
            Self::get_contract_from_snapshot(engine.snapshot_cache().as_ref(), &contract_hash)?
        else {
            return Ok(());
        };

        // C# v3.10.1 destroy has two versions: pre-Gorgon (V0) blocks the
        // contract account *after* erasing state/storage; Gorgon+ (V1) blocks
        // it *before* erasing, so vote-revoke side calls (onNEP17Payment)
        // still find the contract in the snapshot.
        let block_before_erase = engine.is_hardfork_enabled(neo_protocol::Hardfork::HfGorgon);

        if block_before_erase {
            let _ = PolicyContract::new().block_account_internal_with_vm(
                engine,
                vm.as_deref_mut(),
                &contract_hash,
            )?;
            PolicyContract::new().clean_whitelist(engine, &contract)?;
        }

        // NOTE: contract_count is NOT persisted — C# derives it at runtime.
        let context = engine.get_native_storage_context(&self.hash)?;
        engine.delete_storage_item(&context, &Self::contract_storage_key(&contract_hash))?;
        engine.delete_storage_item(&context, &Self::contract_id_storage_key(contract.id))?;

        // Clear storage using `contract.id` directly because the contract metadata
        // keys were deleted above, then remove the per-engine contract cache.
        engine.clear_contract_storage_by_id(contract.id)?;
        engine.remove_contract_cache(&contract_hash);

        // Block the contract hash (pre-Gorgon ordering) so it cannot be
        // redeployed without governance approval; skipped for Gorgon+ where
        // blocking already happened before the erase above.
        if !block_before_erase {
            let _ =
                PolicyContract::new().block_account_internal_with_vm(engine, vm, &contract_hash)?;

            // Clean whitelist entries (emit events) for the destroyed contract.
            PolicyContract::new().clean_whitelist(engine, &contract)?;
        }
        // Emit Destroy event
        engine.emit_notification(&self.hash, "Destroy", &[contract_hash.to_bytes()])?;

        Ok(())
    }
}
