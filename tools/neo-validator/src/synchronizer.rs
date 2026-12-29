//! Synchronous two-upstream validation state machine.

use crate::audit::AuditLog;
use crate::executor::{BlockExecutor, ExecutionOutcome};
use crate::state::{GateRegistry, ValidationPhase, VerifiedPoint};
use crate::upstream::{BlockEvidence, NodeKind, NodeRpc, validate_protocol_identity};
use anyhow::{Context, Result, bail};
use neo_primitives::UInt256;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Outcome of a single [`Synchronizer::run_once`] polling iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopOutcome {
    /// Upstreams are unavailable or already matched the local verified tip.
    Waiting,
    /// Verified one or more new blocks up to the contained height.
    Verified(u32),
    /// Validator is currently quarantined due to a prior incident.
    Quarantined,
}

/// Error returned after an incident has been recorded and gates quarantined.
#[derive(Debug)]
pub struct RecordedIncidentError(String);

impl std::fmt::Display for RecordedIncidentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RecordedIncidentError {}

/// Coordinates lockstep block and state-root verification across `neo-cli`, `neo-go`, and `neo-rs`.
pub struct Synchronizer {
    neo_cli: Arc<dyn NodeRpc>,
    neo_go: Arc<dyn NodeRpc>,
    executor: Arc<dyn BlockExecutor>,
    gates: GateRegistry,
    audit: AuditLog,
    settings: ProtocolSettings,
    poll_interval: Duration,
    max_catch_up_blocks: u32,
    verified_epoch: AtomicU64,
}

impl std::fmt::Debug for Synchronizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Synchronizer")
            .field("gates", &self.gates)
            .field("audit", &self.audit)
            .field("settings", &self.settings)
            .field("poll_interval", &self.poll_interval)
            .field("max_catch_up_blocks", &self.max_catch_up_blocks)
            .finish_non_exhaustive()
    }
}

impl Synchronizer {
    /// Constructs a [`Synchronizer`] from upstream clients, executor, gates, audit log, and settings.
    pub fn new(
        neo_cli: Arc<dyn NodeRpc>,
        neo_go: Arc<dyn NodeRpc>,
        executor: Arc<dyn BlockExecutor>,
        gates: GateRegistry,
        audit: AuditLog,
        settings: ProtocolSettings,
        poll_interval: Duration,
        max_catch_up_blocks: u32,
    ) -> Self {
        Self {
            neo_cli,
            neo_go,
            executor,
            gates,
            audit,
            settings,
            poll_interval,
            max_catch_up_blocks,
            verified_epoch: AtomicU64::new(u64::MAX),
        }
    }

    async fn ensure_protocol_identities(&self, current_height: u32) -> Result<bool> {
        let epoch = self.gates.quarantine_epoch();
        if self.verified_epoch.load(Ordering::Acquire) == epoch {
            return Ok(true);
        }
        for node in [&self.neo_cli, &self.neo_go] {
            let identity = match node.protocol_identity().await {
                Ok(id) => id,
                Err(error) if is_transport_error(&error) => {
                    self.unavailable(node.kind(), &error);
                    return Ok(false);
                }
                Err(error) => {
                    self.fail(
                        ValidationPhase::CapabilityError,
                        current_height,
                        "protocol_identity_unavailable",
                        format!("{} getversion failed: {error}", node.kind().as_str()),
                    )?;
                    unreachable!()
                }
            };
            if let Err(error) = validate_protocol_identity(&identity, &self.settings) {
                self.fail(
                    ValidationPhase::CapabilityError,
                    current_height,
                    "protocol_identity_mismatch",
                    format!(
                        "{} protocol configuration is incompatible: {error}",
                        node.kind().as_str()
                    ),
                )?;
                unreachable!()
            }
        }
        self.verified_epoch.store(epoch, Ordering::Release);
        Ok(true)
    }

    /// Validates upstream protocol identities and reconciles any existing local checkpoint.
    pub async fn initialize(&self) -> Result<()> {
        if matches!(
            self.gates.status().phase,
            ValidationPhase::Mismatch
                | ValidationPhase::CapabilityError
                | ValidationPhase::ExecutorError
        ) {
            return Ok(());
        }

        for node in [&self.neo_cli, &self.neo_go] {
            let identity = node
                .protocol_identity()
                .await
                .with_context(|| format!("{} getversion failed", node.kind().as_str()))?;
            validate_protocol_identity(&identity, &self.settings).with_context(|| {
                format!(
                    "{} protocol configuration is incompatible",
                    node.kind().as_str()
                )
            })?;
        }
        self.verified_epoch
            .store(self.gates.quarantine_epoch(), Ordering::Release);

        if let Some(checkpoint) = self.executor.checkpoint()? {
            if self.gates.is_persistent()
                && (!self.gates.has_persisted_state()
                    || self
                        .gates
                        .persisted_verified_height()
                        .is_none_or(|vh| checkpoint.height > vh))
            {
                self.fail(
                    ValidationPhase::Mismatch,
                    checkpoint.height,
                    "unverified_persisted_block",
                    "persisted block exceeds durable verified watermark",
                )?;
            }
            let (cli, go) = self.fetch_pair(checkpoint.height).await?;
            if let Err(err) = compare_remote(checkpoint.height, &cli, &go) {
                self.fail(
                    ValidationPhase::Mismatch,
                    checkpoint.height,
                    "restart_remote_mismatch",
                    err.to_string(),
                )?;
            }
            if cli.block_hash != checkpoint.block_hash {
                self.fail(
                    ValidationPhase::Mismatch,
                    checkpoint.height,
                    "restart_block_mismatch",
                    "persisted block hash differs from both upstreams",
                )?;
            }
            if cli.state_root != checkpoint.state_root {
                self.fail(
                    ValidationPhase::Mismatch,
                    checkpoint.height,
                    "restart_state_root_mismatch",
                    "persisted state root differs from both upstreams",
                )?;
            }
            self.gates.mark_verified(checkpoint)?;
        }
        Ok(())
    }

    /// Runs after [`Self::initialize`] has validated identities and any restart baseline.
    #[allow(dead_code)]
    pub async fn run(self: Arc<Self>) -> Result<()> {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        self.run_until(rx).await
    }

    /// Runs until `shutdown` becomes `true`, letting any in-flight `verify_height` finish.
    pub async fn run_until(
        self: Arc<Self>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            if matches!(
                self.gates.status().phase,
                ValidationPhase::Mismatch
                    | ValidationPhase::CapabilityError
                    | ValidationPhase::ExecutorError
            ) {
                tokio::select! {
                    () = tokio::time::sleep(self.poll_interval) => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            return Ok(());
                        }
                    }
                }
                continue;
            }
            if let Err(error) = self.run_once_until(Some(&shutdown)).await {
                if error.downcast_ref::<RecordedIncidentError>().is_some() {
                    // The incident is durably audited and both gateways are closed.
                    // Keep the admin API alive for an explicit, authenticated recovery.
                    tokio::select! {
                        () = tokio::time::sleep(self.poll_interval) => {}
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                return Ok(());
                            }
                        }
                    }
                    continue;
                }
                return Err(error);
            }
            tokio::select! {
                () = tokio::time::sleep(self.poll_interval) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Executes one verification pass against both upstreams, catching up bounded blocks.
    pub async fn run_once(&self) -> Result<LoopOutcome> {
        self.run_once_until(None).await
    }

    async fn run_once_until(
        &self,
        shutdown: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> Result<LoopOutcome> {
        let status = self.gates.status();
        if matches!(
            status.phase,
            ValidationPhase::Mismatch
                | ValidationPhase::CapabilityError
                | ValidationPhase::ExecutorError
        ) {
            return Ok(LoopOutcome::Quarantined);
        }
        if status.phase == ValidationPhase::NotReady {
            self.gates.begin_verifying();
        }
        let local_height = self.executor.height()?;
        if !self
            .ensure_protocol_identities(local_height.unwrap_or(0))
            .await?
        {
            return Ok(LoopOutcome::Waiting);
        }
        let (cli_count_res, go_count_res) =
            tokio::join!(self.neo_cli.block_count(), self.neo_go.block_count());
        let mut cap_error = None;
        let cli_count = match cli_count_res {
            Ok(count) => Some(count),
            Err(error) if is_transport_error(&error) => {
                self.unavailable(NodeKind::NeoCli, &error);
                None
            }
            Err(error) => {
                cap_error = Some(format!("neo_cli block_count failed: {error}"));
                None
            }
        };
        let go_count = match go_count_res {
            Ok(count) => Some(count),
            Err(error) if is_transport_error(&error) => {
                self.unavailable(NodeKind::NeoGo, &error);
                None
            }
            Err(error) => {
                cap_error.get_or_insert_with(|| format!("neo_go block_count failed: {error}"));
                None
            }
        };
        if let Some(detail) = cap_error {
            self.fail(
                ValidationPhase::CapabilityError,
                local_height.unwrap_or(0),
                "block_count_unavailable",
                detail,
            )?;
            unreachable!()
        }
        let (cli_count, go_count) = match (cli_count, go_count) {
            (Some(cli), Some(go)) => (cli, go),
            (Some(count), None) => {
                self.verify_surviving_upstream(NodeKind::NeoCli, count)
                    .await?;
                return Ok(LoopOutcome::Waiting);
            }
            (None, Some(count)) => {
                self.verify_surviving_upstream(NodeKind::NeoGo, count)
                    .await?;
                return Ok(LoopOutcome::Waiting);
            }
            (None, None) => return Ok(LoopOutcome::Waiting),
        };
        if cli_count == 0 || go_count == 0 {
            self.fail(
                ValidationPhase::CapabilityError,
                0,
                "empty_upstream",
                "an upstream returned block count zero",
            )?;
        }
        let common_tip = cli_count.min(go_count) - 1;
        if local_height.is_some_and(|height| height > common_tip) {
            self.fail(
                ValidationPhase::Mismatch,
                local_height.unwrap_or(0),
                "local_height_above_common_tip",
                "validator storage is ahead of the common upstream chain",
            )?;
        }
        let Some(next) = local_height.map_or(Some(0), |height| height.checked_add(1)) else {
            let point = self
                .executor
                .checkpoint()?
                .ok_or_else(|| anyhow::anyhow!("caught-up validator has no checkpoint"))?;
            self.verify_caught_up_checkpoint(point).await?;
            return Ok(LoopOutcome::Waiting);
        };
        if next > common_tip {
            let point = self
                .executor
                .checkpoint()?
                .ok_or_else(|| anyhow::anyhow!("caught-up validator has no checkpoint"))?;
            self.verify_caught_up_checkpoint(point).await?;
            return Ok(LoopOutcome::Waiting);
        }
        self.gates.begin_verifying();
        let target =
            common_tip.min(next.saturating_add(self.max_catch_up_blocks.saturating_sub(1)));
        for height in next..=target {
            if shutdown.is_some_and(|rx| *rx.borrow()) {
                return Ok(LoopOutcome::Waiting);
            }
            if !self.verify_height(height).await? {
                return Ok(LoopOutcome::Waiting);
            }
        }
        Ok(LoopOutcome::Verified(target))
    }

    async fn verify_height(&self, height: u32) -> Result<bool> {
        // Evidence acquisition is independent, but comparison and local execution
        // remain strictly ordered by height.
        let (cli_res, go_res) = tokio::join!(
            self.neo_cli.block_evidence(height),
            self.neo_go.block_evidence(height)
        );
        let mut cap_error = None;
        let mut had_transport_error = false;
        let cli = match cli_res {
            Ok(ev) => Some(ev),
            Err(error) if is_transport_error(&error) => {
                self.unavailable(NodeKind::NeoCli, &error);
                had_transport_error = true;
                None
            }
            Err(error) => {
                cap_error = Some(format!("neo_cli evidence fetch failed: {error}"));
                None
            }
        };
        let go = match go_res {
            Ok(ev) => Some(ev),
            Err(error) if is_transport_error(&error) => {
                self.unavailable(NodeKind::NeoGo, &error);
                had_transport_error = true;
                None
            }
            Err(error) => {
                cap_error.get_or_insert_with(|| format!("neo_go evidence fetch failed: {error}"));
                None
            }
        };
        if let Some(detail) = cap_error {
            self.fail(
                ValidationPhase::CapabilityError,
                height,
                "evidence_unavailable",
                detail,
            )?;
            unreachable!()
        }
        if had_transport_error {
            return Ok(false);
        }
        let (Some(cli), Some(go)) = (cli, go) else {
            return Ok(false);
        };
        let (block, remote_root, remote_receipts) = match compare_remote(height, &cli, &go) {
            Ok(value) => value,
            Err(error) => {
                self.fail(
                    ValidationPhase::Mismatch,
                    height,
                    "upstream_mismatch",
                    error.to_string(),
                )?;
                unreachable!()
            }
        };
        if block.hash() != cli.block_hash {
            self.fail(
                ValidationPhase::Mismatch,
                height,
                "decoded_block_hash_mismatch",
                "decoded block hash differs from getblockhash",
            )?;
        }

        let executor = self.executor.clone();
        let execution_block = block.clone();
        let outcome =
            match tokio::task::spawn_blocking(move || executor.execute(execution_block)).await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(error)) => {
                    self.fail(
                        ValidationPhase::ExecutorError,
                        height,
                        "execution_failed",
                        error.to_string(),
                    )?;
                    unreachable!()
                }
                Err(error) => {
                    self.fail(
                        ValidationPhase::ExecutorError,
                        height,
                        "execution_task_failed",
                        error.to_string(),
                    )?;
                    unreachable!()
                }
            };
        self.compare_execution(height, &cli, remote_root, &remote_receipts, outcome)?;
        Ok(true)
    }

    fn compare_execution(
        &self,
        height: u32,
        cli: &BlockEvidence,
        remote_root: UInt256,
        remote_receipts: &[crate::upstream::ExecutionReceipt],
        outcome: ExecutionOutcome,
    ) -> Result<()> {
        if outcome.block_hash != cli.block_hash {
            self.fail(
                ValidationPhase::Mismatch,
                height,
                "local_block_hash_mismatch",
                "neo-rs produced a different block hash",
            )?;
        }
        if outcome.state_root != remote_root {
            self.fail(
                ValidationPhase::Mismatch,
                height,
                "state_root_mismatch",
                format!(
                    "neo-rs root {} differs from upstream root {remote_root}",
                    outcome.state_root
                ),
            )?;
        }
        if let Some(local_receipts) = outcome.executions
            && local_receipts != remote_receipts
        {
            self.fail(
                ValidationPhase::Mismatch,
                height,
                "execution_receipt_mismatch",
                "neo-rs trigger, VM state, exception presence, or GAS differs from both upstreams",
            )?;
        }
        self.gates.mark_verified(VerifiedPoint {
            height,
            block_hash: outcome.block_hash,
            state_root: outcome.state_root,
        })?;
        Ok(())
    }

    async fn verify_caught_up_checkpoint(&self, point: VerifiedPoint) -> Result<()> {
        let (cli_res, go_res) = tokio::join!(
            self.neo_cli.block_evidence(point.height),
            self.neo_go.block_evidence(point.height)
        );
        let mut cap_error = None;
        let cli = match cli_res {
            Ok(ev) => Some(ev),
            Err(error) if is_transport_error(&error) => {
                self.unavailable(NodeKind::NeoCli, &error);
                None
            }
            Err(error) => {
                cap_error = Some(format!("neo_cli evidence fetch failed: {error}"));
                None
            }
        };
        let go = match go_res {
            Ok(ev) => Some(ev),
            Err(error) if is_transport_error(&error) => {
                self.unavailable(NodeKind::NeoGo, &error);
                None
            }
            Err(error) => {
                cap_error.get_or_insert_with(|| format!("neo_go evidence fetch failed: {error}"));
                None
            }
        };
        if let Some(detail) = cap_error {
            self.fail(
                ValidationPhase::CapabilityError,
                point.height,
                "tip_evidence_unavailable",
                detail,
            )?;
            unreachable!()
        }
        for (label, ev) in [("neo_cli", cli.as_ref()), ("neo_go", go.as_ref())] {
            let Some(ev) = ev else {
                continue;
            };
            if ev.block_hash != point.block_hash {
                self.fail(
                    ValidationPhase::Mismatch,
                    point.height,
                    "tip_block_mismatch",
                    format!("{label} caught-up block hash differs from verified checkpoint"),
                )?;
            }
            if ev.state_root != point.state_root {
                self.fail(
                    ValidationPhase::Mismatch,
                    point.height,
                    "tip_state_root_mismatch",
                    format!("{label} caught-up state root differs from verified checkpoint"),
                )?;
            }
        }
        let (Some(cli), Some(go)) = (cli, go) else {
            return Ok(());
        };
        if let Err(err) = compare_remote(point.height, &cli, &go) {
            self.fail(
                ValidationPhase::Mismatch,
                point.height,
                "tip_remote_mismatch",
                err.to_string(),
            )?;
        }
        let current = self.gates.status();
        if current.phase != ValidationPhase::Healthy
            || current.verified.as_ref() != Some(&point)
            || !current.neo_cli.available
            || !current.neo_go.available
        {
            self.gates.mark_verified(point)?;
        }
        Ok(())
    }

    async fn fetch_pair(&self, height: u32) -> Result<(BlockEvidence, BlockEvidence)> {
        let (cli, go) = tokio::join!(
            self.neo_cli.block_evidence(height),
            self.neo_go.block_evidence(height)
        );
        let cli = cli.context("neo_cli evidence fetch failed")?;
        let go = go.context("neo_go evidence fetch failed")?;
        Ok((cli, go))
    }

    async fn verify_surviving_upstream(&self, kind: NodeKind, count: u32) -> Result<()> {
        if count == 0 {
            self.fail(
                ValidationPhase::CapabilityError,
                0,
                "empty_upstream",
                "an upstream returned block count zero",
            )?;
        }
        let Some(point) = self.executor.checkpoint()? else {
            return Ok(());
        };
        if point.height > count - 1 {
            self.fail(
                ValidationPhase::Mismatch,
                point.height,
                "local_height_above_upstream_tip",
                "validator storage is ahead of surviving upstream",
            )?;
        }
        let (label, client) = match kind {
            NodeKind::NeoCli => ("neo_cli", &self.neo_cli),
            NodeKind::NeoGo => ("neo_go", &self.neo_go),
        };
        match client.block_evidence(point.height).await {
            Ok(ev) => {
                if ev.block_hash != point.block_hash {
                    self.fail(
                        ValidationPhase::Mismatch,
                        point.height,
                        "tip_block_mismatch",
                        format!("{label} caught-up block hash differs from verified checkpoint"),
                    )?;
                }
                if ev.state_root != point.state_root {
                    self.fail(
                        ValidationPhase::Mismatch,
                        point.height,
                        "tip_state_root_mismatch",
                        format!("{label} caught-up state root differs from verified checkpoint"),
                    )?;
                }
                Ok(())
            }
            Err(error) if is_transport_error(&error) => {
                self.unavailable(kind, &error);
                Ok(())
            }
            Err(error) => {
                self.fail(
                    ValidationPhase::CapabilityError,
                    point.height,
                    "tip_evidence_unavailable",
                    format!("{label} evidence fetch failed: {error}"),
                )?;
                unreachable!()
            }
        }
    }

    fn unavailable(&self, kind: NodeKind, error: &anyhow::Error) {
        self.gates
            .mark_upstream(kind, false, Some(error.to_string()));
    }

    fn fail(
        &self,
        phase: ValidationPhase,
        height: u32,
        code: &str,
        detail: impl Into<String>,
    ) -> Result<()> {
        let incident = self.gates.quarantine(phase, height, code, detail)?;
        self.verified_epoch.store(u64::MAX, Ordering::Release);
        tracing::error!(
            target: "neo_validator",
            height,
            code,
            incident_id = %incident.id,
            "validation failed; both RPC gateways are quarantined"
        );
        self.audit.append("validation_incident", &incident)?;
        Err(RecordedIncidentError(format!(
            "validation incident {}: {}",
            incident.code, incident.detail
        ))
        .into())
    }
}

fn compare_remote(
    height: u32,
    cli: &BlockEvidence,
    go: &BlockEvidence,
) -> Result<(Block, UInt256, Vec<crate::upstream::ExecutionReceipt>)> {
    if cli.raw_block != go.raw_block {
        bail!("neo-cli and neo-go raw block bytes differ");
    }
    if cli.block_hash != go.block_hash {
        bail!("neo-cli and neo-go block hashes differ");
    }
    if cli.state_root != go.state_root {
        bail!("neo-cli and neo-go state roots differ");
    }
    if cli.executions != go.executions {
        bail!("neo-cli and neo-go execution receipts differ");
    }
    let mut reader = MemoryReader::new(&cli.raw_block);
    let block = Block::deserialize(&mut reader).context("strict block deserialization failed")?;
    if reader.remaining() != 0 || block.index() != height {
        bail!("block has trailing bytes or a mismatched height");
    }
    Ok((block, cli.state_root, cli.executions.clone()))
}

fn is_transport_error(error: &anyhow::Error) -> bool {
    if error
        .chain()
        .any(<dyn std::error::Error + 'static>::is::<tokio::time::error::Elapsed>)
    {
        return true;
    }
    let text = format!("{error:#}");
    text.contains("HTTP request failed")
        || text.contains("reading upstream response")
        || text.contains("upstream returned HTTP")
        || text.contains("timed out")
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use neo_primitives::codec::BinaryWriter;
    use neo_protocol::ProtocolSettings;
    use serde_json::json;
    use std::sync::atomic::AtomicU32;
    use tokio::sync::Notify;

    struct FakeUpstream {
        kind: NodeKind,
        settings: ProtocolSettings,
    }

    #[async_trait]
    impl NodeRpc for FakeUpstream {
        fn kind(&self) -> NodeKind {
            self.kind
        }

        async fn protocol_identity(&self) -> Result<serde_json::Value> {
            Ok(json!({
                "protocol": {
                    "network": self.settings.network,
                    "addressversion": self.settings.address_version,
                    "maxtraceableblocks": self.settings.max_traceable_blocks,
                    "standbycommittee": [],
                    "committee": [],
                    "validatorscount": 0,
                    "seedlist": [],
                    "msperblock": self.settings.milliseconds_per_block,
                    "maxvaliduntilblockincrement": self.settings.max_valid_until_block_increment,
                    "maxtransactionsperblock": self.settings.max_transactions_per_block,
                    "memorypoolmaxtransactions": self.settings.memory_pool_max_transactions,
                    "initialgasdistribution": self.settings.initial_gas_distribution,
                    "hardforks": []
                }
            }))
        }

        async fn block_count(&self) -> Result<u32> {
            Ok(10)
        }

        async fn block_evidence(&self, height: u32) -> Result<BlockEvidence> {
            let mut block = Block::new();
            block.header.set_index(height);
            let mut writer = BinaryWriter::new();
            block.serialize(&mut writer)?;
            Ok(BlockEvidence {
                raw_block: writer.into_bytes(),
                block_hash: block.hash(),
                state_root: UInt256::from([height as u8; 32]),
                executions: Vec::new(),
            })
        }
    }

    struct BlockingExecutor {
        started: Arc<Notify>,
        release: Arc<Notify>,
        executed: Arc<AtomicU32>,
    }

    impl BlockExecutor for BlockingExecutor {
        fn height(&self) -> Result<Option<u32>> {
            Ok(None)
        }

        fn checkpoint(&self) -> Result<Option<VerifiedPoint>> {
            Ok(None)
        }

        fn execute(&self, block: Block) -> Result<ExecutionOutcome> {
            let index = block.index();
            self.executed.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            while !futures::executor::block_on(async {
                tokio::time::timeout(Duration::from_millis(5), self.release.notified())
                    .await
                    .is_ok()
            }) {}
            Ok(ExecutionOutcome {
                block_hash: block.hash(),
                state_root: UInt256::from([index as u8; 32]),
                executions: Some(Vec::new()),
            })
        }
    }

    #[tokio::test]
    async fn run_until_finishes_inflight_height() {
        let dir = tempfile::tempdir().unwrap();
        let settings = ProtocolSettings::default();
        let gates = GateRegistry::default();
        let audit = AuditLog::open(&dir.path().join("audit.jsonl")).unwrap();
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let executed = Arc::new(AtomicU32::new(0));
        let executor = Arc::new(BlockingExecutor {
            started: started.clone(),
            release: release.clone(),
            executed: executed.clone(),
        });
        let sync = Arc::new(Synchronizer {
            neo_cli: Arc::new(FakeUpstream {
                kind: NodeKind::NeoCli,
                settings: settings.clone(),
            }),
            neo_go: Arc::new(FakeUpstream {
                kind: NodeKind::NeoGo,
                settings: settings.clone(),
            }),
            executor,
            gates,
            audit,
            settings,
            poll_interval: Duration::from_millis(10),
            max_catch_up_blocks: 5,
            verified_epoch: AtomicU64::new(0),
        });
        let (tx, rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(sync.run_until(rx));
        started.notified().await;
        tx.send(true).unwrap();
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("run_until completes")
            .unwrap()
            .unwrap();
        assert_eq!(executed.load(Ordering::SeqCst), 1);
    }

    struct StubUpstream {
        kind: NodeKind,
        outcome: Result<BlockEvidence, String>,
    }

    #[async_trait]
    impl NodeRpc for StubUpstream {
        fn kind(&self) -> NodeKind {
            self.kind
        }
        async fn protocol_identity(&self) -> Result<serde_json::Value> {
            Ok(json!({}))
        }
        async fn block_count(&self) -> Result<u32> {
            Ok(2)
        }
        async fn block_evidence(&self, _height: u32) -> Result<BlockEvidence> {
            match &self.outcome {
                Ok(ev) => Ok(BlockEvidence {
                    raw_block: ev.raw_block.clone(),
                    block_hash: ev.block_hash,
                    state_root: ev.state_root,
                    executions: ev.executions.clone(),
                }),
                Err(msg) => Err(anyhow::anyhow!("{msg}")),
            }
        }
    }

    #[tokio::test]
    async fn caught_up_checks_surviving_upstream() {
        let mut block = Block::new();
        block.header.set_index(1);
        let mut writer = BinaryWriter::new();
        block.serialize(&mut writer).unwrap();
        let good = BlockEvidence {
            raw_block: writer.into_bytes(),
            block_hash: block.hash(),
            state_root: UInt256::from([0x11; 32]),
            executions: Vec::new(),
        };
        let bad_root = BlockEvidence {
            raw_block: good.raw_block.clone(),
            block_hash: good.block_hash,
            state_root: UInt256::from([0x22; 32]),
            executions: Vec::new(),
        };
        let bad_hash = BlockEvidence {
            raw_block: good.raw_block.clone(),
            block_hash: UInt256::from([0x33; 32]),
            state_root: good.state_root,
            executions: Vec::new(),
        };
        let point = VerifiedPoint {
            height: 1,
            block_hash: good.block_hash,
            state_root: good.state_root,
        };
        let make_sync = |cli_out, go_out| {
            let dir = tempfile::tempdir().unwrap();
            let gates = GateRegistry::default();
            gates.mark_verified(point.clone()).unwrap();
            let audit = AuditLog::open(&dir.path().join("audit.jsonl")).unwrap();
            let sync = Synchronizer {
                neo_cli: Arc::new(StubUpstream {
                    kind: NodeKind::NeoCli,
                    outcome: cli_out,
                }),
                neo_go: Arc::new(StubUpstream {
                    kind: NodeKind::NeoGo,
                    outcome: go_out,
                }),
                executor: Arc::new(BlockingExecutor {
                    started: Arc::new(Notify::new()),
                    release: Arc::new(Notify::new()),
                    executed: Arc::new(AtomicU32::new(0)),
                }),
                gates,
                audit,
                settings: ProtocolSettings::default(),
                poll_interval: Duration::from_millis(10),
                max_catch_up_blocks: 5,
                verified_epoch: AtomicU64::new(0),
            };
            (dir, sync)
        };

        // Case A1: neo_cli transport error + neo_go diverged state_root.
        let (_d1, s1) = make_sync(
            Err("HTTP request failed: timeout".to_string()),
            Ok(BlockEvidence {
                raw_block: bad_root.raw_block.clone(),
                block_hash: bad_root.block_hash,
                state_root: bad_root.state_root,
                executions: Vec::new(),
            }),
        );
        assert!(s1.verify_caught_up_checkpoint(point.clone()).await.is_err());
        assert_eq!(s1.gates.status().phase, ValidationPhase::Mismatch);

        // Case A2: neo_cli transport error + neo_go capability error.
        let (_d2, s2) = make_sync(
            Err("HTTP request failed: timeout".to_string()),
            Err("method not found".to_string()),
        );
        assert!(s2.verify_caught_up_checkpoint(point.clone()).await.is_err());
        assert_eq!(s2.gates.status().phase, ValidationPhase::CapabilityError);

        // Case B: neo_go transport error + neo_cli diverged block_hash.
        let (_d3, s3) = make_sync(
            Ok(bad_hash),
            Err("HTTP request failed: timeout".to_string()),
        );
        assert!(s3.verify_caught_up_checkpoint(point).await.is_err());
        assert_eq!(s3.gates.status().phase, ValidationPhase::Mismatch);
    }
}
