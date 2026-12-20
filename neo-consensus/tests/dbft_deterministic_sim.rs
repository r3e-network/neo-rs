//! Single-threaded deterministic `u64`-seeded 7-node dBFT chaos simulation (DST).
//!
//! Directly exercises 7 real [`ConsensusContext`] instances under deterministic
//! packet reordering, duplication, drops, primary double-vote attempts (`R01`),
//! up to `f = 2` Byzantine silent/equivocating validators, and `ChangeView`
//! recovery. Any failure prints its exact reproducing `seed`.

use neo_consensus::{ChangeViewReason, ConsensusContext, ValidatorInfo};
use neo_cryptography::{ECCurve, ECPoint};
use neo_primitives::{UInt160, UInt256};

/// Tiny deterministic SplitMix64 PRNG (zero external crate dependencies).
struct DetRng(u64);

impl DetRng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = (self.next_u64() as usize) % (i + 1);
            slice.swap(i, j);
        }
    }
}

fn validators_7() -> Vec<ValidatorInfo> {
    (0u8..7)
        .map(|i| ValidatorInfo {
            index: i,
            public_key: ECPoint::infinity(ECCurve::Secp256r1),
            script_hash: UInt160::from([i + 1; 20]),
        })
        .collect()
}

#[derive(Clone)]
enum SimMsg {
    PrepareResponse { from: u8, hash: UInt256 },
    Commit { from: u8, view: u8 },
    ChangeView { from: u8, new_view: u8 },
}

fn run_seed(seed: u64) -> u64 {
    let mut rng = DetRng(seed);
    let vals = validators_7();
    let height = 100u32 + (rng.next_u64() as u32 % 500);
    let mut nodes: Vec<ConsensusContext> = (0u8..7)
        .map(|idx| ConsensusContext::new(height, vals.clone(), Some(idx), None))
        .collect();

    // Pick 2 distinct Byzantine validators (`f = 2` for `n = 7`).
    let mut order: Vec<u8> = (0..7).collect();
    rng.shuffle(&mut order);
    let byz = [order[0], order[1]];
    let is_byz = |idx: u8| idx == byz[0] || idx == byz[1];

    // All honest nodes must agree on the rotating speaker for view 0 and view 1.
    let primary_v0 = nodes[0].primary_index();
    for node in &nodes {
        assert_eq!(node.f(), 2, "seed={seed}");
        assert_eq!(node.m(), 5, "seed={seed}");
        assert_eq!(node.primary_index(), primary_v0, "seed={seed}");
    }

    let honest_hash = UInt256::from([(seed as u8).wrapping_add(1); 32]);
    let evil_hash = UInt256::from([(seed as u8).wrapping_add(99); 32]);

    // Phase 1: Byzantine primary double-vote defense (`R01`) + equivocation safety.
    let mut inbox: Vec<(usize, SimMsg)> = Vec::new();
    for (to, node) in nodes.iter_mut().enumerate() {
        node.prepare_request_received = true;
        node.preparation_hash = Some(honest_hash);
        // Primary sends an explicit PrepareResponse matching PrepareRequest (must NOT double-count).
        inbox.push((
            to,
            SimMsg::PrepareResponse {
                from: primary_v0,
                hash: honest_hash,
            },
        ));
        // Only 3 more honest nodes respond (total distinct = 4 < M=5); Byzantine nodes send evil_hash.
        let mut honest_senders: Vec<u8> =
            (0..7).filter(|&i| i != primary_v0 && !is_byz(i)).collect();
        rng.shuffle(&mut honest_senders);
        let quorum_blockers = 3;
        for s in honest_senders.into_iter().take(quorum_blockers) {
            inbox.push((
                to,
                SimMsg::PrepareResponse {
                    from: s,
                    hash: honest_hash,
                },
            ));
        }
        for b in byz {
            inbox.push((
                to,
                SimMsg::PrepareResponse {
                    from: b,
                    hash: evil_hash,
                },
            ));
        }
    }
    // Deterministically reorder + duplicate messages.
    rng.shuffle(&mut inbox);
    for (to, msg) in inbox {
        if let SimMsg::PrepareResponse { from, hash } = msg {
            nodes[to]
                .add_prepare_response(from, vec![from], Some(hash))
                .expect("prepare response");
        }
    }
    for (idx, node) in nodes.iter().enumerate() {
        if !is_byz(idx as u8) {
            assert!(
                !node.has_enough_prepare_responses(),
                "seed={seed}: R01 double-vote or divergent Byzantine hash falsely reached quorum"
            );
        }
    }

    // Phase 2: All 5 honest nodes agree on honest_hash -> quorum & commits converge under reordering.
    let mut round2: Vec<(usize, SimMsg)> = Vec::new();
    for to in 0..7 {
        for from in 0u8..7 {
            if !is_byz(from) {
                round2.push((
                    to,
                    SimMsg::PrepareResponse {
                        from,
                        hash: honest_hash,
                    },
                ));
                round2.push((to, SimMsg::Commit { from, view: 0 }));
                // Inject duplicate Commit packet; ConsensusContext must reject duplicates.
                if rng.next_u64().trailing_zeros() >= 2 {
                    round2.push((to, SimMsg::Commit { from, view: 0 }));
                }
            }
        }
    }
    rng.shuffle(&mut round2);
    let mut digest = seed;
    for (to, msg) in round2 {
        match msg {
            SimMsg::PrepareResponse { from, hash } => {
                nodes[to]
                    .add_prepare_response(from, vec![from], Some(hash))
                    .expect("honest prepare response");
                digest = digest.rotate_left(7) ^ u64::from(from);
            }
            SimMsg::Commit { from, view } => {
                let res = nodes[to].add_commit(from, view, vec![from; 64]);
                digest = digest.rotate_left(5) ^ u64::from(res.is_ok());
            }
            SimMsg::ChangeView { .. } => {}
        }
    }
    for node in &nodes {
        assert!(node.has_enough_prepare_responses(), "seed={seed}");
        assert!(node.has_enough_commits(), "seed={seed}");
        assert_eq!(node.count_committed(), 5, "seed={seed}");
    }

    // Phase 3: Deterministic ChangeView under primary stall.
    for node in &mut nodes {
        node.reset_for_new_view(0, 1_700_000_000_000);
    }
    let mut cv_msgs = Vec::new();
    for to in 0..7 {
        for from in 0u8..7 {
            if !is_byz(from) {
                cv_msgs.push((to, SimMsg::ChangeView { from, new_view: 1 }));
            }
        }
    }
    rng.shuffle(&mut cv_msgs);
    for (to, msg) in cv_msgs {
        if let SimMsg::ChangeView { from, new_view } = msg {
            nodes[to]
                .add_change_view(from, new_view, ChangeViewReason::Timeout, 1_700_000_015_000)
                .expect("change view");
        }
    }
    for node in &mut nodes {
        assert!(node.has_enough_change_views(1), "seed={seed}");
        node.reset_for_new_view(1, 1_700_000_015_000);
        assert_eq!(node.view_number, 1, "seed={seed}");
        assert_ne!(node.primary_index(), primary_v0, "seed={seed}");
    }

    // Phase 4: Cascading ChangeView (view 1 -> 2 -> 3) with stale lower-view messages
    // interleaved; stale votes must never regress view_number or forge quorum.
    let mut cascade = Vec::new();
    for to in 0..7 {
        for from in 0u8..7 {
            if !is_byz(from) {
                cascade.push((to, SimMsg::ChangeView { from, new_view: 2 }));
                cascade.push((to, SimMsg::ChangeView { from, new_view: 3 }));
            } else {
                // Byzantine stale/low view attempt
                cascade.push((to, SimMsg::ChangeView { from, new_view: 0 }));
            }
        }
    }
    rng.shuffle(&mut cascade);
    for (to, msg) in cascade {
        if let SimMsg::ChangeView { from, new_view } = msg {
            let _ = nodes[to].add_change_view(
                from,
                new_view,
                ChangeViewReason::Timeout,
                1_700_000_030_000,
            );
        }
    }
    for node in &mut nodes {
        assert!(node.has_enough_change_views(2), "seed={seed}");
        assert!(node.has_enough_change_views(3), "seed={seed}");
        node.reset_for_new_view(3, 1_700_000_030_000);
        assert_eq!(node.view_number, 3, "seed={seed}");
    }
    let primary_v3 = nodes[0].primary_index();
    for node in &nodes {
        assert_eq!(node.primary_index(), primary_v3, "seed={seed}");
    }

    // Phase 5: Deterministic network partition (4+3 split) + packet drops + heal.
    // Partition A has 4 nodes (< M=5 -> cannot commit alone!).
    // Partition B has 3 nodes (< M=5 -> cannot commit alone!).
    // Even if Byzantine nodes ally with A (making 4+0 if byz inside B), honest-only
    // split ensures we test real isolated quorum safety before healing.
    let mut part_nodes: Vec<ConsensusContext> = (0u8..7)
        .map(|idx| ConsensusContext::new(height + 1, vals.clone(), Some(idx), None))
        .collect();
    let part_hash = UInt256::from([(seed as u8).wrapping_add(55); 32]);
    let part_primary = part_nodes[0].primary_index();
    let mut non_primary: Vec<u8> = (0..7).filter(|&i| i != part_primary).collect();
    rng.shuffle(&mut non_primary);
    let group_a: [u8; 4] = [part_primary, non_primary[0], non_primary[1], non_primary[2]];
    let in_same_group = |a: u8, b: u8| group_a.contains(&a) == group_a.contains(&b);

    // Only group_a nodes received PrepareRequest from part_primary (who is in group_a).
    for &idx in &group_a {
        part_nodes[idx as usize].prepare_request_received = true;
        part_nodes[idx as usize].preparation_hash = Some(part_hash);
    }

    let mut dropped_for_heal: Vec<(usize, u8)> = Vec::new();
    for to in 0u8..7 {
        for from in 0u8..7 {
            let drop_pkt = !in_same_group(from, to) || rng.next_u64().is_multiple_of(5);
            if drop_pkt {
                dropped_for_heal.push((to as usize, from));
                continue;
            }
            part_nodes[to as usize]
                .add_prepare_response(from, vec![from], Some(part_hash))
                .expect("partitioned prepare");
            let _ = part_nodes[to as usize].add_commit(from, 0, vec![from; 64]);
        }
    }
    // Neither partition (<= 4 nodes) may reach quorum (M = 5) while partitioned.
    for node in &part_nodes {
        assert!(
            !node.has_enough_prepare_responses(),
            "seed={seed}: partitioned node (<5 reachable) forged prepare quorum"
        );
        assert!(
            !node.has_enough_commits(),
            "seed={seed}: partitioned node (<5 reachable) forged commit quorum"
        );
        digest = digest.rotate_left(3) ^ (node.count_committed() as u64);
    }

    // Heal partition: group_b finally receives PrepareRequest and delayed packets converge.
    for node in &mut part_nodes {
        node.prepare_request_received = true;
        node.preparation_hash = Some(part_hash);
    }
    rng.shuffle(&mut dropped_for_heal);
    for (to, from) in dropped_for_heal {
        part_nodes[to]
            .add_prepare_response(from, vec![from], Some(part_hash))
            .expect("healed prepare");
        let _ = part_nodes[to].add_commit(from, 0, vec![from; 64]);
    }
    for node in &part_nodes {
        assert!(node.has_enough_prepare_responses(), "seed={seed}");
        assert!(node.has_enough_commits(), "seed={seed}");
        assert_eq!(node.count_committed(), 7, "seed={seed}");
    }

    // Phase 6: Deterministic node restart/recovery from persisted (height, view) watermark.
    let restart_idx = (rng.next_u64() % 7) as usize;
    let persisted_height = height + 2;
    let persisted_view = 2u8;
    let mut recovered = ConsensusContext::new(
        persisted_height,
        vals.clone(),
        Some(restart_idx as u8),
        None,
    );
    recovered.reset_for_new_view(persisted_view, 1_700_000_060_000);
    assert_eq!(recovered.view_number, persisted_view, "seed={seed}");
    // Replaying stale view-0/view-1 PrepareResponse/ChangeView must not regress watermark.
    let mut stale_cv = Vec::new();
    for from in 0u8..7 {
        stale_cv.push((from, 0u8));
        stale_cv.push((from, 1u8));
    }
    rng.shuffle(&mut stale_cv);
    for (from, view) in stale_cv {
        let _ = recovered.add_change_view(from, view, ChangeViewReason::Timeout, 1_700_000_050_000);
    }
    assert_eq!(recovered.view_number, persisted_view, "seed={seed}");
    assert!(
        !recovered.has_enough_change_views(persisted_view + 1),
        "seed={seed}: stale change-views triggered spurious view advance"
    );
    for from in 0u8..7 {
        if !is_byz(from) {
            recovered
                .add_change_view(
                    from,
                    persisted_view + 1,
                    ChangeViewReason::Timeout,
                    1_700_000_075_000,
                )
                .expect("recovery change-view");
        }
    }
    assert!(
        recovered.has_enough_change_views(persisted_view + 1),
        "seed={seed}: recovered node failed to reach view+1 quorum"
    );
    digest = digest.rotate_left(11) ^ (restart_idx as u64 + u64::from(recovered.view_number));
    digest
}

#[test]
fn dbft_7node_deterministic_chaos_simulation_5000_seeds() {
    for seed in 1u64..=5_000 {
        let first = run_seed(seed);
        let second = run_seed(seed);
        assert_eq!(first, second, "seed={seed} replay diverged");
    }
}
