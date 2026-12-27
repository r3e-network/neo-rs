//! Only server-decoded, successfully simulated previews can enter the model
//! adapter. Identity, source, hashes, raw calls and exact amounts stay local.

use serde_json::{Value, json};

#[derive(Clone)]
pub(super) struct CouncilSample {
    pub hash: String,
    pub network: u32,
    pub block_hash: String,
    pub height: u32,
    pub valid_until: u32,
    // Bound by the mempool route after resolving an existing verified entry.
    pub pending: Option<(neo_primitives::UInt256, String)>,
    // This is the only field passed to the model adapter.
    pub evidence: Value,
}

fn number(value: &Value) -> Option<u64> {
    value.as_str()?.parse().ok()
}

fn narrow(value: &Value) -> Option<u32> {
    value.as_u64()?.try_into().ok()
}

// Preserve direction without publishing the price. A zero baseline or a
// change to zero has no finite ratio. Never round a small change to "same".
fn delta_band(current: u64, proposed: u64) -> Option<i8> {
    if current == proposed {
        return Some(0);
    }
    let low = current.min(proposed);
    if low == 0 {
        return None;
    }
    let ratio = current.max(proposed) / low;
    let band = match ratio {
        0..=1 => 1,
        2..=9 => 2,
        _ => 3,
    };
    Some(if proposed > current { band } else { -band })
}

fn change(call: &Value) -> Option<Value> {
    let args = call["arguments"].as_array()?;
    let mut targets = 0;
    let topic = match call["method"].as_str()? {
        "setGasPerBlock" => "issuance",
        "setMillisecondsPerBlock" => "timing",
        "setRegisterPrice" => "registration",
        "setAttributeFee" => "attribute_fee",
        "setMinimumDeploymentFee" => "deployment_fee",
        "setMaxValidUntilBlockIncrement" => "validity_window",
        "setMaxTraceableBlocks" => "traceability",
        "setMaxNotValidBeforeDelta" => "notary_window",
        "setTemporaryStorageMaxTTL" => "temporary_storage",
        "setFeePerByte" | "setExecFeeFactor" | "setStoragePrice" => "fee_schedule",
        "setPrice" => "oracle_price",
        "blockAccount" => "account_block",
        "unblockAccount" => "account_release",
        "designateAsRole" => {
            targets = args.get(1)?.as_array()?.len();
            if !(1..=32).contains(&targets) {
                return None;
            }
            "designation"
        }
        _ => return None,
    };
    let delta = match topic {
        "account_block" | "account_release" | "designation" => None,
        _ => {
            // setAttributeFee(type, unit_price) uses the second literal for
            // the price. Never send the attribute type to a model.
            let proposed = match (topic, args.as_slice()) {
                ("attribute_fee", [_, fee]) => number(fee)?,
                ("attribute_fee", _) => return None,
                (_, [value]) => number(value)?,
                _ => return None,
            };
            number(&call["current"]).and_then(|before| delta_band(before, proposed))
        }
    };
    Some(json!({"topic":topic, "delta_band":delta, "targets":targets}))
}

fn near_limit(amount: u64, ceiling: u64) -> bool {
    ceiling > 0 && u128::from(amount) * 10 >= u128::from(ceiling) * 9
}

impl CouncilSample {
    pub(super) fn is_current(&self, pool: &super::AdminMempool) -> bool {
        pool.system.current_block_index() < self.valid_until
            && !pool.system.context().is_fast_sync_mode()
            && self
                .pending
                .as_ref()
                .is_none_or(|(hash, revision)| pool.pending_council(hash, revision).is_ok())
    }

    pub(super) fn from_preview(tx: &Value) -> Option<Self> {
        if tx["kind"] != "council" || tx["simulation"]["vmstate"] != "HALT" {
            return None;
        }
        let height = narrow(&tx["block_height"])?;
        let valid_until = narrow(&tx["valid_until_block"])?;
        let remaining = valid_until.checked_sub(height).filter(|n| *n > 0)?;
        let verified = narrow(&tx["signature_count"])?;
        let threshold = narrow(&tx["threshold"])?;
        let members = tx["members"].as_array()?.len();
        let calls = tx["calls"].as_array()?;
        if threshold as usize != members / 2 + 1
            || members == 0
            || verified > threshold
            || !(1..=16).contains(&calls.len())
        {
            return None;
        }
        let changes: Vec<_> = calls.iter().map(change).collect::<Option<_>>()?;
        let total = number(&tx["total_fees"])?;
        let near_fee_limit = number(&tx["max_fees"]).map(|cap| near_limit(total, cap));
        let tight_network_fee =
            near_limit(number(&tx["min_network_fee"])?, number(&tx["network_fee"])?);
        let tight_system_fee = near_limit(
            number(&tx["simulation"]["gasconsumed"])?,
            number(&tx["system_fee"])?,
        );
        Some(Self {
            hash: tx["hash"].as_str()?.to_owned(),
            network: narrow(&tx["network_magic"])?,
            block_hash: tx["block_hash"].as_str()?.to_owned(),
            height,
            valid_until,
            pending: None,
            evidence: json!({"council":{
                "remaining_blocks":remaining, "members":members, "threshold":threshold, "verified":verified,
                "near_fee_limit":near_fee_limit, "tight_network_fee":tight_network_fee,
                "tight_system_fee":tight_system_fee, "changes":changes
            }}),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_bands_and_fee_headroom_do_not_round_or_overflow() {
        for (before, after, expected) in [
            (0, 0, Some(0)),
            (0, 1, None),
            (1, 0, None),
            (10, 19, Some(1)),
            (10, 20, Some(2)),
            (10, 99, Some(2)),
            (10, 100, Some(3)),
            (1, u64::MAX, Some(3)),
            (u64::MAX - 1, u64::MAX, Some(1)),
        ] {
            assert_eq!(delta_band(before, after), expected);
            assert_eq!(delta_band(after, before), expected.map(|n| -n));
        }
        assert!(!near_limit(89, 100));
        assert!(near_limit(90, 100));
        assert!(near_limit(91, 100));
        assert!(near_limit(u64::MAX - 1, u64::MAX));
        assert!(!near_limit(0, 0));
    }

    #[test]
    fn reduce_native_calls_to_closed_topics_and_counts() {
        let call = |method: &str, args: Value| {
            json!({"method":method,"arguments":args,
            "current":"500000000","contract":"private","title":"private"})
        };
        for (method, topic) in [
            ("setFeePerByte", "fee_schedule"),
            ("setExecFeeFactor", "fee_schedule"),
            ("setStoragePrice", "fee_schedule"),
            ("setMillisecondsPerBlock", "timing"),
            ("setPrice", "oracle_price"),
            ("setRegisterPrice", "registration"),
            ("setGasPerBlock", "issuance"),
            ("setMinimumDeploymentFee", "deployment_fee"),
            ("setMaxValidUntilBlockIncrement", "validity_window"),
            ("setMaxTraceableBlocks", "traceability"),
            ("setMaxNotValidBeforeDelta", "notary_window"),
            ("setTemporaryStorageMaxTTL", "temporary_storage"),
        ] {
            assert_eq!(
                change(&call(method, json!(["100000000"]))).unwrap(),
                json!({"topic":topic,"delta_band":-2,"targets":0})
            );
        }
        for (method, topic) in [
            ("blockAccount", "account_block"),
            ("unblockAccount", "account_release"),
        ] {
            assert_eq!(
                change(&call(method, json!(["private"]))).unwrap(),
                json!({"topic":topic,"delta_band":null,"targets":0})
            );
        }
        assert_eq!(
            change(&call(
                "designateAsRole",
                json!(["4", ["private", "secret"]])
            ))
            .unwrap(),
            json!({"topic":"designation","delta_band":null,"targets":2})
        );
        assert!(change(&call("designateAsRole", json!(["4", []]))).is_none());
        assert_eq!(
            change(&call("setAttributeFee", json!(["34", "100000000"]))).unwrap(),
            json!({"topic":"attribute_fee", "delta_band":-2,"targets":0})
        );
        assert!(change(&call("setAttributeFee", json!(["34"]))).is_none());
        assert!(change(&call("other", json!([]))).is_none());
    }
}
