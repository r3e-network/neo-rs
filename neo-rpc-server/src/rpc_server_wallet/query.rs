use super::*;
use neo_storage::persistence::StoreCache;
impl RpcServerWallet {
    pub(super) fn get_wallet_balance(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Value, RpcError> {
        let asset = parse_uint160(params, 0, "getwalletbalance")?;
        let wallet = Self::require_wallet(server)?;
        if asset == NeoToken::new().hash() {
            let token = NeoToken::new();
            return Self::native_wallet_balance(server, &wallet, |store, account| {
                token
                    .balance_of_snapshot(store, account)
                    .map_err(|err| err.to_string())
            });
        }
        if asset == GasToken::new().hash() {
            let token = GasToken::new();
            return Self::native_wallet_balance(server, &wallet, |store, account| {
                Ok(token.balance_of_snapshot(store, account))
            });
        }

        let balance = Self::calculate_nep17_balance(server, &wallet, &asset)?;
        Ok(json!({ "balance": balance.to_string() }))
    }

    /// Sums one native token over every keyed wallet account.
    ///
    /// The balance callback unifies the two native shapes: `NeoToken` reports
    /// a `CoreResult` (bonus rules can fail), `GasToken` answers directly.
    fn native_wallet_balance(
        server: &RpcServer,
        wallet: &Arc<dyn CoreWallet>,
        balance_of: impl Fn(&StoreCache, &UInt160) -> Result<BigInt, String>,
    ) -> Result<Value, RpcError> {
        let store = server.system().store_cache();
        let mut total = BigInt::zero();
        for account in wallet.get_accounts() {
            if account.is_locked() || account.contract().is_none() {
                continue;
            }
            let amount = balance_of(&store, &account.script_hash())
                .map_err(|err| internal_error(err.to_string()))?;
            total += amount;
        }
        Ok(json!({ "balance": total.to_string() }))
    }

    pub(super) fn get_wallet_unclaimed_gas(
        server: &RpcServer,
        _params: &[Value],
    ) -> Result<Value, RpcError> {
        let wallet = Self::require_wallet(server)?;
        let store = server.system().store_cache();
        let ledger = LedgerContract::new();
        let height = ledger
            .current_index(&store)
            .map_err(|err| internal_error(err.to_string()))?
            .saturating_add(1);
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
        server: &RpcServer,
        wallet: &Arc<dyn CoreWallet>,
        asset: &UInt160,
    ) -> Result<BigInt, RpcError> {
        let accounts: Vec<UInt160> = wallet
            .get_accounts()
            .into_iter()
            .filter(|account| !account.is_locked() && account.contract().is_some())
            .map(|account| account.script_hash())
            .collect();
        if accounts.is_empty() {
            return Ok(BigInt::zero());
        }

        let script = Self::build_balance_script(asset, &accounts)?;
        let store = server.system().store_cache();
        let snapshot = Arc::new(store.data_cache().clone());
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            snapshot,
            None,
            server.system().settings_arc(),
            server.settings().max_gas_invoke,
            None,
            neo_execution::native::composition::default_native_services(),
        )
        .map_err(|err| internal_error(err.to_string()))?;
        engine
            .load_script(script, CallFlags::READ_ONLY, None)
            .map_err(|err| internal_error(err.to_string()))?;
        engine.set_execution_deadline(Some(
            std::time::Instant::now() + crate::session::DEFAULT_RPC_VM_TIMEOUT,
        ));
        if engine.execute_allow_fault() == VMState::FAULT {
            return Ok(BigInt::zero());
        }
        let amount_value = engine
            .peek(1)
            .map_err(internal_error)?
            .as_int()
            .map_err(|err| internal_error(err.to_string()))?;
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
