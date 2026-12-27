//! Only a signed, operator-selected Neo3Scan transaction can obtain a delivery
//! ticket. Manual transactions do not interact with the external service.
use super::neo3scan;
use neo_cryptography::{ECPoint, Hex};
use neo_rpc_server::admin::{AdminAction, AdminSigning, SigningStage};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

const LIFETIME: Duration = Duration::from_secs(300);
const CAPACITY: usize = 32;

struct Ticket {
    id: String,
    issued: Instant,
    reviewed: SigningStage,
    cosigners: Vec<String>,
    body: Value,
}

fn delivery_review(tx: &Value) -> SigningStage {
    // The node verifies each incoming signature before constructing this
    // preview. More members can sign while delivery is awaiting confirmation.
    let mut effects = tx.clone();
    if let Some(fields) = effects.as_object_mut() {
        fields.remove("signature_count");
        fields.remove("verified_signers");
    }
    SigningStage::approved(&effects)
}

impl Ticket {
    fn check(&self, fresh: &Value) -> Result<(), String> {
        if self.issued.elapsed() >= LIFETIME {
            return Err("delivery ticket expired during review. No signature submitted".into());
        }
        if fresh["request_id"] != self.body["request_id"]
            || fresh["public_key"] != self.body["public_key"]
            || fresh["signer_address"] != self.body["signer_address"]
            || self.reviewed != delivery_review(fresh)
            || !fresh["verified_signers"].as_array().is_some_and(|keys| {
                self.cosigners
                    .iter()
                    .all(|member| keys.iter().any(|pk| pk == member))
            })
        {
            return Err(
                "the proposal, signers or governance effects changed. No signature submitted"
                    .into(),
            );
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct CouncilBridge {
    pub(super) key: Option<ECPoint>,
    pub(super) vm_limit: Option<i64>,
    pending: Arc<Mutex<VecDeque<Ticket>>>,
}

impl CouncilBridge {
    pub(super) fn new(key: Option<ECPoint>, vm_limit: Option<i64>) -> Self {
        Self {
            key,
            vm_limit,
            pending: Default::default(),
        }
    }

    pub(super) fn offer(&self, report: &mut Value) {
        let tx = &report["transaction"];
        let (Some(request_id), Some(_), Some(signers), Some(own)) = (
            tx["request_id"].as_u64(),
            tx["hash"].as_str(),
            tx["verified_signers"].as_array(),
            report["public_key"].as_str(),
        ) else {
            return;
        };
        if tx["source"] != "neo3scan"
            || report["relayed"] != false
            || !signers.iter().any(|pk| pk == own)
        {
            return;
        }
        let body = json!({
            "request_id":request_id, "overwrite":false,
            "signer_address":report["signer_address"], "signature":report["signature"],
            "public_key":report["public_key"], "invocation_script":report["invocation_script"],
            "verification_script":report["verification_script"]
        });
        let id = Hex::encode(neo_primitives::random::random_array::<32>());
        let mut pending = self.pending.lock();
        pending.retain(|t| t.issued.elapsed() < LIFETIME && t.body["request_id"] != request_id);
        if pending.len() >= CAPACITY {
            pending.pop_front();
        }
        pending.push_back(Ticket {
            id: id.clone(),
            issued: Instant::now(),
            reviewed: delivery_review(tx),
            cosigners: signers
                .iter()
                .filter_map(Value::as_str)
                .filter(|key| *key != own)
                .map(str::to_owned)
                .collect(),
            body,
        });
        report["submission_ticket"] = Value::String(id);
    }

    fn take(&self, id: &str) -> Result<Ticket, String> {
        let mut pending = self.pending.lock();
        pending.retain(|t| t.issued.elapsed() < LIFETIME);
        pending
            .iter()
            .position(|t| t.id == id)
            .and_then(|i| pending.remove(i))
            .ok_or_else(|| "missing, expired or already used submission ticket".into())
    }

    pub(super) fn site_action(
        self,
        network: u32,
        signing: Option<AdminSigning>,
    ) -> Option<AdminAction> {
        // Local review works on private networks without a proposal provider.
        neo3scan::network_name(network).ok()?;
        let handle = tokio::runtime::Handle::current();
        Some(Arc::new(move |request| {
            let field = |name: &str| {
                request[name]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or("expected a numeric Council field")
            };
            match request["action"].as_str() {
                Some("list") => handle.block_on(neo3scan::list(network, field("offset")?)),
                Some("detail") => handle.block_on(neo3scan::detail(network, field("id")?)),
                Some("submit") => {
                    let signer = signing.as_ref().ok_or("Council signing is disabled")?;
                    let ticket = self.take(
                        request["ticket"]
                            .as_str()
                            .ok_or("missing submission ticket")?,
                    )?;
                    handle.block_on(neo3scan::submit(network, &ticket.body, |row| {
                        let value = json!({"kind":"council","source":"neo3scan","proposal":row});
                        let tx = signer(SigningStage::Preview, &value, None)?;
                        ticket.check(&tx)
                    }))
                }
                _ => Err("unknown Council action".into()),
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_public_n3_networks_offer_site_actions_even_without_a_signer() {
        use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
        for network in [MAINNET_MAGIC, TESTNET_MAGIC, 0, 42] {
            let bridge = CouncilBridge::new(None, None);
            let action = bridge.site_action(network, None);
            assert_eq!(
                action.is_some(),
                matches!(network, MAINNET_MAGIC | TESTNET_MAGIC)
            );
            if let Some(action) = action {
                let result = action(json!({"action":"submit","ticket":"fixture"}));
                assert_eq!(result.unwrap_err(), "Council signing is disabled");
            }
        }
    }

    #[test]
    fn council_delivery_allows_new_verified_members_but_checks_approved_governance_effects() {
        let bridge = CouncilBridge::new(None, None);
        let mut report = json!({"relayed":false,"signature":"example","public_key":"me",
        "signer_address":"alice", "transaction":{
            "request_id":3, "hash":"test", "source":"neo3scan", "block_height":100,
            "block_hash":"old","signature_count":2, "verified_signers":["prior","me"],
            "public_key":"me","signer_address":"alice","calls":[{"current":"200"}]
        }});
        bridge.offer(&mut report);
        let mut ticket = bridge
            .take(report["submission_ticket"].as_str().unwrap())
            .unwrap();
        let mut fresh = report["transaction"].clone();
        fresh["block_height"] = json!(101);
        fresh["block_hash"] = json!("next");
        fresh["signature_count"] = json!(1);
        fresh["verified_signers"] = json!(["prior"]);
        ticket.check(&fresh).unwrap();
        fresh["signature_count"] = json!(2);
        fresh["verified_signers"] = json!(["new", "prior"]);
        ticket.check(&fresh).unwrap();
        for (path, change) in [
            ("/hash", json!("other")),
            ("/public_key", json!("you")),
            ("/verified_signers", json!(["new", "someone"])),
            ("/calls/0/current", json!("199")),
        ] {
            let mut altered = fresh.clone();
            *altered.pointer_mut(path).unwrap() = change;
            assert!(ticket.check(&altered).is_err(), "{path}");
        }
        ticket.issued -= LIFETIME;
        assert!(ticket.check(&fresh).is_err());
    }

    #[test]
    fn manual_results_never_offer_delivery_and_remote_tickets_are_single_use() {
        let bridge = CouncilBridge::new(None, None);
        let mut report = json!({"transaction":{"source":"manual","request_id":3,"hash":"test","verified_signers":["me"]},"relayed":false,"signature":"example","public_key":"me"});
        bridge.offer(&mut report);
        assert!(report["submission_ticket"].is_null());
        report["transaction"]["source"] = json!("neo3scan");
        bridge.offer(&mut report);
        let first = report["submission_ticket"].as_str().unwrap().to_owned();
        bridge.offer(&mut report);
        let next = report["submission_ticket"].as_str().unwrap().to_owned();
        assert!(bridge.take(&first).is_err());
        let ticket = bridge.take(&next).unwrap();
        assert_eq!(ticket.body.as_object().unwrap().len(), 7);
        assert_eq!(ticket.body["overwrite"], false);
        assert!(bridge.take(&next).is_err());
        bridge.offer(&mut report);
        bridge.pending.lock()[0].issued -= LIFETIME;
        assert!(
            bridge
                .take(report["submission_ticket"].as_str().unwrap())
                .is_err()
        );
    }
}
