//! `Extension0` (`0xF0`) State-Sync Sidecar TCP server and Snap Sync client adapter.
//!
//! Connects [`neo_system::state_service::sidecar`] to `neo-node` so archive peers can
//! serve authenticated [`StateRangeProof`](neo_system::state_service::snap_sync::StateRangeProof)
//! chunks to joining nodes without altering any of the 23 canonical Neo N3 P2P
//! message commands.

use crate::startup::BackgroundTasks;
#[cfg(any(feature = "full", feature = "mdbx", test))]
use crate::sync::progress::{Phase, SyncKind, SyncProgress, Unit};
use anyhow::{Context, Result};
#[cfg(any(feature = "full", feature = "mdbx", test))]
use neo_primitives::UInt256;
use neo_storage::persistence::{Store, StoreCache};
#[cfg(any(feature = "full", feature = "mdbx", test))]
use neo_system::state_service::sidecar::{SidecarSyncStats, sync_state_from_sidecar_with_progress};
use neo_system::state_service::sidecar::{handle_sidecar_request, serve_sidecar_connection};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{info, warn};

/// Hard cap on simultaneous in-flight sidecar range-proof connections.
pub(crate) const MAX_SIDECAR_CONCURRENT_CONNS: usize = 16;

/// Read/write socket timeout for one sidecar exchange.
pub(crate) const SIDECAR_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Hard total wall-clock deadline for one sidecar exchange (prevents slow-trickle pinning).
pub(crate) const SIDECAR_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);

struct DeadlineStream {
    inner: std::net::TcpStream,
    deadline: std::time::Instant,
}

impl DeadlineStream {
    fn new(inner: std::net::TcpStream, total: Duration) -> Self {
        Self {
            inner,
            deadline: std::time::Instant::now() + total,
        }
    }

    fn remaining(&self) -> std::io::Result<Duration> {
        let now = std::time::Instant::now();
        if now >= self.deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "sidecar exchange deadline exceeded",
            ));
        }
        Ok((self.deadline - now).min(SIDECAR_IO_TIMEOUT))
    }
}

impl std::io::Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let rem = self.remaining()?;
        let _ = self.inner.set_read_timeout(Some(rem));
        std::io::Read::read(&mut self.inner, buf)
    }
}

impl std::io::Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let rem = self.remaining()?;
        let _ = self.inner.set_write_timeout(Some(rem));
        std::io::Write::write(&mut self.inner, buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let rem = self.remaining()?;
        let _ = self.inner.set_write_timeout(Some(rem));
        std::io::Write::flush(&mut self.inner)
    }
}

/// Default maximum range-proof chunks fetched during one `snap-sync` run.
#[cfg(any(feature = "full", feature = "mdbx"))]
pub(crate) const DEFAULT_MAX_SNAP_CHUNKS: usize = 100_000;

/// Binds and spawns the bounded `Extension0` state-sync sidecar listener on
/// `bind_addr`, tracked by `background_tasks` for cooperative shutdown.
pub(crate) async fn spawn_sidecar_server(
    bind_addr: SocketAddr,
    store: Arc<dyn Store>,
    background_tasks: &BackgroundTasks,
) -> Result<SocketAddr> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind state-sync sidecar listener on {bind_addr}"))?;
    let local_addr = listener.local_addr()?;
    let cancel = background_tasks.cancellation_token();
    let permits = Arc::new(Semaphore::new(MAX_SIDECAR_CONCURRENT_CONNS));

    background_tasks.spawn("state-sync-sidecar", async move {
        loop {
            let accepted = tokio::select! {
                _ = cancel.cancelled() => break,
                res = listener.accept() => res,
            };
            let (stream, peer_addr) = match accepted {
                Ok(pair) => pair,
                Err(err) => {
                    warn!(target: "neo::state_sync", %err, "sidecar accept failed");
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
                    }
                    continue;
                }
            };
            let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                warn!(
                    target: "neo::state_sync",
                    %peer_addr,
                    max_conns = MAX_SIDECAR_CONCURRENT_CONNS,
                    "sidecar connection limit reached; dropping peer"
                );
                drop(stream);
                continue;
            };
            let store = Arc::clone(&store);
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let Ok(std_stream) = stream.into_std() else {
                    return;
                };
                if std_stream.set_nonblocking(false).is_err() {
                    return;
                }
                let mut stream = DeadlineStream::new(std_stream, SIDECAR_TOTAL_TIMEOUT);
                if let Err(err) = serve_sidecar_connection(&mut stream, |req| {
                    let cache = StoreCache::new_from_snapshot(store.snapshot());
                    handle_sidecar_request(&cache, req)
                }) {
                    warn!(
                        target: "neo::state_sync",
                        %peer_addr,
                        error = %err,
                        "sidecar request exchange failed"
                    );
                }
            });
        }
        // Drain active blocking snapshot connections before exiting.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            permits.acquire_many(MAX_SIDECAR_CONCURRENT_CONNS as u32),
        )
        .await;
    });

    info!(
        target: "neo::state_sync",
        addr = %local_addr,
        max_conns = MAX_SIDECAR_CONCURRENT_CONNS,
        "state-sync sidecar listener enabled"
    );
    Ok(local_addr)
}

/// Streams and cryptographically verifies all state entries anchored to
/// `trusted_root` from a sidecar peer into `dst_store`.
#[cfg(any(feature = "full", feature = "mdbx", test))]
pub(crate) fn sync_from_peer(
    peer_addr: SocketAddr,
    dst_store: &Arc<dyn Store>,
    trusted_root: UInt256,
    chunk_size: u32,
    max_chunks: usize,
    timeout: Duration,
    progress: &SyncProgress,
) -> Result<SidecarSyncStats> {
    progress.begin(SyncKind::StateSidecar, Phase::RestoringState);
    sync_state_from_sidecar_with_progress(
        peer_addr,
        dst_store,
        trusted_root,
        chunk_size,
        max_chunks,
        timeout,
        |stats| {
            progress.update(
                Phase::RestoringState,
                Unit::Rows,
                stats.entries_applied as u64,
                None,
            );
        },
    )
    .map_err(|err| anyhow::anyhow!("state-sync sidecar client failed: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_storage::persistence::providers::memory_store::MemoryStore;
    use neo_storage::{SeekDirection, StorageItem, StorageKey};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sidecar_server_and_snap_sync_transfer_authenticated_state_over_tcp() {
        let src_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut expected = Vec::new();
        {
            let mut cache = StoreCache::new_from_store(src_store.clone(), false);
            for contract_id in [1i32, 2, 3] {
                for slot in 0u8..4 {
                    let key = StorageKey::new(contract_id, vec![0x10, slot]);
                    let val = vec![contract_id as u8, slot, 0xaa, 0x55];
                    expected.push((key.to_array(), val.clone()));
                    cache
                        .data_cache()
                        .try_add(key, StorageItem::from_bytes(val))
                        .expect("stage entry");
                }
            }
            cache.try_commit().expect("commit source state");
        }
        expected.sort_by(|a, b| a.0.cmp(&b.0));

        let (state_root, _) = neo_system::state_service::snap_sync::rebuild_mpt_from_plain_state(
            &src_store, 50, true,
        )
        .expect("build archive mpt");

        let tasks = BackgroundTasks::new();
        let bind: SocketAddr = "127.0.0.1:0".parse().expect("loopback");
        let addr = spawn_sidecar_server(bind, src_store, &tasks)
            .await
            .expect("spawn sidecar");

        // Multi-chunk authenticated sync (chunk_size = 4 across 12 keys => 3 chunks).
        let dst_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let trusted = state_root.root_hash;
        let dst_clone = Arc::clone(&dst_store);
        let progress = SyncProgress::recording();
        let observer = progress.clone();
        let stats = tokio::task::spawn_blocking(move || {
            sync_from_peer(
                addr,
                &dst_clone,
                trusted,
                4,
                16,
                Duration::from_secs(5),
                &observer,
            )
        })
        .await
        .expect("join sync")
        .expect("sync succeeds");
        assert!(stats.chunks_applied >= 3);
        assert_eq!(stats.entries_applied, expected.len());
        let rows: Vec<_> = progress
            .events()
            .into_iter()
            .filter(|event| event.unit == Some(Unit::Rows))
            .map(|event| {
                assert_eq!(event.kind, SyncKind::StateSidecar);
                assert_eq!(event.phase, Phase::RestoringState);
                assert_eq!(event.target_height, None);
                assert_eq!(event.total, None);
                event.done
            })
            .collect();
        assert_eq!(rows.len(), stats.chunks_applied);
        assert_eq!(&rows[..3], &[4, 8, 12]);
        assert_eq!(rows.last(), Some(&12));

        let dst_snap = dst_store.snapshot();
        let mut actual: Vec<(Vec<u8>, Vec<u8>)> = dst_snap
            .seek_limited_bytes(None, None, SeekDirection::Forward, 64)
            .into_iter()
            .filter(|(k, _)| k.len() >= 4 && i32::from_le_bytes([k[0], k[1], k[2], k[3]]) > 0)
            .collect();
        actual.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(actual, expected);

        // Requesting an unknown/tampered root fails closed.
        let mut bad_bytes = state_root.root_hash.as_bytes();
        bad_bytes[0] ^= 0xff;
        let bad_root = UInt256::from(bad_bytes);
        let bad_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let failed = SyncProgress::recording();
        let observer = failed.clone();
        let bad_res = tokio::task::spawn_blocking(move || {
            sync_from_peer(
                addr,
                &bad_store,
                bad_root,
                4,
                4,
                Duration::from_secs(5),
                &observer,
            )
        })
        .await
        .expect("join bad");
        assert!(bad_res.is_err());
        assert_eq!(failed.snapshot().unwrap().done, 0);

        assert!(tasks.shutdown(Duration::from_secs(5)).await);
    }
}
