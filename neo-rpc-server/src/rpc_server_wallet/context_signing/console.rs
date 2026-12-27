//! A small, human-reviewable subset of the N3 signing context format.
//! No arbitrary scripts, message signatures or node-side transaction submission.

use super::*;
use crate::admin::SigningStage;
use neo_execution::application_engine::Nep17Parser;
use neo_system::NeoSystem;

fn review_transfer(
    tx: &Transaction,
    settings: &neo_protocol::ProtocolSettings,
    height: u32,
    max_increment: u32,
    max_fees: u64,
    cache: &PersistenceDataCache,
) -> Result<Value, String> {
    if tx.valid_until_block() <= height
        || tx.valid_until_block() > height.saturating_add(max_increment)
    {
        return Err("transaction is expired or outside the allowed block window".into());
    }
    if !tx.attributes().is_empty()
        || tx.signers().len() != 1
        || tx.signers()[0].scopes != WitnessScope::CALLED_BY_ENTRY
    {
        return Err(
            "manual transfers need exactly one CalledByEntry signer and no attributes".into(),
        );
    }
    let fees = tx
        .network_fee()
        .checked_add(tx.system_fee())
        .filter(|_| tx.network_fee() >= 0 && tx.system_fee() >= 0)
        .and_then(|fee| u64::try_from(fee).ok())
        .ok_or("invalid transaction fees")?;
    if fees > max_fees {
        return Err("combined fees exceed the configured signer limit".into());
    }
    let transfer = Nep17Parser::parse_transfer_script(tx.script())
        .map_err(|_| "expected a single standard transfer with null data and ASSERT")?;
    let asset = UInt160::from_bytes(&transfer.contract_hash).map_err(|e| e.to_string())?;
    let (symbol, decimals) = if asset == NeoToken::new().hash() {
        ("NEO", 0)
    } else if asset == GasToken::new().hash() {
        ("GAS", 8)
    } else {
        return Err("only native NEO and GAS transfers can be signed here".into());
    };
    let sender = UInt160::from_bytes(&transfer.from).map_err(|e| e.to_string())?;
    let to = UInt160::from_bytes(&transfer.to).map_err(|e| e.to_string())?;
    let amount = BigInt::from_signed_bytes_le(transfer.amount_bytes());
    if amount <= BigInt::zero() || tx.sender() != Some(sender) || to == UInt160::default() {
        return Err("invalid transfer amount, sender or recipient".into());
    }
    let gas = GasToken::new()
        .balance_of_snapshot(cache, &sender)
        .map_err(|_| "unable to read sender GAS balance")?;
    let available = gas - BigInt::from(fees);
    if available < BigInt::zero()
        || (decimals == 8 && available < amount)
        || (decimals == 0
            && NeoToken::new()
                .balance_of_snapshot(cache, &sender)
                .map_err(|_| "unable to read sender NEO balance")?
                < amount)
    {
        return Err("insufficient balance for transfer and fees".into());
    }
    let contract_recipient = ContractManagement::get_contract_from_snapshot(cache, &to)
        .map_err(|_| "unable to check recipient")?
        .is_some();
    Ok(json!({
        "hash":tx.hash().to_string(),"network":settings.network,"height":height,
        "from": sender.to_address_with_version(settings.address_version),
        "to": to.to_address_with_version(settings.address_version),
        "asset":symbol,"contract":asset.to_string(),"amount":amount.to_string(),"decimals":decimals,
        "network_fee":tx.network_fee().to_string(),"system_fee":tx.system_fee().to_string(),
        "total_fees":fees.to_string(),"max_fees":max_fees.to_string(),"contract_recipient":contract_recipient,
        "valid_until_block":tx.valid_until_block(),"nonce":tx.nonce(),"scope":"CalledByEntry",
    }))
}

impl RpcServerWallet {
    /// Validate or sign a pending single-account transfer using an existing policy-enforcing
    /// transaction signer. The caller must authorize the approval separately from preview.
    ///
    /// # Errors
    /// Refuses unrecognized transfers, incorrect networks, stale contexts, unauthorized
    /// accounts and failed signing. Never relays the result.
    pub fn admin_transfer(
        system: &NeoSystem,
        wallet: &dyn CoreWallet,
        runtime: &RpcSignerRuntime,
        stage: SigningStage,
        value: &Value,
        max_fees: u64,
    ) -> Result<Value, String> {
        let obj = value
            .as_object()
            .ok_or("a transaction signing context is required")?;
        if obj
            .keys()
            .any(|k| !matches!(k.as_str(), "type" | "network" | "items" | "hash" | "data"))
            || obj.get("type").and_then(Value::as_str) != Some(TRANSACTION_TYPE_NAME)
            || obj.get("network").and_then(Value::as_u64)
                != Some(u64::from(system.settings().network))
            || !obj
                .get("items")
                .and_then(Value::as_object)
                .is_some_and(Map::is_empty)
        {
            return Err(
                "provide an unsigned N3 transaction context for this network with empty items"
                    .into(),
            );
        }
        let snapshot = system
            .try_read_snapshot()
            .map_err(|_| "ledger snapshot unavailable")?;
        let cache = snapshot.data_cache();
        let mut ctx = ParsedContractContext::from_json(obj, cache)
            .map_err(|_| "invalid N3 transaction signing context")?;
        let context_model::ParsedVerifiable::Transaction(tx) = &ctx.verifiable else {
            return Err("expected a transaction".into());
        };
        let height = LedgerContract::new()
            .current_index(cache)
            .map_err(|_| "ledger height unavailable")?;
        let increment = PolicyContract::new()
            .get_max_valid_until_block_increment_snapshot(&snapshot, system.settings())
            .map_err(|_| "expiry policy unavailable")?;
        if LedgerContract::new()
            .contains_transaction(&snapshot, &tx.hash())
            .map_err(|_| "cannot check transaction presence")?
        {
            return Err("transaction already committed".into());
        }
        let overview = review_transfer(tx, system.settings(), height, increment, max_fees, cache)?;
        let account_hash = tx.sender().ok_or("missing sender")?;
        let account = wallet
            .get_account(&account_hash)
            .filter(|a| stage == SigningStage::Preview || !a.is_locked())
            .ok_or("transfer sender not available in the current wallet")?;
        let contract = account
            .contract()
            .filter(|c| c.script_hash() == account_hash)
            .ok_or("missing signing contract")?;
        let public_key = super::super::signing::signature_contract_pubkey(&contract.script)
            .map_err(|_| "single-signature account required")?;
        runtime
            .resolve_key(&account_hash.to_string(), &SignPurpose::Transaction)
            .map_err(|_| "sender not authorized by transaction signing policy")?;
        if stage == SigningStage::Preview {
            return Ok(overview);
        }
        stage.require_unchanged(&overview)?;
        drop(snapshot);
        let payload = ctx
            .verifiable
            .sign_data(ctx.network)
            .map_err(|_| "invalid transaction payload")?;
        let signature =
            Self::sign_transaction_with_service(ctx.network, runtime, tx, account_hash, payload)
                .map_err(|_| "signer declined or failed. Check the signer audit before retrying")?;
        if signature.len() != 64
            || !ctx
                .add_signature(contract, &public_key, signature)
                .map_err(|_| "could not assemble signed context")?
            || !ctx.is_completed()
        {
            return Err("incomplete signature context".into());
        }
        Ok(json!({"transaction":overview,"context":ctx.to_json(),"relayed":false}))
    }
}
