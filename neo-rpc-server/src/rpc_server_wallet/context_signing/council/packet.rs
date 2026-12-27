//! Canonical N3 transactions and portable ContractParametersContext handoff.
//! Transport metadata never determines the signing bytes or committee.
use super::*;

#[cfg(test)]
mod complete_tests;
mod manual_json;

const MALFORMED: &str = "expected an N3 committee transaction or N3 signing context";
const INVALID_SIGNATURE: &str = "invalid, duplicate or out-of-order committee signature";

fn hex_bytes(value: &Value) -> Result<Vec<u8>, String> {
    let text = value.as_str().ok_or(MALFORMED)?;
    let text = text.strip_prefix("0x").unwrap_or(text);
    if text.is_empty() || text.len() % 2 != 0 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MALFORMED.into());
    }
    Hex::try_decode(text).map_err(|_| MALFORMED.into())
}

fn parse_raw(text: &str) -> Result<Vec<u8>, String> {
    let stripped = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"));
    if stripped.is_some() || text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return hex_bytes(&Value::String(stripped.unwrap_or(text).into()));
    }
    Base64::try_decode(text).map_err(|_| MALFORMED.into())
}

fn unsigned(network: u32, bytes: &[u8]) -> Value {
    json!({"type":TRANSACTION_TYPE_NAME, "network":network, "data":Base64::encode(bytes), "items":{}})
}

fn verified(key: &[u8], signature: &[u8], payload: &[u8]) -> bool {
    signature
        .try_into()
        .ok()
        .and_then(|sig: &[u8; 64]| Secp256r1Crypto::verify(payload, sig, key).ok())
        == Some(true)
}

impl Committee {
    fn parse_wire(&self, bytes: &[u8], network: u32) -> Result<Value, String> {
        if Transaction::from_unsigned_bytes(bytes).is_ok() {
            return Ok(unsigned(network, bytes));
        }
        // C# Serialize with Witnesses = [] appends a zero count to the
        // unsigned body. Accept that exact draft only for manual handoff.
        if let Some(body) = bytes.strip_suffix(&[0])
            && let Ok(tx) = Transaction::from_unsigned_bytes(body)
            && tx.try_to_bytes().map_err(|_| MALFORMED)? == bytes
        {
            return Ok(unsigned(network, body));
        }
        let tx = Transaction::from_bytes(bytes).map_err(|_| MALFORMED)?;
        if tx.try_to_bytes().map_err(|_| MALFORMED)? != bytes {
            return Err(MALFORMED.into());
        }
        let [witness] = tx.witnesses() else {
            return Err(MALFORMED.into());
        };
        let raw = tx.try_get_hash_data().map_err(|_| MALFORMED)?;
        let mut context = unsigned(network, &raw);
        let invocation = witness.invocation_script();
        if invocation.is_empty() && witness.verification_script().is_empty() {
            return Ok(context);
        }
        let size = SIGNATURE_INVOCATION_SCRIPT_LENGTH;
        if witness.verification_script() != self.contract.script
            || invocation.len() % size != 0
            || invocation.len() / size > self.threshold()
        {
            return Err("expected a standard witness for the current committee".into());
        }
        // CHECKMULTISIG consumes signatures in ascending verification-script key order.
        let payload = get_sign_data_vec(&tx, network).map_err(|_| MALFORMED)?;
        let mut keys = self.keys.iter();
        let mut signatures = Map::new();
        for chunk in invocation.chunks_exact(size) {
            let signature = chunk.strip_prefix(&[0x0c, 0x40]).ok_or(INVALID_SIGNATURE)?;
            let key = keys
                .find(|key| verified(key, signature, &payload))
                .ok_or(INVALID_SIGNATURE)?;
            signatures.insert(Hex::encode(key), Value::String(Base64::encode(signature)));
        }
        context["items"] = self.items(signatures);
        Ok(context)
    }

    fn items(&self, signatures: Map<String, Value>) -> Value {
        // C# ContractParametersContext stores filled slots in reverse witness
        // order. Partial packets keep all slots empty, even for known signers.
        let parameters = if signatures.len() == self.threshold() {
            self.keys
                .iter()
                .rev()
                .filter_map(|key| signatures.get(&Hex::encode(key)))
                .map(|value| json!({"type":"Signature","value":value}))
                .collect()
        } else {
            vec![json!({"type":"Signature"}); self.threshold()]
        };
        json!({(self.contract.script_hash().to_string()): {
            "script":Base64::encode(&self.contract.script),
            "parameters":parameters,
            "signatures":signatures
        }})
    }

    fn proposal(
        &self,
        row: &Value,
        network: u32,
        address_version: u8,
    ) -> Result<(Value, u32), String> {
        use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
        let expected = match network {
            MAINNET_MAGIC => "mainnet",
            TESTNET_MAGIC => "testnet",
            _ => return Err("Neo3Scan is unavailable for this network".into()),
        };
        let params = &row["params"];
        let id = row["id"]
            .as_u64()
            .filter(|&n| (1..=i32::MAX as u64).contains(&n))
            .ok_or("invalid proposal ID")? as u32;
        let valid_network = [
            &row["network"],
            &row["network_mode"],
            &row["networkMode"],
            &params["network"],
        ];
        if !valid_network
            .iter()
            .any(|name| name.as_str() == Some(expected))
            || valid_network
                .iter()
                .any(|name| !name.is_null() && name.as_str() != Some(expected))
            || params["network_magic"] != network
            || (!row["network_magic"].is_null() && row["network_magic"] != network)
            || row["status"] != "PENDING"
            || !matches!(row["locked"], Value::Null | Value::Bool(false))
            || !matches!(row["executed"], Value::Null | Value::Bool(false))
            || params["governance_mode"] != "official"
            || !matches!(params["lab_mode"], Value::Null | Value::Bool(false))
            || !matches!(
                row["metadata"]["offchain_packet_only"],
                Value::Null | Value::Bool(false)
            )
            || !row["broadcast_at"].is_null()
            || !row["broadcast_tx_hash"].is_null()
            || !params["broadcast_witness"].is_null()
            || !row["metadata"]["broadcast_witness"].is_null()
        {
            return Err("expected an open, official on-chain proposal for this network".into());
        }
        let members = params["committee_pubkeys"]
            .as_array()
            .ok_or("missing proposal committee")?;
        if row["signers_required"].as_u64() != Some(self.threshold() as u64)
            || hex_bytes(&params["committee_verification_script"])? != self.contract.script
            || members.len() != self.keys.len()
            || members
                .iter()
                .map(hex_bytes)
                .collect::<Result<BTreeSet<_>, _>>()?
                != self.keys.iter().cloned().collect()
            || params["scriptHash"]
                .as_str()
                .and_then(|s| UInt160::parse(s).ok())
                != Some(self.contract.script_hash())
        {
            return Err("proposal committee does not match the current ledger".into());
        }
        let bytes = hex_bytes(&params["unsigned_tx"])?;
        if !row["unsigned_tx"].is_null() && hex_bytes(&row["unsigned_tx"])? != bytes {
            return Err("proposal transaction copies differ".into());
        }
        let mut context = unsigned(network, &bytes);
        context["hash"] = Value::String(
            params["hash"]
                .as_str()
                .ok_or("missing proposal hash")?
                .into(),
        );
        let signatures = row["signatures"]
            .as_array()
            .ok_or("missing proposal signatures")?;
        if signatures.len() >= self.threshold() {
            return Err("the proposal already has enough signatures".into());
        }
        let id_text = id.to_string();
        let mut map = Map::new();
        for sig in signatures {
            let key = hex_bytes(&sig["public_key"])?;
            let point = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &key)
                .map_err(|_| INVALID_SIGNATURE)?;
            let address = Contract::create_signature_contract(point)
                .script_hash()
                .to_address_with_version(address_version);
            let signature = hex_bytes(&sig["signature"])?;
            if key.len() != 33
                || sig["signer_address"] != address
                || !(sig["request_id"] == id
                    || sig["request_id"].as_str() == Some(id_text.as_str()))
                || map
                    .insert(Hex::encode(&key), Value::String(Base64::encode(&signature)))
                    .is_some()
            {
                return Err(INVALID_SIGNATURE.into());
            }
        }
        context["items"] = self.items(map);
        Ok((context, id))
    }

    pub(super) fn parse(
        &self,
        value: &Value,
        settings: &neo_protocol::ProtocolSettings,
        cache: &PersistenceDataCache,
        own: Option<&[u8]>,
    ) -> Result<(ParsedContractContext, Option<u32>), String> {
        if value["kind"] != "council" {
            return Err("a Council transaction is required".into());
        }
        let network = settings.network;
        let (document, request_id) = match value["source"].as_str() {
            Some("neo3scan") if value.get("payload").is_none() => {
                let (doc, id) =
                    self.proposal(&value["proposal"], network, settings.address_version)?;
                (doc, Some(id))
            }
            Some("manual") | None
                if (value.get("source").is_none() || value["source"] == "manual")
                    && value.get("proposal").is_none() =>
            {
                let text = value["payload"].as_str().ok_or(MALFORMED)?.trim();
                if text.is_empty() || text.len() > 65536 {
                    return Err(MALFORMED.into());
                }
                let doc = if text.starts_with('{') {
                    self.manual_json(text, settings)?
                } else {
                    self.parse_wire(&parse_raw(text)?, network)?
                };
                (doc, None)
            }
            _ => return Err("choose one Council transaction source".into()),
        };
        let obj = document.as_object().ok_or(MALFORMED)?;
        if document["network"].as_u64() != Some(u64::from(network))
            || document["type"] != TRANSACTION_TYPE_NAME
            || obj
                .keys()
                .any(|s| !matches!(s.as_str(), "type" | "network" | "hash" | "data" | "items"))
            || !document["items"].as_object().is_some_and(|v| v.len() <= 1)
        {
            return Err("expected a transaction context for this network".into());
        }
        let mut ctx = ParsedContractContext::from_json(obj, cache)
            .map_err(|_| "invalid N3 transaction context or hash")?;
        let context_model::ParsedVerifiable::Transaction(tx) = &ctx.verifiable else {
            return Err(MALFORMED.into());
        };
        if Base64::encode(tx.try_get_hash_data().map_err(|_| MALFORMED)?) != ctx.data_b64
            || ctx.script_hashes != [self.contract.script_hash()]
        {
            return Err(
                "expected a canonical transaction signed only by the current committee".into(),
            );
        }
        let payload = ctx.verifiable.sign_data(network).map_err(|_| MALFORMED)?;
        if let Some((hash, item)) = ctx.items.pop() {
            let complete = item.signatures.len() == self.threshold();
            if complete && (own.is_some() || request_id.is_some()) {
                return Err("the committee signature threshold has already been met".into());
            }
            if hash != self.contract.script_hash()
                || item.script.as_ref() != Some(&self.contract.script)
                || item.parameters.len() != self.threshold()
                || item.signatures.len() > self.threshold()
                || item
                    .parameters
                    .iter()
                    .any(|p| p.param_type != "Signature" || p.value.is_some() != complete)
            {
                return Err("expected a standard committee signing context".into());
            }
            for (key, signature) in item.signatures {
                if own == Some(key.as_slice()) {
                    return Err("this member already signed".into());
                }
                if !self.keys.contains(&key)
                    || !verified(&key, &signature, &payload)
                    || !ctx
                        .add_signature(&self.contract, &key, signature)
                        .map_err(|_| INVALID_SIGNATURE)?
                {
                    return Err(INVALID_SIGNATURE.into());
                }
            }
            // add_signature rebuilt the entire item from verified signatures.
            // A completed context must carry those exact values in every slot.
            if complete && document["items"] != ctx.to_json()["items"] {
                return Err("committee parameters do not match the verified signatures".into());
            }
        }
        Ok((ctx, request_id))
    }

    pub(super) fn sign_result(
        &self,
        ctx: &mut ParsedContractContext,
        own: &[u8],
        signature: &[u8],
    ) -> Result<String, String> {
        let payload = ctx
            .verifiable
            .sign_data(ctx.network)
            .map_err(|_| MALFORMED)?;
        if !verified(own, signature, &payload)
            || !ctx
                .add_signature(&self.contract, own, signature.to_vec())
                .map_err(|_| INVALID_SIGNATURE)?
        {
            return Err("wallet did not produce the expected member signature".into());
        }
        let mut invocation = Vec::new();
        let entries = &ctx.items.first().ok_or(INVALID_SIGNATURE)?.1.signatures;
        for key in &self.keys {
            if let Some((_, sig)) = entries.iter().find(|(k, _)| k == key) {
                invocation.extend_from_slice(&[0x0c, 0x40]);
                invocation.extend_from_slice(sig);
            }
        }
        let context_model::ParsedVerifiable::Transaction(tx) = &ctx.verifiable else {
            return Err(MALFORMED.into());
        };
        let mut signed = tx.clone();
        signed.set_witnesses(vec![Witness::new_with_scripts(
            invocation,
            self.contract.script.clone(),
        )]);
        Ok(Base64::encode(
            signed
                .try_to_bytes()
                .map_err(|_| "could not serialize signed transaction")?,
        ))
    }
}
