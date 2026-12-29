//! Parsed `ContractParametersContext` model for RPC signing.

use super::*;

pub(super) enum ParsedVerifiable {
    Transaction(Transaction),
    Header(Header),
    Block(Block),
    Extensible(Extensible),
}

impl ParsedVerifiable {
    pub(super) fn from_type_and_data(type_name: &str, data: &[u8]) -> Result<Self, String> {
        match type_name {
            TRANSACTION_TYPE_NAME => {
                let tx = Transaction::from_unsigned_bytes(data).map_err(|err| err.to_string())?;
                Ok(Self::Transaction(tx))
            }
            HEADER_TYPE_NAME => {
                let header = Self::parse_unsigned_header_exact(data)?;
                Ok(Self::Header(header))
            }
            BLOCK_TYPE_NAME => {
                if data.len() < HEADER_UNSIGNED_WIRE_SIZE {
                    return Err("truncated block unsigned payload".to_string());
                }
                let header = Self::parse_unsigned_header_exact(&data[..HEADER_UNSIGNED_WIRE_SIZE])?;
                let mut reader = MemoryReader::new(&data[HEADER_UNSIGNED_WIRE_SIZE..]);
                let count = reader
                    .read_var_int(BLOCK_MAX_TX_WIRE_LIMIT as u64)
                    .map_err(|err| err.to_string())? as usize;
                let mut seen = std::collections::HashSet::with_capacity(count.min(1024));
                let mut hashes = Vec::with_capacity(count.min(512));
                let mut transactions = Vec::with_capacity(count.min(512));
                for _ in 0..count {
                    let tx = <Transaction as Serializable>::deserialize(&mut reader)
                        .map_err(|err| err.to_string())?;
                    let hash = tx.try_hash().map_err(|err| err.to_string())?;
                    if !seen.insert(hash) {
                        return Err(format!("Duplicate transactions on a block: {hash}"));
                    }
                    hashes.push(hash);
                    transactions.push(tx);
                }
                if reader.position() != data.len() - HEADER_UNSIGNED_WIRE_SIZE {
                    return Err("trailing bytes in block unsigned payload".to_string());
                }
                let computed_root = MerkleTree::compute_root(&hashes).unwrap_or_default();
                if computed_root != *header.merkle_root() {
                    return Err(
                        "The computed Merkle root does not match the expected value.".to_string(),
                    );
                }
                Ok(Self::Block(Block {
                    header,
                    transactions,
                }))
            }
            EXTENSIBLE_TYPE_NAME => {
                let mut reader = MemoryReader::new(data);
                let category = reader
                    .read_var_string(MAX_EXTENSIBLE_CATEGORY_LEN)
                    .map_err(|err| err.to_string())?;
                let valid_block_start = reader.read_u32().map_err(|err| err.to_string())?;
                let valid_block_end = reader.read_u32().map_err(|err| err.to_string())?;
                if valid_block_start >= valid_block_end {
                    return Err(
                        "Invalid valid block range: start must be less than end".to_string()
                    );
                }
                let sender = <UInt160 as Serializable>::deserialize(&mut reader)
                    .map_err(|err| err.to_string())?;
                let ext_data = reader
                    .read_var_bytes(MAX_EXTENSIBLE_DATA_LEN)
                    .map_err(|err| err.to_string())?;
                if reader.position() != data.len() {
                    return Err("trailing bytes in extensible unsigned payload".to_string());
                }
                let mut ext = Extensible::new();
                ext.category = category;
                ext.valid_block_start = valid_block_start;
                ext.valid_block_end = valid_block_end;
                ext.sender = sender;
                ext.data = ext_data;
                Ok(Self::Extensible(ext))
            }
            other => Err(format!("json['type']({other}) is not an IVerifiable")),
        }
    }

    pub(super) fn parse_unsigned_header_exact(unsigned_bytes: &[u8]) -> Result<Header, String> {
        if unsigned_bytes.len() != HEADER_UNSIGNED_WIRE_SIZE {
            return Err("invalid unsigned header length".to_string());
        }
        let mut with_empty_witness = Vec::with_capacity(unsigned_bytes.len() + 3);
        with_empty_witness.extend_from_slice(unsigned_bytes);
        with_empty_witness.extend_from_slice(&[1, 0, 0]);
        let mut reader = MemoryReader::new(&with_empty_witness);
        let header =
            <Header as Serializable>::deserialize(&mut reader).map_err(|err| err.to_string())?;
        if reader.position() != with_empty_witness.len() {
            return Err("trailing bytes in header unsigned payload".to_string());
        }
        Ok(header)
    }

    pub(super) fn hash(&self) -> Result<UInt256, String> {
        match self {
            Self::Transaction(tx) => Verifiable::hash(tx).map_err(|err| err.to_string()),
            Self::Header(header) => Verifiable::hash(header).map_err(|err| err.to_string()),
            Self::Block(block) => Verifiable::hash(block).map_err(|err| err.to_string()),
            Self::Extensible(ext) => Verifiable::hash(ext).map_err(|err| err.to_string()),
        }
    }

    pub(super) fn sign_data(&self, network: u32) -> Result<Vec<u8>, String> {
        match self {
            Self::Transaction(tx) => get_sign_data_vec(tx, network).map_err(|err| err.to_string()),
            Self::Header(header) => {
                get_sign_data_vec(header, network).map_err(|err| err.to_string())
            }
            Self::Block(block) => get_sign_data_vec(block, network).map_err(|err| err.to_string()),
            Self::Extensible(ext) => get_sign_data_vec(ext, network).map_err(|err| err.to_string()),
        }
    }

    pub(super) fn script_hashes_for_verifying(
        &self,
        snapshot: &PersistenceDataCache,
    ) -> Vec<UInt160> {
        match self {
            Self::Transaction(tx) => tx.signers().iter().map(|s| s.account).collect(),
            Self::Header(header) => header_script_hashes_for_verifying(header, snapshot),
            Self::Block(block) => block_script_hashes_for_verifying(block, snapshot),
            Self::Extensible(ext) => vec![ext.sender],
        }
    }
}

pub(super) struct ContextParamSlot {
    pub(super) param_type: String,
    pub(super) value: Option<ContractParameter>,
}

impl ContextParamSlot {
    pub(super) fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "parameter entry must be a JSON object".to_string())?;
        let type_str = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "parameter missing 'type' field".to_string())?;
        if !is_valid_parameter_type(type_str) {
            return Err(format!("unknown contract parameter type: {type_str}"));
        }
        let parsed_value = if obj.get("value").is_none_or(Value::is_null) {
            None
        } else {
            Some(ContractParameter::from_json(value)?)
        };
        Ok(Self {
            param_type: type_str.to_string(),
            value: parsed_value,
        })
    }

    pub(super) fn to_json(&self) -> Value {
        match &self.value {
            Some(param) => param.to_json(),
            None => json!({ "type": self.param_type }),
        }
    }
}

pub(super) struct ContextItem {
    pub(super) script: Option<Vec<u8>>,
    pub(super) parameters: Vec<ContextParamSlot>,
    pub(super) signatures: Vec<(Vec<u8>, Vec<u8>)>,
}

impl ContextItem {
    pub(super) fn from_contract(contract: &neo_execution::Contract) -> Self {
        let parameters = contract
            .parameter_list
            .iter()
            .map(|&ty| ContextParamSlot {
                param_type: parameter_type_name(ty).to_string(),
                value: None,
            })
            .collect();
        let script = if contract.script.is_empty() {
            None
        } else {
            Some(contract.script.clone())
        };
        Self {
            script,
            parameters,
            signatures: Vec::new(),
        }
    }

    pub(super) fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "context item must be a JSON object".to_string())?;
        let script = match obj.get("script") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                Some(Base64::try_decode(s).map_err(|err| format!("invalid script: {err}"))?)
            }
            Some(_) => return Err("invalid script type".to_string()),
        };

        let params_array = obj
            .get("parameters")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing or invalid 'parameters' array".to_string())?;
        let mut parameters = Vec::with_capacity(params_array.len());
        for entry in params_array {
            parameters.push(ContextParamSlot::from_json(entry)?);
        }

        let mut signatures = Vec::new();
        if let Some(signatures_val) = obj.get("signatures")
            && !signatures_val.is_null()
        {
            let signatures_obj = signatures_val
                .as_object()
                .ok_or_else(|| "'signatures' must be a JSON object".to_string())?;
            for (pubkey_hex, sig_val) in signatures_obj {
                let pubkey_bytes = Hex::try_decode(pubkey_hex)
                    .map_err(|_| format!("invalid public key '{pubkey_hex}'"))?;
                let point = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &pubkey_bytes)
                    .map_err(|err| format!("invalid public key '{pubkey_hex}': {err}"))?;
                let encoded_point = point
                    .encode_point(true)
                    .map_err(|err| format!("invalid public key '{pubkey_hex}': {err}"))?;
                if signatures
                    .iter()
                    .any(|(existing, _)| existing == &encoded_point)
                {
                    return Err(format!("duplicate signature public key '{pubkey_hex}'"));
                }
                let sig_str = sig_val
                    .as_str()
                    .ok_or_else(|| "signature value must be a Base64 string".to_string())?;
                let sig_bytes = Base64::try_decode(sig_str)
                    .map_err(|err| format!("invalid signature base64: {err}"))?;
                signatures.push((encoded_point, sig_bytes));
            }
        }

        Ok(Self {
            script,
            parameters,
            signatures,
        })
    }

    pub(super) fn to_json(&self) -> Value {
        let mut sigs_map = Map::new();
        for (pubkey, sig) in &self.signatures {
            sigs_map.insert(Hex::encode(pubkey), Value::String(Base64::encode(sig)));
        }
        let params: Vec<Value> = self
            .parameters
            .iter()
            .map(ContextParamSlot::to_json)
            .collect();
        json!({
            "script": self.script.as_ref().map(Base64::encode),
            "parameters": params,
            "signatures": sigs_map,
        })
    }
}

pub(super) struct ParsedContractContext {
    pub(super) type_name: String,
    pub(super) hash: UInt256,
    pub(super) data_b64: String,
    pub(super) network: u32,
    pub(super) verifiable: ParsedVerifiable,
    pub(super) script_hashes: Vec<UInt160>,
    pub(super) items: Vec<(UInt160, ContextItem)>,
}

impl ParsedContractContext {
    pub(super) fn from_json(
        obj: &Map<String, Value>,
        snapshot: &PersistenceDataCache,
    ) -> Result<Self, String> {
        let type_name = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing 'type' field".to_string())?
            .to_string();
        let data_b64 = obj
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing 'data' field".to_string())?
            .to_string();
        let data =
            Base64::try_decode(&data_b64).map_err(|err| format!("invalid base64 data: {err}"))?;
        let verifiable = ParsedVerifiable::from_type_and_data(&type_name, &data)?;
        let hash = verifiable.hash()?;

        if let Some(hash_val) = obj.get("hash")
            && !hash_val.is_null()
        {
            let hash_str = hash_val
                .as_str()
                .ok_or_else(|| "'hash' must be a string".to_string())?;
            let parsed_hash = UInt256::parse(hash_str)
                .map_err(|err| format!("invalid hash '{hash_str}': {err}"))?;
            if parsed_hash != hash {
                return Err(format!("json['hash']({parsed_hash}) != {hash}"));
            }
        }

        let network_f64 = obj
            .get("network")
            .and_then(Value::as_f64)
            .ok_or_else(|| "missing or invalid 'network' field".to_string())?;
        if !network_f64.is_finite()
            || network_f64.fract() != 0.0
            || network_f64 < 0.0
            || network_f64 > f64::from(u32::MAX)
        {
            return Err(format!(
                "json['network']({network_f64}) is not a valid network magic"
            ));
        }
        let network = network_f64 as u32;

        let items_obj = obj
            .get("items")
            .and_then(Value::as_object)
            .ok_or_else(|| "missing or invalid 'items' object".to_string())?;
        let mut items = Vec::with_capacity(items_obj.len());
        for (hash_str, item_val) in items_obj {
            let script_hash = UInt160::parse(hash_str)
                .map_err(|err| format!("invalid item script hash '{hash_str}': {err}"))?;
            if items.iter().any(|(existing, _)| existing == &script_hash) {
                return Err(format!("duplicate item script hash '{hash_str}'"));
            }
            let parsed_item = ContextItem::from_json(item_val)?;
            items.push((script_hash, parsed_item));
        }

        let script_hashes = verifiable.script_hashes_for_verifying(snapshot);
        Ok(Self {
            type_name,
            hash,
            data_b64,
            network,
            verifiable,
            script_hashes,
            items,
        })
    }

    pub(super) fn is_completed(&self) -> bool {
        self.items.len() >= self.script_hashes.len()
            && self
                .items
                .iter()
                .all(|(_, item)| item.parameters.iter().all(|p| p.value.is_some()))
    }

    pub(super) fn item_index(&self, script_hash: &UInt160) -> Option<usize> {
        self.items.iter().position(|(h, _)| h == script_hash)
    }

    pub(super) fn get_or_create_item_index(
        &mut self,
        contract: &neo_execution::Contract,
    ) -> Option<usize> {
        let hash = contract.script_hash();
        if let Some(pos) = self.item_index(&hash) {
            return Some(pos);
        }
        if !self.script_hashes.contains(&hash) {
            return None;
        }
        self.items
            .push((hash, ContextItem::from_contract(contract)));
        Some(self.items.len() - 1)
    }

    pub(super) fn add_signature(
        &mut self,
        contract: &neo_execution::Contract,
        pubkey_compressed: &[u8],
        signature: Vec<u8>,
    ) -> Result<bool, RpcError> {
        if let Some((_m, points)) = ContractHelper::parse_multi_sig_contract(&contract.script) {
            if !points.iter().any(|p| p.as_slice() == pubkey_compressed) {
                return Ok(false);
            }
            let Some(item_idx) = self.get_or_create_item_index(contract) else {
                return Ok(false);
            };
            let item = &mut self.items[item_idx].1;
            if item.parameters.iter().all(|p| p.value.is_some()) {
                return Ok(false);
            }
            if item
                .signatures
                .iter()
                .any(|(pk, _)| pk.as_slice() == pubkey_compressed)
            {
                return Ok(false);
            }
            item.signatures
                .push((pubkey_compressed.to_vec(), signature));

            if item.signatures.len() == contract.parameter_list.len() {
                let index_map: HashMap<&[u8], usize> = points
                    .iter()
                    .enumerate()
                    .map(|(i, p)| (p.as_slice(), i))
                    .collect();
                let mut ordered: Vec<(usize, Vec<u8>)> = item
                    .signatures
                    .iter()
                    .filter_map(|(pk, sig)| {
                        index_map.get(pk.as_slice()).map(|&idx| (idx, sig.clone()))
                    })
                    .collect();
                // C# `OrderByDescending(p => p.Index)`: parameters[0] holds highest key index
                // so reverse iteration on witness serialization pushes lowest key index first.
                ordered.sort_by_key(|a| std::cmp::Reverse(a.0));
                if ordered.len() > item.parameters.len() {
                    return Err(internal_error(
                        "Multi-signature parameter list shorter than signature threshold"
                            .to_string(),
                    ));
                }
                for (slot, (_key_idx, sig)) in ordered.into_iter().enumerate() {
                    item.parameters[slot].value = Some(ContractParameter::new(
                        ContractParameterValue::Signature(sig),
                    ));
                }
            }
            Ok(true)
        } else {
            let mut sig_param_idx: Option<usize> = None;
            for (idx, param_ty) in contract.parameter_list.iter().enumerate() {
                if *param_ty == ContractParameterType::Signature {
                    if sig_param_idx.is_some() {
                        return Err(internal_error(
                            "more than one signature parameter".to_string(),
                        ));
                    }
                    sig_param_idx = Some(idx);
                }
            }
            let Some(sig_param_idx) = sig_param_idx else {
                return Ok(false);
            };
            let Some(item_idx) = self.get_or_create_item_index(contract) else {
                return Ok(false);
            };
            let item = &mut self.items[item_idx].1;
            if item
                .signatures
                .iter()
                .any(|(pk, _)| pk.as_slice() == pubkey_compressed)
            {
                return Ok(false);
            }
            if sig_param_idx >= item.parameters.len() {
                return Err(internal_error(
                    "Context parameter list does not match contract signature parameter"
                        .to_string(),
                ));
            }
            item.signatures
                .push((pubkey_compressed.to_vec(), signature.clone()));
            item.parameters[sig_param_idx].value = Some(ContractParameter::new(
                ContractParameterValue::Signature(signature),
            ));
            Ok(true)
        }
    }

    pub(super) fn add_with_script_hash(
        &mut self,
        snapshot: &PersistenceDataCache,
        script_hash: UInt160,
    ) -> bool {
        let Ok(Some(contract_state)) =
            ContractManagement::get_contract_from_snapshot(snapshot, &script_hash)
        else {
            return false;
        };
        let Some(verify_method) = contract_state
            .manifest
            .abi
            .methods
            .iter()
            .find(|m| m.name == "verify" && m.parameters.is_empty())
        else {
            return false;
        };
        let parameter_list: Vec<ContractParameterType> = verify_method
            .parameters
            .iter()
            .map(|p| p.param_type)
            .collect();
        let deployed = Contract::create_with_hash(script_hash, parameter_list);
        self.get_or_create_item_index(&deployed).is_some()
    }

    pub(super) fn to_json(&self) -> Value {
        let mut items_map = Map::new();
        for (hash, item) in &self.items {
            items_map.insert(hash.to_string(), item.to_json());
        }
        json!({
            "type": self.type_name,
            "hash": self.hash.to_string(),
            "data": self.data_b64,
            "items": items_map,
            "network": self.network,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::WitnessScope;
    use neo_protocol::signer::Signer;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn context_model_rejects_duplicate_keys_and_points() {
        let kp = neo_wallets::KeyPair::generate().unwrap();
        let compressed = Hex::encode(kp.compressed_public_key());
        let uncompressed = Hex::encode(
            kp.get_public_key_point()
                .unwrap()
                .encode_point(false)
                .unwrap(),
        );
        let sig_b64 = Base64::encode([0x11u8; 64]);

        // Case variant duplicate ECPoint rejected.
        let mut sigs_case = Map::new();
        sigs_case.insert(
            compressed.to_ascii_lowercase(),
            Value::String(sig_b64.clone()),
        );
        sigs_case.insert(
            compressed.to_ascii_uppercase(),
            Value::String(sig_b64.clone()),
        );
        let err = ContextItem::from_json(&json!({
            "script": Base64::encode([]),
            "parameters": [],
            "signatures": sigs_case,
        }))
        .err()
        .expect("expected duplicate key error");
        assert!(err.contains("duplicate signature public key"), "{err}");

        // Compressed vs uncompressed duplicate ECPoint rejected.
        let mut sigs_form = Map::new();
        sigs_form.insert(compressed, Value::String(sig_b64.clone()));
        sigs_form.insert(uncompressed, Value::String(sig_b64));
        let err2 = ContextItem::from_json(&json!({
            "script": Base64::encode([]),
            "parameters": [],
            "signatures": sigs_form,
        }))
        .err()
        .expect("expected duplicate key error");
        assert!(err2.contains("duplicate signature public key"), "{err2}");

        // Duplicate UInt160 item keys ("0x..." vs bare hex) rejected.
        let system = crate::test_support::test_system();
        let hash = UInt160::from([0x22; 20]);
        let mut tx = Transaction::new();
        tx.set_script(vec![neo_vm::OpCode::RET as u8]);
        tx.set_signers(vec![Signer::new(hash, WitnessScope::NONE)]);
        let mut writer = neo_primitives::codec::BinaryWriter::new();
        tx.serialize_unsigned(&mut writer).unwrap();
        let data_b64 = Base64::encode(writer.into_bytes());
        let with_prefix = hash.to_string();
        let bare = with_prefix.trim_start_matches("0x").to_string();
        let mut items = Map::new();
        items.insert(with_prefix, json!({ "parameters": [] }));
        items.insert(bare, json!({ "parameters": [] }));
        let ctx_json = json!({
            "type": "Neo.Network.P2P.Payloads.Transaction",
            "data": data_b64,
            "network": system.settings().network,
            "items": items,
        });
        let snap = system.context().store_snapshot_cache();
        let err3 =
            ParsedContractContext::from_json(ctx_json.as_object().unwrap(), snap.data_cache())
                .err()
                .expect("expected duplicate item error");
        assert!(err3.contains("duplicate item script hash"), "{err3}");
    }
}
