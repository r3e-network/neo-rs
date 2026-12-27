//! Sample the launcher-owned children only. Compare the same committed height
//! on each responder, so a one-block height lag is never reported as a fork.

use super::layout::Network;
use crate::ops::health::MempoolSample;
use anyhow::{Context, Result, ensure};
use futures::future::join_all;
use neo_execution::PolicyContract;
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use tokio::sync::watch;

#[cfg(all(feature = "admin", feature = "mcp"))]
mod transactions;

#[derive(Clone)]
pub(crate) struct LocalReader {
    client: Client,
    pub(crate) magic: u32,
    selected: watch::Sender<Option<VerifiedTip>>,
}

#[derive(Clone)]
pub(crate) struct VerifiedTip {
    pub(crate) rpc: u16,
    pub(crate) height: u32,
    hash: String,
    revision: u64,
    observed: Instant,
}

impl VerifiedTip {
    fn fresh(&self) -> bool {
        self.observed.elapsed() < Duration::from_secs(5)
    }

    fn continues(&self, previous: &Self) -> bool {
        self.fresh()
            && self.revision == previous.revision
            && (self.height > previous.height
                || (self.height == previous.height && self.hash == previous.hash))
    }
}

async fn bounded_json(mut response: Response, max: usize) -> Result<Value> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(chunk.len() <= max - body.len(), "oversized local response");
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body)?)
}

impl LocalReader {
    pub(super) fn new(magic: u32) -> Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_millis(600))
            .timeout(Duration::from_secs(3))
            .build()?;
        Ok(Self {
            client,
            magic,
            selected: watch::Sender::new(None),
        })
    }

    fn current_tip(&self) -> Option<VerifiedTip> {
        self.selected.borrow().clone().filter(VerifiedTip::fresh)
    }

    pub(super) fn invalidate(&self, rpc: u16) {
        self.selected.send_if_modified(|selected| {
            if selected.as_ref().is_some_and(|tip| tip.rpc == rpc) {
                *selected = None;
                true
            } else {
                false
            }
        });
    }

    /// An RPC port may be reused after a restart. Verify the exact checkpoint
    /// observed for this process instead of assuming that a port identifies it.
    pub(crate) async fn verified_tip(&self) -> Result<VerifiedTip> {
        let tip = self.current_tip().context("no verified local ledger")?;
        self.verify_checkpoint(&tip).await?;
        Ok(tip)
    }

    pub(crate) async fn verify_checkpoint(&self, tip: &VerifiedTip) -> Result<()> {
        let _ = self.verify(tip.rpc).await?;
        ensure!(
            self.block_hash(tip.rpc, tip.height).await? == tip.hash,
            "devnet checkpoint changed"
        );
        Ok(())
    }

    pub(crate) fn still_current(&self, tip: &VerifiedTip) -> bool {
        self.selected
            .borrow()
            .as_ref()
            .is_some_and(|current| current.continues(tip))
    }

    /// A freshly committed receipt can lead both the node health tick and
    /// the devnet comparison tick. Wait for those ticks without polling RPC.
    /// A restart, expiry or disagreement must end this read.
    pub(crate) async fn covering_tip(
        &self,
        previous: &VerifiedTip,
        height: u32,
    ) -> Result<VerifiedTip> {
        let mut changes = self.selected.subscribe();
        let next = tokio::time::timeout(
            Duration::from_secs(3),
            changes.wait_for(|sample| {
                sample
                    .as_ref()
                    .is_none_or(|tip| !tip.continues(previous) || tip.height >= height)
            }),
        )
        .await??
        .clone()
        .context("devnet comparison unavailable")?;
        ensure!(
            next.continues(previous),
            "devnet changed while awaiting receipt"
        );
        self.verify_checkpoint(previous).await?;
        self.verify_checkpoint(&next).await?;
        if next.rpc != previous.rpc {
            ensure!(
                self.block_hash(next.rpc, previous.height).await? == previous.hash,
                "new reader disagrees at original height"
            );
        }
        Ok(next)
    }

    pub(crate) async fn read(
        &self,
        port: u16,
        method: &'static str,
        params: Value,
    ) -> Result<Option<Value>> {
        let maximum = match method {
            "getversion" | "getblockhash" => 64 * 1024,
            "getblock" => 12 * 1024 * 1024,
            "getrawtransaction" => 1024 * 1024,
            _ => anyhow::bail!("unsupported local read"),
        };
        let response = self
            .client
            .post(format!("http://127.0.0.1:{port}/"))
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .send()
            .await?
            .error_for_status()?;
        Self::read_result(method, bounded_json(response, maximum).await?)
    }

    fn read_result(method: &str, mut message: Value) -> Result<Option<Value>> {
        ensure!(message["id"] == 1, "unexpected local response");
        if let Some(error) = message.get("error") {
            // A missing block or height cannot establish absence of a transaction.
            let code = error["code"].as_i64();
            let missing = match method {
                "getrawtransaction" => code == Some(-103) && message["result"].is_null(),
                _ => matches!(code, Some(-101 | -103 | -109)),
            };
            if missing {
                return Ok(None);
            }
            anyhow::bail!("local ledger read failed");
        }
        let result = message.get_mut("result").context("missing local result")?;
        ensure!(!result.is_null(), "empty local result");
        Ok(Some(result.take()))
    }

    /// This endpoint returns inclusion and bounded execution evidence without
    /// querying the pool or retiring a local withdrawal registration.
    pub(crate) async fn receipt(&self, port: u16, id: &Value) -> Result<Value> {
        let hash = id
            .as_str()
            .filter(|h| canonical_hash(h))
            .context("invalid transaction id")?;
        let response = self
            .client
            .get(format!(
                "http://127.0.0.1:{port}/api/v1/transactions/{hash}/receipt"
            ))
            .send()
            .await?
            .error_for_status()?;
        // A transport failure or a disabled method is never a ledger miss.
        let envelope = bounded_json(response, 8 * 1024).await?;
        Self::read_result("receipt", envelope)?.context("missing transaction receipt")
    }

    pub(crate) async fn block_hash(&self, port: u16, height: u32) -> Result<String> {
        let value = self
            .read(port, "getblockhash", json!([height]))
            .await?
            .context("unknown height")?;
        let hash = value
            .as_str()
            .filter(|h| canonical_hash(h))
            .context("invalid block hash")?;
        Ok(hash.to_ascii_lowercase())
    }

    async fn verify(&self, port: u16) -> Result<Option<u32>> {
        let version = self
            .read(port, "getversion", json!([]))
            .await?
            .context("missing version")?;
        ensure!(
            version["protocol"]["network"] == self.magic,
            "unexpected devnet magic"
        );
        // The interval is optional for older RPC responses. A missing field
        // must not disable reads from an otherwise verified chain.
        Ok(version["protocol"]["msperblock"]
            .as_u64()
            .and_then(|ms| u32::try_from(ms).ok())
            .filter(|&ms| ms != 0))
    }

    async fn observe(&self, node: &mut Member) -> Result<()> {
        let response = self
            .client
            .get(format!("http://127.0.0.1:{}/healthz", node.health))
            .send()
            .await?;
        let status = bounded_json(response, 64 * 1024).await?;
        node.reported_interval_ms = self.verify(node.rpc).await?;
        node.observe_health(&status);
        Ok(())
    }
}

#[derive(Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SampleStatus {
    #[default]
    Unavailable,
    Stale,
    Draining,
    ShuttingDown,
    FatalError,
    Fresh,
}

#[derive(Serialize)]
struct InitialSync {
    sample_age_ms: u64,
    initial_sync_peers: u16,
    min_sync_peers: u16,
}

#[derive(Serialize, Default)]
pub(super) struct Member {
    pub(super) id: usize,
    pub(super) running: bool,
    pub(super) failed: bool,
    pub(super) validating: bool,
    pub(super) quorum_eligible: bool,
    public_key: String,
    p2p: u16,
    rpc: u16,
    health: u16,
    sample_status: SampleStatus,
    healthy: Option<bool>,
    height: Option<u32>,
    headers: Option<u32>,
    header_lag: Option<u32>,
    mempool: Option<MempoolSample>,
    consensus: Option<crate::consensus::DbftProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    initial_sync: Option<InitialSync>,
    dbft_running: Option<bool>,
    peers: Option<u32>,
    time_ms: Option<u64>,
    #[serde(skip)]
    reported_interval_ms: Option<u32>,
    hash: Option<String>,
}

impl Member {
    // Use both counts from the same failed dBFT admission check. The general
    // health peer count is sampled separately and cannot explain a wait.
    fn initial_sync_check(&self, status: &Value) -> Option<InitialSync> {
        let role = &status["role_status"];
        let height = self.height?;
        if !self.running
            || self.failed
            || height == u32::MAX
            || self.headers != Some(height)
            || status["healthy"] != false
            || status["role_sample_current"] != true
            || role["observed_height"] != height
            || role["role"] != "consensus"
            || role["state"] != "waiting_for_round"
            || role["ready"] != false
            || self.dbft_running != Some(true)
            || !role.get("signing_height").is_some_and(Value::is_null)
            || !status["consensus"].is_null()
        {
            return None;
        }
        let sample = InitialSync {
            sample_age_ms: status["sample_age_ms"].as_u64()?,
            initial_sync_peers: role["initial_sync_peers"].as_u64()?.try_into().ok()?,
            min_sync_peers: role["min_sync_peers"].as_u64()?.try_into().ok()?,
        };
        (sample.initial_sync_peers < sample.min_sync_peers).then_some(sample)
    }

    // Each sweep creates a new member. Only publish observations from the
    // expected chain and role, including when /healthz reports HTTP 503.
    fn observe_health(&mut self, status: &Value) {
        self.sample_status = match status["sample_status"].as_str() {
            _ if status["role"] != "consensus" => SampleStatus::Unavailable,
            Some("stale") => SampleStatus::Stale,
            Some("fresh") if status["fatal_error"] == true => SampleStatus::FatalError,
            Some("fresh") if status["shutting_down"] == true => SampleStatus::ShuttingDown,
            Some("fresh") if status["draining"] == true => SampleStatus::Draining,
            Some("fresh") => SampleStatus::Fresh,
            _ => SampleStatus::Unavailable,
        };
        if self.sample_status != SampleStatus::Fresh {
            return;
        }
        let number = |field: &str| status[field].as_u64().and_then(|v| u32::try_from(v).ok());
        self.height = number("current_height");
        self.headers = number("header_height");
        self.header_lag = self
            .headers
            .zip(self.height)
            .map(|(h, b)| h.saturating_sub(b));
        self.mempool = MempoolSample::deserialize(&status["mempool"]).ok();
        let role = &status["role_status"];
        self.dbft_running = role["dbft_running"].as_bool();
        self.initial_sync = self.initial_sync_check(status);
        // HTTP readiness tolerates a role sample from the preceding tick.
        // A stop decision needs evidence for this tip and its successor.
        let active_round = self.dbft_running == Some(true)
            && role["state"] == "validating"
            && role["ready"] == true
            && status
                .get("role_sample_current")
                .is_none_or(|v| v.as_bool() == Some(true))
            && self.height.is_some_and(|h| {
                role["observed_height"] == h
                    && h.checked_add(1)
                        .is_some_and(|next| role["signing_height"] == next)
            });
        if active_round
            && let Ok(progress) = crate::consensus::DbftProgress::deserialize(&status["consensus"])
            && role["signing_height"] == progress.height
        {
            self.consensus = Some(progress);
        }
        self.peers = number("peer_count");
        self.time_ms = status["latest_block_time_ms"].as_u64().filter(|v| *v > 0);
        self.healthy = status["healthy"].as_bool();
        self.validating = self.healthy == Some(true) && self.header_lag == Some(0) && active_round;
    }
}

#[derive(Default)]
pub(super) struct Progress {
    highest: Option<u32>,
    corroborated: Option<u32>,
    advanced: Option<Instant>,
    interrupted: bool,
    observed_block_time_ms: Option<u32>,
    age_limit_ms: Option<u64>,
}

impl Progress {
    // A configured genesis interval can exceed the on-chain setter's cap.
    // A later policy value must satisfy the native contract's own range.
    fn quorum_interval(
        reports: impl Iterator<Item = u32>,
        quorum: usize,
        configured: u32,
    ) -> Option<u32> {
        let mut votes = BTreeMap::new();
        reports
            .filter(|&ms| {
                ms == configured || (1..=PolicyContract::MAX_MILLISECONDS_PER_BLOCK).contains(&ms)
            })
            .find(|&ms| {
                let count = votes.entry(ms).or_insert(0);
                *count += 1;
                *count == quorum
            })
    }

    /// Wait for an advance observed by a quorum. A single faster child or
    /// synchronizing old data after a restart is not proof of block production.
    fn producing(
        &mut self,
        nodes: &mut [Member],
        quorum: usize,
        configured: u32,
        now_ms: u64,
    ) -> bool {
        let mut tips = Vec::with_capacity(nodes.len());
        for node in nodes {
            // A local dBFT round can remain active after losing every peer.
            // Preserve that observation, but don't count it for stop decisions.
            node.quorum_eligible = false;
            if !node.validating || (quorum > 1 && node.peers.unwrap_or_default() == 0) {
                continue;
            }
            let (Some(height), Some(time)) = (node.height, node.time_ms) else {
                continue;
            };
            tips.push((height, time.abs_diff(now_ms), node));
        }
        tips.sort_unstable_by_key(|tip| std::cmp::Reverse(tip.0));
        let quorum_height = tips.get(quorum - 1).map(|tip| tip.0);
        // Use the hash-checked validators at or above the quorum height.
        // Check block age afterwards, so a shorter policy applies even
        // when the current block is already too old under the new rule.
        self.observed_block_time_ms = quorum_height.and_then(|height| {
            let reports = tips
                .iter()
                .take_while(|tip| tip.0 >= height)
                .filter_map(|tip| tip.2.reported_interval_ms);
            Self::quorum_interval(reports, quorum, configured)
        });
        let requested = u64::from(self.observed_block_time_ms.unwrap_or(configured)) * 6;
        // Missing responses or a longer interval cannot revive an old tip.
        // Expand the freshness window only on a new quorum advance.
        let limit_ms = if self.observed_block_time_ms.is_some() && quorum_height > self.highest {
            requested
        } else {
            self.age_limit_ms
                .map_or(requested, |old| old.min(requested))
        };
        self.age_limit_ms = Some(limit_ms);
        // A lagging participant may still be signing for the previous term.
        // Without a quorum height, keep the active minority visible.
        for (height, age, member) in &mut tips {
            member.quorum_eligible = *age < limit_ms && quorum_height.is_none_or(|h| *height >= h);
        }
        // For 3f+1 validators the quorum is 2f+1. A height seen on f+1
        // hash-checked members is evidence of an existing block even when
        // the quorum is one block behind. A lone outlier cannot pin recovery.
        if let Some(&(height, _, _)) = tips.get(quorum / 2) {
            self.corroborated = self.corroborated.max(Some(height));
        }
        let Some(height) = quorum_height else {
            // Raise the baseline only on interruption. During continuous
            // production a quorum catching a faster peer still counts.
            self.highest = self.highest.max(self.corroborated);
            self.interrupted = true;
            self.advanced = None;
            return false;
        };
        let fresh = tips
            .iter()
            .filter(|(h, _, member)| *h >= height && member.quorum_eligible)
            .count()
            >= quorum;
        let high = self.highest.get_or_insert(height);
        // The first complete observation after a restart is a baseline.
        // Retain the highest known quorum height even through a full stop.
        if std::mem::take(&mut self.interrupted) || !fresh || height < *high {
            self.advanced = None;
        } else if height > *high {
            self.advanced = Some(Instant::now());
        }
        *high = (*high).max(height);
        self.advanced
            .is_some_and(|t| t.elapsed() < Duration::from_millis(limit_ms))
    }
}

pub(super) struct Monitor {
    pub(super) reader: LocalReader,
    pub(super) revision: u64,
    pub(super) nodes: Vec<Member>,
    pub(super) progress: Progress,
    pub(super) explorer_port: Option<u16>,
}

type Hashes = BTreeMap<(u16, u32), String>;

#[derive(Default)]
struct Comparison {
    common_hash: Option<String>,
    consistent: Option<bool>,
    tip: Option<VerifiedTip>,
}

/// The oldest responder sets the displayed common height. Also compare each
/// member's own tip to the highest responder at that same height. A lagging
/// member at genesis must not conceal a disagreement between newer blocks.
fn checkpoints(nodes: &[Member], reference: u16, common: u32) -> BTreeSet<(u16, u32)> {
    let mut reads = BTreeSet::new();
    for node in nodes {
        if let Some(height) = node.height {
            reads.extend([(node.rpc, common), (node.rpc, height), (reference, height)]);
        }
    }
    reads
}

fn compare(
    nodes: &mut [Member],
    reference: u16,
    common: u32,
    hashes: &Hashes,
    revision: u64,
) -> Comparison {
    let mut by_height = BTreeMap::new();
    let agree = hashes.iter().all(|(&(_, height), hash)| {
        by_height
            .insert(height, hash)
            .is_none_or(|prev| prev == hash)
    });
    // Losing one RPC reply from the preferred reader must not discard
    // a quorum at the same height. Never fall back to an older tip.
    let top = nodes.iter().filter_map(|node| node.height).max();
    let reference = nodes
        .iter()
        .filter(|n| {
            n.height == top
                && hashes.contains_key(&(n.rpc, common))
                && n.height.is_some_and(|h| hashes.contains_key(&(n.rpc, h)))
        })
        .min_by_key(|n| (n.rpc != reference, !n.validating))
        .map_or(reference, |n| n.rpc);
    let mut complete = true;
    let mut result = Comparison::default();
    for node in nodes.iter_mut().filter(|n| n.running) {
        node.hash = hashes.get(&(node.rpc, common)).cloned();
        let tip_hash = node.height.and_then(|height| {
            hashes.get(&(reference, height))?;
            hashes.get(&(node.rpc, height))
        });
        let checked = node.hash.is_some() && tip_hash.is_some();
        node.validating &= agree && checked;
        complete &= checked;
        if agree
            && checked
            && node.rpc == reference
            && let (Some(height), Some(hash)) = (node.height, tip_hash)
        {
            result.tip = Some(VerifiedTip {
                rpc: node.rpc,
                height,
                hash: hash.clone(),
                revision,
                observed: Instant::now(),
            });
        }
    }
    if !agree {
        result.consistent = Some(false);
    } else {
        result.common_hash = by_height.get(&common).copied().cloned();
        if complete && nodes.iter().filter(|n| n.running).count() > 1 {
            result.consistent = Some(true);
        }
    }
    result
}

impl Monitor {
    pub(super) async fn sample(
        &mut self,
        network: &Network,
        running: &[bool],
        failed: &[bool],
    ) -> Value {
        self.nodes = network
            .ids()
            .map(|id| {
                let [p2p, rpc, health] = network.ports(id);
                Member {
                    id,
                    public_key: network.validators[id - 1].clone(),
                    running: running[id - 1],
                    failed: failed[id - 1],
                    p2p,
                    rpc,
                    health,
                    ..Default::default()
                }
            })
            .collect();
        let reader = &self.reader;
        let queries = self
            .nodes
            .iter_mut()
            .filter(|n| n.running)
            .map(|node| async move {
                let _ =
                    tokio::time::timeout(Duration::from_millis(950), reader.observe(node)).await;
            });
        join_all(queries).await;
        let common_height = self.nodes.iter().filter_map(|node| node.height).min();
        let height = self.nodes.iter().filter_map(|node| node.height).max();
        let reference = self
            .nodes
            .iter()
            .filter(|n| n.height == height)
            .min_by_key(|n| !n.validating)
            .map(|n| n.rpc);
        let evidence = if let (Some(common), Some(rpc)) = (common_height, reference) {
            let reads = checkpoints(&self.nodes, rpc, common);
            let hashes = join_all(reads.into_iter().map(|(port, index)| async move {
                let read = reader.block_hash(port, index);
                let hash = tokio::time::timeout(Duration::from_millis(850), read)
                    .await
                    .ok()?
                    .ok()?;
                Some(((port, index), hash))
            }))
            .await
            .into_iter()
            .flatten()
            .collect();
            compare(&mut self.nodes, rpc, common, &hashes, self.revision)
        } else {
            Comparison::default()
        };
        reader.selected.send_replace(evidence.tip);
        let online = self.nodes.iter().filter(|n| n.running).count();
        let validating = self.nodes.iter().filter(|n| n.validating).count();
        let quorum = neo_consensus::required_signatures(self.nodes.len());
        let now_ms = neo_primitives::time_provider::unix_millis();
        let ready = self
            .progress
            .producing(&mut self.nodes, quorum, network.block_time_ms, now_ms);
        let quorum_eligible = self.nodes.iter().filter(|n| n.quorum_eligible).count();
        let observed = self.progress.observed_block_time_ms;
        json!({
            "network_name":"PrivateNet","version":env!("CARGO_PKG_VERSION"),
            "magic":network.magic,"nodes":self.nodes,"block_time_ms":observed.unwrap_or(network.block_time_ms),
            "configured_block_time_ms":network.block_time_ms,"observed_block_time_ms":observed,
            "updated_at_unix":now_ms/1000,
            "running":online,"validating":validating,"quorum_eligible":quorum_eligible,
            "height":height,"quorum":quorum,
            "ready":ready,"consistent":evidence.consistent,"common_height":common_height,"common_hash":evidence.common_hash,
            "revision":self.revision,"busy":false,"explorer_port":self.explorer_port,
        })
    }
}

fn canonical_hash(hash: &str) -> bool {
    hash.len() == 66
        && hash.starts_with("0x")
        && hash.as_bytes()[2..].iter().all(u8::is_ascii_hexdigit)
}

#[cfg(all(test, feature = "admin", feature = "mcp"))]
mod receipt_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_sync_requires_a_current_waiting_validator_below_the_peer_threshold() {
        let observe = |status: &Value| {
            let mut member = Member {
                running: true,
                ..Member::default()
            };
            member.observe_health(status);
            assert!(!member.quorum_eligible && !member.validating);
            json!(member)["initial_sync"].take()
        };
        // The general peer sample can already differ from the admission check.
        let mut status = json!({
            "role":"consensus","sample_status":"fresh","sample_age_ms":0,"healthy":false,
            "current_height":0,"header_height":0,"peer_count":3,"role_sample_current":true,
            "role_status":{"role":"consensus","dbft_running":true,"ready":false,
                "state":"waiting_for_round","observed_height":0,"signing_height":null,
                "initial_sync_peers":0,"min_sync_peers":2,"detail":"omit"}
        });
        assert_eq!(
            observe(&status),
            json!({"sample_age_ms":0,"initial_sync_peers":0,"min_sync_peers":2})
        );
        status["role_status"]["initial_sync_peers"] = json!(1);
        status["sample_age_ms"] = json!(240);
        assert_eq!(
            observe(&status),
            json!({"sample_age_ms":240,"initial_sync_peers":1,"min_sync_peers":2})
        );
        let mut stopped = Member::default();
        stopped.observe_health(&status);
        assert!(json!(stopped)["initial_sync"].is_null());
        let mut exhausted = status.clone();
        exhausted["current_height"] = json!(u32::MAX);
        exhausted["header_height"] = json!(u32::MAX);
        exhausted["role_status"]["observed_height"] = json!(u32::MAX);
        assert!(observe(&exhausted).is_null());
        for (path, value) in [
            ("/role", json!("candidate")),
            ("/healthy", json!(true)),
            ("/healthy", Value::Null),
            ("/sample_status", json!("stale")),
            ("/sample_age_ms", json!(-1)),
            ("/role_sample_current", json!(false)),
            ("/current_height", json!(1)),
            ("/header_height", json!(1)),
            ("/role_status/role", json!("candidate")),
            ("/role_status/observed_height", json!(1)),
            ("/role_status/dbft_running", json!(false)),
            ("/role_status/state", json!("standby")),
            ("/role_status/ready", json!(true)),
            ("/role_status/signing_height", json!(1)),
            ("/role_status/initial_sync_peers", json!(2)),
            ("/role_status/initial_sync_peers", json!(3)),
            ("/role_status/initial_sync_peers", json!(false)),
            ("/role_status/min_sync_peers", json!(0)),
            ("/role_status/min_sync_peers", json!("2")),
            ("/role_status/min_sync_peers", json!(65536)),
        ] {
            let mut other = status.clone();
            *other.pointer_mut(path).unwrap() = value;
            assert!(observe(&other).is_null(), "{path}");
        }
        for key in ["consensus", "draining", "shutting_down", "fatal_error"] {
            let mut other = status.clone();
            other[key] = if key == "consensus" {
                json!({"height":1})
            } else {
                json!(true)
            };
            assert!(observe(&other).is_null(), "{key}");
        }
        let mut legacy = status.clone();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("role_sample_current");
        assert!(observe(&legacy).is_null());
        for key in ["initial_sync_peers", "min_sync_peers"] {
            let mut other = status.clone();
            other["role_status"].as_object_mut().unwrap().remove(key);
            assert!(observe(&other).is_null(), "{key}");
        }
    }

    #[test]
    fn vote_progress_is_diagnostic_only_and_requires_a_current_round() {
        let read = |status: &Value| {
            let mut member = Member::default();
            member.observe_health(status);
            assert!(!member.quorum_eligible && !member.validating);
            json!(member)["consensus"].take()
        };
        let mut status = json!({
            "role": "consensus", "sample_status": "fresh", "healthy": false,
            "current_height": 7, "header_height": 7,
            "role_status":{"dbft_running": true, "ready":true, "state":"validating",
                "observed_height":7, "signing_height":8},
            "consensus":{"height":8, "view":0, "seat":1, "primary":0, "quorum":3, "observed_seats":3,
                "preparations":2, "commits":1, "height_commits":1, "requested_view":1,
                "change_view_votes":2, "waiting_for_view":true,
                "proposal_received":true, "proposal_rejected":false, "block_assembled":false,
                "missing_transactions":0}
        });
        // Stalled chains may return 503 even though the local timer is fresh.
        assert_eq!(read(&status), status["consensus"]);
        for (path, value) in [
            ("/sample_status", json!("stale")),
            ("/current_height", json!(8)),
            ("/role_status/observed_height", json!(6)),
            ("/role_status/signing_height", json!(9)),
            ("/role_status/dbft_running", json!(false)),
            ("/role_status/state", json!("standby")),
            ("/consensus/height", json!(7)),
            ("/consensus/view", json!(256)),
        ] {
            let mut other = status.clone();
            *other.pointer_mut(path).unwrap() = value;
            assert!(read(&other).is_null(), "{path}");
        }
        status["consensus"] = Value::Null;
        assert!(read(&status).is_null());
    }

    #[test]
    fn member_diagnostics_distinguish_idle_missing_and_stale_samples() {
        let observe = |status: &Value| {
            let mut member = Member::default();
            member.observe_health(status);
            json!(member)
        };
        let mut status = json!({
            "role": "consensus", "sample_status": "fresh", "healthy": false,
            "current_height": 7, "header_height": 10,
            "role_status":{"dbft_running": false},
            "mempool": {"verified":0, "unverified":0, "capacity":500}
        });
        let live = observe(&status);
        assert_eq!(live["mempool"], status["mempool"]);
        assert_eq!(live["header_lag"], 3);
        assert_eq!(live["dbft_running"], false);
        assert_eq!(live["validating"], false);
        status["mempool"]["unverified"] = Value::Null;
        status["header_height"] = Value::Null;
        assert!(observe(&status)["mempool"].is_null());
        assert!(observe(&status)["header_lag"].is_null());
        status["mempool"]["unverified"] = json!(2);
        for sample in ["stale", "unavailable"] {
            status["sample_status"] = json!(sample);
            let missing = observe(&status);
            assert_eq!(missing["sample_status"], sample);
            assert!(missing["height"].is_null() && missing["mempool"].is_null());
            assert!(missing["dbft_running"].is_null());
        }
    }

    fn responders() -> [Member; 4] {
        [(1, 8), (2, 7), (3, 7), (4, 0)].map(|(rpc, height)| Member {
            rpc,
            height: Some(height),
            running: true,
            validating: true,
            ..Default::default()
        })
    }

    fn sample_hashes(nodes: &[Member], common: u32) -> Hashes {
        checkpoints(nodes, 1, common)
            .into_iter()
            .map(|key| (key, format!("0x{:064x}", key.1)))
            .collect()
    }

    #[test]
    fn a_catching_up_member_cannot_mask_divergence_at_a_higher_checkpoint() {
        let mut nodes = responders();
        let mut samples = sample_hashes(&nodes, 0);
        assert!(samples.contains_key(&(1, 7)));
        let valid = compare(&mut nodes, 1, 0, &samples, 5);
        assert_eq!(valid.consistent, Some(true));
        assert!(
            nodes
                .iter()
                .all(|n| n.validating && n.hash == valid.common_hash)
        );
        let tip = valid.tip.unwrap();
        assert_eq!((tip.rpc, tip.height, tip.revision), (1, 8, 5));
        assert_eq!(tip.hash, samples[&(1, 8)]);

        samples.insert((1, 7), format!("0x{:064x}", 777));
        let conflict = compare(&mut nodes, 1, 0, &samples, 5);
        assert_eq!(conflict.consistent, Some(false));
        assert!(conflict.tip.is_none() && conflict.common_hash.is_none());
        assert!(nodes.iter().all(|n| !n.validating));
    }

    #[test]
    fn incomplete_hashes_do_not_count_as_verified_or_select_a_lower_source() {
        let mut nodes = responders();
        let mut samples = sample_hashes(&nodes, 0);
        samples.remove(&(1, 8));
        let partial = compare(&mut nodes, 1, 0, &samples, 7);
        assert!(partial.consistent.is_none() && partial.tip.is_none());
        assert!(!nodes[0].validating);
        assert!(nodes[1].validating && nodes[2].validating);
    }

    #[test]
    fn an_unresponsive_reader_does_not_hide_other_members_at_the_same_height() {
        let mut nodes = responders();
        for n in &mut nodes {
            n.height = Some(8);
        }
        let mut samples = sample_hashes(&nodes, 8);
        assert_eq!(samples.len(), nodes.len());
        samples.remove(&(1, 8));
        let partial = compare(&mut nodes, 1, 8, &samples, 7);
        assert!(partial.consistent.is_none());
        assert_eq!(partial.tip.unwrap().rpc, 2);
        assert!(!nodes[0].validating);
        assert_eq!(nodes.iter().filter(|n| n.validating).count(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn receipt_wait_is_bounded_and_releases_subscriptions_on_invalidation() {
        let reader = LocalReader::new(5).unwrap();
        let tip = VerifiedTip {
            rpc: 0,
            height: 7,
            hash: "pinned".to_owned(),
            revision: 3,
            observed: Instant::now(),
        };
        reader.selected.send_replace(Some(tip.clone()));
        let start = tokio::time::Instant::now();
        let result = reader.covering_tip(&tip, 8).await;
        assert!(result.err().unwrap().is::<tokio::time::error::Elapsed>());
        assert_eq!(start.elapsed(), Duration::from_secs(3));
        assert_eq!(reader.selected.receiver_count(), 0);
        let start = tokio::time::Instant::now();
        let invalidate = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            reader.invalidate(tip.rpc);
        };
        let (result, ()) = tokio::join!(reader.covering_tip(&tip, 8), invalidate);
        assert!(result.is_err());
        assert_eq!(start.elapsed(), Duration::from_millis(100));
        assert_eq!(reader.selected.receiver_count(), 0);
    }

    #[tokio::test]
    async fn explorer_pins_a_recent_generation_and_invalidates_a_stopped_source() {
        let reader = LocalReader::new(5).unwrap();
        let tip = VerifiedTip {
            rpc: 24411,
            height: 15,
            hash: "0x01".to_owned(),
            revision: 7,
            observed: Instant::now(),
        };
        reader.selected.send_replace(Some(tip.clone()));
        reader.invalidate(24412);
        assert!(reader.still_current(&tip));
        reader.invalidate(24411);
        assert!(reader.current_tip().is_none());
        reader.selected.send_replace(Some(VerifiedTip {
            revision: 8,
            ..tip.clone()
        }));
        assert!(!reader.still_current(&tip));
        reader.selected.send_replace(Some(VerifiedTip {
            hash: "0x02".to_owned(),
            ..tip.clone()
        }));
        assert!(!reader.still_current(&tip));
        reader.selected.send_replace(Some(VerifiedTip {
            observed: Instant::now() - Duration::from_secs(6),
            ..tip.clone()
        }));
        assert!(!reader.still_current(&tip));
    }

    fn validator(height: u32, time: u64) -> Member {
        Member {
            validating: true,
            height: Some(height),
            time_ms: Some(time),
            peers: Some(2),
            ..Default::default()
        }
    }

    fn sample_heights(quorum: usize) -> impl FnMut(&[u32]) -> bool {
        let mut progress = Progress::default();
        move |heights| {
            let mut nodes = heights
                .iter()
                .map(|&h| validator(h, 10_000))
                .collect::<Vec<_>>();
            progress.producing(&mut nodes, quorum, 1000, 10_000)
        }
    }

    #[test]
    fn interval_votes_respect_the_genesis_setting_and_policy_bounds() {
        let vote = |reports: &[u32], quorum| {
            Progress::quorum_interval(reports.iter().copied(), quorum, 60_000)
        };
        assert_eq!(vote(&[60_000], 1), Some(60_000));
        assert_eq!(vote(&[30_000], 1), Some(30_000));
        assert_eq!(vote(&[1], 1), Some(1));
        for invalid in [0, 30_001, u32::MAX] {
            assert_eq!(vote(&[invalid], 1), None);
        }
        assert_eq!(
            vote(&[2_000, 2_000, 2_000, 2_000, 30_000, 30_000, 30_000], 5),
            None
        );
        assert_eq!(
            vote(&[30_000, 2_000, 2_000, 2_000, 2_000, 2_000], 5),
            Some(2_000)
        );
    }

    #[test]
    fn interval_reports_require_connected_validators_at_the_quorum_height() {
        let mut progress = Progress::default();
        let mut nodes = [10, 10, 10, 9].map(|height| Member {
            reported_interval_ms: Some(20_000),
            ..validator(height, 100_000)
        });
        nodes[0].reported_interval_ms = Some(30_000);
        let mut sample = |nodes: &mut [Member]| {
            progress.producing(nodes, 3, 2_000, 101_000);
            progress.observed_block_time_ms
        };
        assert_eq!(
            sample(&mut nodes),
            None,
            "the lagging validator cannot break a tie"
        );
        nodes[3].height = Some(10);
        nodes[3].peers = Some(0);
        assert_eq!(sample(&mut nodes), None);
        nodes[3].peers = Some(2);
        nodes[3].validating = false;
        assert_eq!(sample(&mut nodes), None);
        nodes[3].validating = true;
        assert_eq!(sample(&mut nodes), Some(20_000));
        nodes[3].reported_interval_ms = None;
        assert_eq!(sample(&mut nodes), None);
    }

    #[test]
    fn interval_changes_do_not_renew_the_age_of_an_existing_block() {
        let mut progress = Progress::default();
        let mut sample = |height, block_time, now, reported| {
            let mut nodes = [reported; 4].map(|reported_interval_ms| Member {
                reported_interval_ms,
                ..validator(height, block_time)
            });
            let ready = progress.producing(&mut nodes, 3, 2_000, now);
            (
                ready,
                nodes.iter().filter(|node| node.quorum_eligible).count(),
            )
        };
        assert_eq!(sample(8, 100_000, 100_000, Some(2_000)), (false, 4));
        assert_eq!(sample(9, 102_000, 102_000, Some(20_000)), (true, 4));
        // The actual interval is now 20s. The original 12s window no longer applies.
        assert_eq!(sample(9, 102_000, 114_000, Some(20_000)), (true, 4));
        assert_eq!(sample(10, 122_000, 127_999, Some(1_000)), (true, 4));
        // Neither missing reports (configured 2s) nor a longer interval can
        // count the same six-second-old block as new progress.
        assert_eq!(sample(10, 122_000, 128_000, None), (false, 0));
        assert_eq!(sample(10, 122_000, 128_000, Some(20_000)), (false, 0));
        assert_eq!(sample(11, 142_000, 156_000, Some(20_000)), (true, 4));
        assert_eq!(sample(11, 142_000, 156_000, Some(1_000)), (false, 0));
    }

    #[test]
    fn readiness_requires_recent_progress_at_quorum() {
        let mut progress = Progress::default();
        let mut sample = |heights: [u32; 4], time: u64| {
            let mut members = heights.map(|height| Member {
                validating: height != 0,
                ..validator(height, time)
            });
            progress.producing(&mut members, 3, 1000, 10_000)
        };
        assert!(!sample([3, 3, 3, 3], 10_000));
        assert!(!sample([4, 4, 3, 3], 10_000));
        assert!(sample([4, 4, 4, 3], 10_000));
        assert!(!sample([5, 5, 0, 0], 10_000));
        assert!(!sample([5, 5, 5, 0], 10_000));
        assert!(!sample([6, 6, 6, 0], 4_000));
        assert!(sample([7, 7, 7, 0], 4_001));
        assert!(!sample([6, 6, 6, 0], 10_000));
    }

    #[test]
    fn recovery_must_pass_the_previous_quorum_height_before_reporting_new_blocks() {
        let mut sample = sample_heights(3);
        assert!(!sample(&[99; 4]));
        assert!(sample(&[100; 3]));
        assert!(!sample(&[100; 2]));
        assert!(!sample(&[98; 3]));
        assert!(!sample(&[99; 3]));
        assert!(!sample(&[100; 4]));
        assert!(sample(&[101; 4]));
    }

    #[test]
    fn recovery_requires_a_block_beyond_the_pre_pause_tip() {
        let mut sample = sample_heights(3);
        assert!(!sample(&[99, 99, 99, 99]));
        assert!(!sample(&[100, 100, 99, 99]));
        assert!(!sample(&[]));
        assert!(!sample(&[100, 99, 99]));
        assert!(!sample(&[100, 100, 100]), "only caught up to a known block");
        assert!(sample(&[101, 101, 101]));

        let mut seven = sample_heights(5);
        assert!(!seven(&[101, 100, 100, 99, 99, 99, 99]));
        assert!(!seven(&[100, 99]));
        assert!(!seven(&[99; 5]));
        assert!(!seven(&[100; 5]));
        assert!(seven(&[101; 5]));
    }

    #[test]
    fn a_lone_high_report_cannot_pin_recovery() {
        let mut sample = sample_heights(3);
        assert!(!sample(&[u32::MAX, 99, 99, 99]));
        assert!(!sample(&[99, 99]));
        assert!(!sample(&[99, 99, 99]));
        assert!(sample(&[100, 100, 100]));
    }

    #[test]
    fn quorum_impact_requires_a_current_signing_role() {
        let eligible = |status: &Value| {
            let mut member = Member::default();
            member.observe_health(status);
            Progress::default().producing(std::slice::from_mut(&mut member), 1, 1_000, 10_000);
            member.quorum_eligible
        };
        let mut status = json!({
            "role":"consensus", "sample_status":"fresh", "healthy":true,
            "current_height":8, "header_height":8, "latest_block_time_ms":10_000, "peer_count":0,
            "role_status":{"dbft_running":true, "ready":true, "state":"validating",
                "observed_height":8, "signing_height":9}
        });
        // A single validator needs neither peers nor a published vote frame.
        // Older probes lack the explicit flag but report both heights.
        assert!(eligible(&status));
        status["role_sample_current"] = json!(true);
        assert!(eligible(&status));
        for (path, value) in [
            ("/role_sample_current", json!(false)),
            ("/role_status/observed_height", json!(7)),
            ("/role_status/signing_height", json!(8)),
            ("/role_status/dbft_running", json!(false)),
            ("/header_height", json!(9)),
            ("/header_height", Value::Null),
        ] {
            let mut other = status.clone();
            *other.pointer_mut(path).unwrap() = value;
            assert!(!eligible(&other), "{path}");
        }
        // Between ticks /healthz may still be healthy on the preceding term.
        status["role_sample_current"] = json!(false);
        status["role_status"]["observed_height"] = json!(7);
        status["role_status"]["signing_height"] = json!(8);
        assert!(!eligible(&status));
        status
            .as_object_mut()
            .unwrap()
            .remove("role_sample_current");
        assert!(!eligible(&status));
        status["current_height"] = json!(u32::MAX);
        status["header_height"] = json!(u32::MAX);
        status["role_status"]["observed_height"] = json!(u32::MAX);
        status["role_status"]["signing_height"] = json!(0);
        assert!(!eligible(&status));
    }

    #[test]
    fn quorum_impact_excludes_members_behind_the_quorum_height() {
        let mut progress = Progress::default();
        let mut nodes = [7, 7, 7, 7].map(|h| validator(h, 10_000));
        assert!(!progress.producing(&mut nodes, 3, 1_000, 10_000));
        // A seat signing 8 may leave at the refresh. It cannot protect a stop
        // of one of the three members already signing 9, even on the same chain.
        for node in &mut nodes[..3] {
            node.height = Some(8);
        }
        assert!(progress.producing(&mut nodes, 3, 1_000, 10_000));
        assert!(nodes[3].validating);
        assert!(!nodes[3].quorum_eligible);
        assert_eq!(nodes[1..].iter().filter(|m| m.quorum_eligible).count(), 2);
        nodes[3].height = Some(8);
        assert!(progress.producing(&mut nodes, 3, 1_000, 10_000));
        assert!(nodes.iter().all(|m| m.quorum_eligible));
        // Losing quorum must not erase the remaining participants.
        nodes[3].height = Some(7);
        assert!(!progress.producing(&mut nodes[2..], 3, 1_000, 10_000));
        assert!(nodes[2..].iter().all(|m| m.quorum_eligible));
    }

    #[test]
    fn quorum_impact_excludes_disconnected_or_stale_validators() {
        let mut progress = Progress::default();
        let mut nodes = [1, 2, 3, 4].map(|id| Member {
            id,
            ..validator(100, 10_000)
        });
        for (peers, time, eligible) in [
            (None, Some(10_000), false),
            (Some(0), Some(10_000), false),
            (Some(2), None, false),
            (Some(2), Some(4_000), false),
            (Some(2), Some(4_001), true),
        ] {
            nodes[3].peers = peers;
            nodes[3].time_ms = time;
            progress.producing(&mut nodes, 3, 1000, 10_000);
            assert!(nodes[3].validating);
            assert_eq!(nodes[3].quorum_eligible, eligible);
            let remaining = nodes
                .iter()
                .filter(|n| n.id != 1 && n.quorum_eligible)
                .count();
            assert_eq!(remaining >= 3, eligible);
        }
        let mut single = [Member {
            peers: Some(0),
            ..validator(1, 10_000)
        }];
        let mut progress = Progress::default();
        assert!(!progress.producing(&mut single, 1, 1000, 10_000));
        assert!(single[0].quorum_eligible);
        single[0].height = Some(2);
        assert!(progress.producing(&mut single, 1, 1000, 10_000));
    }

    #[test]
    fn a_single_recent_clock_is_not_evidence_of_quorum_progress() {
        let mut progress = Progress::default();
        let mut sample = |height: u32, times: [u64; 3]| {
            let mut members = times
                .into_iter()
                .enumerate()
                .map(|(i, time)| validator(height + i as u32, time))
                .collect::<Vec<_>>();
            progress.producing(&mut members, 3, 1000, 10_000)
        };
        assert!(!sample(20, [10_000; 3]));
        assert!(!sample(21, [10_000, 16_000, 16_001]));
        assert!(!sample(22, [4_000, 10_000, 10_000]));
    }
}
