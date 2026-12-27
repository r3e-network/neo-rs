//! Read-only committee comparisons against the committed tip, never the
//! effects of the proposed calls or a second, potentially newer snapshot.
use neo_execution::application_engine::FEE_FACTOR;
use neo_execution::native::{
    ContractManagement, NeoToken, Notary, OracleContract, PolicyContract, Role, RoleManagement,
};
use neo_primitives::{TransactionAttributeType, UInt160, consensus::required_signatures};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::persistence::PersistenceDataCache;
use num_traits::ToPrimitive;
use serde_json::Value;

/// Only called on the contract/method/ABI combinations decoded by calls::review.
/// Missing or unreadable evidence must not change approval eligibility.
pub(super) fn annotate(
    calls: &mut [Value],
    cache: &PersistenceDataCache,
    settings: &ProtocolSettings,
    height: u32,
) {
    let policy = PolicyContract::new();
    for call in calls {
        if call["method"] == "designateAsRole" {
            // The committed ledger may already designate a replacement for H+1.
            // A new proposal cannot change that handoff. Include the known
            // replacement in the review and its approval comparison.
            let role = call["arguments"][0]
                .as_str()
                .and_then(|id| id.parse().ok())
                .and_then(Role::from_byte);
            let active = role.and_then(|role| active_keys(role, cache, height));
            let next = height
                .checked_add(1)
                .and_then(|h| active_keys(role?, cache, h));
            let scheduled = next
                .as_ref()
                .filter(|keys| active.as_ref().is_some_and(|now| now != *keys));
            if matches!(role, Some(Role::Oracle | Role::StateValidator)) {
                let handover = active.as_ref().and_then(|_| {
                    service_handover(call, next.as_deref()?, scheduled.is_some(), height)
                });
                call["handover"] = handover.unwrap_or(Value::Null);
            }
            call["current"] = serde_json::json!(active.as_ref().map(Vec::len));
            call["active_keys"] = serde_json::json!(active);
            call["scheduled_keys"] = serde_json::json!(scheduled);
        } else {
            call["current"] =
                current(call, cache, settings, height, &policy).unwrap_or(Value::Null);
        }
    }
}

fn block_interval(
    cache: &PersistenceDataCache,
    settings: &ProtocolSettings,
    height: u32,
) -> Option<u32> {
    let ms = if PolicyContract::is_hardfork_enabled(settings, cache, Hardfork::HfEchidna, height) {
        PolicyContract::rpc_milliseconds_per_block_cache(cache, settings)?
    } else {
        settings.milliseconds_per_block
    };
    (ms > 0).then_some(ms)
}

// A proposed role list replaces the active list. Same-size rotations must
// still change the approval, even when every other policy value is stable.
fn active_keys(role: Role, cache: &PersistenceDataCache, height: u32) -> Option<Vec<String>> {
    let nodes = RoleManagement::new()
        .get_designated_by_role_at(cache, role, height)
        .ok()?;
    nodes
        .iter()
        .map(|point| point.encode_point(true).ok().map(hex::encode))
        .collect()
}

/// For Oracle and state roots, estimate the service quorum after rotation.
/// This is a lower bound assuming every retained key participates. Membership
/// alone provides no evidence of liveness. Only the committee approves the tx.
fn service_handover(
    call: &Value,
    baseline: &[String],
    scheduled: bool,
    height: u32,
) -> Option<Value> {
    use std::collections::BTreeSet;

    let keys = call["arguments"][1].as_array()?;
    if !(1..=32).contains(&keys.len()) || baseline.len() > 32 {
        return None;
    }
    let before: BTreeSet<_> = baseline.iter().map(String::as_str).collect();
    let after = keys
        .iter()
        .map(Value::as_str)
        .collect::<Option<BTreeSet<_>>>()?;
    if before.len() != baseline.len() || after.len() != keys.len() {
        return None;
    }
    let retained = before.intersection(&after).count();
    let required = required_signatures(after.len());
    // The earliest including block is H+1. RoleManagement applies the new
    // designation starting at the block following the including block.
    let earliest = height.checked_add(2)?;
    Some(serde_json::json!({
        "baseline": if scheduled { "scheduled" } else { "active" },
        "baseline_nodes": before.len(),
        "baseline_required": required_signatures(before.len()),
        "proposed_nodes": after.len(),
        "proposed_required": required,
        "retained": retained,
        "minimum_new_signers": required.saturating_sub(retained),
        "earliest_height": earliest
    }))
}

/// Compare steady-state issuance at target intervals against the committed
/// baseline. These are estimates, rounded down to the smallest GAS unit.
/// A later setter in a batch may overwrite an earlier one. Do not infer
/// an effective rate for an ambiguous batch.
pub(super) fn issuance(
    calls: &[Value],
    cache: &PersistenceDataCache,
    settings: &ProtocolSettings,
    height: u32,
) -> Option<Value> {
    let mut rate = None;
    let mut time = None;
    for call in calls {
        match call["method"].as_str()? {
            "setGasPerBlock" if rate.is_none() => {
                rate = Some(call["arguments"][0].as_str()?.parse::<u64>().ok()?);
            }
            "setMillisecondsPerBlock" if time.is_none() => {
                time = Some(call["arguments"][0].as_str()?.parse::<u32>().ok()?);
            }
            "setGasPerBlock" | "setMillisecondsPerBlock" => return None,
            _ => {}
        }
    }
    if rate.is_none() && time.is_none() {
        return None;
    }
    let old_ms = block_interval(cache, settings, height)?;
    let new_ms = time.unwrap_or(old_ms);
    if new_ms == 0 {
        return None;
    }
    let neo = NeoToken::new();
    let old_gas = neo.get_gas_per_block_snapshot(cache, height).to_u64()?;
    // The previous block can already have scheduled a different amount for
    // H+1. Changing timing alone should not undo that pending adjustment.
    let scheduled = neo
        .get_gas_per_block_snapshot(cache, height.checked_add(1)?)
        .to_u64()?;
    let new_gas = rate.unwrap_or(scheduled);
    let daily =
        |amount: u64, ms: u32| (u128::from(amount) * 86_400_000 / u128::from(ms)).to_string();
    let direction = match (u128::from(new_gas) * u128::from(old_ms))
        .cmp(&(u128::from(old_gas) * u128::from(new_ms)))
    {
        std::cmp::Ordering::Less => "decrease",
        std::cmp::Ordering::Equal => "unchanged",
        std::cmp::Ordering::Greater => "increase",
    };
    Some(serde_json::json!({
        "target_ms":old_ms, "proposed_target_ms":new_ms,
        "gas_per_block":old_gas.to_string(), "proposed_gas_per_block":new_gas.to_string(),
        "scheduled_gas_per_block":(scheduled != old_gas).then(||scheduled.to_string()),
        "daily_datoshi":daily(old_gas,old_ms), "proposed_daily_datoshi":daily(new_gas,new_ms),
        "direction":direction
    }))
}

fn current(
    call: &Value,
    cache: &PersistenceDataCache,
    settings: &ProtocolSettings,
    height: u32,
    policy: &PolicyContract,
) -> Option<Value> {
    let method = call["method"].as_str()?;
    let active = |fork, at| PolicyContract::is_hardfork_enabled(settings, cache, fork, at);
    let value = match method {
        "setMillisecondsPerBlock" => i64::from(block_interval(cache, settings, height)?),
        "setFeePerByte" => policy.get_fee_per_byte_snapshot(cache).ok()?,
        "setAttributeFee" => {
            let kind =
                TransactionAttributeType::from_byte(call["arguments"][0].as_str()?.parse().ok()?)?;
            if kind == TransactionAttributeType::NotaryAssisted
                && !active(Hardfork::HfEchidna, height)
            {
                return None;
            }
            // Report the per-attribute unit fee, before any transaction-specific multiplier.
            let fee = policy.get_attribute_fee_snapshot(cache, kind).ok()?;
            if fee > i64::from(PolicyContract::MAX_ATTRIBUTE_FEE) {
                return None;
            }
            fee
        }
        // Before Echidna these two limits were supplied by protocol settings.
        "setMaxValidUntilBlockIncrement" => i64::from(if active(Hardfork::HfEchidna, height) {
            policy
                .get_max_valid_until_block_increment_snapshot(cache, settings)
                .ok()?
        } else {
            settings.max_valid_until_block_increment
        }),
        "setMaxTraceableBlocks" => i64::from(if active(Hardfork::HfEchidna, height) {
            PolicyContract::get_max_traceable_blocks_snapshot(cache)?
        } else {
            settings.max_traceable_blocks
        }),
        "setMaxNotValidBeforeDelta" if active(Hardfork::HfEchidna, height) => {
            i64::from(Notary::new().get_max_not_valid_before_delta(cache))
        }
        "setMinimumDeploymentFee" => ContractManagement::new()
            .get_minimum_deployment_fee_from_snapshot(cache)
            .ok()?,
        "setTemporaryStorageMaxTTL" if active(Hardfork::HfHuyao, height) => {
            let ttl = PolicyContract::get_temporary_storage_max_ttl_snapshot(cache)?;
            if ttl > PolicyContract::MAX_TEMPORARY_STORAGE_MAX_TTL {
                return None;
            }
            i64::try_from(ttl).ok()?
        }
        "setExecFeeFactor" | "setStoragePrice" => {
            let faun = active(Hardfork::HfFaun, height);
            let (pico, storage) = policy.get_fee_settings_snapshot(cache, faun)?;
            if method == "setStoragePrice" {
                i64::from(storage)
            } else if faun != active(Hardfork::HfFaun, height.checked_add(1)?) {
                // H and the simulated H+1 setter use different units.
                return None;
            } else if faun {
                // getExecFeeFactor truncates. The setter accepts the full pico value.
                pico
            } else {
                // Before Faun the snapshot helper scales the stored integer exactly.
                pico / FEE_FACTOR
            }
        }
        // A transaction committed at H may already have scheduled H+1.
        // Use the rate effective at H, as for designated membership.
        "setGasPerBlock" => NeoToken::new()
            .get_gas_per_block_snapshot(cache, height)
            .to_i64()?,
        "setRegisterPrice" => NeoToken::new()
            .get_register_price_snapshot(cache)
            .to_i64()?,
        "setPrice" => OracleContract::new().get_price(cache).to_i64()?,
        "blockAccount" | "unblockAccount" => {
            let account = UInt160::parse(call["arguments"][0].as_str()?).ok()?;
            return policy
                .is_blocked_snapshot(cache, &account)
                .ok()
                .map(Value::Bool);
        }
        _ => return None,
    };
    let zero_allowed = matches!(
        method,
        "setFeePerByte"
            | "setGasPerBlock"
            | "setAttributeFee"
            | "setMinimumDeploymentFee"
            | "setTemporaryStorageMaxTTL"
    );
    (value > 0 || (value == 0 && zero_allowed)).then(|| Value::String(value.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_execution::native::NativeContract;
    use neo_primitives::CallFlags;
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::{BinarySerializer, ExecutionEngineLimits, ScriptBuilder, StackValue};
    use num_bigint::BigInt;
    use serde_json::json;

    fn put(cache: &PersistenceDataCache, key: StorageKey, value: i64) {
        cache.add(
            key,
            StorageItem::from_bytes(BigInt::from(value).to_signed_bytes_le()),
        );
    }

    fn scalar(method: &str) -> Value {
        json!({"method":method,"arguments":["1"]})
    }

    #[test]
    fn native_settings_use_the_committed_echidna_height_and_each_attribute_type() {
        let settings = ProtocolSettings::mainnet();
        let h = settings.hardforks[&Hardfork::HfEchidna];
        let cache = PersistenceDataCache::new(false);
        put(&cache, StorageKey::create(PolicyContract::ID, 22), 1_024);
        put(&cache, StorageKey::create(PolicyContract::ID, 23), 60_000);
        put(&cache, StorageKey::create(Notary::new().id(), 10), 173);
        put(
            &cache,
            StorageKey::create(ContractManagement::ID, 20),
            i64::MAX,
        );
        for (kind, amount) in [(33, 5), (34, 10_000_000)] {
            put(
                &cache,
                StorageKey::create_with_byte(PolicyContract::ID, 20, kind),
                amount,
            );
        }
        let attribute = |kind| json!({"method":"setAttributeFee","arguments":[kind,"50"]});
        let mut calls = [
            scalar("setMaxValidUntilBlockIncrement"),
            scalar("setMaxTraceableBlocks"),
            scalar("setMaxNotValidBeforeDelta"),
            scalar("setMinimumDeploymentFee"),
            attribute("1"),
            attribute("33"),
            attribute("34"),
        ];
        // Even if newer rows exist, H-1 uses the protocol settings. The
        // notary and its attribute did not yet have comparable values.
        annotate(&mut calls, &cache, &settings, h - 1);
        assert_eq!(
            calls[0]["current"],
            settings.max_valid_until_block_increment.to_string()
        );
        assert_eq!(
            calls[1]["current"],
            settings.max_traceable_blocks.to_string()
        );
        assert_eq!(calls[2].get("current"), Some(&Value::Null));
        assert_eq!(calls[3]["current"], i64::MAX.to_string());
        assert_eq!(calls[4]["current"], "0");
        assert_eq!(calls[5]["current"], "5");
        assert_eq!(calls[6].get("current"), Some(&Value::Null));
        for height in [h, h + 1] {
            annotate(&mut calls, &cache, &settings, height);
            assert_eq!(calls[0]["current"], "1024");
            assert_eq!(calls[1]["current"], "60000");
            assert_eq!(calls[2]["current"], "173");
            assert_eq!(calls[3]["current"], i64::MAX.to_string());
            assert_eq!(calls[4]["current"], "0");
            assert_eq!(calls[5]["current"], "5");
            assert_eq!(calls[6]["current"], "10000000");
            assert!(issuance(&calls, &cache, &settings, height).is_none());
        }
    }

    #[test]
    fn temporary_storage_ttl_observes_huyao_and_preserves_zero() {
        let settings = ProtocolSettings::mainnet();
        let h = settings.hardforks[&Hardfork::HfHuyao];
        for ttl in [0, 31_536_000_000] {
            let cache = PersistenceDataCache::new(false);
            put(&cache, StorageKey::create(PolicyContract::ID, 24), ttl);
            let mut calls = [scalar("setTemporaryStorageMaxTTL")];
            annotate(&mut calls, &cache, &settings, h - 1);
            assert_eq!(calls[0].get("current"), Some(&Value::Null));
            annotate(&mut calls, &cache, &settings, h);
            assert_eq!(calls[0]["current"], ttl.to_string());
            // After activation the schedule must come from Policy storage.
            annotate(&mut calls, &cache, &settings, h + 1);
            assert_eq!(calls[0].get("current"), Some(&Value::Null));
            put(
                &cache,
                StorageKey::from_prefix_and_suffix(
                    PolicyContract::ID,
                    PolicyContract::PREFIX_HARDFORK,
                    Hardfork::HfHuyao.raw_name().as_bytes(),
                ),
                i64::from(h),
            );
            annotate(&mut calls, &cache, &settings, h + 1);
            assert_eq!(calls[0]["current"], ttl.to_string());
        }
    }

    #[test]
    fn zero_deployment_fee_and_unreadable_settings_are_distinct() {
        let cache = PersistenceDataCache::new(false);
        let settings = ProtocolSettings::mainnet();
        let h = settings.hardforks[&Hardfork::HfHuyao];
        let key = StorageKey::create(ContractManagement::ID, 20);
        put(&cache, key.clone(), 0);
        put(&cache, StorageKey::create(PolicyContract::ID, 22), -1);
        let mut calls = [
            scalar("setMinimumDeploymentFee"),
            scalar("setMaxValidUntilBlockIncrement"),
            scalar("setMaxTraceableBlocks"),
            scalar("setTemporaryStorageMaxTTL"),
        ];
        annotate(&mut calls, &cache, &settings, h);
        assert_eq!(calls[0]["current"], "0");
        cache.update(
            key,
            StorageItem::from_bytes(BigInt::from(u64::MAX).to_signed_bytes_le()),
        );
        annotate(&mut calls, &cache, &settings, h);
        assert!(calls.iter().all(|c| c.get("current") == Some(&Value::Null)));
    }

    #[test]
    fn repeated_calls_compare_to_the_same_unmodified_tip() {
        let settings = ProtocolSettings::mainnet();
        let cache = PersistenceDataCache::new(false);
        let policy = PolicyContract::new();
        let mut script = ScriptBuilder::new();
        for proposed in [100, 200] {
            script.emit_push_int(proposed).emit_push_int(1).emit_pack();
            crate::rpc_helpers::emit_contract_invocation(
                &mut script,
                &policy.hash(),
                "setFeePerByte",
                CallFlags::ALL,
            )
            .unwrap();
        }
        put(&cache, StorageKey::create(PolicyContract::ID, 10), 0);
        let mut calls = super::super::calls::review(&script.to_array()).unwrap();
        annotate(&mut calls, &cache, &settings, 1);
        assert_eq!(calls[0]["arguments"], json!(["100"]));
        assert_eq!(calls[1]["arguments"], json!(["200"]));
        assert!(calls.iter().all(|call| call["current"] == "0"));
        assert_eq!(policy.get_fee_per_byte_snapshot(&cache).unwrap(), 0);
    }

    #[test]
    fn integer_comparisons_keep_exact_units_and_exclude_scheduled_gas() {
        let settings = ProtocolSettings::mainnet();
        let cache = PersistenceDataCache::new(false);
        let h = settings.hardforks[&Hardfork::HfEchidna];
        put(&cache, StorageKey::create(PolicyContract::ID, 21), 3000);
        put(
            &cache,
            StorageKey::create(PolicyContract::ID, PolicyContract::PREFIX_STORAGE_PRICE),
            20_000,
        );
        put(
            &cache,
            StorageKey::create(NeoToken::ID, 13),
            9_007_199_254_740_993,
        );
        put(
            &cache,
            StorageKey::create(OracleContract::new().id(), 5),
            i64::MAX,
        );
        for (index, amount) in [(h - 1, 33), (h, 22), (h + 1, 11)] {
            put(
                &cache,
                StorageKey::create_with_bytes(NeoToken::ID, 29, &index.to_be_bytes()),
                amount,
            );
        }
        let mut calls = [
            scalar("setMillisecondsPerBlock"),
            scalar("setGasPerBlock"),
            scalar("setStoragePrice"),
            scalar("setRegisterPrice"),
            scalar("setPrice"),
        ];
        annotate(&mut calls, &cache, &settings, h - 1);
        assert_eq!(
            calls[0]["current"],
            settings.milliseconds_per_block.to_string()
        );
        assert_eq!(calls[1]["current"], "33");
        annotate(&mut calls, &cache, &settings, h);
        assert_eq!(calls[0]["current"], "3000");
        assert_eq!(calls[1]["current"], "22");
        assert_eq!(calls[2]["current"], "20000");
        assert_eq!(calls[3]["current"], "9007199254740993");
        assert_eq!(calls[4]["current"], i64::MAX.to_string());
        annotate(&mut calls, &cache, &settings, h + 1);
        assert_eq!(calls[1]["current"], "11");
    }

    #[test]
    fn council_issuance_uses_one_tip_and_only_combines_unique_changes() {
        let mut settings = ProtocolSettings::mainnet();
        settings.milliseconds_per_block = 15000;
        let h = settings.hardforks[&Hardfork::HfEchidna];
        let cache = PersistenceDataCache::new(false);
        put(&cache, StorageKey::create(PolicyContract::ID, 21), 3000);
        for (index, value) in [(0u32, 500_000_000), (h + 1, 400_000_000)] {
            put(
                &cache,
                StorageKey::create_with_bytes(NeoToken::ID, 29, &index.to_be_bytes()),
                value,
            );
        }
        let rate = json!({"method":"setGasPerBlock","arguments":["100000000"]});
        let interval = json!({"method":"setMillisecondsPerBlock","arguments":["3000"]});
        let estimate = |calls: &[Value], at| issuance(calls, &cache, &settings, at);
        let before = estimate(std::slice::from_ref(&rate), h - 1).unwrap();
        assert_eq!(before["target_ms"], 15000);
        assert_eq!(before["daily_datoshi"], "2880000000000");
        assert_eq!(before["proposed_daily_datoshi"], "576000000000");
        assert_eq!(before["direction"], "decrease");
        assert!(before["scheduled_gas_per_block"].is_null());
        let joint = estimate(&[rate.clone(), interval.clone()], h - 1).unwrap();
        assert_eq!(joint["direction"], "unchanged");
        assert_eq!(joint["proposed_daily_datoshi"], joint["daily_datoshi"]);
        let at = estimate(std::slice::from_ref(&interval), h).unwrap();
        assert_eq!(at["target_ms"], 3000);
        assert_eq!(at["gas_per_block"], "500000000");
        assert_eq!(at["scheduled_gas_per_block"], "400000000");
        assert_eq!(at["proposed_gas_per_block"], "400000000");
        assert_eq!(at["direction"], "decrease");
        let after = estimate(std::slice::from_ref(&rate), h + 1).unwrap();
        assert!(after["scheduled_gas_per_block"].is_null());
        assert_eq!(after["gas_per_block"], "400000000");
        assert!(estimate(&[rate.clone(), rate], h).is_none());
        assert!(estimate(&[interval.clone(), interval], h).is_none());
        assert!(estimate(&[scalar("blockAccount")], h).is_none());
        let zero = json!({"method":"setMillisecondsPerBlock","arguments":["0"]});
        assert!(estimate(&[zero], h).is_none());
        assert!(estimate(&[scalar("setGasPerBlock")], u32::MAX).is_none());
    }

    #[test]
    fn exec_fee_does_not_compare_across_faun_or_truncate_pico_units() {
        let settings = ProtocolSettings::mainnet();
        let basilisk = settings.hardforks[&Hardfork::HfBasilisk];
        let faun = settings.hardforks[&Hardfork::HfFaun];
        for (h, stored, expected) in [
            (basilisk - 1, 30, Some("30")),
            (basilisk, 30, Some("30")),
            (basilisk + 1, 30, Some("30")),
            (faun - 2, 30, Some("30")),
            (faun - 1, 30, None),
            (faun, 30 * FEE_FACTOR, Some("300000")),
            (faun + 1, 12_345, Some("12345")),
            (faun + 2, 1, Some("1")),
            (faun + 3, 10_000_000_000, Some("10000000000")),
        ] {
            let cache = PersistenceDataCache::new(false);
            put(
                &cache,
                StorageKey::create(PolicyContract::ID, PolicyContract::PREFIX_EXEC_FEE_FACTOR),
                stored,
            );
            let mut calls = [scalar("setExecFeeFactor")];
            annotate(&mut calls, &cache, &settings, h);
            assert_eq!(calls[0].get("current"), Some(&json!(expected)), "H={h}");
        }
    }

    #[test]
    fn huyao_switches_to_persisted_activation_heights_after_the_fork() {
        let cache = PersistenceDataCache::new(false);
        let mut settings = ProtocolSettings::mainnet();
        let huyao = settings.hardforks[&Hardfork::HfHuyao];
        let faun = settings.hardforks[&Hardfork::HfFaun];
        let mut calls = [scalar("setExecFeeFactor")];
        annotate(&mut calls, &cache, &settings, huyao - 1);
        assert_eq!(calls[0]["current"], "300000");
        put(
            &cache,
            StorageKey::from_prefix_and_suffix(
                PolicyContract::ID,
                PolicyContract::PREFIX_HARDFORK,
                Hardfork::HfFaun.raw_name().as_bytes(),
            ),
            i64::from(faun),
        );
        annotate(&mut calls, &cache, &settings, huyao);
        assert_eq!(calls[0]["current"], "300000");
        // A changed local schedule must not override the persisted table.
        settings.hardforks.remove(&Hardfork::HfFaun);
        annotate(&mut calls, &cache, &settings, huyao + 1);
        assert_eq!(calls[0]["current"], "300000");
    }

    #[test]
    fn handover_uses_the_scheduled_roster_and_preserves_same_size_rotations() {
        let settings = ProtocolSettings::mainnet();
        let cache = PersistenceDataCache::new(false);
        let blocked = UInt160::from_bytes(&[7; 20]).unwrap();
        cache.add(
            StorageKey::create_with_uint160(
                PolicyContract::ID,
                PolicyContract::PREFIX_BLOCKED_ACCOUNT,
                &blocked,
            ),
            StorageItem::from_bytes(Vec::new()),
        );
        for (h, count, offset) in [(10u32, 1, 0), (11, 2, 0), (12, 2, 1)] {
            let keys = settings
                .standby_committee
                .iter()
                .skip(offset)
                .take(count)
                .map(|key| StackValue::ByteString(key.as_bytes().to_vec()))
                .collect();
            let encoded = BinarySerializer::serialize_stack_value(
                &StackValue::Array(keys),
                &ExecutionEngineLimits::default(),
            )
            .unwrap();
            cache.add(
                StorageKey::create_with_bytes(
                    RoleManagement::new().id(),
                    Role::Oracle as u8,
                    &h.to_be_bytes(),
                ),
                StorageItem::from_bytes(encoded),
            );
        }
        let proposed: Vec<_> = settings
            .standby_committee
            .iter()
            .take(4)
            .map(|key| hex::encode(key.encode_point(true).unwrap()))
            .collect();
        let mut calls = [
            json!({"method":"blockAccount","arguments":[UInt160::zero().to_string()]}),
            json!({"method":"unblockAccount","arguments":[blocked.to_string()]}),
            json!({"method":"designateAsRole","arguments":["8",proposed]}),
        ];
        for (h, count, offset) in [(9, 0, 0), (10, 1, 0), (11, 2, 0), (12, 2, 1)] {
            annotate(&mut calls, &cache, &settings, h);
            assert_eq!(calls[0]["current"], false);
            assert_eq!(calls[1]["current"], true);
            assert_eq!(calls[2]["current"], count);
            let keys = calls[2]["active_keys"].as_array().unwrap();
            assert_eq!(keys.len(), count);
            for (key, point) in keys
                .iter()
                .zip(settings.standby_committee.iter().skip(offset))
            {
                assert_eq!(*key, hex::encode(point.encode_point(true).unwrap()));
            }
            let scheduled = &calls[2]["scheduled_keys"];
            match h {
                9 | 10 => assert_eq!(scheduled.as_array().unwrap().len(), count + 1),
                11 => {
                    assert_eq!(scheduled.as_array().unwrap().len(), count);
                    assert_eq!(scheduled[0], keys[1]);
                    assert_ne!(scheduled[1], keys[1]);
                }
                _ => assert!(scheduled.is_null()),
            }
            let baseline = match h {
                9 => 1,
                10 => 2,
                _ => count,
            };
            assert_eq!(
                calls[2]["handover"],
                json!({
                    "baseline":if h < 12 { "scheduled" } else { "active" },
                    "baseline_nodes":baseline,"baseline_required":baseline,
                    "proposed_nodes":4,"proposed_required":3,"retained":baseline,
                    "minimum_new_signers":3 - baseline,"earliest_height":h + 2
                })
            );
        }
        // H11 has [a,b], H12 is already scheduled for [b,c]. Proposing
        // [a,b] for H13 looks unchanged against H11, but requires a new voter.
        calls[2]["arguments"][1] = json!(&proposed[..2]);
        annotate(&mut calls, &cache, &settings, 11);
        assert_eq!(
            calls[2]["handover"],
            json!({
                "baseline":"scheduled", "baseline_nodes":2, "baseline_required":2,
                "proposed_nodes":2, "proposed_required":2, "retained":1,
                "minimum_new_signers":1, "earliest_height":13
            })
        );
    }

    #[test]
    fn handover_keeps_service_thresholds_separate_from_committee_approval() {
        let settings = ProtocolSettings::mainnet();
        let cache = PersistenceDataCache::new(false);
        let targets: Vec<_> = settings
            .standby_committee
            .iter()
            .take(7)
            .map(|key| hex::encode(key.encode_point(true).unwrap()))
            .collect();
        for (n, required) in [(1, 1), (3, 3), (4, 3), (5, 4), (7, 5)] {
            for role in ["4", "8", "16", "32"] {
                let mut calls =
                    [json!({"method":"designateAsRole","arguments":[role,&targets[..n]]})];
                annotate(&mut calls, &cache, &settings, 1);
                if matches!(role, "4" | "8") {
                    assert_eq!(
                        calls[0]["handover"],
                        json!({
                            "baseline":"active", "baseline_nodes":0, "baseline_required":0,
                            "proposed_nodes":n, "proposed_required":required, "retained":0,
                            "minimum_new_signers":required, "earliest_height":3
                        })
                    );
                    annotate(&mut calls, &cache, &settings, u32::MAX - 1);
                    assert!(calls[0]["handover"].is_null());
                } else {
                    assert!(calls[0].get("handover").is_none());
                }
            }
        }
    }

    #[test]
    fn invalid_evidence_is_explicitly_unknown_and_does_not_abort_other_reads() {
        let cache = PersistenceDataCache::new(false);
        let settings = ProtocolSettings::mainnet();
        put(&cache, StorageKey::create(PolicyContract::ID, 10), -1);
        put(&cache, StorageKey::create(PolicyContract::ID, 21), 0);
        put(&cache, StorageKey::create(NeoToken::ID, 13), -1);
        cache.add(
            StorageKey::create(PolicyContract::ID, PolicyContract::PREFIX_EXEC_FEE_FACTOR),
            StorageItem::from_bytes(BigInt::from(u64::MAX).to_signed_bytes_le()),
        );
        put(
            &cache,
            StorageKey::create_with_bytes(
                RoleManagement::new().id(),
                Role::Oracle as u8,
                &0u32.to_be_bytes(),
            ),
            1,
        );
        let mut calls = [
            scalar("setFeePerByte"),
            scalar("setMillisecondsPerBlock"),
            scalar("setRegisterPrice"),
            scalar("setExecFeeFactor"),
            json!({"method":"designateAsRole","arguments":["8",[]]}),
            scalar("setPrice"),
        ];
        annotate(
            &mut calls,
            &cache,
            &settings,
            settings.hardforks[&Hardfork::HfEchidna],
        );
        for call in &calls[..5] {
            assert_eq!(call.get("current"), Some(&Value::Null));
        }
        assert_eq!(calls[5]["current"], "50000000");
    }
}
