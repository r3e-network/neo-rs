//! Section 6 untrusted cutoff token holder hints codec and zero-trust NeoVM verifier.
//!
//! Security boundary: Section 6 NEVER carries token amounts. Every hint is an
//! untrusted `(standard, asset, account[, token_id])` tuple that the importer
//! verifies directly in NeoVM (`balanceOf` / `ownerOf`) against the
//! cryptographically authenticated `cutoff_state_root` snapshot. Any fake,
//! zero, negative, or faulted hint is discarded.

use crate::sync::ncsp::format::{
    V3_HINT_STANDARD_NEP11_DIVISIBLE, V3_HINT_STANDARD_NEP11_INDIVISIBLE, V3_HINT_STANDARD_NEP17,
};
use crate::sync::progress::{Phase, SyncProgress};
use anyhow::{Result, bail};
use neo_execution::native::contract_management::ContractManagement;
use neo_execution::native::{GasToken, NeoToken, PolicyContract};
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_primitives::constants::MAX_STORAGE_KEY_SIZE;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Block, Header};
use neo_protocol::witness::Witness;
use neo_rpc_server::tokens_tracker::trackers::tracker_base::ContractCall;
use neo_rpc_server::tokens_tracker::{
    Nep11BalanceKey, Nep11Tracker, Nep17Tracker, TokensTrackerService, TrackerBase,
};
use neo_storage::persistence::{PersistenceDataCache, SeekDirection, StoreCache, store::Store};
use neo_system::NeoSystem;
use neo_vm::{StackItem, VmState};
use num_bigint::{BigInt, Sign};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tracing::{info, warn};

const NEP17_BALANCE_OF_GAS: i64 = 17_000_000;
const NEP11_BALANCE_OF_GAS: i64 = 34_000_000;
const VERIFY_BATCH_SIZE: usize = 16;

/// Token standard hint tag stored in Section 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum TokenHintStandard {
    Nep17,
    Nep11Indivisible,
    Nep11Divisible,
}

impl TokenHintStandard {
    fn to_byte(self) -> u8 {
        match self {
            Self::Nep17 => V3_HINT_STANDARD_NEP17,
            Self::Nep11Indivisible => V3_HINT_STANDARD_NEP11_INDIVISIBLE,
            Self::Nep11Divisible => V3_HINT_STANDARD_NEP11_DIVISIBLE,
        }
    }

    fn from_byte(tag: u8) -> Result<Self> {
        match tag {
            V3_HINT_STANDARD_NEP17 => Ok(Self::Nep17),
            V3_HINT_STANDARD_NEP11_INDIVISIBLE => Ok(Self::Nep11Indivisible),
            V3_HINT_STANDARD_NEP11_DIVISIBLE => Ok(Self::Nep11Divisible),
            other => bail!("NCSP v3 Section 6 unknown token hint standard tag {other}"),
        }
    }
}

/// Untrusted cutoff holder hint (carries NO balance amount).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct TokenHolderHint {
    pub(crate) standard: TokenHintStandard,
    pub(crate) asset: UInt160,
    pub(crate) account: UInt160,
    pub(crate) token_id: Vec<u8>,
}

/// Summary of zero-trust NeoVM verification of Section 6 hints at `cutoff_height`.
#[derive(Debug, Clone, Default)]
pub(crate) struct VerifiedTokenHintsReport {
    pub(crate) nep17_verified: usize,
    pub(crate) nep11_verified: usize,
    pub(crate) discarded_zero_or_invalid: usize,
    pub(crate) nep17_supply_exact_matches: usize,
}

pub(crate) fn encode_token_hints(hints: &[TokenHolderHint]) -> Result<Vec<u8>> {
    let mut bw = BinaryWriter::with_capacity(4 + hints.len().saturating_mul(44));
    bw.write_u32(
        u32::try_from(hints.len())
            .map_err(|_| anyhow::anyhow!("NCSP v3 Section 6 frame exceeds u32 hint count"))?,
    )?;
    for hint in hints {
        if hint.standard == TokenHintStandard::Nep17 && !hint.token_id.is_empty() {
            bail!("NCSP v3 NEP-17 hint must not carry a token_id");
        }
        if hint.token_id.len() > MAX_STORAGE_KEY_SIZE {
            bail!("NCSP v3 NEP-11 hint token_id exceeds {MAX_STORAGE_KEY_SIZE} bytes");
        }
        bw.write_byte(hint.standard.to_byte())?;
        bw.write_bytes(hint.asset.as_byte_slice())?;
        bw.write_bytes(hint.account.as_byte_slice())?;
        bw.write_byte(hint.token_id.len() as u8)?;
        if !hint.token_id.is_empty() {
            bw.write_bytes(&hint.token_id)?;
        }
    }
    Ok(bw.into_bytes())
}

pub(crate) fn decode_token_hints(raw: &[u8]) -> Result<Vec<TokenHolderHint>> {
    let mut r = MemoryReader::new(raw);
    let count = r.read_u32()? as usize;
    let mut hints = Vec::with_capacity(count.min(65_536));
    for _ in 0..count {
        let standard = TokenHintStandard::from_byte(r.read_u8()?)?;
        let asset_bytes = r.read_bytes(UInt160::LENGTH)?;
        let account_bytes = r.read_bytes(UInt160::LENGTH)?;
        let token_len = usize::from(r.read_u8()?);
        if token_len > MAX_STORAGE_KEY_SIZE {
            bail!("NCSP v3 Section 6 token_id length {token_len} exceeds {MAX_STORAGE_KEY_SIZE}");
        }
        if standard == TokenHintStandard::Nep17 && token_len != 0 {
            bail!("NCSP v3 Section 6 NEP-17 hint carries non-empty token_id");
        }
        let token_id = if token_len == 0 {
            Vec::new()
        } else {
            r.read_bytes(token_len)?
        };
        let asset = UInt160::from_bytes(&asset_bytes)
            .map_err(|e| anyhow::anyhow!("NCSP v3 hint asset: {e}"))?;
        let account = UInt160::from_bytes(&account_bytes)
            .map_err(|e| anyhow::anyhow!("NCSP v3 hint account: {e}"))?;
        hints.push(TokenHolderHint {
            standard,
            asset,
            account,
            token_id,
        });
    }
    if r.position() != raw.len() {
        bail!("trailing bytes in NCSP v3 Section 6 token hints frame");
    }
    Ok(hints)
}

/// Extracts deduplicated, sorted non-native NEP-17 and NEP-11 holder hints
/// from a `TokensTracker` store (stripping all amounts so the importer must
/// cryptographically prove every balance against the cutoff state root).
pub(crate) fn collect_token_holder_hints_from_tracker(
    tracker_store: &dyn Store,
    cutoff_chain_cache: &StoreCache,
) -> Result<Vec<TokenHolderHint>> {
    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let mut hints: BTreeSet<TokenHolderHint> = BTreeSet::new();
    let snap = tracker_store
        .try_snapshot()
        .map_err(|e| anyhow::anyhow!("open tracker snapshot for NCSP v3 hints: {e}"))?;

    // 1. Non-native NEP-17 balances (`0xe8 || account(20) || asset(20)`).
    let nep17_prefix = [Nep17Tracker::rpc_prefixes().0];
    let mut cursor: Option<Vec<u8>> = None;
    loop {
        let page = snap.seek_limited_bytes(
            Some(&nep17_prefix),
            cursor.as_deref(),
            SeekDirection::Forward,
            256,
        );
        let full = page.len() == 256;
        if full {
            cursor = page.last().map(|(k, _)| k.clone());
        }
        for (key, _) in page {
            if key.len() != 1 + UInt160::LENGTH * 2 {
                continue;
            }
            let Ok(account) = UInt160::from_bytes(&key[1..1 + UInt160::LENGTH]) else {
                continue;
            };
            let Ok(asset) = UInt160::from_bytes(&key[1 + UInt160::LENGTH..]) else {
                continue;
            };
            if asset == gas_hash || asset == neo_hash {
                continue;
            }
            hints.insert(TokenHolderHint {
                standard: TokenHintStandard::Nep17,
                asset,
                account,
                token_id: Vec::new(),
            });
        }
        if !full {
            break;
        }
    }

    // 2. Non-native NEP-11 balances (`0xf8 || account(20) || asset(20) || var_bytes(token_id)`).
    let nep11_prefix = [Nep11Tracker::rpc_prefixes().0];
    let mut cursor: Option<Vec<u8>> = None;
    let mut divisibility_cache: BTreeMap<UInt160, bool> = BTreeMap::new();
    let cutoff_data = cutoff_chain_cache.data_cache();
    loop {
        let page = snap.seek_limited_bytes(
            Some(&nep11_prefix),
            cursor.as_deref(),
            SeekDirection::Forward,
            256,
        );
        let full = page.len() == 256;
        if full {
            cursor = page.last().map(|(k, _)| k.clone());
        }
        for (key, _) in page {
            if key.len() <= 1 + UInt160::LENGTH * 2 {
                continue;
            }
            let mut reader = MemoryReader::new(&key[1..]);
            let Ok(parsed) = <Nep11BalanceKey as Serializable>::deserialize(&mut reader) else {
                continue;
            };
            if parsed.token.len() > MAX_STORAGE_KEY_SIZE {
                continue;
            }
            let divisible = *divisibility_cache
                .entry(parsed.asset_script_hash)
                .or_insert_with(|| {
                    ContractManagement::get_contract_from_snapshot(
                        cutoff_data,
                        &parsed.asset_script_hash,
                    )
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.manifest.abi.get_method_ref("balanceOf", 2).is_some())
                });
            hints.insert(TokenHolderHint {
                standard: if divisible {
                    TokenHintStandard::Nep11Divisible
                } else {
                    TokenHintStandard::Nep11Indivisible
                },
                asset: parsed.asset_script_hash,
                account: parsed.user_script_hash,
                token_id: parsed.token,
            });
        }
        if !full {
            break;
        }
    }

    Ok(hints.into_iter().collect())
}

fn build_cutoff_query_block(
    cutoff_header: &Header,
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
) -> Block {
    let interval = PolicyContract::rpc_milliseconds_per_block_cache(snapshot, settings)
        .unwrap_or(settings.milliseconds_per_block);
    let header = Header::from_parts(
        0,
        cutoff_header.hash(),
        UInt256::zero(),
        cutoff_header
            .timestamp()
            .saturating_add(u64::from(interval)),
        0,
        cutoff_header.index().saturating_add(1),
        0,
        *cutoff_header.next_consensus(),
        Witness::new(),
        None,
    );
    Block {
        header,
        transactions: Vec::new(),
    }
}

fn verify_nep17_asset_hints(
    snapshot: &PersistenceDataCache,
    query_block: &Block,
    settings: &ProtocolSettings,
    asset: UInt160,
    accounts: &[UInt160],
) -> (Vec<(UInt160, UInt160, BigInt)>, usize, bool) {
    let Some(contract) = ContractManagement::get_contract_from_snapshot(snapshot, &asset)
        .ok()
        .flatten()
    else {
        return (Vec::new(), accounts.len(), false);
    };
    if !contract.manifest.supports_standard("NEP-17")
        || PolicyContract::new()
            .is_blocked_snapshot(snapshot, &asset)
            .unwrap_or(true)
    {
        return (Vec::new(), accounts.len(), false);
    }

    let mut verified = Vec::new();
    let mut discarded = 0usize;
    let mut verified_sum = BigInt::from(0u8);

    for chunk in accounts.chunks(VERIFY_BATCH_SIZE) {
        let calls: Vec<ContractCall<'_>> = chunk
            .iter()
            .map(|account| ContractCall {
                method: "balanceOf",
                args: vec![account.to_bytes()],
            })
            .collect();
        let batch_gas = NEP17_BALANCE_OF_GAS.saturating_mul(chunk.len() as i64);
        let batch_ok = TrackerBase::call_script(&asset, &calls).and_then(|script| {
            let engine = TrackerBase::run_script_allow_fault(
                snapshot,
                Some(query_block),
                settings,
                batch_gas,
                &script,
                None,
            )
            .ok()?;
            if engine.state().contains(VmState::FAULT) || engine.result_stack().len() != chunk.len()
            {
                return None;
            }
            // Stack index 0 is the LAST call's result (deepest is index chunk.len() - 1).
            let mut results = Vec::with_capacity(chunk.len());
            for i in 0..chunk.len() {
                let stack_idx = chunk.len() - 1 - i;
                let item = engine.result_stack().peek(stack_idx).ok()?;
                let StackItem::Integer(val) = item else {
                    return None;
                };
                results.push(val.to_bigint());
            }
            Some(results)
        });

        if let Some(balances) = batch_ok {
            for (&account, bal) in chunk.iter().zip(balances) {
                if bal.sign() == Sign::Plus {
                    verified_sum += &bal;
                    verified.push((account, asset, bal));
                } else {
                    discarded += 1;
                }
            }
        } else {
            // Isolate individual failures so one bad account cannot drop valid siblings.
            for &account in chunk {
                let call = [ContractCall {
                    method: "balanceOf",
                    args: vec![account.to_bytes()],
                }];
                let single_bal = TrackerBase::call_script(&asset, &call).and_then(|script| {
                    let engine = TrackerBase::run_script_allow_fault(
                        snapshot,
                        Some(query_block),
                        settings,
                        NEP17_BALANCE_OF_GAS,
                        &script,
                        None,
                    )
                    .ok()?;
                    if engine.state().contains(VmState::FAULT) || engine.result_stack().is_empty() {
                        return None;
                    }
                    let StackItem::Integer(val) = engine.result_stack().peek(0).ok()? else {
                        return None;
                    };
                    Some(val.to_bigint())
                });
                match single_bal {
                    Some(bal) if bal.sign() == Sign::Plus => {
                        verified_sum += &bal;
                        verified.push((account, asset, bal));
                    }
                    _ => discarded += 1,
                }
            }
        }
    }

    // Optional completeness audit via totalSupply().
    let supply_exact = TrackerBase::call_script(
        &asset,
        &[ContractCall {
            method: "totalSupply",
            args: Vec::new(),
        }],
    )
    .and_then(|script| {
        let engine = TrackerBase::run_script_allow_fault(
            snapshot,
            Some(query_block),
            settings,
            NEP17_BALANCE_OF_GAS,
            &script,
            None,
        )
        .ok()?;
        if engine.state().contains(VmState::FAULT) || engine.result_stack().is_empty() {
            return None;
        }
        let StackItem::Integer(val) = engine.result_stack().peek(0).ok()? else {
            return None;
        };
        let total_supply = val.to_bigint();
        if verified_sum > total_supply {
            warn!(
                target: "neo::ncsp",
                %asset,
                %verified_sum,
                %total_supply,
                "NCSP v3 NEP-17 verified holder sum exceeded reported totalSupply"
            );
        }
        Some(verified_sum == total_supply)
    })
    .unwrap_or(false);

    (verified, discarded, supply_exact)
}

fn verify_nep11_asset_hints(
    snapshot: &PersistenceDataCache,
    query_block: &Block,
    settings: &ProtocolSettings,
    asset: UInt160,
    entries: &[(UInt160, Vec<u8>)],
) -> (Vec<(UInt160, UInt160, Vec<u8>, BigInt)>, usize) {
    let Some(contract) = ContractManagement::get_contract_from_snapshot(snapshot, &asset)
        .ok()
        .flatten()
    else {
        return (Vec::new(), entries.len());
    };
    if !contract.manifest.supports_standard("NEP-11")
        || PolicyContract::new()
            .is_blocked_snapshot(snapshot, &asset)
            .unwrap_or(true)
    {
        return (Vec::new(), entries.len());
    }
    let is_divisible = contract
        .manifest
        .abi
        .get_method_ref("balanceOf", 2)
        .is_some();

    let mut verified = Vec::new();
    let mut discarded = 0usize;
    for (account, token_id) in entries {
        if is_divisible {
            let call = [ContractCall {
                method: "balanceOf",
                args: vec![account.to_bytes(), token_id.clone()],
            }];
            let bal = TrackerBase::call_script(&asset, &call).and_then(|script| {
                let engine = TrackerBase::run_script_allow_fault(
                    snapshot,
                    Some(query_block),
                    settings,
                    NEP11_BALANCE_OF_GAS,
                    &script,
                    None,
                )
                .ok()?;
                if engine.state().contains(VmState::FAULT) || engine.result_stack().is_empty() {
                    return None;
                }
                let StackItem::Integer(val) = engine.result_stack().peek(0).ok()? else {
                    return None;
                };
                Some(val.to_bigint())
            });
            match bal {
                Some(amount) if amount.sign() == Sign::Plus => {
                    verified.push((*account, asset, token_id.clone(), amount));
                }
                _ => discarded += 1,
            }
        } else {
            let call = [ContractCall {
                method: "ownerOf",
                args: vec![token_id.clone()],
            }];
            let owner_matches = TrackerBase::call_script(&asset, &call).and_then(|script| {
                let engine = TrackerBase::run_script_allow_fault(
                    snapshot,
                    Some(query_block),
                    settings,
                    NEP11_BALANCE_OF_GAS,
                    &script,
                    None,
                )
                .ok()?;
                if engine.state().contains(VmState::FAULT) || engine.result_stack().is_empty() {
                    return None;
                }
                let StackItem::ByteString(bytes) = engine.result_stack().peek(0).ok()? else {
                    return None;
                };
                let owner = UInt160::from_bytes(bytes).ok()?;
                Some(owner == *account)
            });
            if owner_matches == Some(true) {
                verified.push((*account, asset, token_id.clone(), BigInt::from(1u8)));
            } else {
                discarded += 1;
            }
        }
    }
    (verified, discarded)
}

/// Zero-trust verifies all Section 6 non-native holder hints against the
/// cryptographically authenticated cutoff state in `system` and persists the
/// proven non-zero balances into the attached [`TokensTrackerService`].
pub(crate) fn verify_and_seed_token_hints_at_cutoff(
    system: &Arc<NeoSystem>,
    cutoff_header: &Header,
    hints: &[TokenHolderHint],
) -> Result<VerifiedTokenHintsReport> {
    let Ok(Some(tracker)) = system.get_service::<TokensTrackerService>() else {
        return Ok(VerifiedTokenHintsReport::default());
    };
    SyncProgress::of(system).phase(Phase::RestoringTokens);
    if hints.is_empty() {
        tracker
            .write_verified_ncsp_cutoff_balances(
                &[],
                &[],
                cutoff_header.index(),
                cutoff_header.hash(),
                hints.len(),
            )
            .map_err(|err| anyhow::anyhow!("stamp tokens tracker cutoff watermark: {err}"))?;
        return Ok(VerifiedTokenHintsReport::default());
    }

    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let mut nep17_by_asset: BTreeMap<UInt160, Vec<UInt160>> = BTreeMap::new();
    let mut nep11_by_asset: BTreeMap<UInt160, Vec<(UInt160, Vec<u8>)>> = BTreeMap::new();
    for hint in hints {
        match hint.standard {
            TokenHintStandard::Nep17 => {
                if !tracker.settings().enabled_nep17()
                    || hint.asset == gas_hash
                    || hint.asset == neo_hash
                {
                    continue;
                }
                nep17_by_asset
                    .entry(hint.asset)
                    .or_default()
                    .push(hint.account);
            }
            TokenHintStandard::Nep11Indivisible | TokenHintStandard::Nep11Divisible => {
                if !tracker.settings().enabled_nep11() {
                    continue;
                }
                nep11_by_asset
                    .entry(hint.asset)
                    .or_default()
                    .push((hint.account, hint.token_id.clone()));
            }
        }
    }

    let store = system.store();
    let settings = system.settings().clone();
    let base_cache = StoreCache::new_from_snapshot(store.snapshot());
    let query_block = build_cutoff_query_block(cutoff_header, base_cache.data_cache(), &settings);
    drop(base_cache);

    let nep17_groups: Vec<(UInt160, Vec<UInt160>)> = nep17_by_asset.into_iter().collect();
    let nep17_results: Vec<_> = nep17_groups
        .par_iter()
        .map(|(asset, accounts)| {
            let local_cache = StoreCache::new_from_snapshot(store.snapshot());
            verify_nep17_asset_hints(
                local_cache.data_cache(),
                &query_block,
                &settings,
                *asset,
                accounts,
            )
        })
        .collect();

    let nep11_groups: Vec<(UInt160, Vec<(UInt160, Vec<u8>)>)> =
        nep11_by_asset.into_iter().collect();
    let nep11_results: Vec<_> = nep11_groups
        .par_iter()
        .map(|(asset, entries)| {
            let local_cache = StoreCache::new_from_snapshot(store.snapshot());
            verify_nep11_asset_hints(
                local_cache.data_cache(),
                &query_block,
                &settings,
                *asset,
                entries,
            )
        })
        .collect();

    let mut report = VerifiedTokenHintsReport::default();
    let mut nep17_rows = Vec::new();
    for (rows, discarded, exact) in nep17_results {
        report.nep17_verified += rows.len();
        report.discarded_zero_or_invalid += discarded;
        if exact {
            report.nep17_supply_exact_matches += 1;
        }
        nep17_rows.extend(rows);
    }
    let mut nep11_rows = Vec::new();
    for (rows, discarded) in nep11_results {
        report.nep11_verified += rows.len();
        report.discarded_zero_or_invalid += discarded;
        nep11_rows.extend(rows);
    }

    tracker
        .write_verified_ncsp_cutoff_balances(
            &nep17_rows,
            &nep11_rows,
            cutoff_header.index(),
            cutoff_header.hash(),
            hints.len(),
        )
        .map_err(|e| anyhow::anyhow!("persist verified NCSP v3 cutoff token balances: {e}"))?;

    info!(
        target: "neo::ncsp",
        cutoff_height = cutoff_header.index(),
        nep17_verified = report.nep17_verified,
        nep11_verified = report.nep11_verified,
        discarded = report.discarded_zero_or_invalid,
        nep17_supply_exact_matches = report.nep17_supply_exact_matches,
        "verified and seeded NCSP v3 Section 6 non-native token balances via NeoVM"
    );
    Ok(report)
}
