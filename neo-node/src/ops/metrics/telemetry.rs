use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

/// Values published together after a single iteration of the metrics pump.
#[derive(Clone, Copy, Default)]
pub(crate) struct NodeMetrics {
    pub(crate) block_height: u32,
    pub(crate) header_height: u32,
    pub(crate) verified_height: u32,
    pub(crate) mempool_counts: Option<(usize, usize)>,
    pub(crate) connection_count: usize,
    pub(crate) local_root_index: Option<u64>,
    pub(crate) validated_root_index: Option<u64>,
    pub(crate) deferred_pending: Option<u64>,
    pub(crate) application_logs_height: Option<u64>,
    pub(crate) application_logs_errors: Option<u64>,
    pub(crate) tokens_tracker_height: Option<u64>,
    pub(crate) tokens_tracker_errors: Option<u64>,
    pub(crate) tracked_local_txs: u64,
    pub(crate) admission_witness_timeouts: u64,
    pub(crate) witness_bans: (usize, neo_system::mempool::tx_firewall::WitnessBanTotals),
}

/// Simple telemetry collector for node metrics
pub(crate) struct Telemetry {
    name: String,
    version: String,
    node: parking_lot::Mutex<NodeMetrics>,
    timeout_count: AtomicU64,
    storage_free_bytes: AtomicU64,
    storage_total_bytes: AtomicU64,
    mdbx_enabled: std::sync::atomic::AtomicBool,
    mdbx_map_size_bytes: AtomicU64,
    mdbx_used_bytes: AtomicU64,
    mdbx_max_readers: AtomicU64,
    mdbx_num_readers: AtomicU64,
    consensus_commits_total: AtomicU64,
    consensus_last_commit_unix_secs: AtomicU64,
    consensus_primary_proposals_total: AtomicU64,
    consensus_view_changes_total: AtomicU64,
    // One event may arrive during a scrape. Its height and view must agree.
    last_consensus_event: AtomicU64,
    securesign_rpcs_total: AtomicU64,
    securesign_errors_total: AtomicU64,
    securesign_slow_rpcs_total: AtomicU64,
    securesign_duration_ms_sum: AtomicU64,
    securesign_last_duration_ms: AtomicU64,
    securesign_keepalive_ok: std::sync::atomic::AtomicBool,
    mempool_rebroadcasts_total: AtomicU64,
}

impl Telemetry {
    pub(crate) fn new(name: &str, version: &str) -> Self {
        Self {
            name: name.to_string(),
            version: version.to_string(),
            node: parking_lot::Mutex::default(),
            timeout_count: AtomicU64::new(0),
            storage_free_bytes: AtomicU64::new(0),
            storage_total_bytes: AtomicU64::new(0),
            mdbx_enabled: std::sync::atomic::AtomicBool::new(false),
            mdbx_map_size_bytes: AtomicU64::new(0),
            mdbx_used_bytes: AtomicU64::new(0),
            mdbx_max_readers: AtomicU64::new(0),
            mdbx_num_readers: AtomicU64::new(0),
            consensus_commits_total: AtomicU64::new(0),
            consensus_last_commit_unix_secs: AtomicU64::new(0),
            consensus_primary_proposals_total: AtomicU64::new(0),
            consensus_view_changes_total: AtomicU64::new(0),
            last_consensus_event: AtomicU64::new(0),
            securesign_rpcs_total: AtomicU64::new(0),
            securesign_errors_total: AtomicU64::new(0),
            securesign_slow_rpcs_total: AtomicU64::new(0),
            securesign_duration_ms_sum: AtomicU64::new(0),
            securesign_last_duration_ms: AtomicU64::new(0),
            securesign_keepalive_ok: std::sync::atomic::AtomicBool::new(false),
            mempool_rebroadcasts_total: AtomicU64::new(0),
        }
    }

    pub(crate) fn record_mempool_rebroadcast(&self, count: u64) {
        self.mempool_rebroadcasts_total
            .fetch_add(count, Ordering::Relaxed);
    }

    fn record_consensus_event(&self, height: u32, view: u8) {
        let event = (u64::from(height) << u8::BITS) | u64::from(view);
        self.last_consensus_event.store(event, Ordering::Relaxed);
    }

    pub(crate) fn record_consensus_commit(&self, block_index: u32, view: u8, now_unix_secs: u64) {
        self.consensus_commits_total.fetch_add(1, Ordering::Relaxed);
        self.consensus_last_commit_unix_secs
            .store(now_unix_secs, Ordering::Relaxed);
        self.record_consensus_event(block_index, view);
    }

    pub(crate) fn record_consensus_primary_proposal(&self, block_index: u32, view: u8) {
        self.consensus_primary_proposals_total
            .fetch_add(1, Ordering::Relaxed);
        self.record_consensus_event(block_index, view);
    }

    pub(crate) fn record_consensus_view_change(&self, block_index: u32, new_view: u8) {
        self.consensus_view_changes_total
            .fetch_add(1, Ordering::Relaxed);
        self.record_consensus_event(block_index, new_view);
    }

    pub(crate) fn record_securesign_rpc(&self, duration_ms: u64, ok: bool, slow: bool) {
        self.securesign_rpcs_total.fetch_add(1, Ordering::Relaxed);
        if !ok {
            self.securesign_errors_total.fetch_add(1, Ordering::Relaxed);
        }
        if slow {
            self.securesign_slow_rpcs_total
                .fetch_add(1, Ordering::Relaxed);
        }
        self.securesign_duration_ms_sum
            .fetch_add(duration_ms, Ordering::Relaxed);
        self.securesign_last_duration_ms
            .store(duration_ms, Ordering::Relaxed);
    }

    pub(crate) fn record_securesign_keepalive(&self, ok: bool) {
        self.securesign_keepalive_ok.store(ok, Ordering::Relaxed);
    }

    pub(crate) fn publish(&self, mut sample: NodeMetrics) {
        let mut current = self.node.lock();
        // Pool contention provides no new observation. Retain the previous pair.
        sample.mempool_counts = sample.mempool_counts.or(current.mempool_counts);
        *current = sample;
    }

    pub(crate) fn update_timeouts(&self, count: u64) {
        self.timeout_count.store(count, Ordering::Relaxed);
    }

    pub(crate) fn update_storage(&self, free_bytes: u64, total_bytes: u64) {
        self.storage_free_bytes.store(free_bytes, Ordering::Relaxed);
        self.storage_total_bytes
            .store(total_bytes, Ordering::Relaxed);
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
        // Copy once and release the guard before formatting or allocating.
        let node = *self.node.lock();
        let (mempool_v, mempool_u) = node.mempool_counts.unwrap_or_default();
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
            node.block_height,
            node.header_height,
            node.verified_height,
            mempool_v,
            mempool_u,
            node.connection_count,
            timeouts,
            free,
            total
        );
        if let Some(local) = node.local_root_index {
            let _ = writeln!(
                text,
                "\n# HELP neo_state_local_root_index Local StateService root index\n\
# TYPE neo_state_local_root_index gauge\n\
neo_state_local_root_index {local}"
            );
            if let Some(tip_lag) = u64::from(node.block_height).checked_sub(local) {
                let _ = writeln!(
                    text,
                    "\n# HELP neo_state_tip_lag_blocks Lag between block height and local StateService root index\n\
# TYPE neo_state_tip_lag_blocks gauge\n\
neo_state_tip_lag_blocks {tip_lag}"
                );
            }
        }
        if let (Some(local), Some(validated)) = (node.local_root_index, node.validated_root_index) {
            let _ = writeln!(
                text,
                "\n# HELP neo_state_validated_root_index Quorum-validated StateService root index\n\
# TYPE neo_state_validated_root_index gauge\n\
neo_state_validated_root_index {validated}"
            );
            if let Some(lag) = local.checked_sub(validated) {
                let _ = writeln!(
                    text,
                    "\n# HELP neo_state_lag Lag between local and quorum-validated StateService root indices\n\
# TYPE neo_state_lag gauge\n\
neo_state_lag {lag}"
                );
            }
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
\n# HELP neo_mdbx_max_readers Effective MDBX environment reader slot limit\n\
# TYPE neo_mdbx_max_readers gauge\n\
neo_mdbx_max_readers {max_r}\n\
\n# HELP neo_mdbx_num_readers MDBX reader slot high-water mark\n\
# TYPE neo_mdbx_num_readers gauge\n\
neo_mdbx_num_readers {num_r}\n"
            ));
        }
        if let Some(pending) = node.deferred_pending {
            text.push_str(&format!(
                "\n# HELP neo_deferred_relay_pending Escrowed future-dated transactions awaiting maturity\n\
# TYPE neo_deferred_relay_pending gauge\n\
neo_deferred_relay_pending {pending}\n"
            ));
        }
        if let Some(app_h) = node.application_logs_height {
            let _ = writeln!(
                text,
                "\n# HELP neo_application_logs_height Highest block height durably indexed by ApplicationLogs\n\
# TYPE neo_application_logs_height gauge\n\
neo_application_logs_height {app_h}"
            );
        }
        if let Some(app_errs) = node.application_logs_errors {
            let _ = writeln!(
                text,
                "\n# HELP neo_application_logs_errors_total Total ApplicationLogs handler errors or panics since startup\n\
# TYPE neo_application_logs_errors_total counter\n\
neo_application_logs_errors_total {app_errs}"
            );
        }
        if let Some(tok_h) = node.tokens_tracker_height {
            let _ = writeln!(
                text,
                "\n# HELP neo_tokens_tracker_height Highest block height indexed by TokensTracker\n\
# TYPE neo_tokens_tracker_height gauge\n\
neo_tokens_tracker_height {tok_h}"
            );
        }
        if let Some(tok_errs) = node.tokens_tracker_errors {
            let _ = writeln!(
                text,
                "\n# HELP neo_tokens_tracker_errors_total Total TokensTracker handler errors or panics since startup\n\
# TYPE neo_tokens_tracker_errors_total counter\n\
neo_tokens_tracker_errors_total {tok_errs}"
            );
        }
        let rebroadcasts = self.mempool_rebroadcasts_total.load(Ordering::Relaxed);
        let tracked_local = node.tracked_local_txs;
        let _ = writeln!(
            text,
            "\n# HELP neo_mempool_tracked_local_txs Locally submitted pending transactions tracked for automatic rebroadcast\n\
# TYPE neo_mempool_tracked_local_txs gauge\n\
neo_mempool_tracked_local_txs {tracked_local}\n\
\n# HELP neo_mempool_rebroadcasts_total Total periodic Inv(Transaction) rebroadcasts emitted for locally submitted pending transactions\n\
# TYPE neo_mempool_rebroadcasts_total counter\n\
neo_mempool_rebroadcasts_total {rebroadcasts}"
        );
        let (active, bans) = node.witness_bans;
        let _ = writeln!(
            text,
            "\n# HELP neo_mempool_admission_witness_timeouts_total Admission attempts that reached the local witness verification deadline\n\
# TYPE neo_mempool_admission_witness_timeouts_total counter\n\
neo_mempool_admission_witness_timeouts_total {}\n\
\n# HELP neo_mempool_witness_ban_hits_total Checks deferred by an active local witness cooldown including preflight\n\
# TYPE neo_mempool_witness_ban_hits_total counter\n\
neo_mempool_witness_ban_hits_total {}\n\
\n# HELP neo_mempool_witness_bans_active Signed transaction encodings currently on local witness cooldown\n\
# TYPE neo_mempool_witness_bans_active gauge\n\
neo_mempool_witness_bans_active {active}\n\
\n# HELP neo_mempool_witness_bans_total New local witness cooldowns by verification stage\n\
# TYPE neo_mempool_witness_bans_total counter",
            node.admission_witness_timeouts, bans.hits
        );
        for (stage, total) in bans.by_stage() {
            let _ = writeln!(
                text,
                "neo_mempool_witness_bans_total{{stage=\"{stage}\"}} {total}"
            );
        }
        let commits = self.consensus_commits_total.load(Ordering::Relaxed);
        let last_commit = self.consensus_last_commit_unix_secs.load(Ordering::Relaxed);
        let proposals = self
            .consensus_primary_proposals_total
            .load(Ordering::Relaxed);
        let view_changes = self.consensus_view_changes_total.load(Ordering::Relaxed);
        let event = self.last_consensus_event.load(Ordering::Relaxed);
        let height = event >> u8::BITS;
        let view = event & u64::from(u8::MAX);
        let rpcs = self.securesign_rpcs_total.load(Ordering::Relaxed);
        let errs = self.securesign_errors_total.load(Ordering::Relaxed);
        let slow = self.securesign_slow_rpcs_total.load(Ordering::Relaxed);
        let dur_sum = self.securesign_duration_ms_sum.load(Ordering::Relaxed);
        let last_dur = self.securesign_last_duration_ms.load(Ordering::Relaxed);
        let keepalive = u8::from(self.securesign_keepalive_ok.load(Ordering::Relaxed));
        text.push_str(&format!(
            "\n# HELP neo_consensus_commits_total Total dBFT Commit messages queued locally by this validator\n\
# TYPE neo_consensus_commits_total counter\n\
neo_consensus_commits_total {commits}\n\
\n# HELP neo_consensus_last_commit_timestamp_seconds Unix timestamp of the latest locally queued dBFT Commit\n\
# TYPE neo_consensus_last_commit_timestamp_seconds gauge\n\
neo_consensus_last_commit_timestamp_seconds {last_commit}\n\
\n# HELP neo_consensus_primary_proposals_total Total dBFT PrepareRequest proposals queued locally as primary\n\
# TYPE neo_consensus_primary_proposals_total counter\n\
neo_consensus_primary_proposals_total {proposals}\n\
\n# HELP neo_consensus_view_changes_total Total dBFT view changes observed by this validator\n\
# TYPE neo_consensus_view_changes_total counter\n\
neo_consensus_view_changes_total {view_changes}\n\
\n# HELP neo_consensus_height Block height of the last local dBFT event (queued Commit, queued PrepareRequest or view change)\n\
# TYPE neo_consensus_height gauge\n\
neo_consensus_height {height}\n\
\n# HELP neo_consensus_view View number of the last local dBFT event (queued Commit, queued PrepareRequest or view change)\n\
# TYPE neo_consensus_view gauge\n\
neo_consensus_view {view}\n\
\n# HELP neo_securesign_rpcs_total Total SecureSign remote signing RPCs attempted\n\
# TYPE neo_securesign_rpcs_total counter\n\
neo_securesign_rpcs_total {rpcs}\n\
\n# HELP neo_securesign_errors_total Total SecureSign remote signing RPC errors\n\
# TYPE neo_securesign_errors_total counter\n\
neo_securesign_errors_total {errs}\n\
\n# HELP neo_securesign_slow_rpcs_total Total SecureSign RPCs exceeding slow threshold\n\
# TYPE neo_securesign_slow_rpcs_total counter\n\
neo_securesign_slow_rpcs_total {slow}\n\
\n# HELP neo_securesign_rpc_duration_ms_sum Cumulative SecureSign signing RPC latency in milliseconds\n\
# TYPE neo_securesign_rpc_duration_ms_sum counter\n\
neo_securesign_rpc_duration_ms_sum {dur_sum}\n\
\n# HELP neo_securesign_last_rpc_duration_ms Latency of the most recent SecureSign RPC in milliseconds\n\
# TYPE neo_securesign_last_rpc_duration_ms gauge\n\
neo_securesign_last_rpc_duration_ms {last_dur}\n\
\n# HELP neo_securesign_keepalive_up 1 when the latest SecureSign readiness/keepalive probe returned Single\n\
# TYPE neo_securesign_keepalive_up gauge\n\
neo_securesign_keepalive_up {keepalive}\n"
        ));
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
    fn witness_ban_metrics_export_only_fixed_stages_and_keep_totals_after_expiry() {
        use neo_protocol::payloads::{Signer, Transaction, Witness};
        use neo_system::mempool::TxAnomalyFirewall;
        use neo_system::mempool::tx_firewall::{WITNESS_BAN_TTL_MS, WitnessPhase};
        let tel = Telemetry::new("neo-node", "1.0.0");
        let firewall = TxAnomalyFirewall::new();
        let mut tx = Transaction::new();
        tx.set_signers(vec![Signer::new(
            neo_primitives::UInt160::zero(),
            neo_primitives::WitnessScope::NONE,
        )]);
        tx.set_valid_until_block(42);
        tx.set_script(vec![0x11]);
        tx.set_witnesses(vec![Witness::empty()]);
        for (nonce, phase) in [
            WitnessPhase::Admission,
            WitnessPhase::Reverification,
            WitnessPhase::Reverification,
            WitnessPhase::Proposal,
            WitnessPhase::Proposal,
            WitnessPhase::Proposal,
        ]
        .into_iter()
        .enumerate()
        {
            tx.set_nonce(nonce as u32);
            firewall.record_witness_timeout(&tx, phase, 100).unwrap();
        }
        for _ in 0..3 {
            assert!(firewall.check_transaction(&tx, 100).is_some());
        }
        for (now, active) in [(100, 6), (100 + WITNESS_BAN_TTL_MS, 0)] {
            tel.publish(NodeMetrics {
                admission_witness_timeouts: 4,
                witness_bans: firewall.witness_ban_metrics(now),
                ..Default::default()
            });
            let text = tel.export_prometheus();
            assert!(text.contains("# TYPE neo_mempool_witness_ban_hits_total counter\n"));
            assert!(text.contains("\nneo_mempool_witness_ban_hits_total 3\n"));
            assert!(text.contains("# TYPE neo_mempool_witness_bans_active gauge\n"));
            assert!(text.contains(&format!("\nneo_mempool_witness_bans_active {active}\n")));
            assert!(text.contains("# TYPE neo_mempool_admission_witness_timeouts_total counter\n"));
            assert!(text.contains("\nneo_mempool_admission_witness_timeouts_total 4\n"));
            assert!(text.contains("# TYPE neo_mempool_witness_bans_total counter\n"));
            let lines: Vec<_> = text
                .lines()
                .filter(|line| line.starts_with("neo_mempool_witness_bans_total"))
                .collect();
            assert_eq!(
                lines,
                [
                    "neo_mempool_witness_bans_total{stage=\"admission\"} 1",
                    "neo_mempool_witness_bans_total{stage=\"reverification\"} 2",
                    "neo_mempool_witness_bans_total{stage=\"proposal\"} 3",
                ]
            );
        }
    }

    #[test]
    fn mdbx_reader_gauges_report_environment_capacity_and_high_water_mark() {
        let tel = Telemetry::new("neo-node", "1.0.0");
        assert!(!tel.export_prometheus().contains("neo_mdbx_num_readers"));
        tel.update_mdbx_stats(4096, 1024, 112, 87);
        let text = tel.export_prometheus();
        assert!(text.contains(
            "# HELP neo_mdbx_max_readers Effective MDBX environment reader slot limit\n"
        ));
        assert!(text.contains("# HELP neo_mdbx_num_readers MDBX reader slot high-water mark\n"));
        assert!(text.contains("neo_mdbx_max_readers 112\n"));
        assert!(text.contains("neo_mdbx_num_readers 87\n"));
    }

    #[test]
    fn state_scrapes_observe_one_complete_update() {
        let tel = Telemetry::new("neo-node", "1.0.0");
        let publish = |block: u32| {
            tel.publish(NodeMetrics {
                block_height: block,
                header_height: block + 1,
                verified_height: block - 1,
                mempool_counts: Some((block as usize, block as usize + 1)),
                connection_count: block as usize + 2,
                local_root_index: Some(u64::from(block - 2)),
                validated_root_index: Some(u64::from(block - 5)),
                deferred_pending: Some(u64::from(block - 3)),
                application_logs_height: None,
                application_logs_errors: None,
                tokens_tracker_height: None,
                tokens_tracker_errors: None,
                tracked_local_txs: 0,
                admission_witness_timeouts: 0,
                witness_bans: Default::default(),
            });
        };
        publish(100);
        let first = tel.export_prometheus();
        publish(200);
        let second = tel.export_prometheus();
        assert!(first.contains("neo_state_validated_root_index 95\n"));
        assert!(second.contains("neo_deferred_relay_pending 197\n"));
        for sample in [&first, &second] {
            assert!(sample.contains("neo_state_tip_lag_blocks 2\n"));
            assert!(sample.contains("neo_state_lag 3\n"));
        }

        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..100_000 {
                    publish(100);
                    publish(200);
                }
            });
            start.wait();
            let mut mixed = 0;
            for _ in 0..8000 {
                let text = tel.export_prometheus();
                if text != first && text != second {
                    mixed += 1;
                }
            }
            assert_eq!(mixed, 0, "scrapes must not combine multiple polls");
        });
    }

    #[test]
    fn state_lag_gauges_require_ordered_observations() {
        let tel = Telemetry::new("neo-node", "1.0.0");
        let mut sample = NodeMetrics {
            block_height: 100,
            header_height: 100,
            verified_height: 100,
            local_root_index: Some(101),
            validated_root_index: Some(102),
            ..Default::default()
        };
        tel.publish(sample);
        let reversed = tel.export_prometheus();
        assert!(reversed.contains("neo_state_local_root_index 101\n"));
        assert!(reversed.contains("neo_state_validated_root_index 102\n"));
        assert!(!reversed.contains("neo_state_tip_lag_blocks"));
        assert!(!reversed.contains("neo_state_lag"));
        sample.local_root_index = Some(100);
        sample.validated_root_index = Some(100);
        tel.publish(sample);
        let equal = tel.export_prometheus();
        assert!(equal.contains("neo_state_tip_lag_blocks 0\n"));
        assert!(equal.contains("neo_state_lag 0\n"));
    }

    #[test]
    fn exports_state_lag_and_deferred_relay_only_when_enabled() {
        let tel = Telemetry::new("neo-node", "1.0.0");
        let base = tel.export_prometheus();
        assert!(!base.contains("neo_state_lag"));
        assert!(!base.contains("neo_deferred_relay_pending"));

        tel.publish(NodeMetrics {
            local_root_index: Some(120),
            validated_root_index: Some(115),
            deferred_pending: Some(4),
            ..Default::default()
        });
        let full = tel.export_prometheus();
        assert!(full.contains("neo_state_local_root_index 120"));
        assert!(full.contains("neo_state_validated_root_index 115"));
        assert!(full.contains("neo_state_lag 5"));
        assert!(full.contains("neo_deferred_relay_pending 4"));
    }

    #[test]
    fn height_and_view_describe_the_last_local_event_even_between_rounds() {
        let tel = Telemetry::new("neo-node", "1.0.0");
        let check =
            |height: u32, view: u8| {
                let body = tel.export_prometheus();
                assert!(body.contains(&format!("\nneo_consensus_height {height}\n")));
                assert!(body.contains(&format!("\nneo_consensus_view {view}\n")));
                assert!(body.contains(
                    "# HELP neo_consensus_height Block height of the last local dBFT event"
                ));
                assert!(body.contains(
                    "# HELP neo_consensus_view View number of the last local dBFT event"
                ));
            };
        check(0, 0);
        tel.record_consensus_primary_proposal(41, 3);
        check(41, 3);
        tel.record_consensus_view_change(41, u8::MAX);
        check(41, u8::MAX);
        tel.record_consensus_commit(u32::MAX, 0, 42);
        check(u32::MAX, 0);
        // Events can also be replays of an older view.
        tel.record_consensus_commit(41, 1, 43);
        check(41, 1);
    }

    #[test]
    fn exports_consensus_and_securesign_metrics() {
        let tel = Telemetry::new("neo-node", "1.0.0");
        let base = tel.export_prometheus();
        assert!(base.contains("neo_consensus_commits_total 0"));
        assert!(base.contains("neo_securesign_rpcs_total 0"));

        tel.record_consensus_primary_proposal(15_970_000, 0);
        tel.record_consensus_commit(15_970_000, 0, 1_798_000_000);
        tel.record_consensus_view_change(15_970_001, 1);
        tel.record_securesign_keepalive(true);
        tel.record_securesign_rpc(42, true, false);
        tel.record_securesign_rpc(310, false, true);

        let full = tel.export_prometheus();
        assert!(full.contains("neo_consensus_commits_total 1"));
        assert!(full.contains("neo_consensus_last_commit_timestamp_seconds 1798000000"));
        assert!(full.contains("neo_consensus_primary_proposals_total 1"));
        assert!(full.contains("neo_consensus_view_changes_total 1"));
        assert!(full.contains("neo_consensus_height 15970001"));
        assert!(full.contains("neo_consensus_view 1"));
        assert!(full.contains("neo_securesign_rpcs_total 2"));
        assert!(full.contains("neo_securesign_errors_total 1"));
        assert!(full.contains("neo_securesign_slow_rpcs_total 1"));
        assert!(full.contains("neo_securesign_rpc_duration_ms_sum 352"));
        assert!(full.contains("neo_securesign_last_rpc_duration_ms 310"));
        assert!(full.contains("neo_securesign_keepalive_up 1"));
    }
}
