use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Simple telemetry collector for node metrics
pub(crate) struct Telemetry {
    name: String,
    version: String,
    block_height: AtomicU32,
    header_height: AtomicU32,
    verified_height: AtomicU32,
    mempool_verified: AtomicUsize,
    mempool_unverified: AtomicUsize,
    connection_count: AtomicUsize,
    timeout_count: AtomicU64,
    storage_free_bytes: AtomicU64,
    storage_total_bytes: AtomicU64,
}

impl Telemetry {
    pub(crate) fn new(name: &str, version: &str) -> Self {
        Self {
            name: name.to_string(),
            version: version.to_string(),
            block_height: AtomicU32::new(0),
            header_height: AtomicU32::new(0),
            verified_height: AtomicU32::new(0),
            mempool_verified: AtomicUsize::new(0),
            mempool_unverified: AtomicUsize::new(0),
            connection_count: AtomicUsize::new(0),
            timeout_count: AtomicU64::new(0),
            storage_free_bytes: AtomicU64::new(0),
            storage_total_bytes: AtomicU64::new(0),
        }
    }

    pub(crate) fn update_heights(&self, block: u32, header: u32, verified: u32) {
        self.block_height.store(block, Ordering::Relaxed);
        self.header_height.store(header, Ordering::Relaxed);
        self.verified_height.store(verified, Ordering::Relaxed);
    }

    pub(crate) fn update_mempool(&self, verified: usize, unverified: usize) {
        self.mempool_verified.store(verified, Ordering::Relaxed);
        self.mempool_unverified.store(unverified, Ordering::Relaxed);
    }

    pub(crate) fn update_connections(&self, count: usize) {
        self.connection_count.store(count, Ordering::Relaxed);
    }

    pub(crate) fn update_timeouts(&self, count: u64) {
        self.timeout_count.store(count, Ordering::Relaxed);
    }

    pub(crate) fn update_storage(&self, free_bytes: u64, total_bytes: u64) {
        self.storage_free_bytes.store(free_bytes, Ordering::Relaxed);
        self.storage_total_bytes
            .store(total_bytes, Ordering::Relaxed);
    }

    pub(crate) fn export_prometheus(&self) -> String {
        let block = self.block_height.load(Ordering::Relaxed);
        let header = self.header_height.load(Ordering::Relaxed);
        let verified = self.verified_height.load(Ordering::Relaxed);
        let mempool_v = self.mempool_verified.load(Ordering::Relaxed);
        let mempool_u = self.mempool_unverified.load(Ordering::Relaxed);
        let connections = self.connection_count.load(Ordering::Relaxed);
        let timeouts = self.timeout_count.load(Ordering::Relaxed);
        let free = self.storage_free_bytes.load(Ordering::Relaxed);
        let total = self.storage_total_bytes.load(Ordering::Relaxed);

        format!(
            r#"# HELP neo_node_info Node information
# TYPE neo_node_info gauge
neo_node_info{{name="{}",version="{}"}} 1

# HELP neo_block_height Current block height
# TYPE neo_block_height gauge
neo_block_height {}

# HELP neo_header_height Current header height
# TYPE neo_header_height gauge
neo_header_height {}

# HELP neo_verified_height Current verified height
# TYPE neo_verified_height gauge
neo_verified_height {}

# HELP neo_mempool_verified Verified transactions in mempool
# TYPE neo_mempool_verified gauge
neo_mempool_verified {}

# HELP neo_mempool_unverified Unverified transactions in mempool
# TYPE neo_mempool_unverified gauge
neo_mempool_unverified {}

# HELP neo_connections Active P2P connections
# TYPE neo_connections gauge
neo_connections {}

# HELP neo_timeouts_total Total timeout count
# TYPE neo_timeouts_total counter
neo_timeouts_total {}

# HELP neo_storage_free_bytes Free space on the volume holding the storage path, in bytes
# TYPE neo_storage_free_bytes gauge
neo_storage_free_bytes {}

# HELP neo_storage_total_bytes Size of the volume holding the storage path, in bytes
# TYPE neo_storage_total_bytes gauge
neo_storage_total_bytes {}
"#,
            self.name,
            self.version,
            block,
            header,
            verified,
            mempool_v,
            mempool_u,
            connections,
            timeouts,
            free,
            total
        )
    }
}
