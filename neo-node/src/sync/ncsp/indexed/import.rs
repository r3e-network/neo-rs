use super::{format::Section, package::Package, *};
use crate::sync::ncsp::{
    ImportNcspSummary, detached_signature,
    external_roots::{ExternalTipAnchor, fetch_matching_anchors},
    format::EpochRootAnchor,
    history::flush_indexes,
    state_snapshot::{
        bootstrap::{finish_import, prepare_import, rollback_incomplete_ncsp_import},
        live_state::{collect_state_entries, compute_state_root},
        trusted_root::trusted_state_root_from_env,
    },
    verify::verify_tip_state_root_witness_with_snapshot,
};
use neo_storage::persistence::store_snapshot::with_exclusive_snapshot;
use neo_system::state_service::{StateRoot, commit_handlers::stage_validated_state_root_record};
use std::time::Instant;

#[cfg(test)]
#[path = "transaction_tests.rs"]
mod transaction_tests;

pub(in crate::sync) fn import(
    system: &Arc<NeoSystem>,
    path: &Path,
    package_sha256: Option<[u8; 32]>,
) -> Result<ImportNcspSummary> {
    // Never implicitly authorize the published state-snapshot key to attest
    // to transaction receipts and transfer indexes.
    let key = detached_signature::pinned_pubkey_from_env()?.context(
        "set NEO_NCSP_ML_DSA_PUBKEY to a trusted operator's public key for indexed NCSP",
    )?;
    import_with_key(system, path, &key, None, package_sha256)
}

pub(in crate::sync) fn import_with_key(
    system: &Arc<NeoSystem>,
    path: &Path,
    key: &[u8; neo_cryptography::pqc::ML_DSA_65_PUBLIC_KEY_LEN],
    catalog_tip: Option<u32>,
    package_sha256: Option<[u8; 32]>,
) -> Result<ImportNcspSummary> {
    let started = Instant::now();
    ensure!(
        system.current_block_index() == 0 || has_incomplete_ncsp_import(&system.store()),
        "an indexed NCSP requires an empty primary store"
    );
    let mut sig = path.as_os_str().to_os_string();
    sig.push(".sig");
    let package = Package::open(path, Path::new(&sig), key)?;
    ensure!(
        package_sha256.is_none_or(|pin| pin == package.digest),
        "indexed NCSP package SHA-256 does not match the required file"
    );
    let manifest = &package.manifest;
    let h = &manifest.history;
    ensure!(
        catalog_tip.is_none_or(|end| end == h.height),
        "indexed NCSP height does not match catalog"
    );
    let genesis = system.genesis_block().hash();
    ensure!(
        manifest.genesis == genesis.to_string() && system.settings().network == h.network,
        "wrong network or genesis for indexed NCSP"
    );
    let hash = h.block_hash.parse()?;
    let root_hash = h.state_root.parse()?;
    if let Some(anchor) = trusted_state_root_from_env()? {
        ensure!(
            anchor == (h.height, root_hash),
            "indexed NCSP tip does not match the trusted state root"
        );
    }
    let target = Stores::attached(system)?;
    target.check_destination(h, genesis)?;
    let expected = EpochRootAnchor {
        height: h.height,
        root_hash,
        witness: None,
    };
    let anchors = fetch_matching_anchors(&expected, hash)?;
    tracing::info!(target: "neo::ncsp", height = h.height, package_sha256 = %neo_cryptography::Hex::encode(package.digest),
        "verified indexed NCSP operator signature and external commitments");
    let history = restore(system, &target, package, &anchors)?;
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
        tip_witness_verified: true,
        elapsed_secs,
    })
}

fn restore(
    system: &Arc<NeoSystem>,
    target: &Stores,
    mut package: Package,
    anchors: &[ExternalTipAnchor],
) -> Result<SnapshotHistory> {
    let result = (|| {
        prepare_import(system, true)?;
        let audit = records::Audit::for_chain(system.settings(), package.manifest.history.height);
        let audit = package.scan(audit, |section, mut rows| {
            // A consensus-only recipient may not have any RPC index stores.
            if let Some(store) = target.store(section) {
                if section == Section::Chain && !target.full {
                    rows.retain(|(key, _)| !records::trie_key(key));
                }
                write_rows(&store, rows)?;
            }
            Ok(())
        })?;
        let manifest = package.manifest;
        let mut history = manifest.history.clone();
        let primary = &target.primary;
        let view = primary.try_snapshot()?;
        let retained_bodies = audit.retained_bodies;
        let contents = audit
            .finish(&mut history, target.full.then_some(view.as_ref()))?
            .finish(&manifest, package.counts)?;
        history.source = Some(contents.source(
            neo_cryptography::Hex::encode(package.digest),
            package.key_sha256,
        ));
        let cache = StoreCache::new_from_snapshot(view);
        let tip = chain::check(&cache, system.settings(), &manifest, target.logs.as_deref())?;
        tip.check_body_count(retained_bodies)?;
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
        let witness = witness.context("indexed NCSP lacks a verified StateRoot witness")?;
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
        ensure!(
            actual == root_hash,
            "indexed NCSP plain state does not match the verified StateRoot"
        );
        let mut validated = StateRoot::new_current(history.height, root_hash);
        validated.witness = Some(witness);
        let mut writer = StoreCache::new_from_store(primary.clone(), false);
        stage_validated_state_root_record(&writer, &validated).map_err(anyhow::Error::msg)?;
        writer.try_commit()?;
        drop(writer);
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
        flush_indexes(system)?;
        target.reload(&tip, &mut history)?;
        finish_import(primary, Some(&history))?;
        Ok(history)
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
