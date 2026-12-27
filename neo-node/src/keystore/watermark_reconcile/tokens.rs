use anyhow::{Context, Result, ensure};
use neo_primitives::UInt256;
use neo_rpc_server::tokens_tracker::TokensTrackerService;
use tracing::warn;

/// A later block can advance a lagging index without filling its missing
/// transfers. Check the last committed height before accepting new blocks.
pub(super) fn check_required_tokens_index(
    network: u32,
    tip: u32,
    hash: UInt256,
    tokens: Option<&TokensTrackerService>,
) -> Result<()> {
    // Some existing genesis-only nodes have never run a tracker.
    if tip == 0 && tokens.is_none() {
        return Ok(());
    }
    let tokens = tokens.context("TokensTracker is required for this role")?;
    ensure!(
        !tokens.is_disabled() && tokens.error_count() == 0,
        "TokensTracker reported indexing errors at ledger height {tip}. Check the store before restarting"
    );
    let checkpoint = tokens.try_required_checkpoint().map_err(|err| {
        anyhow::anyhow!("cannot verify the TokensTracker checkpoint at ledger height {tip}. {err}")
    })?;
    let Some(cursor) = checkpoint else {
        ensure!(
            tip == 0,
            "TokensTracker has no committed height for ledger height {tip}. Restore matching stores or replay into fresh storage"
        );
        return Ok(());
    };
    ensure!(
        cursor.height == tip,
        "TokensTracker height {} does not match ledger height {tip}. Restore matching ledger and index backups or reimport into fresh storage before serving this role",
        cursor.height
    );
    if let Some((magic, block)) = cursor.binding {
        ensure!(
            cursor.verifies(network, tip, hash),
            "TokensTracker checkpoint at height {tip} belongs to network {magic:08X}, block {block}. Expected network {network:08X}, block {hash}. Restore matching stores or replay into fresh storage"
        );
    } else {
        warn!(target: "neo", tip, "TokensTracker has only a height cursor. Verify the restored network and block independently before relying on balances");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_rpc_server::tokens_tracker::TokensTrackerSettings;
    use neo_storage::persistence::providers::MemoryStore;
    use std::sync::Arc;

    #[test]
    fn token_capability_gate_checks_only_requested_indexes_and_retained_history() {
        let settings = TokensTrackerSettings {
            enabled_trackers: vec!["NEP-17".into(), "NEP-11".into()],
            retention_blocks: Some(3),
            ..Default::default()
        };
        let network = settings.network;
        let hash = UInt256::from([17; 32]);
        let store = Arc::new(MemoryStore::new());
        let full = TokensTrackerService::new(settings.clone(), store.clone());
        let check = |service: &TokensTrackerService| {
            check_required_tokens_index(network, 8, hash, Some(service))
        };
        full.commit_external_deltas_with_tip(Default::default(), 8, Some(hash))
            .unwrap();
        // A matching bound cursor without evidence of skipped indexes remains usable.
        check(&full).unwrap();
        let set = |slots: [u64; 4]| {
            let mut bytes = network.to_be_bytes().to_vec();
            for slot in slots {
                bytes.extend(slot.to_be_bytes());
            }
            let mut view = full.store().try_snapshot().unwrap();
            let writer = Arc::get_mut(&mut view).unwrap();
            writer.put(b"\xfeTCAP\x01".to_vec(), bytes).unwrap();
            writer.try_commit().unwrap();
        };
        // Slots encode H+1, including genesis. At tip 8 the retained range is 6..=8.
        for (slots, feature) in [
            ([1, 0, 0, 0], "NEP-17 balances"),
            ([0, 1, 0, 0], "NEP-11 balances"),
            ([0, 0, 7, 0], "NEP-17 history"),
            ([0, 0, 0, 7], "NEP-11 history"),
        ] {
            set(slots);
            let err = check(&full).unwrap_err();
            assert!(format!("{err:#}").contains(feature), "{err:#}");
        }
        set([0, 0, 6, 6]);
        check(&full).unwrap();
        let mut expanded = settings.clone();
        expanded.retention_blocks = Some(4);
        let longer = TokensTrackerService::new(expanded, store.clone());
        assert!(check(&longer).is_err());
        let limited = TokensTrackerService::new(
            TokensTrackerSettings {
                enabled_trackers: vec!["NEP-17".into()],
                track_history: false,
                ..settings
            },
            store,
        );
        set([0, 9, 9, 9]);
        check(&limited).unwrap();
        set([9, 9, 9, 9]);
        assert!(check(&limited).is_err());
    }

    #[test]
    fn matches_network_and_block_even_at_genesis_and_rejects_damaged_bindings() {
        let service = TokensTrackerService::new(Default::default(), Arc::new(MemoryStore::new()));
        let network = service.settings().network;
        let hash = UInt256::from([42; 32]);
        let check =
            |magic, tip, block| check_required_tokens_index(magic, tip, block, Some(&service));
        check(network, 0, hash).unwrap();
        for height in [0, 17] {
            service
                .commit_external_deltas_with_tip(Default::default(), height, Some(hash))
                .unwrap();
            check(network, height, hash).unwrap();
            assert!(check(network ^ 1, height, hash).is_err());
            assert!(check(network, height, UInt256::zero()).is_err());
        }
        // A downgraded node can advance the old height alone, leaving a
        // stale binding. Neither this nor a truncated marker is a legacy DB.
        let overwrite = |key: u8, value: Vec<u8>| {
            let mut view = service.store().try_snapshot().unwrap();
            let writer = Arc::get_mut(&mut view).unwrap();
            writer.put(vec![key], value).unwrap();
            writer.try_commit().unwrap();
        };
        overwrite(0xfc, 18_u32.to_be_bytes().to_vec());
        assert!(check(network, 18, hash).is_err());
        overwrite(0xfd, vec![0; 8]);
        assert!(check(network, 18, hash).is_err());
        service.reset_store_after_rollback().unwrap();
        overwrite(0xfc, vec![0; 3]);
        assert!(check(network, 0, hash).is_err());
        service.reset_store_after_rollback().unwrap();
        service
            .commit_external_deltas_with_tip(Default::default(), u32::MAX, Some(hash))
            .unwrap();
        check(network, u32::MAX, hash).unwrap();
    }

    #[test]
    fn requires_exact_committed_height_even_after_cached_health_read() {
        let check = |tip, tokens| check_required_tokens_index(1, tip, UInt256::zero(), tokens);
        assert!(check(1, None).is_err());
        let store = Arc::new(MemoryStore::new());
        let observer = TokensTrackerService::new(Default::default(), store.clone());
        let writer = TokensTrackerService::new(Default::default(), store);
        assert!(check(1, Some(&observer)).is_err());
        writer
            .commit_external_deltas_at(Default::default(), 8)
            .unwrap();
        assert_eq!(observer.last_indexed_height(), Some(8));
        check(8, Some(&observer)).unwrap();
        for tip in [7, 9, u32::MAX] {
            assert!(check(tip, Some(&observer)).is_err());
        }
        writer
            .commit_external_deltas_at(Default::default(), 9)
            .unwrap();
        assert!(check(8, Some(&observer)).is_err());
        check(9, Some(&observer)).unwrap();
        writer.reset_store_after_rollback().unwrap();
        assert!(check(9, Some(&observer)).is_err());
    }
}
