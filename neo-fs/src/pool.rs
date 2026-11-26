//! Flat NeoFS node pool with the neo-go helper's timeout constants
//! (`pool.New(pool.NewFlatNodeParams(addresses), signer, params)` shape).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Default timeout for NeoFS requests (neo-go `DefaultTimeout`).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Default timeout used to establish connections with NeoFS storage nodes
/// (neo-go `DefaultDialTimeout`).
pub const DEFAULT_DIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for NeoFS streams; intentionally large to survive heavy
/// SEARCH requests (neo-go `DefaultStreamTimeout`).
pub const DEFAULT_STREAM_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Timeout for the request that decides whether a storage node is alive
/// (neo-go `DefaultHealthcheckTimeout`).
pub const DEFAULT_HEALTHCHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Default number of workers downloading objects (neo-go
/// `DefaultDownloaderWorkersCount`).
pub const DEFAULT_DOWNLOADER_WORKERS_COUNT: usize = 500;

/// Default size of the batch to upload in parallel (neo-go
/// `DefaultBatchSize`).
pub const DEFAULT_BATCH_SIZE: usize = 128_000;

/// Default attribute name for block objects (neo-go `DefaultBlockAttribute`).
pub const DEFAULT_BLOCK_ATTRIBUTE: &str = "Block";

/// Default attribute name for state objects (neo-go `DefaultStateAttribute`).
pub const DEFAULT_STATE_ATTRIBUTE: &str = "State";

/// Default attribute name for state object witnesses (neo-go
/// `DefaultWitnessAttribute`).
pub const DEFAULT_WITNESS_ATTRIBUTE: &str = "Witness";

/// Default attribute name for the stateroot field of a state object (neo-go
/// `DefaultStateRootAttribute`).
pub const DEFAULT_STATE_ROOT_ATTRIBUTE: &str = "StateRoot";

/// Number of contract storage key-value objects flushed to the node's DB in
/// one batch (neo-go `DefaultKVBatchSize`).
pub const DEFAULT_KV_BATCH_SIZE: usize = 1_000;

/// Number of objects to search in one batch (neo-go
/// `DefaultSearchBatchSize`).
pub const DEFAULT_SEARCH_BATCH_SIZE: usize = 1_000;

/// Pool configuration (mirrors the neo-go helper's pool options).
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Storage node gRPC endpoints, e.g. `grpc://node1.frostfs.info:8080`.
    pub addresses: Vec<String>,
    /// Timeout for establishing a connection.
    pub dial_timeout: Duration,
    /// Timeout for stream operations.
    pub stream_timeout: Duration,
    /// Timeout for the healthcheck request.
    pub healthcheck_timeout: Duration,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            addresses: Vec::new(),
            dial_timeout: DEFAULT_DIAL_TIMEOUT,
            stream_timeout: DEFAULT_STREAM_TIMEOUT,
            healthcheck_timeout: DEFAULT_HEALTHCHECK_TIMEOUT,
        }
    }
}

/// Round-robin pool over a flat list of NeoFS storage nodes. Requests that
/// fail call [`Pool::rotate`] so the next attempt lands on another node.
#[derive(Debug)]
pub struct Pool {
    config: Arc<PoolConfig>,
    current: AtomicUsize,
}

impl Pool {
    /// Creates a pool from endpoint addresses (neo-go
    /// `pool.New(NewFlatNodeParams(...))`; rejects an empty list the way the
    /// SDK rejects a nil node list).
    pub fn new(addresses: Vec<String>) -> Result<Self, crate::error::NeoFsError> {
        let trimmed: Vec<String> = addresses
            .into_iter()
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();
        if trimmed.is_empty() {
            return Err(crate::error::NeoFsError::Client(
                "address is empty".to_string(),
            ));
        }
        Ok(Self {
            config: Arc::new(PoolConfig {
                addresses: trimmed,
                ..PoolConfig::default()
            }),
            current: AtomicUsize::new(0),
        })
    }

    /// Creates a pool with an explicit configuration.
    pub fn with_config(config: PoolConfig) -> Result<Self, crate::error::NeoFsError> {
        if config.addresses.is_empty() {
            return Err(crate::error::NeoFsError::Client(
                "address is empty".to_string(),
            ));
        }
        Ok(Self {
            config: Arc::new(config),
            current: AtomicUsize::new(0),
        })
    }

    /// Immutable pool configuration.
    pub fn config(&self) -> &PoolConfig {
        &self.config
    }

    /// Number of nodes in the pool.
    pub fn len(&self) -> usize {
        self.config.addresses.len()
    }

    /// Whether the pool has any node.
    pub fn is_empty(&self) -> bool {
        self.config.addresses.is_empty()
    }

    /// The endpoint that the next request should target.
    #[must_use]
    pub fn current_endpoint(&self) -> &str {
        let index = self.current.load(Ordering::Relaxed) % self.config.addresses.len();
        &self.config.addresses[index]
    }

    /// Marks the current node as failed and advances to the next one
    /// (neo-go's pool shifts to another node on error).
    pub fn rotate(&self) -> &str {
        let next = (self.current.fetch_add(1, Ordering::Relaxed) + 1) % self.config.addresses.len();
        &self.config.addresses[next]
    }
}
