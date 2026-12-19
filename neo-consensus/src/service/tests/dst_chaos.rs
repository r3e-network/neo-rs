//! Deterministic single-seed 7-node dBFT 2.0 chaos simulation harness (DST).
//!
//! Exercises 7 real [`ConsensusService`] instances over a priority-queue
//! virtual network with zero external simulation crates and zero real-time I/O:
//! - `SplitMix64` PRNG seeded by one `u64` (100% deterministic replay);
//! - random latency jitter, reordering, packet drops, and duplicate replays;
//! - asymmetric network partitions (`{0,1,2}` vs `{3,4,5,6}`) followed by heal;
//! - Byzantine equivocating primary sending conflicting `PrepareRequest`s;
//! - minority crash/restart (`<= f = 2` validators).
//!
//! Asserts both **Safety** (no two honest nodes ever commit conflicting block
//! hashes at the same height) and **Liveness** (honest quorum converges once
//! partitions heal).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use neo_primitives::UInt256;
use tokio::sync::mpsc;

use super::helpers::{create_validators_with_keys, prepare_request_of, sign_payload};
use crate::messages::{ConsensusPayload, PrepareRequestMessage};
use crate::{ConsensusEvent, ConsensusMessageType, ConsensusService};

const NETWORK: u32 = 0x4E454F;
const N_VALIDATORS: usize = 7;
const QUORUM_M: usize = 5; // n - f = 7 - 2

/// Deterministic `SplitMix64` PRNG for reproducible chaos runs.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: u64) -> u64 {
        if upper == 0 {
            0
        } else {
            self.next_u64() % upper
        }
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.range(100) < percent
    }
}

struct InFlight {
    deliver_at: u64,
    seq: u64,
    from: usize,
    to: usize,
    payload: ConsensusPayload,
}

impl Eq for InFlight {}
impl PartialEq for InFlight {
    fn eq(&self, other: &Self) -> bool {
        self.deliver_at == other.deliver_at && self.seq == other.seq
    }
}
impl Ord for InFlight {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by (deliver_at, seq).
        other
            .deliver_at
            .cmp(&self.deliver_at)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}
impl PartialOrd for InFlight {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct SimResult {
    committed_hash: UInt256,
    committed_nodes: usize,
    messages_delivered: u64,
    messages_dropped: u64,
    byzantine_equivocations: u64,
}

fn run_chaos_seed(seed: u64, byzantine_primary: bool) -> SimResult {
    let mut rng = Rng(seed);
    let (validators, keys) = create_validators_with_keys(N_VALIDATORS);
    let base_time = 10_000u64;
    let clock = Arc::new(AtomicU64::new(base_time));
    let mut services = Vec::with_capacity(N_VALIDATORS);
    let mut receivers = Vec::with_capacity(N_VALIDATORS);
    for (i, key) in keys.iter().enumerate() {
        let (tx, rx) = mpsc::channel(256);
        let mut svc =
            ConsensusService::new(NETWORK, validators.clone(), Some(i as u8), key.to_vec(), tx);
        let clk = Arc::clone(&clock);
        svc.set_clock(Some(Arc::new(move || clk.load(AtomicOrdering::Relaxed))));
        let node_nonce = Arc::new(AtomicU64::new(
            seed.wrapping_mul(1_000).wrapping_add(i as u64),
        ));
        svc.set_nonce_source(Some(Arc::new(move || {
            node_nonce.fetch_add(1, AtomicOrdering::Relaxed)
        })));
        services.push(svc);
        receivers.push(rx);
    }

    let prev_hash = UInt256::from([(seed as u8).wrapping_add(1); 32]);
    let block_index = 1u32;
    for svc in &mut services {
        svc.start(block_index, base_time, prev_hash, 0)
            .expect("start validator");
    }

    let mut queue: BinaryHeap<InFlight> = BinaryHeap::new();
    let mut seq = 0u64;
    let mut now = base_time;
    let mut committed: BTreeMap<usize, UInt256> = BTreeMap::new();
    let mut delivered = 0u64;
    let mut dropped = 0u64;
    let mut equivocations = 0u64;

    // Partition window: `{0,1,2}` isolated from `{3,4,5,6}` for first ~45% of chaos phase.
    let partition_until = base_time + 18_000 + rng.range(12_000);
    let heal_time = partition_until + 6_000;
    let offline_node = if byzantine_primary {
        None
    } else {
        Some(1 + (rng.range(2) as usize))
    };

    // Optional Byzantine equivocation by the ACTUAL primary of view 0
    // (`(block_index - 0) % 7 == 1`): sign two conflicting PrepareRequests with
    // distinct nonces/timestamps and route one to each side of the partition.
    let byz_validator = 1usize;
    if byzantine_primary {
        for (variant, targets) in [(111u64, &[0usize, 2][..]), (222u64, &[3usize, 4, 5, 6][..])] {
            let prep = PrepareRequestMessage::new(
                block_index,
                0,
                byz_validator as u8,
                0,
                prev_hash,
                base_time + 100 + variant,
                variant,
                Vec::new(),
            );
            let mut payload = ConsensusPayload::new(
                NETWORK,
                block_index,
                byz_validator as u8,
                0,
                ConsensusMessageType::PrepareRequest,
                prep.serialize(),
            );
            sign_payload(&services[byz_validator], &mut payload, &keys[byz_validator]);
            for &to in targets {
                seq += 1;
                queue.push(InFlight {
                    deliver_at: base_time + 50 + rng.range(200),
                    seq,
                    from: byz_validator,
                    to,
                    payload: payload.clone(),
                });
            }
            equivocations += 1;
        }
    }

    // Drain events emitted by all validators into the virtual chaos network.
    let enqueue_events = |services: &mut [ConsensusService],
                          receivers: &mut [mpsc::Receiver<ConsensusEvent>],
                          queue: &mut BinaryHeap<InFlight>,
                          seq: &mut u64,
                          rng: &mut Rng,
                          now: u64,
                          partition_until: u64,
                          heal_time: u64,
                          offline_node: Option<usize>,
                          committed: &mut BTreeMap<usize, UInt256>,
                          dropped: &mut u64| {
        for sender in 0..N_VALIDATORS {
            while let Ok(event) = receivers[sender].try_recv() {
                match event {
                    ConsensusEvent::RequestTransactions { .. } => {
                        let _ = services[sender].on_transactions_received(Vec::new());
                    }
                    ConsensusEvent::BlockCommitted {
                        block_index: idx,
                        block_hash,
                        ..
                    } => {
                        assert_eq!(idx, block_index);
                        // Safety invariant: one node must never commit two different hashes.
                        if let Some(prev) = committed.insert(sender, block_hash) {
                            assert_eq!(
                                prev, block_hash,
                                "seed={seed}: validator {sender} committed conflicting hashes"
                            );
                        }
                    }
                    ConsensusEvent::BroadcastMessage(payload) => {
                        for to in 0..N_VALIDATORS {
                            if to == sender {
                                continue;
                            }
                            let partitioned = now < partition_until && ((sender < 3) != (to < 3));
                            let is_offline = now < heal_time && offline_node == Some(to);
                            let chaos_drop = now < heal_time && rng.chance(15);
                            if partitioned || is_offline || chaos_drop {
                                *dropped += 1;
                                continue;
                            }
                            let jitter = if now < heal_time {
                                rng.range(400)
                            } else {
                                rng.range(50)
                            };
                            *seq += 1;
                            queue.push(InFlight {
                                deliver_at: now + 10 + jitter,
                                seq: *seq,
                                from: sender,
                                to,
                                payload: payload.clone(),
                            });
                            // Occasional duplicate replay to exercise deduplication/idempotence.
                            if now < heal_time && rng.chance(10) {
                                *seq += 1;
                                queue.push(InFlight {
                                    deliver_at: now + 20 + rng.range(600),
                                    seq: *seq,
                                    from: sender,
                                    to,
                                    payload: payload.clone(),
                                });
                            }
                        }
                    }
                    ConsensusEvent::ViewChanged { .. } => {}
                }
            }
        }
    };

    // Drive virtual clock across chaos window + generous post-heal convergence window.
    let end_time = heal_time + 600_000;
    let tick_step = 2_500u64;
    let mut next_tick = base_time + 15_001;

    while now <= end_time {
        enqueue_events(
            &mut services,
            &mut receivers,
            &mut queue,
            &mut seq,
            &mut rng,
            now,
            partition_until,
            heal_time,
            offline_node,
            &mut committed,
            &mut dropped,
        );

        // Once healed, wait until the Byzantine-adjusted honest quorum commits:
        // - With an honest primary, >= QUORUM_M (5) honest nodes must commit.
        // - With an equivocating primary (1 Byzantine node counting toward the
        //   5-sig block quorum per C# DBFTPlugin OnRecoveryMessageReceived),
        //   >= QUORUM_M - 1 (4) honest nodes must commit while the remaining
        //   equivocated minority syncs the finalized block over P2P.
        let required_honest = if byzantine_primary {
            QUORUM_M - 1
        } else {
            QUORUM_M
        };
        let honest_committed = committed
            .keys()
            .filter(|idx| !(byzantine_primary && **idx == byz_validator))
            .count();
        if honest_committed >= required_honest && now >= heal_time {
            break;
        }

        let next_msg_time = queue.peek().map(|m| m.deliver_at);
        if let Some(mt) = next_msg_time
            && mt <= next_tick
        {
            now = mt;
            clock.store(now, AtomicOrdering::Relaxed);
            let msg = queue.pop().expect("peeked msg");
            let partitioned = now < partition_until && ((msg.from < 3) != (msg.to < 3));
            let is_offline = now < heal_time && offline_node == Some(msg.to);
            if partitioned || is_offline {
                dropped += 1;
                continue;
            }
            let maybe_prepare = prepare_request_of(&msg.payload).ok().flatten();
            let _ = services[msg.to].process_message(msg.payload);
            if let Some(prep) = maybe_prepare {
                let _ = services[msg.to].on_transactions_received(prep.transaction_hashes);
            }
            delivered += 1;
            continue;
        }

        now = next_tick;
        clock.store(now, AtomicOrdering::Relaxed);
        next_tick += tick_step;
        for (idx, svc) in services.iter_mut().enumerate() {
            if now < heal_time && offline_node == Some(idx) {
                continue;
            }
            if svc.is_running() {
                let _ = svc.on_timer_tick(now);
            }
        }
    }

    // Drain any final events after exit.
    enqueue_events(
        &mut services,
        &mut receivers,
        &mut queue,
        &mut seq,
        &mut rng,
        now,
        partition_until,
        heal_time,
        offline_node,
        &mut committed,
        &mut dropped,
    );

    // STRICT SAFETY: every honest node that committed MUST agree on the exact same block hash.
    let honest_hashes: Vec<(usize, UInt256)> = committed
        .iter()
        .filter(|(idx, _)| !(byzantine_primary && **idx == byz_validator))
        .map(|(idx, hash)| (*idx, *hash))
        .collect();
    let diag: Vec<String> = services
        .iter()
        .enumerate()
        .map(|(i, s)| {
            format!(
                "n{i}:v={},st={:?},run={},prop={},cm={:?},inv={:?},sent_c={},h={}",
                s.context().view_number,
                s.context().state,
                s.is_running(),
                s.context().proposed_block_hash.is_some(),
                {
                    let mut ks: Vec<u8> = s.context().commits.keys().copied().collect();
                    ks.sort_unstable();
                    ks
                },
                {
                    let mut ks: Vec<u8> = s.context().commit_invocations.keys().copied().collect();
                    ks.sort_unstable();
                    ks
                },
                s.context().has_sent_commit(),
                s.context()
                    .proposed_block_hash
                    .map(|h| format!("{h}")[2..10].to_string())
                    .unwrap_or_else(|| "-".to_string()),
            )
        })
        .collect();
    let required_honest = if byzantine_primary {
        QUORUM_M - 1
    } else {
        QUORUM_M
    };
    assert!(
        honest_hashes.len() >= required_honest,
        "seed={seed} (byz={byzantine_primary}): expected >= {required_honest} honest commits after heal, got {} (delivered={delivered}, dropped={dropped}, offline={offline_node:?}, now={now}) [{}]",
        honest_hashes.len(),
        diag.join("; ")
    );
    let canonical = honest_hashes[0].1;
    for (idx, hash) in &honest_hashes {
        assert_eq!(
            *hash, canonical,
            "SAFETY VIOLATION on seed={seed}: validator {idx} committed {hash} != canonical {canonical}"
        );
    }

    SimResult {
        committed_hash: canonical,
        committed_nodes: honest_hashes.len(),
        messages_delivered: delivered,
        messages_dropped: dropped,
        byzantine_equivocations: equivocations,
    }
}

#[tokio::test]
async fn dbft_7_node_deterministic_chaos_preserves_safety_and_liveness() {
    let mut total_equivocations = 0u64;
    let mut total_dropped = 0u64;
    for seed in 1..=200u64 {
        let byzantine = seed % 3 == 0;
        let res = run_chaos_seed(seed, byzantine);
        let required = if byzantine { QUORUM_M - 1 } else { QUORUM_M };
        assert!(res.committed_nodes >= required);
        total_equivocations += res.byzantine_equivocations;
        total_dropped += res.messages_dropped;
    }
    assert!(
        total_equivocations > 0,
        "expected Byzantine equivocation runs"
    );
    assert!(total_dropped > 0, "expected dropped/partitioned messages");
}

#[tokio::test]
async fn dbft_7_node_chaos_seed_replay_is_bit_deterministic() {
    let first = run_chaos_seed(0x00C0_FFEE_1234, true);
    let second = run_chaos_seed(0x00C0_FFEE_1234, true);
    assert_eq!(first.committed_hash, second.committed_hash);
    assert_eq!(first.committed_nodes, second.committed_nodes);
    assert_eq!(first.messages_delivered, second.messages_delivered);
    assert_eq!(first.messages_dropped, second.messages_dropped);
}

#[tokio::test]
async fn dbft_recovery_liveness_after_commit_sent_timeout_seed_105() {
    // Regression lock for the `lifecycle.rs` CommitSent-timeout recovery fix:
    // without also emitting `RecoveryRequest`, a validator stranded at M-1
    // commits stalls forever because already-Committed peers drop RecoveryMessage.
    let res = run_chaos_seed(105, 105 % 3 == 0);
    assert!(res.committed_nodes >= QUORUM_M - 1);
}

fn run_multiblock_chained_chaos_seed(seed: u64, heights: u32) -> Vec<UInt256> {
    let mut rng = Rng(seed ^ 0xA5A5_5A5A_1234_5678);
    let (validators, keys) = create_validators_with_keys(N_VALIDATORS);
    let mut base_time = 100_000u64;
    let clock = Arc::new(AtomicU64::new(base_time));
    let mut services = Vec::with_capacity(N_VALIDATORS);
    let mut receivers = Vec::with_capacity(N_VALIDATORS);

    let build_node = |idx: usize, clk: Arc<AtomicU64>, nonce_base: u64| {
        let (tx, rx) = mpsc::channel(256);
        let mut svc = ConsensusService::new(
            NETWORK,
            validators.clone(),
            Some(idx as u8),
            keys[idx].to_vec(),
            tx,
        );
        svc.set_clock(Some(Arc::new(move || clk.load(AtomicOrdering::Relaxed))));
        let node_nonce = Arc::new(AtomicU64::new(nonce_base));
        svc.set_nonce_source(Some(Arc::new(move || {
            node_nonce.fetch_add(1, AtomicOrdering::Relaxed)
        })));
        (svc, rx)
    };

    for i in 0..N_VALIDATORS {
        let (svc, rx) = build_node(
            i,
            Arc::clone(&clock),
            seed.wrapping_mul(10_000).wrapping_add(i as u64 * 100),
        );
        services.push(svc);
        receivers.push(rx);
    }

    let mut prev_hash = UInt256::from([(seed as u8).wrapping_add(7); 32]);
    let mut chain_hashes = Vec::with_capacity(heights as usize);

    for block_index in 1..=heights {
        clock.store(base_time, AtomicOrdering::Relaxed);
        for svc in &mut services {
            svc.start(block_index, base_time, prev_hash, 0)
                .expect("start chained validator");
        }

        let primary_v0 = (block_index as usize) % N_VALIDATORS;
        let byzantine_primary = (seed + u64::from(block_index)).is_multiple_of(4);
        let crash_victim = (seed as usize + block_index as usize + 2) % N_VALIDATORS;
        let crash_victim = if crash_victim == primary_v0 {
            (crash_victim + 1) % N_VALIDATORS
        } else {
            crash_victim
        };
        let restart_time = base_time + 14_000 + rng.range(10_000);
        let mut did_restart = false;
        let partition_until = base_time + 12_000 + rng.range(8_000);
        let heal_time = partition_until + 4_000;

        let mut queue: BinaryHeap<InFlight> = BinaryHeap::new();
        let mut seq = 0u64;
        let mut now = base_time;
        let mut committed: BTreeMap<usize, UInt256> = BTreeMap::new();

        if byzantine_primary {
            for (variant, targets) in [
                (333u64, &[0usize, 1, 2][..]),
                (444u64, &[3usize, 4, 5, 6][..]),
            ] {
                let prep = PrepareRequestMessage::new(
                    block_index,
                    0,
                    primary_v0 as u8,
                    0,
                    prev_hash,
                    base_time + 100 + variant,
                    variant,
                    Vec::new(),
                );
                let mut payload = ConsensusPayload::new(
                    NETWORK,
                    block_index,
                    primary_v0 as u8,
                    0,
                    ConsensusMessageType::PrepareRequest,
                    prep.serialize(),
                );
                sign_payload(&services[primary_v0], &mut payload, &keys[primary_v0]);
                for &to in targets {
                    if to == primary_v0 {
                        continue;
                    }
                    seq += 1;
                    queue.push(InFlight {
                        deliver_at: base_time + 40 + rng.range(160),
                        seq,
                        from: primary_v0,
                        to,
                        payload: payload.clone(),
                    });
                }
            }
        }

        let end_time = heal_time + 600_000;
        let tick_step = 2_500u64;
        let mut next_tick = base_time + 15_001;

        while now <= end_time {
            // Simulate a single non-primary validator crashing and rebooting with wiped RAM.
            if !did_restart && now >= restart_time && !committed.contains_key(&crash_victim) {
                did_restart = true;
                let (mut fresh, rx) = build_node(
                    crash_victim,
                    Arc::clone(&clock),
                    seed.wrapping_mul(10_000)
                        .wrapping_add(u64::from(block_index) * 1_000)
                        .wrapping_add(crash_victim as u64 * 100 + 50),
                );
                fresh
                    .start(block_index, now, prev_hash, 0)
                    .expect("restart validator");
                services[crash_victim] = fresh;
                receivers[crash_victim] = rx;
            }

            for sender in 0..N_VALIDATORS {
                while let Ok(event) = receivers[sender].try_recv() {
                    match event {
                        ConsensusEvent::RequestTransactions { .. } => {
                            let _ = services[sender].on_transactions_received(Vec::new());
                        }
                        ConsensusEvent::BlockCommitted {
                            block_index: idx,
                            block_hash,
                            ..
                        } => {
                            assert_eq!(idx, block_index);
                            if let Some(prev) = committed.insert(sender, block_hash) {
                                assert_eq!(prev, block_hash);
                            }
                        }
                        ConsensusEvent::BroadcastMessage(payload) => {
                            for to in 0..N_VALIDATORS {
                                if to == sender {
                                    continue;
                                }
                                let partitioned =
                                    now < partition_until && ((sender < 3) != (to < 3));
                                let chaos_drop = now < heal_time && rng.chance(12);
                                if partitioned || chaos_drop {
                                    continue;
                                }
                                seq += 1;
                                queue.push(InFlight {
                                    deliver_at: now
                                        + 10
                                        + rng.range(if now < heal_time { 350 } else { 40 }),
                                    seq,
                                    from: sender,
                                    to,
                                    payload: payload.clone(),
                                });
                            }
                        }
                        ConsensusEvent::ViewChanged { .. } => {}
                    }
                }
            }

            let required_honest = if byzantine_primary {
                QUORUM_M - 1
            } else {
                QUORUM_M
            };
            let honest_committed = committed
                .keys()
                .filter(|idx| !(byzantine_primary && **idx == primary_v0))
                .count();
            if honest_committed >= required_honest && now >= heal_time {
                break;
            }

            if let Some(mt) = queue.peek().map(|m| m.deliver_at)
                && mt <= next_tick
            {
                now = mt;
                clock.store(now, AtomicOrdering::Relaxed);
                let msg = queue.pop().expect("peeked msg");
                if now < partition_until && ((msg.from < 3) != (msg.to < 3)) {
                    continue;
                }
                let maybe_prepare = prepare_request_of(&msg.payload).ok().flatten();
                let _ = services[msg.to].process_message(msg.payload);
                if let Some(prep) = maybe_prepare {
                    let _ = services[msg.to].on_transactions_received(prep.transaction_hashes);
                }
                continue;
            }

            now = next_tick;
            clock.store(now, AtomicOrdering::Relaxed);
            next_tick += tick_step;
            for svc in &mut services {
                if svc.is_running() {
                    let _ = svc.on_timer_tick(now);
                }
            }
        }

        let honest_hashes: Vec<(usize, UInt256)> = committed
            .iter()
            .filter(|(idx, _)| !(byzantine_primary && **idx == primary_v0))
            .map(|(idx, hash)| (*idx, *hash))
            .collect();
        let required_honest = if byzantine_primary {
            QUORUM_M - 1
        } else {
            QUORUM_M
        };
        let diag: Vec<String> = services
            .iter()
            .enumerate()
            .map(|(i, s)| {
                format!(
                    "n{i}:v={},st={:?},run={},prop={},pr={},txav={},can={},hepr={},presp={:?},prh={:?},cm={:?},inv={:?},sent_c={},ph={},h={}",
                    s.context().view_number,
                    s.context().state,
                    s.is_running(),
                    s.context().proposed_block_hash.is_some(),
                    s.context().prepare_request_received,
                    s.context().transactions_available,
                    s.context().can_sign_commit(),
                    s.context().has_enough_prepare_responses(),
                    {
                        let mut ks: Vec<u8> =
                            s.context().prepare_responses.keys().copied().collect();
                        ks.sort_unstable();
                        ks
                    },
                    {
                        let mut kv: Vec<(u8, String)> = s
                            .context()
                            .prepare_response_hashes
                            .iter()
                            .map(|(k, v)| (*k, format!("{v}")[2..8].to_string()))
                            .collect();
                        kv.sort_by_key(|(k, _)| *k);
                        kv
                    },
                    {
                        let mut ks: Vec<u8> = s.context().commits.keys().copied().collect();
                        ks.sort_unstable();
                        ks
                    },
                    {
                        let mut ks: Vec<u8> =
                            s.context().commit_invocations.keys().copied().collect();
                        ks.sort_unstable();
                        ks
                    },
                    s.context().has_sent_commit(),
                    s.context()
                        .preparation_hash
                        .map(|h| format!("{h}")[2..8].to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    s.context()
                        .proposed_block_hash
                        .map(|h| format!("{h}")[2..10].to_string())
                        .unwrap_or_else(|| "-".to_string()),
                )
            })
            .collect();
        assert!(
            honest_hashes.len() >= required_honest,
            "multiblock seed={seed} height={block_index} (primary={primary_v0}, byz={byzantine_primary}, crash={crash_victim}, restarted={did_restart}, now={now}): expected >= {required_honest} commits, got {} [{}]",
            honest_hashes.len(),
            diag.join("; ")
        );
        let canonical = honest_hashes[0].1;
        for (idx, hash) in &honest_hashes {
            assert_eq!(
                *hash, canonical,
                "SAFETY VIOLATION multiblock seed={seed} height={block_index}: node {idx} {hash} != {canonical}"
            );
        }
        prev_hash = canonical;
        base_time = now + 5_000;
        chain_hashes.push(canonical);
    }

    chain_hashes
}

#[tokio::test]
async fn dbft_7_node_multiblock_rotation_and_crash_restart_chaos() {
    for seed in 1..=25u64 {
        let hashes = run_multiblock_chained_chaos_seed(seed, 5);
        assert_eq!(hashes.len(), 5);
    }
}
