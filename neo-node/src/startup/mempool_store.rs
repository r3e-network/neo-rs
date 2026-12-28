//! Mempool persistence: the pooled transactions survive a clean restart.
//!
//! Bitcoin Core's `-persistmempool`. The pool is written on a clean shutdown and
//! read back at the next start, after any bootstrap that moves the chain and
//! before the P2P node connects. Nothing here trusts the file: every
//! transaction goes into the unverified set and is verified again against the
//! current chain, so a snapshot that is stale, truncated or edited costs
//! verification work only, which the pool's capacity bounds.

use crate::config::NodeConfig;
use neo_cryptography::Hex;
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_protocol::payloads::transaction::Transaction;
use neo_system::NeoSystem;
use neo_system::mempool::MemoryPool;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};

/// Upper bound on a snapshot the node is willing to read. A pool of 50,000
/// transactions is a few MiB of hex; anything near this is not a snapshot.
const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024 * 1024;
/// Temporary consume-on-load suffix preventing infinite poison-pill crash loops.
const RESTORING_SUFFIX: &str = ".restoring";
/// Default snapshot filename under persistent MDBX storage when unconfigured.
const DEFAULT_SNAPSHOT_FILENAME: &str = "mempool.snapshot";

/// A separate non-hex line keeps every transaction readable by old binaries.
/// A marker applies to the immediately following physical line only.
const LOCAL_MARKER: &str = "#local-v1";

#[derive(Default)]
enum SnapshotOrigin {
    #[default]
    Unmarked,
    Local(UInt256),
    Invalid,
}

#[derive(Default)]
struct RestoredPool {
    restored: usize,
    skipped: usize,
    local: Vec<(UInt256, u32)>,
}

fn restoring_path(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}{RESTORING_SUFFIX}", path.display()))
}

/// Reads the snapshot into the unverified set using atomic consume-on-load.
///
/// Renames `mempool.snapshot` -> `mempool.snapshot.restoring` before decoding
/// and deletes `.restoring` after completion. If `.restoring` already exists on
/// boot, a prior restart crashed during mempool restore, so it is skipped and
/// quarantined instead of crash-looping.
pub(crate) fn restore_mempool(node_config: &NodeConfig, system: &Arc<NeoSystem>) {
    let Some(path) = configured_path(node_config) else {
        return;
    };
    let in_flight = restoring_path(&path);
    if in_flight.exists() {
        let quarantined = PathBuf::from(format!("{}.quarantined", path.display()));
        warn!(
            target: "neo",
            path = %in_flight.display(),
            quarantined = %quarantined.display(),
            "detected leftover mempool.snapshot.restoring from prior crash; quarantining to prevent crash loop"
        );
        if let Err(err) = neo_primitives::durable_fs::replace_file_durable(&in_flight, &quarantined)
        {
            warn!(
                target: "neo",
                error = %err,
                path = %in_flight.display(),
                "failed to quarantine leftover mempool.snapshot.restoring; removing source"
            );
            let _ = std::fs::remove_file(&in_flight);
        }
        return;
    }
    if !path.exists() {
        return;
    }
    if let Err(error) = std::fs::rename(&path, &in_flight) {
        warn!(
            target: "neo",
            path = %path.display(),
            %error,
            "failed to move mempool snapshot to .restoring; skipping restore"
        );
        return;
    }
    let file = match std::fs::File::open(&in_flight) {
        Ok(file) => file,
        Err(error) => {
            warn!(
                target: "neo",
                path = %in_flight.display(),
                %error,
                "failed to open mempool snapshot for streaming restore"
            );
            let _ = std::fs::remove_file(&in_flight);
            return;
        }
    };
    let firewall = Arc::clone(system.tx_firewall());
    let now_ms = neo_primitives::time_provider::unix_millis();
    let current_height = system.current_block_index();
    let mempool = system.mempool();
    let RestoredPool {
        restored,
        skipped,
        local,
    } = {
        let mut pool = mempool.lock();
        load_reader_with_firewall(
            file.take(MAX_SNAPSHOT_BYTES),
            &mut pool,
            Some(&firewall),
            now_ms,
            current_height,
            system.settings().network,
        )
    };
    let _ = std::fs::remove_file(&in_flight);
    // Tracking never admits a transaction or authorizes relay. The broadcast
    // worker selects only verified entries after the normal pool checks.
    let tracked = local.len();
    for (hash, valid_until) in local {
        system.track_local_transaction(hash, valid_until);
    }
    if restored > 0 {
        system.schedule_mempool_reverify();
    }
    info!(
        target: "neo",
        path = %path.display(),
        restored,
        skipped,
        tracked,
        "mempool snapshot restored into the unverified set"
    );
}

/// Writes the pool to the snapshot. Called while the system still owns the
/// pool; a failure is reported and the previous snapshot, if any, is kept.
pub(crate) fn persist_mempool(node_config: &NodeConfig, system: &Arc<NeoSystem>) {
    let Some(path) = configured_path(node_config) else {
        return;
    };
    let transactions = system.mempool().lock().all_transactions_vec();
    let bytes = encode_snapshot(&transactions, system.settings().network, |hash| {
        system.is_local_transaction_tracked(hash)
    });
    if let Err(error) = neo_primitives::durable_fs::write_file_durable(&path, &bytes) {
        warn!(
            target: "neo",
            path = %path.display(),
            %error,
            "mempool snapshot not written"
        );
        return;
    }
    info!(
        target: "neo",
        path = %path.display(),
        count = transactions.len(),
        "mempool snapshot written"
    );
}

pub(crate) fn configured_path(node_config: &NodeConfig) -> Option<PathBuf> {
    if let Some(explicit) = node_config
        .mempool
        .as_ref()
        .and_then(|m| m.persistence_path.as_deref())
    {
        let trimmed = explicit.trim();
        return (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
    }
    let storage = &node_config.storage;
    if storage
        .backend
        .as_deref()
        .is_some_and(|b| b.eq_ignore_ascii_case("memory"))
    {
        return None;
    }
    let dir = storage.path.as_deref()?.trim();
    if dir.is_empty() {
        return None;
    }
    Some(PathBuf::from(dir).join(DEFAULT_SNAPSHOT_FILENAME))
}

/// Write each full transaction on its own hex line. For locally submitted
/// transactions, bind a preceding rebroadcast hint to their network and hash.
fn encode_snapshot(
    transactions: &[Arc<Transaction>],
    network: u32,
    is_local: impl Fn(&UInt256) -> bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    for transaction in transactions {
        let mut writer = BinaryWriter::new();
        if let Err(error) = transaction.serialize(&mut writer) {
            warn!(
                target: "neo",
                %error,
                "transaction skipped from the mempool snapshot: it does not encode"
            );
            continue;
        }
        let hash = transaction.hash();
        if is_local(&hash) {
            out.extend_from_slice(format!("{LOCAL_MARKER} {network} {hash}\n").as_bytes());
        }
        out.extend_from_slice(Hex::encode(writer.into_bytes()).as_bytes());
        out.push(b'\n');
    }
    out
}

fn load_reader_with_firewall<R: Read>(
    reader: R,
    pool: &mut MemoryPool,
    firewall: Option<&neo_system::mempool::TxAnomalyFirewall>,
    now_ms: u64,
    current_height: u32,
    network: u32,
) -> RestoredPool {
    use std::io::BufRead;

    // A serialized transaction is at most `MAX_TRANSACTION_SIZE` bytes -> 2x hex chars.
    const MAX_HEX_LINE_BYTES: usize = neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE * 2;
    let mut buf_reader = std::io::BufReader::new(reader);
    let mut line_buf: Vec<u8> = Vec::new();
    let mut result = RestoredPool::default();
    let mut pending = SnapshotOrigin::Unmarked;
    let mut pool_full = false;

    loop {
        line_buf.clear();
        let mut oversized = false;
        // Read one line without allocating more than `MAX_HEX_LINE_BYTES + 16` bytes.
        loop {
            let available = match buf_reader.fill_buf() {
                Ok([]) => break,
                Ok(b) => b,
                Err(_) => return result,
            };
            let newline_pos = available.iter().position(|&b| b == b'\n');
            let take = newline_pos.map_or(available.len(), |pos| pos + 1);
            if !oversized {
                if line_buf.len().saturating_add(take) <= MAX_HEX_LINE_BYTES + 16 {
                    line_buf.extend_from_slice(&available[..take]);
                } else {
                    oversized = true;
                    line_buf.clear();
                }
            }
            buf_reader.consume(take);
            if newline_pos.is_some() {
                break;
            }
        }
        if !oversized && line_buf.is_empty() {
            break;
        }
        let origin = std::mem::take(&mut pending);
        if oversized {
            result.skipped += 1;
            continue;
        }
        let Ok(line_str) = std::str::from_utf8(&line_buf) else {
            result.skipped += 1;
            continue;
        };
        let line = line_str.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(tag) = line.strip_prefix(LOCAL_MARKER) {
            if !pool_full {
                // A damaged or foreign local record must never fall through
                // to the unmarked legacy path.
                pending = tag
                    .strip_prefix(' ')
                    .and_then(|tag| tag.split_once(' '))
                    .filter(|(magic, _)| magic.parse::<u32>() == Ok(network))
                    .and_then(|(_, hash)| hash.parse().ok())
                    .map_or(SnapshotOrigin::Invalid, SnapshotOrigin::Local);
            }
            continue;
        }
        if pool_full || matches!(origin, SnapshotOrigin::Invalid) || line.len() > MAX_HEX_LINE_BYTES
        {
            result.skipped += 1;
            continue;
        }
        let decoded = Hex::decode(line).ok().and_then(|raw| {
            let mut reader = MemoryReader::new(&raw);
            let tx = Transaction::deserialize(&mut reader).ok()?;
            (reader.remaining() == 0).then_some(tx)
        });
        let Some(transaction) = decoded else {
            result.skipped += 1;
            continue;
        };
        let Ok(hash) = transaction.try_hash() else {
            result.skipped += 1;
            continue;
        };
        let valid_until = transaction.valid_until_block();
        if let SnapshotOrigin::Local(expected) = origin
            && (expected != hash || valid_until <= current_height)
        {
            result.skipped += 1;
            continue;
        }
        let script_hash = neo_system::mempool::script_sha256(transaction.script());
        let _crumb = crate::ops::crash_recovery::BreadcrumbGuard::enter(
            "mempool_restore",
            current_height,
            Some(hash),
            Some(script_hash),
        );
        if firewall.is_some_and(|fw| fw.check_transaction(&transaction, now_ms).is_some()) {
            result.skipped += 1;
            continue;
        }
        if pool.contains_key(&hash) {
            result.skipped += 1;
            continue;
        }
        if !pool.insert_unverified(transaction) {
            // Only a full pool refuses a transaction. Count remaining non-empty lines
            // without decoding or allocating per line.
            result.skipped += 1;
            pool_full = true;
            continue;
        }
        if matches!(origin, SnapshotOrigin::Local(_)) {
            result.local.push((hash, valid_until));
        }
        result.restored += 1;
    }
    result
}

/// Reads the file at `path` when it holds at most `max_bytes`. The size is taken
/// from the directory entry first, so a file that is too large for `label` is
/// never read into memory. Returns `None` when there is nothing to read: the
/// file is missing, unreadable or too large (the last two are reported).
/// Shared with the ban list, which is read the same way.
pub(super) fn read_bounded(path: &Path, max_bytes: u64, label: &str) -> Option<Vec<u8>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn!(target: "neo", path = %path.display(), %error, "{label} not read");
            return None;
        }
    };
    let too_large = |bytes: u64| {
        warn!(
            target: "neo",
            path = %path.display(),
            bytes,
            max_bytes,
            "{label} is larger than the node reads; it is skipped"
        );
    };
    if let Ok(size) = file.metadata()
        && size.len() > max_bytes
    {
        too_large(size.len());
        return None;
    }
    let mut bytes = Vec::new();
    // Bounding the read itself holds even when the file grows after `metadata`.
    if let Err(error) = file
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
    {
        warn!(target: "neo", path = %path.display(), %error, "{label} not read");
        return None;
    }
    if bytes.len() as u64 > max_bytes {
        too_large(bytes.len() as u64);
        return None;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::{UInt160, WitnessScope};
    use neo_protocol::ProtocolSettings;
    use neo_protocol::payloads::{Signer, Witness};

    fn encode(transactions: &[Arc<Transaction>]) -> Vec<u8> {
        encode_snapshot(transactions, 42, |_| false)
    }

    fn load(bytes: &[u8], pool: &mut MemoryPool) -> (usize, usize) {
        let result = load_reader_with_firewall(bytes, pool, None, 0, 0, 42);
        assert!(result.local.is_empty());
        (result.restored, result.skipped)
    }

    /// Wire-shaped without a signature: one signer and the witness count the
    /// encoding requires. Only the snapshot format is under test here.
    fn transaction(system_fee: i64) -> Transaction {
        let mut tx = Transaction::new();
        tx.set_network_fee(1_0000_0000);
        tx.set_system_fee(system_fee);
        tx.set_valid_until_block(100);
        tx.set_script(vec![0x51]);
        tx.set_signers(vec![Signer::new(UInt160::default(), WitnessScope::NONE)]);
        tx.set_witnesses(vec![Witness::new_with_scripts(Vec::new(), Vec::new())]);
        tx
    }

    fn pool_with_capacity(capacity: u32) -> MemoryPool {
        let settings = ProtocolSettings {
            memory_pool_max_transactions: capacity as i32,
            ..Default::default()
        };
        MemoryPool::new(&settings)
    }

    fn config(path: &Path) -> NodeConfig {
        let section = crate::config::MempoolSection {
            persistence_path: Some(path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        NodeConfig {
            mempool: Some(section),
            ..Default::default()
        }
    }

    #[test]
    fn snapshot_round_trips_into_the_unverified_set() {
        let first = transaction(30);
        let second = transaction(31);
        let bytes = encode(&[Arc::new(first.clone()), Arc::new(second.clone())]);

        let mut pool = pool_with_capacity(100);
        assert_eq!(load(&bytes, &mut pool), (2, 0));
        assert_eq!(pool.unverified_count(), 2);
        assert!(pool.try_get(&first.hash()).is_some());
        assert!(pool.try_get(&second.hash()).is_some());
    }

    #[test]
    fn only_the_exact_local_entry_is_tracked_and_it_still_needs_verification() {
        let sent = Arc::new(transaction(30));
        let received = Arc::new(transaction(31));
        let txs = [sent.clone(), received.clone()];
        let bytes = encode_snapshot(&txs, 42, |hash| hash == &sent.hash());
        // Older readers skip the non-hex metadata and retain both raw rows.
        let legacy_rows = bytes
            .split_inclusive(|&b| b == b'\n')
            .filter(|line| !line.starts_with(LOCAL_MARKER.as_bytes()))
            .flatten()
            .copied()
            .collect::<Vec<u8>>();
        assert_eq!(legacy_rows, encode(&txs));
        let mut pool = pool_with_capacity(2);
        let result = load_reader_with_firewall(bytes.as_slice(), &mut pool, None, 0, 99, 42);
        assert_eq!((result.restored, result.skipped), (2, 0));
        assert_eq!(result.local, vec![(sent.hash(), 100)]);
        assert_eq!(pool.unverified_count(), 2);
        assert!(
            pool.try_get_with_verified(&sent.hash())
                .is_some_and(|(_, verified)| !verified)
        );
        // No implicit promotion of old snapshots to locally submitted status.
        assert_eq!(load(&legacy_rows, &mut pool_with_capacity(2)), (2, 0));
    }

    #[test]
    fn restore_rejects_foreign_expired_and_mismatched_local_rows() {
        let tx = Arc::new(transaction(30));
        let bytes = encode_snapshot(std::slice::from_ref(&tx), 42, |_| true);
        for (network, height) in [(43, 99), (42, 100), (42, 101)] {
            let mut pool = pool_with_capacity(2);
            let result =
                load_reader_with_firewall(bytes.as_slice(), &mut pool, None, 0, height, network);
            assert_eq!((result.restored, result.skipped), (0, 1));
            assert!(result.local.is_empty());
            assert_eq!(pool.count(), 0);
        }
        let marker = format!("{LOCAL_MARKER} 42 {}\n", tx.hash());
        let peer = Arc::new(transaction(31));
        let mut mismatched = marker.as_bytes().to_owned();
        mismatched.extend(encode(&[peer, tx.clone()]));
        let mut pool = pool_with_capacity(2);
        assert_eq!(load(&mismatched, &mut pool), (1, 1));
        assert!(pool.try_get(&tx.hash()).is_some());
        // A broken line also consumes a pending hint.
        let mut broken = marker.into_bytes();
        broken.extend_from_slice(b"bad row\n");
        broken.extend(encode(&[tx]));
        assert_eq!(load(&broken, &mut pool_with_capacity(2)), (1, 1));
    }

    #[test]
    fn load_skips_lines_that_are_not_transactions() {
        let tx = transaction(30);
        let mut bytes = b"not hex\n\n".to_vec();
        bytes.extend(encode(&[Arc::new(tx.clone())]));
        bytes.extend(encode(&[Arc::new(tx.clone())]));

        let mut pool = pool_with_capacity(100);
        assert_eq!(load(&bytes, &mut pool), (1, 2));
        assert_eq!(pool.unverified_count(), 1);
    }

    #[test]
    fn incomplete_snapshot_rows_cannot_grant_rebroadcast_tracking() {
        use neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE;

        let tx = Arc::new(transaction(30));
        let raw = encode(std::slice::from_ref(&tx));
        let marker = format!("#local-v1 42 {}\n", tx.hash());
        for bytes in [b"".as_slice(), b"#local-v1 42 0x", marker.as_bytes()] {
            assert_eq!(load(bytes, &mut pool_with_capacity(1)).0, 0);
        }
        // Interrupt the reader inside the transaction at its byte limit.
        let marked = [marker.as_bytes(), &raw].concat();
        let truncated = marked.as_slice().take((marked.len() - 3) as u64);
        let mut pool = pool_with_capacity(1);
        let result = load_reader_with_firewall(truncated, &mut pool, None, 0, 0, 42);
        assert_eq!((result.restored, result.skipped), (0, 1));
        assert!(result.local.is_empty());
        let oversized = vec![b'0'; MAX_TRANSACTION_SIZE * 2 + 17];
        for invalid in [b"".as_slice(), b"\xff", &oversized] {
            let bytes = [marker.as_bytes(), invalid, b"\n", &raw].concat();
            // The following complete legacy row is still a peer transaction.
            assert_eq!(load(&bytes, &mut pool_with_capacity(1)).0, 1);
        }
        assert_eq!(load(&raw[..raw.len() - 1], &mut pool), (1, 0));
    }

    #[test]
    fn malformed_local_metadata_and_extra_payload_bytes_reject_the_record() {
        let tx = Arc::new(transaction(30));
        let raw = encode(std::slice::from_ref(&tx));
        for marker in [
            "#local-v1".to_owned(),
            "#local-v1 42 0x00".into(),
            format!("#local-v1 -1 {}", tx.hash()),
            format!("#local-v1 4294967296 {}", tx.hash()),
        ] {
            let bytes = [marker.as_bytes(), b"\n", &raw].concat();
            assert_eq!(load(&bytes, &mut pool_with_capacity(1)), (0, 1));
        }
        let mut padded = encode_snapshot(&[tx], 42, |_| true);
        padded.pop();
        padded.extend_from_slice(b"00\n");
        assert_eq!(load(&padded, &mut pool_with_capacity(1)), (0, 1));
    }

    #[test]
    fn duplicate_full_pool_and_firewall_rejections_never_restore_local_status() {
        use neo_system::mempool::{BlacklistDimension, TxAnomalyFirewall};

        let tx = Arc::new(transaction(30));
        let local = encode_snapshot(std::slice::from_ref(&tx), 42, |_| true);
        for first in [tx.clone(), Arc::new(transaction(31))] {
            let mut bytes = encode(&[first]);
            bytes.extend_from_slice(&local);
            assert_eq!(load(&bytes, &mut pool_with_capacity(1)), (1, 1));
        }
        let firewall = TxAnomalyFirewall::new();
        firewall.blacklist(
            BlacklistDimension::TxHash(tx.hash()),
            5000,
            "test",
            "test",
            false,
            0,
        );
        let mut pool = pool_with_capacity(1);
        let result =
            load_reader_with_firewall(local.as_slice(), &mut pool, Some(&firewall), 1, 0, 42);
        assert_eq!((result.restored, result.skipped), (0, 1));
        assert!(result.local.is_empty());
        assert_eq!(pool.count(), 0);
    }

    #[test]
    fn load_stops_when_the_pool_is_full() {
        let bytes = (30..35).map(transaction).map(Arc::new).collect::<Vec<_>>();
        let bytes = encode(&bytes);

        let mut pool = pool_with_capacity(2);
        // The three lines after the full pool are counted, not decoded.
        assert_eq!(load(&bytes, &mut pool), (2, 3));
        assert_eq!(pool.count(), 2);
    }

    #[test]
    fn read_bounded_returns_a_small_file_and_skips_an_oversized_one() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("mempool.snapshot");
        assert!(
            read_bounded(&path, 16, "mempool snapshot").is_none(),
            "a missing file is the normal first start"
        );

        std::fs::write(&path, b"abc").expect("write");
        assert_eq!(
            read_bounded(&path, 3, "mempool snapshot").as_deref(),
            Some(b"abc".as_slice()),
            "the cap is inclusive"
        );
        assert!(
            read_bounded(&path, 2, "mempool snapshot").is_none(),
            "a file over the cap is not returned"
        );
    }

    #[test]
    fn role_preview_reports_effective_snapshot_storage() {
        let mut cfg = NodeConfig::default();
        cfg.storage.backend = Some("mdbx".into());
        cfg.storage.path = Some("data".into());
        assert_eq!(cfg.role_preview()["mempool_persistence"], true);
        cfg.mempool = Some(crate::config::MempoolSection {
            persistence_path: Some("   ".into()),
            ..Default::default()
        });
        assert_eq!(cfg.role_preview()["mempool_persistence"], false);
        cfg.mempool = None;
        cfg.storage.backend = Some("memory".into());
        assert_eq!(cfg.role_preview()["mempool_persistence"], false);
        cfg.mempool = config(Path::new("explicit.snapshot")).mempool;
        assert_eq!(cfg.role_preview()["mempool_persistence"], true);
    }

    #[test]
    fn configured_path_follows_the_section_and_ignores_blank_values() {
        let section = crate::config::MempoolSection {
            persistence_path: Some("  ".to_owned()),
            ..Default::default()
        };
        let blank = NodeConfig {
            mempool: Some(section),
            ..Default::default()
        };
        assert_eq!(configured_path(&blank), None);
        assert_eq!(configured_path(&NodeConfig::default()), None);
        assert_eq!(
            configured_path(&config(Path::new("data/mempool.snapshot"))),
            Some(PathBuf::from("data/mempool.snapshot"))
        );
    }
}
