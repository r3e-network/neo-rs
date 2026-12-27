//! Manual JSON handoff. Only standard N3 transaction fields or a signing
//! context belong here. Site responses use the separate proposal route.
use super::*;
use neo_protocol::ProtocolSettings;

const INVALID_TRANSACTION: &str = "expected standard N3 transaction JSON for the current committee with matching hash, size and sender";

fn only_fields(value: &Value, fields: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|obj| obj.keys().all(|key| fields.contains(&key.as_str())))
}

impl Committee {
    pub(super) fn manual_json(
        &self,
        text: &str,
        settings: &ProtocolSettings,
    ) -> Result<Value, String> {
        // The Neo parser rejects repeated names at any depth, including escaped
        // equivalents. It also permits comments, so first require JSON syntax.
        serde_json::from_str::<serde::de::IgnoredAny>(text).map_err(|_| MALFORMED)?;
        let doc = neo_primitives::codec::json::parse_strict_str(text, 0).map_err(|_| MALFORMED)?;
        if doc.get("type").is_some() {
            // The shared context parser accepts extensions. Keep these manual
            // reviews unambiguous without normalizing existing signatures.
            for item in doc["items"].as_object().ok_or(MALFORMED)?.values() {
                if !only_fields(item, &["script", "parameters", "signatures"])
                    || !item["parameters"].as_array().is_some_and(|params| {
                        params.iter().all(|p| only_fields(p, &["type", "value"]))
                    })
                {
                    return Err(MALFORMED.into());
                }
            }
            return Ok(doc);
        }
        let bytes = self
            .transaction_wire(&doc, settings)
            .ok_or(INVALID_TRANSACTION)?;
        self.parse_wire(&bytes, settings.network)
    }

    fn transaction_wire(&self, doc: &Value, settings: &ProtocolSettings) -> Option<Vec<u8>> {
        let number = |v: &Value| u32::try_from(v.as_u64()?).ok();
        let fee = |v: &Value| v.as_str()?.parse::<i64>().ok().filter(|n| *n >= 0);
        let bytes = |v: &Value| Base64::try_decode(v.as_str()?).ok();

        // Reconstruct only the supported signer and empty attributes. The full
        // ToJson comparison below also requires these fields on the input.
        let mut tx = Transaction::new();
        tx.set_nonce(number(&doc["nonce"])?);
        tx.set_system_fee(fee(&doc["sysfee"])?);
        tx.set_network_fee(fee(&doc["netfee"])?);
        tx.set_valid_until_block(number(&doc["validuntilblock"])?);
        tx.set_signers(vec![Signer::new(
            self.contract.script_hash(),
            WitnessScope::CALLED_BY_ENTRY,
        )]);
        tx.set_script(bytes(&doc["script"])?);
        if let Some(witnesses) = doc.get("witnesses") {
            match witnesses.as_array()?.as_slice() {
                [] => {}
                [witness] => tx.set_witnesses(vec![Witness::new_with_scripts(
                    bytes(&witness["invocation"])?,
                    bytes(&witness["verification"])?,
                )]),
                _ => return None,
            }
        }

        // Check the complete canonical shape including nested objects, field
        // types, fee strings, Base64, address version and serialized witness count.
        let wire = tx.try_to_bytes().ok()?;
        let mut expected = tx.to_json(settings);
        for field in ["hash", "size", "sender", "witnesses"] {
            if doc.get(field).is_none() {
                expected.as_object_mut()?.remove(field);
            }
        }
        (expected == *doc).then_some(wire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> (Committee, ProtocolSettings, Transaction) {
        let settings = ProtocolSettings::mainnet();
        let committee = Committee::new(&settings.standby_committee[..4], 4).unwrap();
        let mut tx = Transaction::new();
        tx.set_nonce(u32::MAX);
        tx.set_valid_until_block(u32::MAX);
        tx.set_system_fee(9_007_199_254_740_993);
        tx.set_network_fee(123);
        tx.set_signers(vec![Signer::new(
            committee.contract.script_hash(),
            WitnessScope::CALLED_BY_ENTRY,
        )]);
        tx.set_script(vec![0x11]); // Structural parsing only. VM review is separate.
        (committee, settings, tx)
    }

    #[test]
    fn transaction_json_exactly_round_trips_with_optional_derived_fields() {
        let (committee, settings, tx) = draft();
        let draft = tx.to_json(&settings);
        let bytes = tx.try_to_bytes().unwrap();
        assert_eq!(draft["size"], bytes.len());
        assert_eq!(draft["sysfee"], "9007199254740993");
        for mask in 0..16 {
            let mut doc = draft.clone();
            for (bit, field) in ["hash", "size", "sender", "witnesses"].iter().enumerate() {
                if mask & (1 << bit) != 0 {
                    doc.as_object_mut().unwrap().remove(*field).unwrap();
                }
            }
            let text = serde_json::to_string_pretty(&doc).unwrap();
            assert_eq!(
                committee.manual_json(&text, &settings).unwrap(),
                committee.parse_wire(&bytes, settings.network).unwrap()
            );
        }
    }

    #[test]
    fn transaction_json_rejects_mismatched_fields_or_other_envelopes() {
        let (committee, settings, tx) = draft();
        let draft = tx.to_json(&settings);
        let reject = |doc: &Value| {
            assert!(committee.manual_json(&doc.to_string(), &settings).is_err());
        };
        for (pointer, value) in [
            ("/hash", json!(tx.hash().to_string().to_uppercase())),
            ("/size", json!(tx.try_get_hash_data().unwrap().len())),
            ("/sender", json!(tx.sender().unwrap().to_string())),
            ("/version", json!(1)),
            ("/nonce", json!(4_294_967_296u64)),
            ("/validuntilblock", json!("4294967295")),
            ("/sysfee", json!(9_007_199_254_740_993u64)),
            ("/sysfee", json!("9223372036854775808")),
            ("/netfee", json!("0123")),
            ("/netfee", json!("+123")),
            ("/netfee", json!("123.0")),
            ("/netfee", json!("-123")),
            ("/signers/0/account", json!(UInt160::zero().to_string())),
            ("/signers/0/scopes", json!("Global")),
            (
                "/signers",
                json!([draft["signers"][0], draft["signers"][0]]),
            ),
            ("/attributes", json!([{"type":"HighPriority"}])),
            ("/script", json!("11")),
            ("/witnesses", Value::Null),
            (
                "/witnesses",
                json!([{"invocation":"","verification":"","extra":0}]),
            ),
            ("/witnesses", json!([{}, {}])),
        ] {
            let mut doc = draft.clone();
            *doc.pointer_mut(pointer).unwrap() = value;
            reject(&doc);
        }
        for field in [
            "attributes",
            "signers",
            "version",
            "nonce",
            "script",
            "netfee",
            "sysfee",
            "validuntilblock",
        ] {
            let mut doc = draft.clone();
            doc.as_object_mut().unwrap().remove(field);
            reject(&doc);
        }
        for field in [
            "blockhash",
            "request_id",
            "network",
            "proposal",
            "items",
            "extra",
        ] {
            let mut doc = draft.clone();
            doc[field] = Value::Null;
            reject(&doc);
        }
        reject(&json!({"jsonrpc":"2.0","result":draft,"id":1}));
        reject(&json!({"id":41,"params":{"unsigned_tx":draft}}));
        let mut extra = draft.clone();
        extra["signers"][0]["allowedcontracts"] = json!([]);
        reject(&extra);
    }

    #[test]
    fn duplicate_keys_and_mixed_json_are_rejected_before_context_interpretation() {
        let (committee, settings, tx) = draft();
        let cache = PersistenceDataCache::new(false);
        let accept = |payload: &str| {
            let request = json!({"kind":"council","payload":payload});
            committee.parse(&request, &settings, &cache, None).is_ok()
        };
        let draft = tx.to_json(&settings).to_string();
        let mut context = unsigned(settings.network, &tx.try_get_hash_data().unwrap());
        context["items"] = committee.items(Map::new());
        let raw = context.to_string();
        for (doc, field, extra) in [
            (&draft, r#""nonce":"#, r#""non\u0063e":0,"nonce":"#),
            (&draft, r#""scopes":"#, r#""scopes":"Global","scopes":"#),
            (&draft, r#""script":"#, r#"/*comment*/"script":"#),
            (&raw, r#""network":"#, r#""network":1,"network":"#),
            (&raw, r#""signatures":"#, r#""signatures":{},"signatures":"#),
            (&raw, r#""parameters":"#, r#""unknown":0,"parameters":"#),
            (
                &raw,
                r#""type":"Signature""#,
                r#""type":"Signature","other":"" "#,
            ),
        ] {
            assert!(accept(doc));
            let ambiguous = doc.replacen(field, extra, 1);
            assert_ne!(&ambiguous, doc);
            assert!(!accept(&ambiguous), "{field}");
        }
        context["signers"] = tx.to_json(&settings)["signers"].clone();
        assert!(!accept(&context.to_string()));
    }
}
