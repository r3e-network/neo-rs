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
    state_enabled: std::sync::atomic::AtomicBool,
    state_local_enabled: std::sync::atomic::AtomicBool,
    state_local_root_index: AtomicU64,
    state_validated_root_index: AtomicU64,
    mdbx_enabled: std::sync::atomic::AtomicBool,
    mdbx_map_size_bytes: AtomicU64,
    mdbx_used_bytes: AtomicU64,
    mdbx_max_readers: AtomicU64,
    mdbx_num_readers: AtomicU64,
    deferred_relay_enabled: std::sync::atomic::AtomicBool,
    deferred_relay_pending: AtomicU64,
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
            state_enabled: std::sync::atomic::AtomicBool::new(false),
            state_local_enabled: std::sync::atomic::AtomicBool::new(false),
            state_local_root_index: AtomicU64::new(0),
            state_validated_root_index: AtomicU64::new(0),
            mdbx_enabled: std::sync::atomic::AtomicBool::new(false),
            mdbx_map_size_bytes: AtomicU64::new(0),
            mdbx_used_bytes: AtomicU64::new(0),
            mdbx_max_readers: AtomicU64::new(0),
            mdbx_num_readers: AtomicU64::new(0),
            deferred_relay_enabled: std::sync::atomic::AtomicBool::new(false),
            deferred_relay_pending: AtomicU64::new(0),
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

    pub(crate) fn update_state_and_deferred(
        &self,
        local_root_index: Option<u64>,
        validated_root_index: Option<u64>,
        deferred_pending: Option<u64>,
    ) {
        if let Some(local) = local_root_index {
            self.state_local_root_index.store(local, Ordering::Relaxed);
            self.state_local_enabled.store(true, Ordering::Release);
        } else {
            self.state_local_enabled.store(false, Ordering::Release);
        }
        match (local_root_index, validated_root_index) {
            (Some(local), Some(validated)) => {
                self.state_local_root_index.store(local, Ordering::Relaxed);
                self.state_validated_root_index
                    .store(validated, Ordering::Relaxed);
                self.state_enabled.store(true, Ordering::Release);
            }
            _ => {
                self.state_enabled.store(false, Ordering::Release);
            }
        }
        match deferred_pending {
            Some(count) => {
                self.deferred_relay_pending.store(count, Ordering::Relaxed);
                self.deferred_relay_enabled.store(true, Ordering::Release);
            }
            None => {
                self.deferred_relay_enabled.store(false, Ordering::Release);
            }
        }
    }

    pub(crate) fn update_mdbx_stats(
        &self,
        map_size_bytes: u64,
        used_bytes: u64,
        max_readers: u64,
        num_readers: u64,
    ) {
        self.mdbx_map_size_bytes
            .store(map_size_bytes, Ordering::Relaxed);
        self.mdbx_used_bytes.store(used_bytes, Ordering::Relaxed);
        self.mdbx_max_readers.store(max_readers, Ordering::Relaxed);
        self.mdbx_num_readers.store(num_readers, Ordering::Relaxed);
        self.mdbx_enabled.store(true, Ordering::Release);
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

        let mut text = format!(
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
            escape_prometheus_label(&self.name),
            escape_prometheus_label(&self.version),
            block,
            header,
            verified,
            mempool_v,
            mempool_u,
            connections,
            timeouts,
            free,
            total
        );
        if self.state_local_enabled.load(Ordering::Acquire) {
            let local = self.state_local_root_index.load(Ordering::Relaxed);
            let tip_lag = u64::from(block).saturating_sub(local);
            text.push_str(&format!(
                "\n# HELP neo_state_local_root_index Local StateService root index\n\
# TYPE neo_state_local_root_index gauge\n\
neo_state_local_root_index {local}\n\
\n# HELP neo_state_tip_lag_blocks Lag between block height and local StateService root index\n\
# TYPE neo_state_tip_lag_blocks gauge\n\
neo_state_tip_lag_blocks {tip_lag}\n"
            ));
        }
        if self.state_enabled.load(Ordering::Acquire) {
            let local = self.state_local_root_index.load(Ordering::Relaxed);
            let validated = self.state_validated_root_index.load(Ordering::Relaxed);
            let lag = local.saturating_sub(validated);
            text.push_str(&format!(
                "\n# HELP neo_state_validated_root_index Quorum-validated StateService root index\n\
# TYPE neo_state_validated_root_index gauge\n\
neo_state_validated_root_index {validated}\n\
\n# HELP neo_state_lag Lag between local and quorum-validated StateService root indices\n\
# TYPE neo_state_lag gauge\n\
neo_state_lag {lag}\n"
            ));
        }
        if self.mdbx_enabled.load(Ordering::Acquire) {
            let map_size = self.mdbx_map_size_bytes.load(Ordering::Relaxed);
            let used = self.mdbx_used_bytes.load(Ordering::Relaxed);
            let max_r = self.mdbx_max_readers.load(Ordering::Relaxed);
            let num_r = self.mdbx_num_readers.load(Ordering::Relaxed);
            text.push_str(&format!(
                "\n# HELP neo_mdbx_map_size_bytes Configured MDBX memory map ceiling in bytes\n\
# TYPE neo_mdbx_map_size_bytes gauge\n\
neo_mdbx_map_size_bytes {map_size}\n\
\n# HELP neo_mdbx_used_bytes Current MDBX allocated database bytes\n\
# TYPE neo_mdbx_used_bytes gauge\n\
neo_mdbx_used_bytes {used}\n\
\n# HELP neo_mdbx_max_readers Configured MDBX maximum reader slots\n\
# TYPE neo_mdbx_max_readers gauge\n\
neo_mdbx_max_readers {max_r}\n\
\n# HELP neo_mdbx_num_readers Currently occupied MDBX reader slots\n\
# TYPE neo_mdbx_num_readers gauge\n\
neo_mdbx_num_readers {num_r}\n"
            ));
        }
        if self.deferred_relay_enabled.load(Ordering::Acquire) {
            let pending = self.deferred_relay_pending.load(Ordering::Relaxed);
            text.push_str(&format!(
                "\n# HELP neo_deferred_relay_pending Escrowed future-dated transactions awaiting maturity\n\
# TYPE neo_deferred_relay_pending gauge\n\
neo_deferred_relay_pending {pending}\n"
            ));
        }
        text
    }
}

fn escape_prometheus_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_state_lag_and_deferred_relay_only_when_enabled() {
        let tel = Telemetry::new("neo-node", "0.26.0");
        let base = tel.export_prometheus();
        assert!(!base.contains("neo_state_lag"));
        assert!(!base.contains("neo_deferred_relay_pending"));

        tel.update_state_and_deferred(Some(120), Some(115), Some(4));
        let full = tel.export_prometheus();
        assert!(full.contains("neo_state_local_root_index 120"));
        assert!(full.contains("neo_state_validated_root_index 115"));
        assert!(full.contains("neo_state_lag 5"));
        assert!(full.contains("neo_deferred_relay_pending 4"));
    }
}
