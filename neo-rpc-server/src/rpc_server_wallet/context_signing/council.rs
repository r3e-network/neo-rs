//! Browser-only, explicitly approved N3 committee transaction signing.
//! Every approval recomputes membership, canonical sign data and VM effects
//! on the current disposable ledger snapshot. This module has no network I/O.
use super::*;
use crate::admin::SigningStage;
use neo_system::NeoSystem;

mod calls;
mod impact;
mod packet;

struct Committee {
    contract: Contract,
    // CHECKMULTISIG order, independent of the proposal's display order.
    keys: Vec<Vec<u8>>,
}

impl Committee {
    fn new(members: &[ECPoint], expected: usize) -> Result<Self, String> {
        if members.is_empty() || members.len() != expected {
            return Err("incomplete persisted committee".into());
        }
        let threshold = members.len() / 2 + 1;
        let contract = Contract::try_create_multi_sig_contract(threshold, members)
            .map_err(|_| "invalid committee keys")?;
        let (_, keys) = ContractHelper::parse_multi_sig_contract(&contract.script)
            .ok_or("invalid committee contract")?;
        if keys.iter().collect::<BTreeSet<_>>().len() != expected {
            return Err("duplicate committee key".into());
        }
        Ok(Self { contract, keys })
    }

    fn threshold(&self) -> usize {
        self.contract.parameter_list.len()
    }

    // Only signatures verified against this transaction are added to the
    // context. Use witness order, independent of the order they arrived in.
    fn verified_signers(&self, context: &ParsedContractContext) -> Vec<String> {
        let Some((_, item)) = context.items.first() else {
            return Vec::new();
        };
        self.keys
            .iter()
            .filter(|key| item.signatures.iter().any(|(member, _)| member == *key))
            .map(Hex::encode)
            .collect()
    }
}

fn check_envelope(
    tx: &Transaction,
    height: u32,
    increment: u32,
    max_fees: Option<u64>,
) -> Result<u64, String> {
    if tx.valid_until_block() <= height || tx.valid_until_block() > height.saturating_add(increment)
    {
        return Err("transaction is expired or outside the allowed block window".into());
    }
    if !tx.attributes().is_empty()
        || tx.signers().len() != 1
        || tx.signers()[0].scopes != WitnessScope::CALLED_BY_ENTRY
    {
        return Err("Council signing requires one CalledByEntry signer and no attributes".into());
    }
    tx.network_fee()
        .checked_add(tx.system_fee())
        .filter(|_| tx.system_fee() > 0 && tx.network_fee() > 0)
        .and_then(|n| u64::try_from(n).ok())
        .filter(|fees| max_fees.is_none_or(|limit| *fees <= limit))
        .ok_or_else(|| "invalid fees or combined fees exceed the signer limit".into())
}

struct CheckedCouncil {
    committee: Committee,
    ctx: ParsedContractContext,
    payload: Vec<u8>,
    height: u32,
    overview: Value,
}

impl CheckedCouncil {
    // No wallet or signer is accessible here. An optional member restricts
    // eligibility for an approval in addition to the shared ledger checks.
    fn verify(
        system: &NeoSystem,
        value: &Value,
        signing: Option<(&[u8], u64)>,
        vm_limit: Option<i64>,
    ) -> Result<Self, String> {
        let settings = system.settings();
        let network = settings.network;
        if system.context().is_fast_sync_mode() {
            return Err("Council signing is unavailable during fast sync".into());
        }
        let snapshot = system
            .try_read_snapshot()
            .map_err(|_| "ledger snapshot unavailable")?;
        let cache = snapshot.data_cache();
        let ledger = LedgerContract::new();
        let height = ledger
            .current_index(cache)
            .map_err(|_| "ledger height unavailable")?;
        let tip = ledger
            .current_hash(cache)
            .map_err(|_| "ledger tip unavailable")?;
        if !ledger
            .get_trimmed_block(cache, &tip)
            .map_err(|_| "ledger block unavailable")?
            .is_some_and(|block| block.header.index() == height && block.header.hash() == tip)
        {
            return Err("inconsistent ledger tip".into());
        }
        let keys = NeoToken::new()
            .committee_from_snapshot(cache)
            .ok_or("persisted committee unavailable")?;
        let committee = Committee::new(&keys, settings.committee_members_count())?;
        let own = signing.map(|(key, _)| key);
        let max_fees = signing.map(|(_, limit)| limit);
        if own.is_some_and(|key| !committee.keys.iter().any(|k| k == key)) {
            return Err("the configured key is not a current committee member".into());
        }
        let (ctx, request_id) = committee.parse(value, settings, cache, own)?;
        let context_model::ParsedVerifiable::Transaction(tx) = &ctx.verifiable else {
            return Err("expected a transaction".into());
        };
        let increment = PolicyContract::new()
            .get_max_valid_until_block_increment_snapshot(&snapshot, settings)
            .map_err(|_| "expiry policy unavailable")?;
        let fees = check_envelope(tx, height, increment, max_fees)?;
        if ledger
            .contains_transaction(&snapshot, &ctx.hash)
            .map_err(|_| "cannot check transaction presence")?
        {
            return Err("transaction already committed".into());
        }
        if system
            .tx_firewall()
            .check_transaction(tx, neo_primitives::time_provider::unix_millis())
            .is_some()
        {
            return Err("blocked by local transaction policy".into());
        }
        let mut calls = calls::review(tx.script())?;
        let committee_hash = committee.contract.script_hash();
        let balance = GasToken::new()
            .balance_of_snapshot(cache, &committee_hash)
            .map_err(|_| "committee balance unavailable")?;
        if balance < BigInt::from(fees) {
            return Err("committee has insufficient GAS for the fees".into());
        }
        let min_fee = tx_builder::calculate_network_fee(
            tx,
            cache,
            settings,
            Some(Box::new(|h| {
                (*h == committee_hash).then(|| committee.contract.script.clone())
            })),
            tx.network_fee(),
        )
        .map_err(|_| "cannot price the committee witness")?;
        if tx.network_fee() < min_fee {
            return Err("network fee below the committee witness cost".into());
        }
        let max_gas = vm_limit.unwrap_or(100_000_000).clamp(0, 100_000_000);
        if max_gas == 0 {
            return Err("local VM simulation is disabled".into());
        }
        // The simulation can write to this disposable overlay. Capture H's
        // baseline first, and discard it with the preview if the VM faults.
        impact::annotate(&mut calls, cache, settings, height);
        let issuance = impact::issuance(&calls, cache, settings, height);
        let (ok, simulation) =
            crate::exchange_api::simulate_application(tx, &snapshot, settings, max_gas)
                .map_err(|_| "Council VM simulation unavailable")?;
        if !ok {
            return Err("Council call failed local VM simulation or its fee budget".into());
        }
        drop(snapshot);
        let payload = ctx
            .verifiable
            .sign_data(network)
            .map_err(|_| "invalid signing data")?;
        let verified_signers = committee.verified_signers(&ctx);
        let overview = json!({
            "commitment":Hex::encode(&payload),
            "kind":"council","hash":ctx.hash.to_string(),"network_magic":network,"block_height":height,
            "block_hash":tip.to_string(),"valid_until_block":tx.valid_until_block(),"nonce":tx.nonce(),
            "system_fee":tx.system_fee().to_string(),"network_fee":tx.network_fee().to_string(),
            "min_network_fee":min_fee.to_string(),"total_fees":fees.to_string(),"max_fees":max_fees.map(|limit|limit.to_string()),
            "committee_address":committee_hash.to_address_with_version(settings.address_version),
            "committee_hash":committee_hash.to_string(),"threshold":committee.threshold(),
            "members":committee.keys.iter().map(Hex::encode).collect::<Vec<_>>(),
            "signature_count":verified_signers.len(),"verified_signers":verified_signers,
            "calls":calls,"issuance":issuance,"script":Hex::encode(tx.script()), "request_id":request_id,
            "source":if request_id.is_some() {"neo3scan"} else {"manual"},
            "unsigned_tx":Hex::encode(tx.try_get_hash_data().map_err(|_|"missing transaction body")?),
            "scope":"CalledByEntry","simulation":simulation
        });
        Ok(Self {
            committee,
            ctx,
            payload,
            height,
            overview,
        })
    }
}

impl RpcServerWallet {
    // A hint for the detail panel only. An ABI match is not proof of a
    // committee transaction. Inspection still verifies every member, the
    // canonical witness, the snapshot, fees and a local VM run.
    pub(crate) fn looks_like_council(tx: &Transaction) -> bool {
        tx.attributes().is_empty()
            && tx.signers().len() == 1
            && tx.signers()[0].scopes == WitnessScope::CALLED_BY_ENTRY
            && tx.witnesses().len() == 1
            && ContractHelper::parse_multi_sig_contract(tx.witnesses()[0].verification_script())
                .is_some()
            && calls::review(tx.script()).is_ok()
    }

    /// Read-only Council inspection. No member binding, private key,
    /// approval challenge, model request or relay is involved.
    pub(crate) fn inspect_council(
        system: &NeoSystem,
        value: &Value,
        vm_limit: i64,
    ) -> Result<Value, String> {
        Ok(CheckedCouncil::verify(system, value, None, Some(vm_limit))?.overview)
    }

    /// Preview a committee transaction or add one signature after the session's
    /// separate approval. No signature is published or submitted to the mempool.
    ///
    /// # Errors
    /// Refuses stale membership, ambiguous formats, unsupported calls, failed
    /// simulations, incorrect witnesses and unavailable or unauthorized accounts.
    #[allow(clippy::too_many_arguments)]
    pub fn admin_council(
        system: &NeoSystem,
        wallet: &dyn CoreWallet,
        runtime: &RpcSignerRuntime,
        stage: SigningStage,
        value: &Value,
        member: &ECPoint,
        max_fees: u64,
        vm_limit: Option<i64>,
    ) -> Result<Value, String> {
        let settings = system.settings();
        let network = settings.network;
        let own = member
            .encode_point(true)
            .map_err(|_| "invalid member key")?;
        let account = Contract::create_signature_contract(member.clone());
        let account_hash = account.script_hash();
        if !wallet.get_account(&account_hash).is_some_and(|a| {
            (stage == SigningStage::Preview || !a.is_locked())
                && a.has_key()
                && a.contract().is_some_and(|c| c.script == account.script)
        }) {
            return Err("the configured committee member is unavailable in this wallet".into());
        }
        runtime
            .resolve_key(&account_hash.to_string(), &SignPurpose::Transaction)
            .map_err(|_| "committee member not authorized by the transaction signer")?;
        let CheckedCouncil {
            committee,
            mut ctx,
            payload,
            height,
            mut overview,
        } = CheckedCouncil::verify(system, value, Some((&own, max_fees)), vm_limit)?;
        overview["public_key"] = Value::String(Hex::encode(&own));
        overview["signer_address"] =
            Value::String(account_hash.to_address_with_version(settings.address_version));
        if stage == SigningStage::Preview {
            return Ok(overview);
        }
        stage.require_unchanged(&overview)?;
        if !system.signing_tip_is_current(height) {
            return Err(
                "the ledger advanced during review. Verify the Council transaction again".into(),
            );
        }
        let context_model::ParsedVerifiable::Transaction(tx) = &ctx.verifiable else {
            return Err("expected a transaction".into());
        };
        let signature =
            Self::sign_transaction_with_service(network, runtime, tx, account_hash, payload)
                .map_err(|_| "signer declined or failed. Check the signer audit before retrying")?;
        let raw = committee.sign_result(&mut ctx, &own, &signature)?;
        let verified_signers = committee.verified_signers(&ctx);
        overview["signature_count"] = json!(verified_signers.len());
        overview["verified_signers"] = json!(verified_signers);
        let complete = ctx.is_completed();
        let signature = Hex::encode(signature);
        Ok(json!({
            "public_key":Hex::encode(&own),"signer_address":account_hash.to_address_with_version(settings.address_version),
            "signature":signature,"invocation_script":format!("0c40{signature}"),"verification_script":Hex::encode(account.script),
            "context":ctx.to_json(),"raw_transaction":complete.then_some(&raw),
            "partial_transaction":(!complete).then_some(&raw),"complete":complete,
            "transaction":overview,"submission_ticket":null,"relayed":false
        }))
    }
}
