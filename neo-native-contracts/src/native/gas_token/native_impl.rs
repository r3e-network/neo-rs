//! GAS token `NativeContract` implementation.
//!
//! Migrated from `neo-core/src/smart_contract/native/gas_token/native_impl.rs`.
//! Import adaptation: `crate::error::*` → `neo_smart_contract::error::*`;
//! `crate::impl_native_contract` → `neo_smart_contract::impl_native_contract`;
//! `crate::persistence::read_only_store::*` →
//! `neo_storage::persistence::read_only_store::*`;
//! `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`;
//! `crate::smart_contract::application_engine::*` →
//! `neo_smart_contract::application_engine::*`; `crate::smart_contract::manifest::*`
//! → `neo_smart_contract::manifest::*`; `crate::smart_contract::native::*` →
//! `crate::native::*`; `crate::smart_contract::storage_key::StorageKey` →
//! `neo_storage::StorageKey`; `crate::smart_contract::Contract` →
//! `neo_smart_contract::contract::Contract`.

use super::GasToken;
use crate::native::fungible_token::PREFIX_ACCOUNT as ACCOUNT_PREFIX;
use crate::native::{LedgerContract, NativeContract, NativeHelpers, NeoToken, PolicyContract};
use neo_cryptography::Hex;
use neo_protocol::Hardfork;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::{CoreError, CoreResult};
use neo_smart_contract::impl_native_contract;
use neo_storage::StorageKey;
use neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric;
use num_bigint::BigInt;

impl NativeContract for GasToken {
    impl_native_contract!(
        *super::GAS_HASH,
        Self::NAME,
        methods,
        events = event_descriptors
    );

    fn id(&self) -> i32 {
        Self::ID
    }

    fn is_active_with(
        &self,
        _hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        _block_height: u32,
    ) -> bool {
        true
    }

    fn supported_standards_with(
        &self,
        _hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        _block_height: u32,
    ) -> Vec<String> {
        Self::supported_standards_metadata()
    }

    fn initialize(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        let snapshot = engine.snapshot_cache();
        if snapshot
            .as_ref()
            .try_get(&Self::total_supply_key())
            .is_some()
        {
            return Ok(());
        }

        let validators = engine.protocol_settings().standby_validators();
        if validators.is_empty() {
            return Ok(());
        }
        let account = NativeHelpers::get_bft_address(&validators);
        let amount = BigInt::from(engine.protocol_settings().initial_gas_distribution);
        self.mint(engine, &account, &amount, false)
    }

    fn on_persist(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        // An empty block burns no system or network fee, so there is neither a
        // sender to debit nor a network fee to mint: the per-transaction loop
        // would not iterate and `total_network_fee` would stay zero. Return while
        // the block is still borrowed so the clone, the header hash, the snapshot
        // handle and the policy contract are never built.
        //
        // GasToken OnPersist has no height- or hardfork-dependent branch (both
        // the burn and the mint are driven purely by block transactions), so this
        // early return cannot hide a per-height transition.
        if engine
            .persisting_block()
            .is_some_and(|block| block.transactions.is_empty())
        {
            return Ok(());
        }

        let block = engine
            .persisting_block_arc()
            .ok_or_else(|| CoreError::native_contract("No persisting block available"))?;
        let block_hash = block.header.hash();

        let mut total_network_fee: i64 = 0;
        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();
        let policy = PolicyContract::new();

        // Burn system fee + network fee from each transaction sender
        for tx in &block.transactions {
            let Some(sender) = tx.sender() else { continue };
            let total_fee = tx.system_fee() + tx.network_fee();
            let burn_amount = BigInt::from(total_fee);
            if Self::is_watched_account(&sender) {
                let pre_balance = self.balance_of_snapshot(snapshot_ref, &sender);
                let sender_balance_key =
                    StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, &sender).to_array();
                tracing::info!(
                    target: "neo",
                    block_index = block.index(),
                    block_hash = %block_hash,
                    tx_hash = %tx.hash(),
                    sender = %sender,
                    sender_balance_key = %format!("0x{}", Hex::encode(&sender_balance_key)),
                    system_fee = tx.system_fee(),
                    network_fee = tx.network_fee(),
                    burn_amount = %burn_amount,
                    pre_balance = %pre_balance,
                    "watched GAS on_persist sender burn preparation"
                );
            }
            self.burn(engine, &sender, &burn_amount).map_err(|err| {
                let pre_balance = self.balance_of_snapshot(snapshot_ref, &sender);
                if pre_balance < burn_amount {
                    // Diagnostic: dump key state to understand why sender has insufficient GAS
                    let total_supply = self.total_supply_snapshot(snapshot_ref);
                    // Diagnostics only: a configuration without standby validators
                    // has no BFT address to report, and constructing one would
                    // panic inside the multi-sig script builder.
                    let bft_account = {
                        let validators = engine.protocol_settings().standby_validators();
                        (!validators.is_empty()).then(|| {
                            crate::native::helpers::NativeHelpers::get_bft_address(&validators)
                        })
                    };
                    let bft_balance =
                        bft_account.map(|account| self.balance_of_snapshot(snapshot_ref, &account));
                    let ledger = LedgerContract::new();
                    let current_idx = ledger.current_index(snapshot_ref).unwrap_or(999999);
                    tracing::warn!(
                        target: "neo",
                        block_index = block.index(),
                        block_hash = %block_hash,
                        tx_hash = %tx.hash(),
                        sender = %sender,
                        system_fee = tx.system_fee(),
                        network_fee = tx.network_fee(),
                        burn_amount = %burn_amount,
                        pre_balance = %pre_balance,
                        total_supply = %total_supply,
                        bft_address = ?bft_account,
                        bft_balance = ?bft_balance,
                        ledger_current_index = current_idx,
                        "insufficient sender balance before gas burn"
                    );
                }
                CoreError::native_contract(format!(
                    "GasToken burn failed at block {} ({block_hash}), tx {} sender {sender} (system_fee={}, network_fee={}, burn={burn_amount}, balance={pre_balance}): {err}",
                    block.index(),
                    tx.hash(),
                    tx.system_fee(),
                    tx.network_fee()))
            })?;
            total_network_fee = total_network_fee.saturating_add(tx.network_fee());

            total_network_fee = total_network_fee.saturating_sub(Self::notary_fee_deduction(
                &policy,
                snapshot_ref,
                tx,
            )?);
        }

        // Mint total network fee to the primary consensus node
        if total_network_fee > 0 {
            let neo_token = NeoToken::new();
            let validators = neo_token
                .get_next_block_validators_snapshot(
                    snapshot_ref,
                    usize::try_from(engine.protocol_settings().validators_count.max(0))
                        .unwrap_or(0),
                    engine.protocol_settings(),
                )
                .unwrap_or_else(|_| engine.protocol_settings().standby_validators());

            if !validators.is_empty() {
                let primary_index = block.header.primary_index() as usize;
                if primary_index < validators.len() {
                    let primary_validator = &validators[primary_index];
                    let primary_account =
                        neo_smart_contract::contract::Contract::create_signature_contract(
                            primary_validator.clone(),
                        )
                        .script_hash();
                    let mint_amount = BigInt::from(total_network_fee);
                    self.mint(engine, &primary_account, &mint_amount, false)?;
                }
            }
        }

        Ok(())
    }
}
