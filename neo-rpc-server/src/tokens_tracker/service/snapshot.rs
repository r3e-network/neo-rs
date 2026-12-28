//! Offline restoration of a trusted, signed token index. Structural checks and
//! a bound cursor do not prove that every historical transfer was indexed.

use super::{
    NcspBalanceSeed, Nep11Tracker, Nep17Tracker, TokensTrackerService, TrackerCheckpoint, coverage,
};
use crate::tokens_tracker::{TokenBalance, TokenTransfer, TokenTransferKey};
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::constants::MAX_STORAGE_KEY_SIZE;
use neo_primitives::{UInt160, UInt256};
use std::sync::atomic::Ordering;

const SEED_KEY: &[u8] = b"\xfeNCSP\x01";
const BINDING_LEN: usize = 8 + UInt256::LENGTH;

impl TokensTrackerService {
    /// Check one raw key/value pair before writing a signed index snapshot.
    /// The caller checks uniqueness and the package signature separately.
    pub fn verify_snapshot_record(key: &[u8], value: &[u8], tip: u32) -> Result<(), String> {
        check_record(key, value, tip).ok_or_else(|| {
            format!("invalid or unsupported TokensTracker snapshot record at tip {tip}")
        })
    }

    /// Publish an offline restore after all validated records have been committed.
    /// The caller must keep indexing stopped until this succeeds or rolls back.
    pub fn reload_snapshot(&self, network: u32, height: u32, hash: UInt256) -> Result<(), String> {
        if self.settings.network != network {
            return Err(
                "TokensTracker snapshot network differs from the configured network".into(),
            );
        }
        if self.is_disabled() || self.error_count() != 0 {
            return Err("cannot reload a disabled or failed TokensTracker".into());
        }
        let snapshot = self.store.try_snapshot().map_err(|err| err.to_string())?;
        let tip = TrackerCheckpoint::load(snapshot.as_ref())?
            .filter(|tip| tip.verifies(network, height, hash))
            .ok_or("TokensTracker snapshot requires an exact network, height and block binding")?;
        coverage::check_required(snapshot.as_ref(), &self.settings, Some(tip))?;
        if snapshot.has_record_bytes(SEED_KEY) {
            NcspBalanceSeed::load(snapshot.as_ref())
                .filter(|seed| {
                    seed.network == network
                        && seed.cutoff_height <= height
                        && (seed.cutoff_height != height || seed.cutoff_hash == hash)
                })
                .ok_or("invalid or inconsistent TokensTracker NCSP balance seed")?;
        }
        drop(snapshot);

        // An earlier runtime can have a higher cursor or unflushed batch.
        // Replace that observation exactly, without overwriting the restored rows.
        if let Some(runtime) = &self.runtime {
            runtime.reset_after_rollback();
        }
        self.external_indexed_height
            .store(u64::from(height) + 1, Ordering::Release);
        self.watermark_loaded.store(true, Ordering::Release);
        Ok(())
    }
}

fn check_record(key: &[u8], value: &[u8], tip: u32) -> Option<()> {
    match key {
        [0xfc] => return (value == tip.to_be_bytes()).then_some(()),
        [0xfd] => return (binding_height(value)? == tip).then_some(()),
        SEED_KEY => {
            let (binding, counts) = value.split_first_chunk::<BINDING_LEN>()?;
            let cutoff = binding_height(binding)?;
            let (hints, verified) = counts.split_first_chunk::<8>()?;
            let hints = u64::from_be_bytes(*hints);
            let verified = u64::from_be_bytes(verified.try_into().ok()?);
            return ((1..=tip).contains(&cutoff) && verified <= hints && hints <= 50_000_000)
                .then_some(());
        }
        coverage::KEY => {
            let (_, slots) = value.split_first_chunk::<4>()?;
            return (slots.len() == 4 * 8
                && slots
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .all(|&slot| u64::from_be_bytes(slot) <= u64::from(tip) + 1))
            .then_some(());
        }
        [0xfb, height @ .., tag] => {
            let height = u32::from_be_bytes(height.try_into().ok()?);
            (height <= tip).then_some(())?;
            return check_history(*tag, value);
        }
        // An unfinished first write cannot belong to a completed snapshot.
        _ => {}
    }

    let (&prefix, payload) = key.split_first()?;
    let balance17 = Nep17Tracker::rpc_prefixes().0;
    let balance11 = Nep11Tracker::rpc_prefixes().0;
    let mut reader = MemoryReader::new(value);
    let height = if prefix == balance17 || prefix == balance11 || prefix == 0xeb {
        token_suffix(payload.get(2 * UInt160::LENGTH..)?, prefix == balance11)?;
        if prefix == 0xeb {
            // Unresolved NEP-17 balance. The previous balance may still exist.
            return (u32::from_be_bytes(value.try_into().ok()?) <= tip).then_some(());
        }
        TokenBalance::read_parts(&mut reader).ok()?.1
    } else {
        transfer_tag(key, false)?;
        TokenTransfer::deserialize(&mut reader).ok()?.block_index
    };
    (reader.position() == value.len() && height <= tip).then_some(())
}

fn binding_height(bytes: &[u8]) -> Option<u32> {
    let binding: &[u8; BINDING_LEN] = bytes.try_into().ok()?;
    Some(u32::from_be_bytes(binding[4..8].try_into().ok()?))
}

fn token_suffix(bytes: &[u8], nft: bool) -> Option<()> {
    if !nft {
        return bytes.is_empty().then_some(());
    }
    // Preserve legacy opaque IDs accepted by the RPC reader. Read the length
    // in place, bounded by the already limited snapshot key.
    let mut reader = MemoryReader::new(bytes);
    reader.read_var_memory(bytes.len()).ok()?;
    (reader.position() == bytes.len()).then_some(())
}

fn transfer_tag(key: &[u8], retention_marker: bool) -> Option<u8> {
    let (&prefix, payload) = key.split_first()?;
    let (_, sent11, received11) = Nep11Tracker::rpc_prefixes();
    let (_, sent17, received17) = Nep17Tracker::rpc_prefixes();
    let nft = prefix == sent11 || prefix == received11;
    if !nft && prefix != sent17 && prefix != received17 {
        return None;
    }
    let suffix = payload.get(TokenTransferKey::default().size()..)?;
    if nft && retention_marker {
        // The retention reader requires a single-byte length for current IDs.
        let (&len, token) = suffix.split_first()?;
        (token.len() <= MAX_STORAGE_KEY_SIZE && token.len() == usize::from(len)).then_some(())?;
    } else {
        token_suffix(suffix, nft)?;
    }
    Some(if nft { sent11 } else { sent17 })
}

// Account caps can already have pruned the referenced rows. Check each key
// against the marker's standard, just as TrackerBase does before pruning.
fn check_history(tag: u8, mut bytes: &[u8]) -> Option<()> {
    if bytes.is_empty() {
        return None;
    }
    while !bytes.is_empty() {
        let (size, rest) = bytes.split_first_chunk::<4>()?;
        let (key, rest) = rest.split_at_checked(u32::from_le_bytes(*size) as usize)?;
        if transfer_tag(key, true)? != tag {
            return None;
        }
        bytes = rest;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens_tracker::{
        Nep11BalanceKey, Nep11TransferKey, Nep17BalanceKey, TokensTracker, TokensTrackerSettings,
    };
    use neo_primitives::codec::SerializableExtensions as _;
    use neo_protocol::{ProtocolSettings, payloads::Block};
    use neo_storage::persistence::{
        PersistenceDataCache, SeekDirection, Store, providers::MemoryStore,
    };
    use neo_system::NeoSystem;
    use std::{collections::BTreeMap, sync::Arc};

    const ALL: &[&str] = &["NEP-17", "NEP-11"];

    fn settings(standards: &[&str], history: bool) -> TokensTrackerSettings {
        TokensTrackerSettings {
            network: ProtocolSettings::testnet().network,
            enabled_trackers: standards.iter().map(ToString::to_string).collect(),
            track_history: history,
            ..Default::default()
        }
    }

    fn key(prefix: u8, payload: &impl Serializable) -> Vec<u8> {
        let mut key = vec![prefix];
        key.extend(payload.to_array().unwrap());
        key
    }

    fn verify_at_nine(key: &[u8], value: &[u8]) {
        let verify = TokensTrackerService::verify_snapshot_record;
        verify(key, value, 9).unwrap();
        assert!(verify(key, value, 8).is_err());
        assert!(verify(&key[..key.len() - 1], value, 9).is_err());
        assert!(verify(key, &value[..value.len() - 1], 9).is_err());
        assert!(verify(key, &[value, &[0]].concat(), 9).is_err());
    }

    #[test]
    fn snapshot_rows_use_tracker_codecs_and_preserve_legacy_token_ids() {
        let balance = TokenBalance {
            balance: 42.into(),
            last_updated_block: 9,
        }
        .to_array()
        .unwrap();
        let transfer = TokenTransfer {
            block_index: 9,
            ..Default::default()
        }
        .to_array()
        .unwrap();
        let (ft, sent, received) = Nep17Tracker::rpc_prefixes();
        verify_at_nine(&key(ft, &Nep17BalanceKey::default()), &balance);
        verify_at_nine(&key(0xeb, &Nep17BalanceKey::default()), &9u32.to_be_bytes());
        for prefix in [sent, received] {
            verify_at_nine(&key(prefix, &TokenTransferKey::default()), &transfer);
        }
        let (nft, sent, received) = Nep11Tracker::rpc_prefixes();
        for len in [0, 64, 252, 253] {
            let token = vec![0xab; len];
            let k = Nep11BalanceKey {
                token: token.clone(),
                ..Default::default()
            };
            verify_at_nine(&key(nft, &k), &balance);
            let k = Nep11TransferKey {
                token,
                ..Default::default()
            };
            for prefix in [sent, received] {
                verify_at_nine(&key(prefix, &k), &transfer);
            }
        }
        let verify = TokensTrackerService::verify_snapshot_record;
        for prefix in [0x42, 0xfe, 0xff] {
            assert!(verify(&key(prefix, &Nep17BalanceKey::default()), &balance, 9).is_err());
        }
        let too_wide = [&[33][..], &[0; 33], &9u32.to_le_bytes()].concat();
        assert!(verify(&key(ft, &Nep17BalanceKey::default()), &too_wide, 9).is_err());
    }

    #[test]
    fn retention_markers_only_reference_transfers_of_their_own_standard() {
        let verify = TokensTrackerService::verify_snapshot_record;
        for (nft, (_, sent, received)) in [
            (false, Nep17Tracker::rpc_prefixes()),
            (true, Nep11Tracker::rpc_prefixes()),
        ] {
            let mut marker = [0xfb, 0, 0, 0, 9, sent];
            let mut list = Vec::new();
            for prefix in [sent, received] {
                let row = if nft {
                    key(prefix, &Nep11TransferKey::default())
                } else {
                    key(prefix, &TokenTransferKey::default())
                };
                list.extend((row.len() as u32).to_le_bytes());
                list.extend(row);
            }
            verify_at_nine(&marker, &list);
            assert!(verify(&marker, &[], 9).is_err());
            assert!(verify(&marker, &[0xff; 4], 9).is_err());
            marker[5] = received;
            assert!(verify(&marker, &list, 9).is_err());
            marker[5] = sent;
            list[4] = if nft {
                Nep17Tracker::rpc_prefixes().1
            } else {
                Nep11Tracker::rpc_prefixes().1
            };
            assert!(verify(&marker, &list, 9).is_err());
        }
    }

    #[test]
    fn snapshot_requires_bound_checkpoint_and_configured_indexes() {
        let hash = UInt256::from([4; 32]);
        let network = settings(ALL, true).network;
        for standards in [&ALL[..1], &ALL[1..], ALL] {
            for history in [false, true] {
                let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
                let service =
                    TokensTrackerService::new(settings(standards, history), store.clone());
                service
                    .commit_external_deltas_at(BTreeMap::new(), 9)
                    .unwrap();
                assert!(service.reload_snapshot(network, 9, hash).is_err());
                service
                    .commit_external_deltas_with_tip(BTreeMap::new(), 9, Some(hash))
                    .unwrap();
                service.reload_snapshot(network, 9, hash).unwrap();
                assert_eq!(service.last_indexed_height(), Some(9));
                let rows =
                    store
                        .snapshot()
                        .seek_limited_bytes(None, None, SeekDirection::Forward, 10);
                for (key, bytes) in rows {
                    verify_at_nine(&key, &bytes);
                }
                let full = TokensTrackerService::new(settings(ALL, true), store);
                assert_eq!(
                    full.reload_snapshot(network, 9, hash).is_ok(),
                    standards == ALL && history
                );
            }
        }
        let verify = TokensTrackerService::verify_snapshot_record;
        assert!(verify(&[], &[], 9).is_err());
        assert!(verify(b"\xfeTSTART\x01", &network.to_be_bytes(), 9).is_err());
        let mut coverage = network.to_be_bytes().to_vec();
        coverage.extend((u64::from(u32::MAX) + 1).to_be_bytes().repeat(4));
        verify(coverage::KEY, &coverage, u32::MAX).unwrap();
        assert!(verify(coverage::KEY, &coverage, u32::MAX - 1).is_err());
    }

    #[test]
    fn snapshot_seed_must_match_network_and_cutoff_without_assuming_full_history() {
        let service = TokensTrackerService::new(settings(ALL, true), Arc::new(MemoryStore::new()));
        let hash = UInt256::from([1; 32]);
        let network = service.settings().network;
        service
            .write_verified_ncsp_cutoff_balances(&[], &[], 9, hash, 0)
            .unwrap();
        service.reload_snapshot(network, 9, hash).unwrap();
        let mut seed = service.store().snapshot().try_get_bytes(SEED_KEY).unwrap();
        verify_at_nine(SEED_KEY, &seed);
        let install = |bytes: &[u8]| {
            let mut snapshot = service.store().snapshot();
            let writer = Arc::get_mut(&mut snapshot).unwrap();
            writer.put(SEED_KEY.to_vec(), bytes.to_vec()).unwrap();
            writer.try_commit().unwrap();
        };
        for offset in [0, 8, seed.len() - 1] {
            seed[offset] ^= 1;
            install(&seed);
            assert!(service.reload_snapshot(network, 9, hash).is_err());
            seed[offset] ^= 1;
        }
        install(&seed);
        let next = UInt256::from([2; 32]);
        service
            .commit_external_deltas_with_tip(BTreeMap::new(), 10, Some(next))
            .unwrap();
        service.reload_snapshot(network, 10, next).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn reload_replaces_live_and_cached_progress_and_discards_stale_batches() {
        let mut protocol = ProtocolSettings::testnet();
        protocol.seed_list.clear();
        let network = protocol.network;
        let system = NeoSystem::new(protocol, None, None).unwrap();
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let config = settings(ALL, true);
        let runtime = Arc::new(TokensTracker::new(
            config.clone(),
            store.clone(),
            system.clone(),
        ));
        let service = TokensTrackerService::with_runtime(config, store.clone(), runtime.clone());
        let index = |height| {
            let mut block = Block::new();
            block.header.set_index(height);
            runtime
                .index_block_direct(&block, &PersistenceDataCache::new(false), &[])
                .unwrap();
            block.hash()
        };
        index(21);
        assert_eq!(service.last_indexed_height(), Some(21));
        service.begin_batch_session();
        index(22);
        let hash = UInt256::from([3; 32]);
        {
            let mut snapshot = store.snapshot();
            let writer = Arc::get_mut(&mut snapshot).unwrap();
            writer.put(vec![0xfc], 9u32.to_be_bytes().to_vec()).unwrap();
            let mut binding = network.to_be_bytes().to_vec();
            binding.extend(9u32.to_be_bytes());
            binding.extend_from_slice(hash.as_byte_slice());
            writer.put(vec![0xfd], binding).unwrap();
            writer.try_commit().unwrap();
        }
        assert!(service.reload_snapshot(network ^ 1, 9, hash).is_err());
        assert!(service.reload_snapshot(network, 10, hash).is_err());
        assert!(
            service
                .reload_snapshot(network, 9, UInt256::zero())
                .is_err()
        );
        assert_eq!(service.last_indexed_height(), Some(21));
        service.reload_snapshot(network, 9, hash).unwrap();
        service.end_batch_session().unwrap();
        assert_eq!(service.last_indexed_height(), Some(9));
        assert!(
            service
                .try_required_checkpoint()
                .unwrap()
                .unwrap()
                .verifies(network, 9, hash)
        );
        let next = index(10);
        assert!(
            service
                .try_required_checkpoint()
                .unwrap()
                .unwrap()
                .verifies(network, 10, next)
        );
        assert_eq!(service.last_indexed_height(), Some(10));
        system.shutdown().await.unwrap();
    }
}
