//! `NativeContract` trait implementation for the Notary native contract.
//!
//! Migrated from `neo-core/src/smart_contract/native/notary/native_impl.rs`.
//!
//! The only behavioural adaptation is the `NativeChainQueries` passthrough in
//! `on_persist`: the engine-owned carrier is lifted into a local
//! `Option<Arc<dyn NativeChainQueries>>` and handed to `get_notary_nodes` as an
//! explicit `Option<&dyn NativeChainQueries>` via `as_deref()`. Holding the `Arc`
//! in a local keeps the borrow off `engine`, so the later `&mut engine` uses
//! (notably `GasToken::mint`) stay valid.

use super::{DEFAULT_MAX_NOT_VALID_BEFORE_DELTA, Notary, deserialize_deposit};
use crate::application_engine::ApplicationEngine;
use crate::contract::Contract;
use crate::error::{CoreError as Error, CoreResult};
use crate::impl_native_contract;
use crate::native::{NativeContract, gas_token::GasToken, policy_contract::PolicyContract};
use neo_primitives::UInt160;
use neo_protocol::Hardfork;
use neo_protocol::payloads::{TransactionAttribute, TransactionAttributeType};
use neo_storage::StorageItem;
use neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric;
use num_bigint::{BigInt, Sign};
use num_traits::Zero;

neo_storage::impl_default_via_new!(Notary);

impl NativeContract for Notary {
    impl_native_contract!(hash, "Notary", methods);

    fn id(&self) -> i32 {
        self.id
    }

    fn active_in(&self) -> Option<Hardfork> {
        Some(Hardfork::HfEchidna)
    }

    fn activations(&self) -> Vec<Hardfork> {
        vec![Hardfork::HfEchidna, Hardfork::HfFaun]
    }

    fn supported_standards_with(
        &self,
        hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        block_height: u32,
    ) -> Vec<String> {
        let mut standards = vec!["NEP-27".to_string()];
        if hf_checker(Hardfork::HfFaun, block_height) {
            standards.push("NEP-30".to_string());
        }
        standards
    }

    fn initialize(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        let snapshot = engine.snapshot_cache();
        let key = Self::max_delta_key();
        if snapshot.as_ref().try_get(&key).is_none() {
            snapshot.add(
                key,
                StorageItem::from_bytes(crate::native::helpers::encode_u64_signed_le(u64::from(
                    DEFAULT_MAX_NOT_VALID_BEFORE_DELTA,
                ))),
            );
        }
        Ok(())
    }

    fn try_invoke_stack_items_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: &mut neo_vm::ExecutionEngine,
        method: &str,
        args: &[neo_vm::StackItem],
        huyao_enabled: bool,
    ) -> Option<CoreResult<neo_vm::StackItem>> {
        use neo_vm::StackItem;
        if method == "onNEP17Payment" && args.len() == 3 {
            let (StackItem::ByteString(from_bytes), StackItem::Integer(amount_int)) =
                (&args[0], &args[1])
            else {
                return None;
            };
            if from_bytes.len() != neo_primitives::UINT160_SIZE {
                return None;
            }
            let from = UInt160::from_bytes(from_bytes).ok()?;
            return Some(
                self.on_nep17_payment_typed(
                    engine,
                    from,
                    amount_int.to_bigint(),
                    Some(&args[2]),
                    None,
                )
                .map(|()| StackItem::Null),
            );
        }
        if method == "withdraw" && args.len() == 2 {
            let StackItem::ByteString(from_bytes) = &args[0] else {
                return None;
            };
            if from_bytes.len() != neo_primitives::UINT160_SIZE {
                return None;
            }
            let to_bytes = match &args[1] {
                StackItem::Null => None,
                StackItem::ByteString(bytes) => Some(bytes.as_slice()),
                _ => return None,
            };
            return Some(
                self.withdraw_with_vm_typed(engine, Some(vm), from_bytes, to_bytes)
                    .map(StackItem::Boolean),
            );
        }
        self.try_invoke_stack_items(engine, method, args, huyao_enabled)
    }

    fn try_invoke_stack_items(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[neo_vm::StackItem],
        _huyao_enabled: bool,
    ) -> Option<CoreResult<neo_vm::StackItem>> {
        use neo_vm::StackItem;
        match method {
            "balanceOf" if args.len() == 1 => {
                let StackItem::ByteString(account_bytes) = &args[0] else {
                    return None;
                };
                if account_bytes.len() != neo_primitives::UINT160_SIZE {
                    return None;
                }
                let account = UInt160::from_bytes(account_bytes).ok()?;
                let snapshot = engine.snapshot_cache();
                Some(Ok(StackItem::from_int(
                    self.balance_of_arc(&snapshot, &account),
                )))
            }
            "expirationOf" if args.len() == 1 => {
                let StackItem::ByteString(account_bytes) = &args[0] else {
                    return None;
                };
                if account_bytes.len() != neo_primitives::UINT160_SIZE {
                    return None;
                }
                let account = UInt160::from_bytes(account_bytes).ok()?;
                let snapshot = engine.snapshot_cache();
                Some(Ok(StackItem::from_i64(i64::from(
                    self.expiration_of_arc(&snapshot, &account),
                ))))
            }
            "getMaxNotValidBeforeDelta" if args.is_empty() => {
                let snapshot = engine.snapshot_cache();
                Some(Ok(StackItem::from_i64(i64::from(
                    self.get_max_not_valid_before_delta_arc(&snapshot),
                ))))
            }
            "verify" if args.len() == 1 => {
                let StackItem::ByteString(sig_bytes) = &args[0] else {
                    return None;
                };
                Some(self.verify_bytes(engine, sig_bytes).map(StackItem::Boolean))
            }
            "lockDepositUntil" if args.len() == 2 => {
                let (StackItem::ByteString(account_bytes), StackItem::Integer(till_int)) =
                    (&args[0], &args[1])
                else {
                    return None;
                };
                if account_bytes.len() != neo_primitives::UINT160_SIZE {
                    return None;
                }
                let account = UInt160::from_bytes(account_bytes).ok()?;
                let till = till_int.to_i64().and_then(|v| u32::try_from(v).ok())?;
                Some(
                    self.lock_deposit_until_typed(engine, account, till)
                        .map(StackItem::Boolean),
                )
            }
            "setMaxNotValidBeforeDelta" if args.len() == 1 => {
                let StackItem::Integer(val_int) = &args[0] else {
                    return None;
                };
                let value = val_int.to_i64().and_then(|v| u32::try_from(v).ok())?;
                Some(
                    self.set_max_not_valid_before_delta_typed(engine, value)
                        .map(|()| StackItem::Null),
                )
            }
            _ => None,
        }
    }

    fn invoke_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: &mut neo_vm::ExecutionEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if method == "withdraw" {
            self.withdraw_with_vm(engine, Some(vm), args)
        } else {
            self.invoke_method(engine, method, args)
        }
    }

    fn on_persist(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        // Every branch below is gated on a `NotaryAssisted` attribute, so a block
        // whose transactions carry none (including an empty block) can only reach
        // the zero-fee return at the bottom. Decide that first, while the block is
        // still borrowed, so the block clone, the snapshot handle and the
        // chain-query carrier are never created.
        //
        // Notary OnPersist has no height- or hardfork-dependent branch: fees are
        // driven purely by block transactions and the deposit deduction runs
        // inside the same attribute guard, so this early return cannot skip a
        // per-height transition. `get_notary_nodes` is only consulted once a
        // notary-carrying transaction is present, so skipping it here is
        // side-effect free.
        let requires_notary_work = match engine.persisting_block() {
            Some(block) => block.transactions.iter().any(|tx| {
                tx.get_attribute(TransactionAttributeType::NotaryAssisted)
                    .is_some()
            }),
            // Preserve the previous missing-block error instead of turning it
            // into a silent success.
            None => return Err(Error::native_contract("No persisting block available")),
        };
        if !requires_notary_work {
            return Ok(());
        }

        let block = engine.get_persisting_block()?;

        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();
        // Explicit `NativeChainQueries` carrier for the snapshot-only
        // `get_notary_nodes` height fallback. Kept as an owned `Arc` so the
        // borrow does not extend into the `&mut engine` calls below.
        let chain_queries = engine.chain_queries();
        let mut total_fees: i64 = 0;
        let mut notaries: Option<Vec<neo_cryptography::ECPoint>> = None;

        for tx in &block.transactions {
            if let Some(TransactionAttribute::NotaryAssisted(attr)) =
                tx.get_attribute(TransactionAttributeType::NotaryAssisted)
            {
                if notaries.is_none() {
                    notaries = Some(self.get_notary_nodes(snapshot_ref, chain_queries.as_deref())?);
                }

                total_fees = total_fees
                    .saturating_add(i64::from(attr.nkeys))
                    .saturating_add(1);

                if tx.sender() == Some(self.hash()) {
                    let payer = tx
                        .signers()
                        .get(1)
                        .ok_or_else(|| {
                            Error::invalid_operation("Notary transaction missing payer signer")
                        })?
                        .account;
                    let key = Self::deposit_key(&payer);
                    let item = snapshot_ref.try_get(&key).ok_or_else(|| {
                        Error::invalid_operation(format!("Deposit not found for {payer}"))
                    })?;
                    let mut deposit = deserialize_deposit(&item.value_bytes())?;
                    let total_fee = tx
                        .system_fee()
                        .checked_add(tx.network_fee())
                        .ok_or_else(|| Error::native_contract("Transaction fee overflow"))?;
                    deposit.amount -= BigInt::from(total_fee);
                    if deposit.amount.sign() == Sign::Minus {
                        return Err(Error::invalid_operation(format!(
                            "Insufficient deposit for {payer}: need {total_fee}, overdraw is {}",
                            deposit.amount
                        )));
                    }
                    if deposit.amount.is_zero() {
                        snapshot.delete(&key);
                    } else {
                        Self::persist_deposit(&snapshot, key, true, &deposit);
                    }
                }
            }
        }

        if total_fees == 0 {
            return Ok(());
        }

        let Some(notaries) = notaries else {
            return Ok(());
        };

        // C# v3.11.2: `if (notaries is null || notaries.Length == 0) return;`
        // — an empty designated-notary list no longer faults OnPersist; the
        // reward distribution step is skipped silently instead.
        if notaries.is_empty() {
            return Ok(());
        }

        let policy = PolicyContract::new();
        let fee_per_key = policy
            .get_attribute_fee_for_type(
                snapshot_ref,
                TransactionAttributeType::NotaryAssisted as u8,
            )
            .map_err(|err| {
                Error::native_contract(format!("Failed to read Notary attribute fee: {err}"))
            })?;

        let notary_count = i64::try_from(notaries.len())
            .map_err(|_| Error::native_contract("Notary node count exceeds i64 capacity"))?;
        let single_reward = total_fees
            .checked_mul(fee_per_key)
            .ok_or_else(|| Error::native_contract("Notary reward overflow"))?
            / notary_count;

        for notary in notaries {
            let account = Contract::create_signature_contract(notary).script_hash();
            GasToken::new().mint(engine, &account, &BigInt::from(single_reward), false)?;
        }

        Ok(())
    }
}

impl Notary {
    /// Dispatches a Notary method invocation.
    fn invoke_method(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        match method {
            "balanceOf" => {
                if args.is_empty() {
                    return Err(Error::native_contract(
                        "balanceOf requires account argument".to_string(),
                    ));
                }
                let account = UInt160::from_bytes(&args[0])
                    .map_err(|_| Error::native_contract("Invalid account hash"))?;
                let balance = self.balance_of_arc(&snapshot, &account);
                Ok(balance.to_signed_bytes_le())
            }
            "expirationOf" => {
                if args.is_empty() {
                    return Err(Error::native_contract(
                        "expirationOf requires account argument".to_string(),
                    ));
                }
                let account = UInt160::from_bytes(&args[0])
                    .map_err(|_| Error::native_contract("Invalid account hash"))?;
                let expiration = self.expiration_of_arc(&snapshot, &account);
                Ok(crate::native::helpers::encode_u64_signed_le(u64::from(
                    expiration,
                )))
            }
            "getMaxNotValidBeforeDelta" => {
                let delta = self.get_max_not_valid_before_delta_arc(&snapshot);
                Ok(crate::native::helpers::encode_u64_signed_le(u64::from(
                    delta,
                )))
            }
            "verify" => self.verify(engine, args),
            "onNEP17Payment" => self.on_nep17_payment(engine, args),
            "lockDepositUntil" => self.lock_deposit_until(engine, args),
            "withdraw" => self.withdraw_with_vm(engine, None, args),
            "setMaxNotValidBeforeDelta" => self.set_max_not_valid_before_delta(engine, args),
            _ => Err(Error::native_contract(format!(
                "Unknown Notary method: {method}"
            ))),
        }
    }
}
