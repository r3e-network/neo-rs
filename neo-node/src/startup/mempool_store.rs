//! Mempool persistence: the pooled transactions survive a clean restart.
//!
//! Bitcoin Core's `-persistmempool`. The pool is written on a clean shutdown and
//! read back at the next start, after any bootstrap that moves the chain and
//! before the P2P node connects. Nothing here trusts the file: every
//! transaction goes into the unverified set and is verified again against the
//! current chain, so a snapshot that is stale, truncated or edited costs
//! verification work only, which the pool's capacity bounds.

use crate::config::NodeConfig;
use neo_crypto::Hex;
use neo_io::{BinaryWriter, Serializable};
use neo_mempool::MemoryPool;
use neo_protocol::payloads::transaction::Transaction;
use neo_system::NeoSystem;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};

/// Upper bound on a snapshot the node is willing to read. A pool of 50,000
/// transactions is a few MiB of hex; anything near this is not a snapshot.
const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024 * 1024;

/// Reads the snapshot into the unverified set. A missing file is the normal
/// first start; an unreadable or oversized one is reported and skipped.
pub(crate) fn restore_mempool(node_config: &NodeConfig, system: &Arc<NeoSystem>) {
    let Some(path) = configured_path(node_config) else {
        return;
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            warn!(
                target: "neo",
                path = %path.display(),
                %error,
                "mempool snapshot not read; starting with an empty pool"
            );
            return;
        }
    };
    if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
        warn!(
            target: "neo",
            path = %path.display(),
            bytes = bytes.len(),
            "mempool snapshot is larger than the node reads; starting with an empty pool"
        );
        return;
    }
    let mempool = system.mempool();
    let (restored, skipped) = {
        let mut pool = mempool.lock();
        load(&bytes, &mut pool)
    };
    info!(
        target: "neo",
        path = %path.display(),
        restored,
        skipped,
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
    let bytes = encode(&transactions);
    if let Err(error) = write_snapshot(&path, &bytes) {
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

fn configured_path(node_config: &NodeConfig) -> Option<PathBuf> {
    node_config
        .mempool
        .as_ref()?
        .persistence_path
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
}

/// One transaction per line, as the hex of its full encoding, so the file can
/// be inspected with the same tools that read `getrawtransaction`.
fn encode(transactions: &[Arc<Transaction>]) -> Vec<u8> {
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
        out.extend_from_slice(Hex::encode(writer.into_bytes()).as_bytes());
        out.push(b'\n');
    }
    out
}

/// Returns `(restored, skipped)`. Reading stops at the first transaction the
/// full pool refuses, so the rest of the file is left for the next start.
fn load(bytes: &[u8], pool: &mut MemoryPool) -> (usize, usize) {
    let text = String::from_utf8_lossy(bytes);
    let (mut restored, mut skipped) = (0, 0);
    for line in text.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        let decoded = Hex::decode(line)
            .ok()
            .and_then(|raw| Transaction::from_bytes(&raw).ok());
        let Some(transaction) = decoded else {
            skipped += 1;
            continue;
        };
        if pool.contains_key(&transaction.hash()) || !pool.insert_unverified(transaction) {
            skipped += 1;
            continue;
        }
        restored += 1;
    }
    (restored, skipped)
}

/// Writes a snapshot beside the configured file and renames it into place,
/// so a crash mid-write leaves the previous snapshot whole. Shared with the
/// ban list, which is written the same way.
pub(super) fn write_snapshot(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::{UInt160, WitnessScope};
    use neo_protocol::ProtocolSettings;
    use neo_protocol::payloads::{Signer, Witness};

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
        let mut settings = ProtocolSettings::default();
        settings.memory_pool_max_transactions = capacity as i32;
        MemoryPool::new(&settings)
    }

    fn config(path: &Path) -> NodeConfig {
        let mut config = NodeConfig::default();
        let mut section = crate::config::MempoolSection::default();
        section.persistence_path = Some(path.to_string_lossy().into_owned());
        config.mempool = Some(section);
        config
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
    fn load_stops_when_the_pool_is_full() {
        let bytes = (30..33).map(transaction).map(Arc::new).collect::<Vec<_>>();
        let bytes = encode(&bytes);

        let mut pool = pool_with_capacity(2);
        assert_eq!(load(&bytes, &mut pool), (2, 1));
        assert_eq!(pool.count(), 2);
    }

    #[test]
    fn write_replaces_the_previous_snapshot_and_creates_the_directory() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("nested").join("mempool.snapshot");

        write_snapshot(&path, b"first\n").expect("first write");
        write_snapshot(&path, b"second\n").expect("second write");

        assert_eq!(std::fs::read(&path).expect("read"), b"second\n");
        assert!(!path.with_extension("tmp").exists());
    }

    #[test]
    fn configured_path_follows_the_section_and_ignores_blank_values() {
        let mut blank = NodeConfig::default();
        let mut section = crate::config::MempoolSection::default();
        section.persistence_path = Some("  ".to_owned());
        blank.mempool = Some(section);
        assert_eq!(configured_path(&blank), None);
        assert_eq!(configured_path(&NodeConfig::default()), None);
        assert_eq!(
            configured_path(&config(Path::new("data/mempool.snapshot"))),
            Some(PathBuf::from("data/mempool.snapshot"))
        );
    }
}
