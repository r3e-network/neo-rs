use super::*;
use neo_cryptography::Hex;

/// Queries NEP-17 contract metadata (decimals and symbol).
///
/// Corresponds to C# RpcServer.AssetDescriptor class.
/// Executes the contract's `decimals()` and `symbol()` methods using ApplicationEngine.
///
/// Reference: neo-project/neo-modules RpcServer.Wallet.cs
pub(super) struct AssetDescriptor {
    pub(super) decimals: u8,
    _symbol: String,
}

impl AssetDescriptor {
    pub(super) fn new(
        cache: &PersistenceDataCache,
        settings: &Arc<neo_protocol::ProtocolSettings>,
        asset: UInt160,
    ) -> Result<Self, String> {
        // Handle native contracts (NEO and GAS) directly
        if asset == NeoToken::new().hash() {
            return Ok(Self {
                decimals: NeoToken::new().decimals(),
                _symbol: "NEO".to_string(),
            });
        }
        if asset == GasToken::new().hash() {
            return Ok(Self {
                decimals: GasToken::new().decimals(),
                _symbol: "GAS".to_string(),
            });
        }

        // Query NEP-17 contract via ApplicationEngine
        Self::query_nep17_metadata(cache, settings, &asset)
    }

    pub(super) fn query_nep17_metadata(
        cache: &PersistenceDataCache,
        settings: &Arc<neo_protocol::ProtocolSettings>,
        asset: &UInt160,
    ) -> Result<Self, String> {
        // Build script to call decimals() and symbol() methods; each call
        // passes an empty argument array with read-only flags.
        let mut script = ScriptBuilder::new();
        for method in ["decimals", "symbol"] {
            script.emit_opcode(OpCode::PUSH0); // empty args array
            script.emit_opcode(OpCode::NEWARRAY);
            crate::rpc_helpers::emit_contract_invocation(
                &mut script,
                asset,
                method,
                CallFlags::READ_ONLY,
            )
            .map_err(|e| format!("Failed to build {method} call: {e}"))?;
        }

        // Execute the script
        let persisting_block =
            crate::tokens_tracker::trackers::tracker_base::BalanceContext::new(cache)
                .block(settings)
                .cloned();
        let snapshot = Arc::new(cache.clone());
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            snapshot,
            persisting_block,
            Arc::clone(settings),
            30_000_000, // 0.3 GAS gas limit for metadata query
            None,
            neo_execution::native::composition::default_native_services(),
        )
        .map_err(|e| format!("Failed to create engine: {e}"))?;

        engine
            .load_script(script.to_array(), CallFlags::READ_ONLY, None)
            .map_err(|e| format!("Failed to load script: {e}"))?;
        engine.set_execution_deadline(Some(
            std::time::Instant::now() + crate::session::DEFAULT_RPC_VM_TIMEOUT,
        ));

        engine
            .execute()
            .map_err(|e| format!("Failed to execute script: {e}"))?;

        if engine.state() != VMState::HALT {
            return Err(format!(
                "Contract execution failed (state: {:?}). Asset may not be a valid NEP-17 token.",
                engine.state()
            ));
        }

        // Read results from stack (symbol is on top, decimals below)
        let symbol_item = engine
            .result_stack()
            .peek(0)
            .map_err(|e| format!("Failed to read symbol from stack: {e}"))?;
        let decimals_item = engine
            .result_stack()
            .peek(1)
            .map_err(|e| format!("Failed to read decimals from stack: {e}"))?;

        // Parse decimals
        let decimals_bigint = decimals_item
            .as_int()
            .map_err(|e| format!("decimals() did not return an integer: {e}"))?;
        let decimals = decimals_bigint
            .to_u8()
            .ok_or_else(|| format!("decimals value out of range: {decimals_bigint}"))?;

        // Parse symbol
        let symbol_bytes = symbol_item
            .as_bytes()
            .map_err(|e| format!("symbol() did not return a byte array: {e}"))?;
        let symbol = String::from_utf8(symbol_bytes)
            .map_err(|e| format!("symbol() returned invalid UTF-8: {e}"))?;

        if symbol.is_empty() {
            return Err("symbol() returned empty string".to_string());
        }

        Ok(Self {
            decimals,
            _symbol: symbol,
        })
    }
}

/// Type name the RPC wallet reports for a transaction context, matching C#.
pub(super) const TRANSACTION_TYPE_NAME: &str = "Neo.Network.P2P.Payloads.Transaction";

/// Local ledger answers for RPC wallet authorization.
///
/// Every method reads the snapshot in place, so each port future is ready on
/// its first poll and the synchronous RPC handlers can drive it without a
/// reactor. [`TransactionAuthorizer`] consumes these results through
/// [`TransactionChainQuery`].
pub(super) struct LedgerChainQuery {
    snapshot: PersistenceDataCache,
}

impl LedgerChainQuery {
    pub(super) fn new(snapshot: PersistenceDataCache) -> Self {
        Self { snapshot }
    }
}

#[async_trait::async_trait]
impl TransactionChainQuery for LedgerChainQuery {
    type Error = String;

    async fn block_height(&self) -> Result<u32, Self::Error> {
        LedgerContract::new()
            .current_index(&self.snapshot)
            .map_err(|err| err.to_string())
    }

    async fn gas_balance(&self, account: &UInt160) -> Result<BigInt, Self::Error> {
        GasToken::new()
            .balance_of_snapshot(&self.snapshot, account)
            .map_err(|err| err.to_string())
    }

    async fn network_fee(&self, transaction: &Transaction) -> Result<i64, Self::Error> {
        // The node prices a transaction from its signed witnesses at relay
        // time; wallet preparation validates the caller-supplied fee against
        // the policy floor and `MaxFee` instead of re-estimating it here.
        Ok(transaction.network_fee())
    }
}

/// Renders an authorization context as the JSON the wallet RPC returns.
///
/// Signature slots, requirement counts and completion are read from the shared
/// [`TransactionAuthorizer`]; only the wire shape is owned by the RPC layer.
pub(super) fn authorization_json(
    authorizer: &TransactionAuthorizer,
    network: u32,
    type_name: Option<&str>,
) -> Value {
    let data = authorizer
        .tx()
        .try_get_hash_data()
        .map_or_default(|bytes| neo_cryptography::Base64::encode(&bytes));

    let mut items = Map::new();
    for (script_hash, context) in authorizer.entries() {
        let mut signatures = Map::new();
        for (public_key, signature) in context.collected_signatures() {
            signatures.insert(
                Hex::encode(public_key),
                Value::String(neo_cryptography::Base64::encode(signature)),
            );
        }

        let contract = authorizer.contract(script_hash);
        let parameter_count = contract.map_or_else(
            || context.required().max(1),
            |entry| entry.parameter_list.len().max(1),
        );
        let mut parameters = if let Some(entry) = contract {
            entry
                .parameter_list
                .iter()
                .map(|ty| {
                    json!({
                        "type": super::context_signing::parameter_type_name(*ty)
                    })
                })
                .collect::<Vec<_>>()
        } else {
            vec![json!({ "type": "Signature" }); parameter_count]
        };

        if context.is_complete() {
            let collected = context.collected_signatures();
            apply_signatures_to_parameters(&mut parameters, context.script(), &collected);
        }

        let script_val = if context.script().is_empty() {
            Value::Null
        } else {
            Value::String(neo_cryptography::Base64::encode(context.script()))
        };
        items.insert(
            script_hash.to_string(),
            json!({
                "script": script_val,
                "parameters": parameters,
                "signatures": signatures,
            }),
        );
    }

    json!({
        "type": type_name.unwrap_or(TRANSACTION_TYPE_NAME),
        "hash": authorizer.tx().hash().to_string(),
        "data": data,
        "items": items,
        "network": network,
    })
}
#[derive(Debug)]
pub(super) struct PreparedTransaction {
    /// Authorization state for this signing request.
    pub(super) authorizer: TransactionAuthorizer,
    /// Unsigned serialization the signatures are produced against.
    pub(super) unsigned_data: Vec<u8>,
}

impl PreparedTransaction {
    pub(super) fn transaction(&self) -> &Transaction {
        self.authorizer.tx()
    }

    pub(super) fn complete(mut self, witnesses: Vec<Witness>) -> Result<Transaction, RpcError> {
        self.authorizer.install_witnesses(witnesses);
        let current_unsigned_data = self
            .authorizer
            .tx()
            .try_get_hash_data()
            .map_err(|err| internal_error(err.to_string()))?;
        if current_unsigned_data != self.unsigned_data {
            return Err(internal_error(
                "Transaction hash fields changed after authorization; signatures were discarded"
                    .to_string(),
            ));
        }
        Ok(self.authorizer.tx().clone())
    }
}

pub(super) enum WalletAuthorization {
    Signed(Transaction),
    Pending(Value),
}

fn apply_signatures_to_parameters(
    parameters: &mut [Value],
    script: &[u8],
    collected: &[(&[u8], &[u8])],
) {
    let sig_slots: Vec<usize> = parameters
        .iter()
        .enumerate()
        .filter_map(|(idx, param)| {
            (param.get("type").and_then(Value::as_str) == Some("Signature")).then_some(idx)
        })
        .collect();
    if let Some((_m, points)) = ContractHelper::parse_multi_sig_contract(script) {
        let mut ordered: Vec<(usize, &[u8])> = collected
            .iter()
            .filter_map(|&(pk, sig)| {
                points
                    .iter()
                    .position(|p| p.as_slice() == pk)
                    .map(|idx| (idx, sig))
            })
            .collect();
        // C# OrderByDescending(p => p.Index)
        ordered.sort_by_key(|(idx, _)| std::cmp::Reverse(*idx));
        for (slot_idx, (_, sig)) in ordered.into_iter().enumerate().take(sig_slots.len()) {
            parameters[sig_slots[slot_idx]] = json!({
                "type": "Signature",
                "value": neo_cryptography::Base64::encode(sig),
            });
        }
    } else if let Some((_, sig)) = collected.first()
        && let Some(&slot) = sig_slots.first()
    {
        parameters[slot] = json!({
            "type": "Signature",
            "value": neo_cryptography::Base64::encode(sig),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_signatures_targets_signature_slots_without_clobbering_non_signature_params() {
        let mut params = vec![
            json!({ "type": "Integer" }),
            json!({ "type": "Signature" }),
            json!({ "type": "ByteArray" }),
        ];
        let pk = [0x02u8; 33];
        let sig = [0xAAu8; 64];
        apply_signatures_to_parameters(&mut params, &[0x40], &[(&pk, &sig)]);
        assert_eq!(params[0], json!({ "type": "Integer" }));
        assert_eq!(
            params[1],
            json!({
                "type": "Signature",
                "value": neo_cryptography::Base64::encode(sig),
            })
        );
        assert_eq!(params[2], json!({ "type": "ByteArray" }));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn query_nep17_metadata_supports_runtime_get_time() {
        use neo_execution::contract_state::{ContractState, NefFile};
        use neo_execution::manifest::{ContractAbi, ContractManifest, ContractMethodDescriptor};
        use neo_execution::native::contract_management::{ContractManagement, PREFIX_CONTRACT};
        use neo_primitives::ContractParameterType;
        use neo_primitives::codec::Serializable;
        use neo_storage::{StorageItem, StorageKey};

        let system = crate::test_support::test_system();
        let mut sb = ScriptBuilder::new();
        sb.emit_syscall("System.Runtime.GetTime").expect("time");
        sb.emit_opcode(OpCode::DROP);
        sb.emit_push_int(8);
        sb.emit_opcode(OpCode::RET);
        let symbol_offset = sb.len() as i32;
        sb.emit_push_string("TST");
        sb.emit_opcode(OpCode::RET);

        let nef = NefFile::new("time-token".to_string(), sb.to_array());
        let mut manifest = ContractManifest::new("TimeToken".to_string());
        manifest.supported_standards.push("NEP-17".to_string());
        manifest.abi = ContractAbi::new(
            vec![
                ContractMethodDescriptor::new(
                    "decimals".to_string(),
                    vec![],
                    ContractParameterType::Integer,
                    0,
                    true,
                )
                .expect("decimals"),
                ContractMethodDescriptor::new(
                    "symbol".to_string(),
                    vec![],
                    ContractParameterType::String,
                    symbol_offset,
                    true,
                )
                .expect("symbol"),
            ],
            vec![],
        );
        let hash = ContractState::calculate_hash(&UInt160::zero(), nef.checksum, &manifest.name);
        let contract = ContractState::new(12, hash, nef, manifest);
        let mut writer = neo_primitives::codec::BinaryWriter::new();
        contract.serialize(&mut writer).expect("serialize");
        let bytes = writer.into_bytes();

        let store = system.try_read_snapshot().expect("snapshot");
        let cache = store.data_cache().clone_cache();
        cache.add(
            StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, &hash),
            StorageItem::from_bytes(bytes),
        );
        let settings = Arc::new(system.settings().clone());
        let desc = AssetDescriptor::query_nep17_metadata(&cache, &settings, &hash)
            .expect("metadata with GetTime");
        assert_eq!(desc.decimals, 8);
    }
}
