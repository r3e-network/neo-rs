use super::{format::Section, package::Package, policy::Policy, *};
use crate::config::{FastSyncSection, NodeConfig, RequiredHistory};
use crate::sync::ncsp::{
    ImportNcspSummary, detached_signature,
    external_roots::{ExternalTipAnchor, fetch_matching_anchors, fetch_policy_anchors},
    format::EpochRootAnchor,
    history::flush_indexes,
    resolve_trusted_state_root,
    state_snapshot::{
        bootstrap::{prepare_import, rollback_incomplete_ncsp_import},
        live_state::{collect_state_entries, compute_state_root},
        trusted_root::trusted_state_root_from_env,
    },
    verify::verify_tip_state_root_witness_with_snapshot,
};
use crate::sync::progress::{Phase, SyncKind, SyncProgress, Unit};
use neo_cryptography::pqc::ML_DSA_65_PUBLIC_KEY_LEN;
use neo_storage::persistence::store_snapshot::with_exclusive_snapshot;
use neo_system::snapshot_history::{SnapshotProof, SnapshotRootAuthority};
use neo_system::state_service::record_schema::{
    encode_cursor, local_root_cursor_key, validated_root_cursor_key,
};
use neo_system::state_service::{StateRoot, commit_handlers::stage_validated_state_root_record};
use std::time::Instant;

#[cfg(test)]
#[path = "transaction_tests.rs"]
mod transaction_tests;

pub(in crate::sync) fn import(
    system: &Arc<NeoSystem>,
    path: &Path,
    settings: &FastSyncSection,
) -> Result<ImportNcspSummary> {
    import_with_key(system, path, operator_key()?.as_ref(), None, settings)
}

fn operator_key() -> Result<Box<[u8; ML_DSA_65_PUBLIC_KEY_LEN]>> {
    // Never implicitly authorize the published state-snapshot key to attest
    // to transaction receipts and transfer indexes.
    detached_signature::pinned_pubkey_from_env()?
        .context("set NEO_NCSP_ML_DSA_PUBKEY to a trusted operator's public key for indexed NCSP")
}

fn require_empty_ledger(system: &NeoSystem) -> Result<()> {
    ensure!(
        system.current_block_index() == 0 || has_incomplete_ncsp_import(&system.store()),
        "an indexed NCSP requires an empty primary store"
    );
    Ok(())
}

pub(in crate::sync) fn import_with_key(
    system: &Arc<NeoSystem>,
    path: &Path,
    key: &[u8; ML_DSA_65_PUBLIC_KEY_LEN],
    catalog_tip: Option<u32>,
    settings: &FastSyncSection,
) -> Result<ImportNcspSummary> {
    let started = Instant::now();
    let progress = SyncProgress::of(system);
    progress.begin(SyncKind::NcspV4, Phase::VerifyingPolicy);
    if let Some(tip) = catalog_tip {
        progress.target_height(tip);
    }
    require_empty_ledger(system)?;
    let target = Stores::attached(system)?;
    if let Some(needed) = settings.require_history {
        needed.check_services(target.logs.is_some(), target.reads.is_some())?;
    }
    let trusted_root = match settings.trusted_state_root.as_deref() {
        Some(root) => resolve_trusted_state_root(None, Some(root))?,
        None => trusted_state_root_from_env()?,
    };
    let checked = CheckedImport::verify(
        system.settings(),
        path,
        key,
        Anchors {
            catalog_tip,
            trusted_root,
        },
        settings,
        &progress,
        |h| target.check_destination(h, system.genesis_block().hash()),
    )?;
    let (history, tip_witness_verified) = checked.apply(system, &target)?;
    let elapsed_secs = started.elapsed().as_secs_f64();
    tracing::info!(target: "neo::ncsp", height = history.height, ?history, elapsed_secs,
        "restored indexed NCSP v4 with operator-attested history");
    Ok(ImportNcspSummary {
        start_height: 0,
        final_height: history.height,
        traceable_window_start: history.ledger_from,
        traceable_empty_blocks_folded: 0,
        traceable_tx_blocks: 0,
        epoch_roots_verified: 1,
        tip_witness_verified,
        elapsed_secs,
    })
}

/// The detached signature, required proofs and external commitments have
/// been checked. Ledger, witness and state verification still run on restore.
/// Keep this handle open through the second, independently measured read.
pub(crate) struct CheckedImport {
    package: Package,
    anchors: Vec<ExternalTipAnchor>,
    evidence: Option<Evidence>,
    require_history: Option<RequiredHistory>,
}

struct Anchors {
    catalog_tip: Option<u32>,
    trusted_root: Option<(u32, UInt256)>,
}

impl CheckedImport {
    pub(crate) fn for_stage(
        config: &NodeConfig,
        settings: &ProtocolSettings,
        path: &Path,
        progress: &SyncProgress,
    ) -> Result<Self> {
        let required = Requirements::from_config(config, settings)?;
        ensure!(
            config.fast_sync.trust_indexes && config.fast_sync.package_sha256.is_some(),
            "ncsp stage requires --trust-ncsp-indexes and --ncsp-package-sha256 or their [fast_sync] equivalents"
        );
        Self::verify(
            settings,
            path,
            operator_key()?.as_ref(),
            Anchors {
                catalog_tip: None,
                // Stage accepts explicit arguments and the receiver TOML only.
                // A live node on this host may have an unrelated environment pin.
                trusted_root: resolve_trusted_state_root(
                    None,
                    config.fast_sync.trusted_state_root.as_deref(),
                )?,
            },
            &config.fast_sync,
            progress,
            |h| required.check(h),
        )
    }

    pub(crate) fn stage(self, system: &Arc<NeoSystem>) -> Result<SnapshotHistory> {
        require_empty_ledger(system)?;
        let target = Stores::attached(system)?;
        let manifest = &self.package.manifest;
        let genesis = system.genesis_block().hash();
        self.package
            .check_chain(system.settings().network, genesis)?;
        target.check_destination(&manifest.history, genesis)?;
        self.apply(system, &target).map(|(history, _)| history)
    }

    fn apply(self, system: &Arc<NeoSystem>, target: &Stores) -> Result<(SnapshotHistory, bool)> {
        restore(
            system,
            target,
            self.package,
            &self.anchors,
            self.evidence,
            self.require_history,
        )
    }

    fn verify(
        protocol: &ProtocolSettings,
        path: &Path,
        key: &[u8; ML_DSA_65_PUBLIC_KEY_LEN],
        anchors: Anchors,
        settings: &FastSyncSection,
        progress: &SyncProgress,
        check_target: impl FnOnce(&SnapshotHistory) -> Result<()>,
    ) -> Result<Self> {
        settings.validate_package_pin()?;
        let policy = Policy::load(settings, Path::new(""))?;
        let mut sig = path.as_os_str().to_os_string();
        sig.push(".sig");
        progress.phase(Phase::VerifyingSignature);
        let mut package = Package::open(path, Path::new(&sig), key)?;
        ensure!(
            settings
                .package_sha256
                .is_none_or(|pin| pin == package.digest),
            "indexed NCSP package SHA-256 does not match the required file"
        );
        let manifest = &package.manifest;
        let h = &manifest.history;
        progress.target_height(h.height);
        progress.phase(Phase::VerifyingPolicy);
        ensure!(
            anchors.catalog_tip.is_none_or(|end| end == h.height),
            "indexed NCSP height does not match catalog"
        );
        package.check_chain(
            protocol.network,
            neo_execution::ledger::create_genesis_block(protocol).hash(),
        )?;
        let hash = h.block_hash.parse()?;
        let root_hash = h.state_root.parse()?;
        if let Some(anchor) = anchors.trusted_root {
            ensure!(
                anchor == (h.height, root_hash),
                "indexed NCSP tip does not match the trusted state root"
            );
        }
        check_target(h)?;
        if let Some(needed) = settings.require_history {
            needed.check_manifest(h)?;
        }
        let expected = EpochRootAnchor {
            height: h.height,
            root_hash,
            witness: None,
        };
        let height = h.height;
        let mut stage = Instant::now();
        if policy.as_ref().is_some_and(Policy::proof_required) {
            progress.phase(Phase::VerifyingProof);
        }
        let proof = Policy::verify(
            policy.as_ref(),
            &mut package,
            protocol,
            settings.require_history,
        )?;
        if policy.is_some() || settings.require_history.is_some() {
            crate::sync::ncsp::finish_stage(&mut stage, "indexed_policy");
        }
        progress.phase(Phase::CheckingReferences);
        let (anchors, evidence) = if let Some(policy) = policy {
            let (anchors, rpc_origins) =
                fetch_policy_anchors(&expected, hash, policy.root_authority, protocol.network)?;
            (
                anchors,
                Some(Evidence {
                    policy,
                    rpc_origins,
                    proof,
                }),
            )
        } else {
            (fetch_matching_anchors(&expected, hash)?, None)
        };
        tracing::info!(target: "neo::ncsp", height, package_sha256 = %neo_cryptography::Hex::encode(package.digest),
        "verified indexed NCSP operator signature and external commitments");
        Ok(Self {
            package,
            anchors,
            evidence,
            require_history: settings.require_history,
        })
    }
}

struct Evidence {
    policy: Policy,
    rpc_origins: u32,
    proof: Option<SnapshotProof>,
}

fn restore(
    system: &Arc<NeoSystem>,
    target: &Stores,
    mut package: Package,
    anchors: &[ExternalTipAnchor],
    evidence: Option<Evidence>,
    require_history: Option<RequiredHistory>,
) -> Result<(SnapshotHistory, bool)> {
    let progress = SyncProgress::of(system);
    let result = (|| {
        progress.phase(Phase::RestoringLedger);
        prepare_import(system, true)?;
        let audit = records::Audit::for_chain(system.settings(), package.manifest.history.height);
        // A sender's validated cursor is not evidence that this receiver
        // verified a StateValidator signature. Advance it only below.
        let cursor = validated_root_cursor_key().to_array();
        let totals = package.counts;
        let mut counts = [0_u64; format::STORE_COUNT];
        // Unselected sections share one check, even when several consecutive
        // index stores are absent. Avoid a new 0..100 cycle per discarded type.
        let checked_only_total = Section::ALL
            .into_iter()
            .filter(|&s| target.store(s).is_none())
            .try_fold(0_u64, |sum, s| sum.checked_add(totals[s.index()]));
        let mut checked_only = 0_u64;
        let audit = package.scan(audit, |section, mut rows| {
            let store = target.store(section);
            let phase = match section {
                Section::Chain => Phase::RestoringLedger,
                _ if store.is_none() => Phase::CheckingIndexes,
                Section::Logs => Phase::RestoringLogs,
                Section::Tokens => Phase::RestoringTokens,
                Section::Reads => Phase::RestoringReads,
            };
            // Measure source rows processed, including verified rows that a
            // pruned or consensus-only receiver deliberately does not retain.
            let (done, total) = if store.is_some() {
                (&mut counts[section.index()], Some(totals[section.index()]))
            } else {
                (&mut checked_only, checked_only_total)
            };
            if *done == 0 {
                progress.update(phase, Unit::Rows, 0, total);
            }
            let processed = rows.len() as u64;
            // A consensus-only recipient may not have any RPC index stores.
            if let Some(store) = store {
                if section == Section::Chain {
                    rows.retain(|(key, _)| {
                        key != &cursor && (target.full || !records::trie_key(key))
                    });
                }
                write_rows(&store, rows)?;
            }
            *done = done.saturating_add(processed);
            progress.update(phase, Unit::Rows, *done, total);
            Ok(())
        })?;
        progress.phase(Phase::CheckingLedger);
        let manifest = package.manifest;
        let mut history = manifest.history.clone();
        let primary = &target.primary;
        let view = primary.try_snapshot()?;
        let retained_bodies = audit.retained_bodies;
        let latest_signed = audit.latest_signed;
        let contents = audit
            .finish(&mut history, target.full.then_some(view.as_ref()))?
            .finish(&manifest, package.counts)?;
        let mut source = contents.source(
            neo_cryptography::Hex::encode(package.digest),
            package.key_sha256,
        );
        let cache = StoreCache::new_from_snapshot(view);
        let tip = chain::check(
            &cache,
            system.settings(),
            &manifest,
            target.logs.as_deref(),
            &progress,
        )?;
        tip.check_body_count(retained_bodies)?;
        progress.phase(Phase::VerifyingState);
        let root_hash = history.state_root.parse()?;
        let mut witness = tip.witness.clone();
        for anchor in anchors {
            if let Some(proof) = &anchor.witness {
                let signed = EpochRootAnchor {
                    height: history.height,
                    root_hash,
                    witness: Some(proof.clone()),
                };
                verify_tip_state_root_witness_with_snapshot(
                    cache.data_cache(),
                    &signed,
                    system.settings(),
                )?;
                witness.get_or_insert_with(|| proof.clone());
            }
        }
        let tip_witness_verified = witness.is_some();
        if !tip_witness_verified {
            ensure!(
                evidence.as_ref().is_some_and(
                    |e| e.policy.root_authority == SnapshotRootAuthority::PinnedCheckpoint
                ),
                "indexed NCSP lacks a verified StateRoot witness"
            );
            tracing::warn!(target:"neo::ncsp", height=history.height,
                "using explicit independently pinned NCSP checkpoint without a StateValidator witness");
        }
        let validated = if let Some(witness) = witness {
            let mut signed = StateRoot::new_current(history.height, root_hash);
            signed.witness = Some(witness);
            Some(signed)
        } else {
            latest_signed
                .map(|height| chain::verified_previous_root(&cache, system.settings(), height))
                .transpose()?
        };
        if let Some(evidence) = evidence {
            source.assurance = Some(evidence.policy.evidence(
                &source,
                evidence.rpc_origins,
                tip_witness_verified,
                evidence.proof,
            )?);
        }
        source.validate().map_err(anyhow::Error::msg)?;
        history.source = Some(source);
        progress.phase(Phase::BuildingTrie);
        let entries = collect_state_entries(&cache);
        drop(cache);
        let actual = if target.full {
            // Recompute from plain state independently of the transported
            // archive trie. Keep older nodes so historical proofs still work.
            compute_state_root(&entries, history.height)?
        } else {
            neo_system::state_service::snap_sync::rebuild_mpt_from_sorted_entries(
                primary,
                history.height,
                false,
                &entries,
            )?
            .0
            .root_hash
        };
        drop(entries);
        progress.phase(Phase::VerifyingState);
        ensure!(
            actual == root_hash,
            "indexed NCSP plain state does not match the verified StateRoot"
        );
        // Establish modern progress even for a pre-cursor archive. A reopened
        // store must not infer validation by scanning old local root records.
        {
            let mut writer = StoreCache::new_from_store(primary.clone(), false);
            writer.data_cache().update(
                local_root_cursor_key(),
                neo_storage::StorageItem::from_bytes(encode_cursor(history.height)),
            );
            if let Some(validated) = validated {
                stage_validated_state_root_record(&writer, &validated)
                    .map_err(anyhow::Error::msg)?;
            }
            writer.try_commit()?;
        }
        let handlers = system
            .state_commit_handlers()
            .context("indexed NCSP needs StateService")?;
        handlers.set_flat_history(None);
        handlers.recover_from_storage()?;
        handlers.undo_ring().clear();
        system.clear_execution_caches_after_state_import();
        crate::sync::ncsp::state_snapshot::bootstrap::refresh_root_progress(system)?;
        system
            .reanchor_runtime_caches_to_store_tip()
            .map_err(anyhow::Error::msg)?;
        progress.phase(Phase::Flushing);
        flush_indexes(system)?;
        target.reload(&tip, &mut history)?;
        if let Some(needed) = require_history {
            needed.check_installed(&history)?;
        }
        crate::sync::ncsp::history::publish(system, &history)?;
        Ok((history, tip_witness_verified))
    })();
    if result.is_err() && has_incomplete_ncsp_import(&target.primary) {
        rollback_incomplete_ncsp_import(system);
    }
    result
}

fn write_rows(store: &Arc<dyn Store>, rows: format::Rows) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    if let Some(result) = store.commit_tracked_and_raw_entries(&mut [], &rows, None) {
        return result.context("commit indexed NCSP batch");
    }
    let mut snapshot = store.try_snapshot()?;
    with_exclusive_snapshot(&mut snapshot, "indexed NCSP batch", |view| {
        for (key, value) in rows {
            view.put(key, value).map_err(|e| e.to_string())?;
        }
        view.try_commit().map_err(|e| e.to_string())
    })
    .map_err(anyhow::Error::msg)
}
