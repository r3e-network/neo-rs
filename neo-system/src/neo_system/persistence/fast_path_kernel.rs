//! Shared pure state-transition helpers for fast-path persistence modules
//! (`empty_fast_path`, `simple_tx_fast_path`, and `hybrid_fast_op`).
//!
//! Centralizes hardfork lookup tables, GAS transfer witness authorization,
//! plain-account balance transition arithmetic, and `Transfer` notification
//! construction so all fast paths enforce identical Neo C# `v3.11.3` invariants
//! from a single source of truth.

use super::{hardfork_activation_height_precomputed, is_hardfork_enabled_precomputed};
use neo_execution::PolicyContract;
use neo_primitives::{UInt160, Verifiable, WitnessScope};
use neo_protocol::payloads::{Transaction, TransactionAttribute};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{NotifyEventArgs, StackItem};
use std::sync::Arc;

/// Precomputed config + Policy hardfork activation height tables shared across
/// fast-path persistence paths.
#[derive(Clone, Copy, Debug)]
pub(super) struct HardforkTables {
    pub(super) config: [Option<u32>; Hardfork::COUNT],
    pub(super) policy: [Option<u32>; Hardfork::COUNT],
    pub(super) last_config_managed: Option<u32>,
}

impl HardforkTables {
    /// Reads config and Policy hardfork activation heights once for a block or batch.
    pub(super) fn load(settings: &ProtocolSettings, snapshot: &PersistenceDataCache) -> Self {
        let mut config = [None; Hardfork::COUNT];
        for hf in Hardfork::ALL {
            config[usize::from(hf.index())] = settings.hardforks.get(&hf).copied();
        }
        let last_config_managed = config[usize::from(Hardfork::LAST_CONFIG_MANAGED.index())];
        let mut policy = [None; Hardfork::COUNT];
        for (hardfork, height) in PolicyContract::all_hardfork_heights(snapshot) {
            policy[usize::from(hardfork.index())] = Some(height);
        }
        Self {
            config,
            policy,
            last_config_managed,
        }
    }

    #[inline]
    pub(super) fn activation_height(&self, hardfork: Hardfork, index: u32) -> Option<u32> {
        hardfork_activation_height_precomputed(
            &self.config,
            &self.policy,
            self.last_config_managed,
            hardfork,
            index,
        )
    }

    #[inline]
    pub(super) fn is_active(&self, hardfork: Hardfork, index: u32) -> bool {
        is_hardfork_enabled_precomputed(
            &self.config,
            &self.policy,
            self.last_config_managed,
            hardfork,
            index,
        )
    }

    /// Collects sorted, deduplicated effective activation heights across config
    /// and Policy tables (used to invalidate cached fast-path state at boundaries).
    pub(super) fn collect_activation_heights(&self) -> Vec<u32> {
        let mut heights = Vec::with_capacity(Hardfork::COUNT);
        for hf in Hardfork::ALL {
            for candidate in [
                self.config[usize::from(hf.index())],
                self.policy[usize::from(hf.index())],
            ]
            .into_iter()
            .flatten()
            {
                if candidate > 0 && self.activation_height(hf, candidate) == Some(candidate) {
                    heights.push(candidate);
                }
            }
        }
        heights.sort_unstable();
        heights.dedup();
        heights
    }
}

/// Checks whether `from`'s witness authorizes a direct top-level `GasToken.transfer`.
///
/// Returns:
/// - `Some(true)` when the fast path may proceed without running `ApplicationEngine`;
/// - `Some(false)` when authorization is guaranteed to fail;
/// - `None` when the transaction must fall back to canonical VM execution
///   (`OracleResponse`, `WitnessRules`, or `CustomGroups` on `from`).
#[inline]
pub(super) fn is_gas_transfer_witness_authorized(
    tx: &Transaction,
    from: &UInt160,
    gas_hash: &UInt160,
) -> Option<bool> {
    if tx
        .attributes()
        .iter()
        .any(|attr| matches!(attr, TransactionAttribute::OracleResponse(_)))
    {
        return None;
    }
    let mut from_signer = None;
    for signer in tx.signers() {
        if signer.scopes().contains(WitnessScope::WITNESS_RULES) {
            return None;
        }
        if from_signer.is_none() && signer.account == *from {
            from_signer = Some(signer);
        }
    }
    let Some(signer) = from_signer else {
        return Some(false);
    };
    let scopes = signer.scopes();
    if scopes == WitnessScope::GLOBAL
        || scopes.contains(WitnessScope::CALLED_BY_ENTRY)
        || (scopes.contains(WitnessScope::CUSTOM_CONTRACTS)
            && signer.allowed_contracts.contains(gas_hash))
    {
        return Some(true);
    }
    if scopes.contains(WitnessScope::CUSTOM_GROUPS) {
        return None;
    }
    Some(false)
}

/// Builds a canonical NEP-17 `Transfer(from, to, amount)` notification for `GasToken`.
pub(super) fn make_gas_transfer_notification(
    container: Option<&Arc<dyn Verifiable>>,
    gas_hash: UInt160,
    from: Option<&UInt160>,
    to: Option<&UInt160>,
    amount: i128,
) -> Option<NotifyEventArgs> {
    let amount_i64 = i64::try_from(amount).ok()?;
    let from_item = from.map_or_else(StackItem::null, |addr| {
        StackItem::from_byte_string(addr.as_byte_slice().as_slice())
    });
    let to_item = to.map_or_else(StackItem::null, |addr| {
        StackItem::from_byte_string(addr.as_byte_slice().as_slice())
    });
    Some(NotifyEventArgs::new_with_optional_container(
        container.cloned(),
        gas_hash,
        "Transfer".to_string(),
        vec![from_item, to_item, StackItem::from_i64(amount_i64)],
    ))
}

/// Computes post-transfer balances for a plain `GasToken.transfer(from, to, amount, null)`.
///
/// Mirrors C# `FungibleToken.Transfer`:
/// - Rejects negative amounts or insufficient `from_balance`.
/// - For self-transfers (`from == to`), still verifies `from_balance.checked_add(amount)`
///   and returns `Ok((from_balance, None))` (no recipient slot update).
/// - For distinct accounts, returns `(from_balance - amount, Some(to_balance + amount))`.
#[inline]
pub(super) fn compute_plain_gas_transfer_balances(
    from: &UInt160,
    to: &UInt160,
    from_balance: i128,
    to_balance: i128,
    amount: i128,
) -> Option<(i128, Option<i128>)> {
    if amount < 0 || from_balance < amount {
        return None;
    }
    if amount == 0 {
        return Some((from_balance, None));
    }
    if from == to {
        from_balance.checked_add(amount)?;
        return Some((from_balance, None));
    }
    let new_from = from_balance - amount;
    let new_to = to_balance.checked_add(amount)?;
    Some((new_from, Some(new_to)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_gas_transfer_balances_match_fungible_token_semantics() {
        let a = UInt160::from_bytes(&[1u8; 20]).unwrap();
        let b = UInt160::from_bytes(&[2u8; 20]).unwrap();

        assert_eq!(
            compute_plain_gas_transfer_balances(&a, &b, 100, 20, 30),
            Some((70, Some(50)))
        );
        assert_eq!(
            compute_plain_gas_transfer_balances(&a, &b, 100, 20, 0),
            Some((100, None))
        );
        assert_eq!(
            compute_plain_gas_transfer_balances(&a, &a, 100, 100, 40),
            Some((100, None))
        );
        // Self-transfer overflow check matches C# FungibleToken.Transfer.
        assert_eq!(
            compute_plain_gas_transfer_balances(&a, &a, i128::MAX - 5, i128::MAX - 5, 10),
            None
        );
        assert_eq!(
            compute_plain_gas_transfer_balances(&a, &b, 10, 20, 11),
            None
        );
        assert_eq!(
            compute_plain_gas_transfer_balances(&a, &b, 10, 20, -1),
            None
        );
    }
}
