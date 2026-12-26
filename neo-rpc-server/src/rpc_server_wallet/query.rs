use super::*;
use crate::rpc_helpers::required_read_uint160;
use crate::rpc_server_tokens_tracker::canonical_native_deployment;
use crate::tokens_tracker::service::native_balance;
use crate::tokens_tracker::trackers::tracker_base::{BalanceContext, TrackerBase};
use neo_execution::native::fungible_token::PREFIX_ACCOUNT;
use neo_execution::native::ledger_contract::PREFIX_CURRENT_BLOCK;
use neo_protocol::Hardfork;
use neo_protocol::payloads::Block;
use neo_storage::StorageKey;
use neo_storage::persistence::ReadOnlyStoreGeneric;

/// Per-account gas budget matching C# `Wallet.GetBalance` (`0_60000000L * accounts.Length`).
const WALLET_BALANCE_GAS_PER_ACCOUNT: i64 = 60_000_000;
const MAX_FAST_NATIVE_WALLET_ACCOUNTS: usize = 256;
const MAX_STANDARD_EXEC_FEE_PICO: u32 =
    PolicyContract::MAX_EXEC_FEE_FACTOR * neo_execution::application_engine::FEE_FACTOR as u32;

impl RpcServerWallet {
    pub(super) fn get_wallet_balance(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Value, RpcError> {
        let asset = required_read_uint160(params, 0, "assetId")?;
        let wallet = Self::require_wallet(server)?;

        // C# `Wallet.GetAvailable` (`Wallet.cs:327`) includes all non-watch-only
        // accounts (`Contract != null`), including locked accounts.
        let accounts: Vec<UInt160> = wallet
            .get_accounts()
            .into_iter()
            .filter(|account| account.contract().is_some())
            .map(|account| account.script_hash())
            .collect();

        let system = server.system();
        let store = system.try_read_snapshot().map_err(internal_error)?;
        let settings = system.settings();
        let snapshot = store.data_cache();
        // C# `ApplicationEngine.Run` builds a dummy persisting block before
        // executing, even when `accounts` is empty.
        let context = BalanceContext::new(snapshot);
        let block = context
            .block(settings)
            .ok_or_else(|| internal_error("Ledger current-block pointer is missing"))?;

        if accounts.is_empty() {
            return Ok(json!({ "balance": "0" }));
        }

        if let Some(total) =
            Self::try_native_wallet_balance(server, snapshot, settings, block, &asset, &accounts)
        {
            return Ok(json!({ "balance": total.to_string() }));
        }

        let balance = Self::calculate_nep17_balance(snapshot, settings, block, &asset, &accounts)?;
        Ok(json!({ "balance": balance.to_string() }))
    }

    /// Zero-VM fast path for canonical `NEO` / `GAS` wallet balances.
    ///
    /// Returns `None` whenever policy, deployment, fee settings, or any account
    /// row is non-standard or corrupt so the caller falls back to full VM
    /// execution and matches C# `Wallet.GetBalance` (`FAULT -> "0"`) identically.
    fn try_native_wallet_balance(
        server: &RpcServer,
        snapshot: &PersistenceDataCache,
        settings: &neo_protocol::ProtocolSettings,
        block: &Block,
        asset: &UInt160,
        accounts: &[UInt160],
    ) -> Option<BigInt> {
        let (contract_id, is_gas) = if *asset == NeoToken::contract_hash() {
            (NeoToken::ID, false)
        } else if *asset == GasToken::contract_hash() {
            (GasToken::ID, true)
        } else {
            return None;
        };
        if block.index() == 0 || accounts.len() > MAX_FAST_NATIVE_WALLET_ACCOUNTS {
            return None;
        }
        let contract = canonical_native_deployment(server, snapshot, asset)?;
        let abi = &contract.manifest.abi;
        let bal_method = abi.get_method_ref("balanceOf", 1)?;
        let dec_method = abi.get_method_ref("decimals", 0)?;
        if !bal_method.safe || !dec_method.safe || bal_method.offset == dec_method.offset {
            return None;
        }
        let policy = PolicyContract::new();
        if policy.is_blocked_snapshot(snapshot, asset).ok()? {
            return None;
        }
        snapshot.try_get(&StorageKey::create(
            PolicyContract::ID,
            PolicyContract::PREFIX_EXEC_FEE_FACTOR,
        ))?;
        snapshot.try_get(&StorageKey::create(
            PolicyContract::ID,
            PolicyContract::PREFIX_STORAGE_PRICE,
        ))?;
        let faun_enabled = PolicyContract::is_hardfork_enabled(
            settings,
            snapshot,
            Hardfork::HfFaun,
            block.index(),
        );
        let (exec_fee_factor, _) = policy.get_fee_settings_snapshot(snapshot, faun_enabled)?;
        if exec_fee_factor > i64::from(MAX_STANDARD_EXEC_FEE_PICO) {
            return None;
        }

        let mut total = BigInt::zero();
        for account in accounts {
            let key = StorageKey::create_with_uint160(contract_id, PREFIX_ACCOUNT, account);
            if let Some(item) = snapshot.try_get(&key) {
                let amount = native_balance(&item.value_bytes(), is_gas)?;
                total += amount;
            }
        }
        Some(total)
    }

    pub(super) fn get_wallet_unclaimed_gas(
        server: &RpcServer,
        _params: &[Value],
    ) -> Result<Value, RpcError> {
        let wallet = Self::require_wallet(server)?;
        let store = server
            .system()
            .try_read_snapshot()
            .map_err(internal_error)?;
        let tip_key = StorageKey::create(LedgerContract::ID, PREFIX_CURRENT_BLOCK);
        let current = store
            .data_cache()
            .with_value_bytes(&tip_key, LedgerContract::decode_current_block_state)
            .ok_or_else(|| internal_error("Ledger current-block pointer is missing"))?
            .map_err(|err| internal_error(err.to_string()))?;
        let height = current.index.wrapping_add(1);
        let neo = NeoToken::new();
        let mut total = BigInt::zero();
        for account in wallet.get_accounts() {
            let gas = neo
                .unclaimed_gas(&store, &account.script_hash(), height)
                .map_err(|err| internal_error(err.to_string()))?;
            total += gas;
        }
        Ok(Value::String(total.to_string()))
    }

    pub(super) fn list_address(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let wallet = Self::require_wallet(server)?;
        let entries = wallet
            .get_accounts()
            .into_iter()
            .map(|account| Self::account_to_json(&account))
            .collect::<Vec<_>>();
        Ok(Value::Array(entries))
    }

    pub(super) fn account_to_json(account: &Arc<dyn WalletAccount>) -> Value {
        let has_key = account.has_key();
        let mut map = Map::new();
        map.insert("address".to_string(), Value::String(account.address()));
        map.insert("haskey".to_string(), Value::Bool(has_key));
        map.insert(
            "label".to_string(),
            account
                .label()
                .map_or(Value::Null, |label| Value::String(label.to_string())),
        );
        map.insert(
            "watchonly".to_string(),
            Value::Bool(account.contract().is_none()),
        );
        Value::Object(map)
    }

    fn calculate_nep17_balance(
        snapshot: &PersistenceDataCache,
        settings: &neo_protocol::ProtocolSettings,
        block: &Block,
        asset: &UInt160,
        accounts: &[UInt160],
    ) -> Result<BigInt, RpcError> {
        let script = Self::build_balance_script(asset, accounts)?;
        let gas = WALLET_BALANCE_GAS_PER_ACCOUNT.saturating_mul(accounts.len() as i64);
        let engine = TrackerBase::run_script_allow_fault(
            snapshot,
            Some(block),
            settings,
            gas,
            &script,
            None,
        )?;
        if engine.state() == VMState::FAULT {
            return Ok(BigInt::zero());
        }
        let stack = engine.result_stack();
        // C# `Wallet.GetBalance`: `byte decimals = (byte)engine.ResultStack.Pop().GetInteger();`
        let decimals = stack
            .peek(0)
            .map_err(internal_error)?
            .as_int()
            .map_err(internal_error)?;
        u8::try_from(&decimals)
            .map_err(|_| internal_error("Arithmetic operation resulted in an overflow."))?;
        let amount_value = stack
            .peek(1)
            .map_err(internal_error)?
            .as_int()
            .map_err(internal_error)?;
        Ok(amount_value)
    }

    fn build_balance_script(asset: &UInt160, accounts: &[UInt160]) -> Result<Vec<u8>, RpcError> {
        let mut builder = ScriptBuilder::new();
        builder.emit_push_int(0);
        for account in accounts {
            let account_bytes = account.to_bytes();
            Self::emit_contract_call(
                &mut builder,
                asset,
                "balanceOf",
                &[account_bytes.as_slice()],
                CallFlags::READ_ONLY,
            )?;
            builder.emit_opcode(OpCode::ADD);
        }
        Self::emit_contract_call(&mut builder, asset, "decimals", &[], CallFlags::READ_ONLY)?;
        Ok(builder.to_array())
    }

    fn emit_contract_call(
        builder: &mut ScriptBuilder,
        contract: &UInt160,
        method: &str,
        args: &[&[u8]],
        flags: CallFlags,
    ) -> Result<(), RpcError> {
        if args.is_empty() {
            builder.emit_opcode(OpCode::NEWARRAY0);
        } else {
            for arg in args.iter().rev() {
                builder.emit_push(arg);
            }
            builder.emit_push_int(args.len() as i64);
            builder.emit_opcode(OpCode::PACK);
        }

        crate::rpc_helpers::emit_contract_invocation(builder, contract, method, flags)
    }
}
