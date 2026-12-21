//! Production-bound exhaustive Stateright model check driving real
//! [`ConsensusContext`] instances (including `NCON v1` `to_bytes`/`from_bytes`
//! crash recovery, Byzantine primary equivocation in view 0, `R01` primary
//! non-double-count checks, `R02` commit-sign guard, and `ChangeView`
//! recovery into view 1).
//!
//! Unlike abstract quorum models, every transition reconstructs and mutates
//! the actual production [`ConsensusContext`] and asserts its invariants
//! directly on every reachable state in the BFS graph.
//!
//! To avoid redundant interleaving blowup while preserving full asynchronous
//! adversary power, Byzantine validator `3`'s equivocating messages are seeded
//! in the initial network bag; Stateright still explores every subset and
//! every delivery order (including early `PrepareResponse` before
//! `PrepareRequest`, conflicting `A`/`B` proposals, and dropped messages).

use neo_consensus::{ChangeViewReason, ConsensusContext, ValidatorInfo};
use neo_cryptography::{ECCurve, ECPoint};
use neo_primitives::{UInt160, UInt256};
use stateright::{Checker, Model, Property};
use std::collections::{BTreeMap, BTreeSet};

const N: usize = 4;
const F: usize = 1;
/// Block index chosen so view-0 primary is `(3 - 0) % 4 = 3` (Byzantine!)
/// and view-1 primary is `(3 - 1) % 4 = 2` (honest).
const BLOCK_INDEX: u32 = 3;
const MAX_VIEW: u8 = 1;

const BLOCK_A: u8 = 0xA1;
const BLOCK_B: u8 = 0xB2;

fn hash_of(tag: u8) -> UInt256 {
    UInt256::from([tag; 32])
}

fn validators_4() -> Vec<ValidatorInfo> {
    (0..N as u8)
        .map(|i| ValidatorInfo {
            index: i,
            public_key: ECPoint::infinity(ECCurve::Secp256r1),
            script_hash: UInt160::from([i + 1; 20]),
        })
        .collect()
}

/// Verifies a real `NCON v1` `to_bytes()` -> `from_bytes()` crash-restart
/// round-trip preserves every safety-critical predicate on `ConsensusContext`.
fn verify_crash_restart(ctx: &ConsensusContext, node: u8) -> (ConsensusContext, bool) {
    let encoded = ctx.to_bytes().expect("serialize consensus context");
    let after = ConsensusContext::from_bytes(&encoded, validators_4(), Some(node))
        .expect("deserialize consensus context");
    let drifted = after.block_index != ctx.block_index
        || after.view_number != ctx.view_number
        || after.preparation_hash != ctx.preparation_hash
        || after.proposed_block_hash != ctx.proposed_block_hash
        || after.prepare_request_received != ctx.prepare_request_received
        || after.has_sent_commit() != ctx.has_sent_commit()
        || after.has_enough_prepare_responses() != ctx.has_enough_prepare_responses()
        || after.has_enough_commits() != ctx.has_enough_commits()
        || after.has_enough_change_views(MAX_VIEW) != ctx.has_enough_change_views(MAX_VIEW);
    (after, drifted)
}

/// Canonical, hashable projection of a real [`ConsensusContext`] so Stateright
/// BFS deduplicates equivalent states deterministically (free of `HashMap`
/// random iteration order).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct NodeSnapshot {
    id: u8,
    view: u8,
    prepare_request_received: bool,
    preparation_hash: Option<u8>,
    proposed_block_hash: Option<u8>,
    transactions_available: bool,
    /// `(validator_index -> block_tag)`
    prepare_response_hashes: BTreeMap<u8, u8>,
    /// `(validator_index -> (view, block_tag))`
    commits: BTreeMap<u8, (u8, u8)>,
    /// `(validator_index -> new_view)`
    change_views: BTreeMap<u8, u8>,
    /// Finalized block hash tag, if `has_enough_commits()` fired.
    finalized: Option<u8>,
    /// Honest node's own committed block tag history (must never hold > 1 distinct value).
    ever_signed_commit_for: BTreeSet<u8>,
    /// Tracks whether a crash-restart happened while `has_sent_commit() == true`.
    restarted_while_committed: bool,
}

impl NodeSnapshot {
    fn new(id: u8) -> Self {
        Self {
            id,
            view: 0,
            prepare_request_received: false,
            preparation_hash: None,
            proposed_block_hash: None,
            transactions_available: false,
            prepare_response_hashes: BTreeMap::new(),
            commits: BTreeMap::new(),
            change_views: BTreeMap::new(),
            finalized: None,
            ever_signed_commit_for: BTreeSet::new(),
            restarted_while_committed: false,
        }
    }

    fn to_real_context(&self) -> ConsensusContext {
        let mut ctx = ConsensusContext::new(BLOCK_INDEX, validators_4(), Some(self.id), None);
        ctx.view_number = self.view;
        ctx.prepare_request_received = self.prepare_request_received;
        ctx.preparation_hash = self.preparation_hash.map(hash_of);
        ctx.proposed_block_hash = self.proposed_block_hash.map(hash_of);
        ctx.transactions_available = self.transactions_available;
        if self.prepare_request_received {
            ctx.prepare_request_invocation = Some(vec![0x01]);
        }
        for (&sender, &tag) in &self.prepare_response_hashes {
            ctx.add_prepare_response(sender, vec![sender], Some(hash_of(tag)))
                .expect("valid prepare response");
        }
        for (&sender, &(v, _tag)) in &self.commits {
            ctx.add_commit(sender, v, vec![sender; 64])
                .expect("valid commit");
        }
        for (&sender, &nv) in &self.change_views {
            ctx.add_change_view(sender, nv, ChangeViewReason::Timeout, 1_000)
                .expect("valid change view");
        }
        ctx
    }

    fn sync_from(&mut self, ctx: &ConsensusContext, commit_block_lookup: &BTreeMap<(u8, u8), u8>) {
        self.view = ctx.view_number;
        self.prepare_request_received = ctx.prepare_request_received;
        self.preparation_hash = ctx.preparation_hash.map(|h| h.as_byte_slice()[0]);
        self.proposed_block_hash = ctx.proposed_block_hash.map(|h| h.as_byte_slice()[0]);
        self.transactions_available = ctx.transactions_available;
        self.prepare_response_hashes = ctx
            .prepare_response_hashes
            .iter()
            .map(|(&k, v)| (k, v.as_byte_slice()[0]))
            .collect();
        self.commits = ctx
            .commits
            .keys()
            .map(|&k| {
                let v = ctx.commit_view_numbers[&k];
                let tag = self
                    .commits
                    .get(&k)
                    .map(|&(_, old_tag)| old_tag)
                    .or_else(|| commit_block_lookup.get(&(k, v)).copied())
                    .or(self.proposed_block_hash)
                    .expect("commit block tag known");
                (k, (v, tag))
            })
            .collect();
        self.change_views = ctx
            .change_views
            .iter()
            .map(|(&k, &(nv, _))| (k, nv))
            .collect();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum NetMsg {
    PrepareRequest { from: u8, view: u8, block: u8 },
    PrepareResponse { from: u8, view: u8, block: u8 },
    Commit { from: u8, view: u8, block: u8 },
    ChangeView { from: u8, new_view: u8 },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ClusterState {
    nodes: [NodeSnapshot; N - F],
    network: BTreeSet<NetMsg>,
    honest_commit_tags: BTreeMap<(u8, u8), u8>,
    r01_violated: bool,
    r02_violated: bool,
    restart_drift: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Action {
    HonestPropose { node: u8, block: u8 },
    Deliver { to: u8, msg: NetMsg },
    RequestChangeView { node: u8 },
}

struct RealContextDbftModel {
    start_view_1: bool,
    allow_change_view: bool,
}

impl RealContextDbftModel {
    fn maybe_sign_commit_with_crash_check(
        state: &mut ClusterState,
        idx: usize,
        ctx: &mut ConsensusContext,
        block_tag: u8,
    ) {
        if !ctx.has_sent_commit() && ctx.has_enough_prepare_responses() {
            if !ctx.can_sign_commit() {
                state.r02_violated = true;
                return;
            }
            let id = ctx.my_index.expect("honest index");
            let view = ctx.view_number;
            ctx.add_commit(id, view, vec![id; 64])
                .expect("local commit insert");
            state.honest_commit_tags.insert((id, view), block_tag);
            state.nodes[idx].ever_signed_commit_for.insert(block_tag);
            state.nodes[idx].commits.insert(id, (view, block_tag));
            state.network.insert(NetMsg::Commit {
                from: id,
                view,
                block: block_tag,
            });
            // Immediately prove real `NCON v1` crash-restart preserves the
            // CommitSent lock and every quorum predicate.
            let (restarted, drifted) = verify_crash_restart(ctx, id);
            if drifted {
                state.restart_drift = true;
            }
            *ctx = restarted;
            state.nodes[idx].restarted_while_committed = true;
            if ctx.has_enough_commits() {
                state.nodes[idx].finalized = Some(block_tag);
            }
        }
    }
}

impl Model for RealContextDbftModel {
    type State = ClusterState;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        let mut network = BTreeSet::new();
        let mut nodes: [NodeSnapshot; N - F] = std::array::from_fn(|i| NodeSnapshot::new(i as u8));

        if !self.start_view_1 {
            // Seed full equivocating power of Byzantine view-0 primary `3`.
            for block in [BLOCK_A, BLOCK_B] {
                network.insert(NetMsg::PrepareRequest {
                    from: 3,
                    view: 0,
                    block,
                });
                network.insert(NetMsg::PrepareResponse {
                    from: 3,
                    view: 0,
                    block,
                });
                network.insert(NetMsg::Commit {
                    from: 3,
                    view: 0,
                    block,
                });
            }
            if self.allow_change_view {
                network.insert(NetMsg::ChangeView {
                    from: 3,
                    new_view: 1,
                });
            }
        } else {
            // Start right after honest nodes enter ChangeView(1) quorum via
            // real `ConsensusContext::reset_for_new_view(1, ...)`, with
            // Byzantine node `3` still free to forge conflicting view-1 commits.
            for (i, node) in nodes.iter_mut().enumerate() {
                let mut ctx = node.to_real_context();
                ctx.add_change_view(0, 1, ChangeViewReason::Timeout, 1_500)
                    .expect("cv0");
                ctx.add_change_view(1, 1, ChangeViewReason::Timeout, 1_500)
                    .expect("cv1");
                ctx.add_change_view(3, 1, ChangeViewReason::Timeout, 1_500)
                    .expect("cv3");
                assert!(ctx.has_enough_change_views(1));
                ctx.reset_for_new_view(1, 2_000);
                // Verify crash-restart immediately after view change.
                let (restarted, drifted) = verify_crash_restart(&ctx, i as u8);
                assert!(!drifted, "drift after view change restart on node {i}");
                node.sync_from(&restarted, &BTreeMap::new());
            }
            network.insert(NetMsg::Commit {
                from: 3,
                view: 1,
                block: BLOCK_A,
            });
            network.insert(NetMsg::Commit {
                from: 3,
                view: 1,
                block: BLOCK_B,
            });
        }

        vec![ClusterState {
            nodes,
            network,
            honest_commit_tags: BTreeMap::new(),
            r01_violated: false,
            r02_violated: false,
            restart_drift: false,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        for node in &state.nodes {
            let ctx = node.to_real_context();
            if self.start_view_1
                && ctx.is_primary()
                && !ctx.prepare_request_received
                && !ctx.has_sent_commit()
            {
                actions.push(Action::HonestPropose {
                    node: node.id,
                    block: BLOCK_A,
                });
                actions.push(Action::HonestPropose {
                    node: node.id,
                    block: BLOCK_B,
                });
            }

            if self.allow_change_view
                && !self.start_view_1
                && !ctx.has_sent_commit()
                && node.view < MAX_VIEW
                && !node.change_views.contains_key(&node.id)
            {
                actions.push(Action::RequestChangeView { node: node.id });
            }

            for &msg in &state.network {
                let useful = match msg {
                    NetMsg::PrepareRequest { from, view, .. } => {
                        view == node.view
                            && from == ctx.primary_index()
                            && !node.prepare_request_received
                            && !ctx.has_sent_commit()
                    }
                    NetMsg::PrepareResponse { from, view, block } => {
                        view == node.view
                            && !ctx.has_sent_commit()
                            && node.prepare_response_hashes.get(&from) != Some(&block)
                    }
                    NetMsg::Commit { from, view, block } => {
                        view == node.view
                            && !node.commits.contains_key(&from)
                            && node.proposed_block_hash.is_none_or(|h| h == block)
                    }
                    NetMsg::ChangeView { from, new_view } => {
                        new_view > node.view
                            && !ctx.has_sent_commit()
                            && node.change_views.get(&from).is_none_or(|&v| new_view > v)
                    }
                };
                if useful {
                    actions.push(Action::Deliver { to: node.id, msg });
                }
            }
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        match action {
            Action::HonestPropose { node, block } => {
                let idx = usize::from(node);
                let mut ctx = next.nodes[idx].to_real_context();
                if !ctx.is_primary() || ctx.prepare_request_received || ctx.has_sent_commit() {
                    return None;
                }
                let h = hash_of(block);
                ctx.prepare_request_received = true;
                ctx.preparation_hash = Some(h);
                ctx.proposed_block_hash = Some(h);
                ctx.transactions_available = true;
                ctx.purge_mismatched_prepare_responses(h);
                next.network.insert(NetMsg::PrepareRequest {
                    from: node,
                    view: ctx.view_number,
                    block,
                });
                Self::maybe_sign_commit_with_crash_check(&mut next, idx, &mut ctx, block);
                next.nodes[idx].sync_from(&ctx, &next.honest_commit_tags);
            }
            Action::RequestChangeView { node } => {
                let idx = usize::from(node);
                let mut ctx = next.nodes[idx].to_real_context();
                if ctx.has_sent_commit() || ctx.view_number >= MAX_VIEW {
                    return None;
                }
                let new_view = ctx.view_number + 1;
                ctx.add_change_view(node, new_view, ChangeViewReason::Timeout, 2_000)
                    .expect("local change view");
                next.network.insert(NetMsg::ChangeView {
                    from: node,
                    new_view,
                });
                if ctx.has_enough_change_views(new_view) {
                    ctx.reset_for_new_view(new_view, 2_000);
                }
                next.nodes[idx].sync_from(&ctx, &next.honest_commit_tags);
            }
            Action::Deliver { to, msg } => {
                let idx = usize::from(to);
                let mut ctx = next.nodes[idx].to_real_context();
                match msg {
                    NetMsg::PrepareRequest { from, view, block } => {
                        if view != ctx.view_number
                            || from != ctx.primary_index()
                            || ctx.prepare_request_received
                            || ctx.has_sent_commit()
                        {
                            return None;
                        }
                        let h = hash_of(block);
                        ctx.prepare_request_received = true;
                        ctx.preparation_hash = Some(h);
                        ctx.proposed_block_hash = Some(h);
                        ctx.transactions_available = true;
                        ctx.purge_mismatched_prepare_responses(h);
                        ctx.add_prepare_response(to, vec![to], Some(h))
                            .expect("self prepare response");
                        next.network.insert(NetMsg::PrepareResponse {
                            from: to,
                            view,
                            block,
                        });
                        Self::maybe_sign_commit_with_crash_check(&mut next, idx, &mut ctx, block);
                    }
                    NetMsg::PrepareResponse { from, view, block } => {
                        if view != ctx.view_number || ctx.has_sent_commit() {
                            return None;
                        }
                        let h = hash_of(block);
                        let primary = ctx.primary_index();
                        let had_enough_before = ctx.has_enough_prepare_responses();
                        let matching_primary_dup = from == primary
                            && ctx.prepare_request_received
                            && ctx.preparation_hash == Some(h);

                        ctx.add_prepare_response(from, vec![from], Some(h))
                            .expect("add prepare response");

                        // R01: explicit PrepareResponse from primary matching its
                        // PrepareRequest must never inflate quorum count.
                        if matching_primary_dup
                            && !had_enough_before
                            && ctx.has_enough_prepare_responses()
                        {
                            next.r01_violated = true;
                        }

                        if let Some(expected_hash) = ctx.preparation_hash
                            && h == expected_hash
                        {
                            Self::maybe_sign_commit_with_crash_check(
                                &mut next, idx, &mut ctx, block,
                            );
                        }
                    }
                    NetMsg::Commit { from, view, block } => {
                        if view != ctx.view_number || ctx.commits.contains_key(&from) {
                            return None;
                        }
                        if let Some(expected) = ctx.proposed_block_hash
                            && expected != hash_of(block)
                        {
                            return None;
                        }
                        ctx.add_commit(from, view, vec![from; 64])
                            .expect("add commit");
                        next.nodes[idx].commits.insert(from, (view, block));
                        if ctx.has_enough_commits() {
                            next.nodes[idx].finalized = Some(block);
                        }
                    }
                    NetMsg::ChangeView { from, new_view } => {
                        if new_view <= ctx.view_number || ctx.has_sent_commit() {
                            return None;
                        }
                        ctx.add_change_view(from, new_view, ChangeViewReason::Timeout, 2_000)
                            .expect("add change view");
                        if ctx.has_enough_change_views(new_view) {
                            ctx.reset_for_new_view(new_view, 2_000);
                        }
                    }
                }
                next.nodes[idx].sync_from(&ctx, &next.honest_commit_tags);
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        let mut props = vec![
            Property::<Self>::always(
                "agreement: honest nodes never finalize conflicting blocks",
                |_, state| {
                    let finalized: BTreeSet<u8> =
                        state.nodes.iter().filter_map(|n| n.finalized).collect();
                    finalized.len() <= 1
                },
            ),
            Property::<Self>::always(
                "commit_lock: no honest node ever signs commits for two different blocks",
                |_, state| {
                    state
                        .nodes
                        .iter()
                        .all(|n| n.ever_signed_commit_for.len() <= 1)
                },
            ),
            Property::<Self>::always("r01_no_primary_double_count", |_, state| {
                !state.r01_violated
            }),
            Property::<Self>::always("r02_no_commit_without_verified_proposal", |_, state| {
                !state.r02_violated
            }),
            Property::<Self>::always("crash_recovery_state_preservation", |_, state| {
                !state.restart_drift
            }),
        ];

        if self.start_view_1 {
            props.push(Property::<Self>::sometimes(
                "non_vacuity: crash-restart while committed preserves lock through finalization",
                |_, state| {
                    state
                        .nodes
                        .iter()
                        .any(|n| n.restarted_while_committed && n.finalized.is_some())
                },
            ));
            props.push(Property::<Self>::sometimes(
                "non_vacuity: honest view-1 primary finalizes a block",
                |_, state| {
                    state
                        .nodes
                        .iter()
                        .any(|n| n.view == 1 && n.finalized.is_some())
                },
            ));
        } else if self.allow_change_view {
            props.push(Property::<Self>::sometimes(
                "non_vacuity: honest node commits and survives crash-restart",
                |_, state| state.nodes.iter().any(|n| n.restarted_while_committed),
            ));
            props.push(Property::<Self>::sometimes(
                "non_vacuity: honest nodes can reach view 1 via ChangeView quorum",
                |_, state| state.nodes.iter().any(|n| n.view == 1),
            ));
        } else {
            props.push(Property::<Self>::sometimes(
                "non_vacuity: crash-restart while committed preserves lock through finalization",
                |_, state| {
                    state
                        .nodes
                        .iter()
                        .any(|n| n.restarted_while_committed && n.finalized.is_some())
                },
            ));
        }

        props
    }
}

#[test]
fn stateright_real_context_n4_f1_byzantine_view0_finalization() {
    let checker = RealContextDbftModel {
        start_view_1: false,
        allow_change_view: false,
    }
    .checker()
    .threads(4)
    .target_max_depth(8)
    .spawn_bfs()
    .join();

    checker.assert_properties();
    assert!(
        checker.unique_state_count() > 100,
        "expected non-trivial view-0 finalization state graph, got {}",
        checker.unique_state_count()
    );
    eprintln!(
        "real_context view0+finalization+crash BFS explored {} unique states",
        checker.unique_state_count()
    );
}

#[test]
fn stateright_real_context_n4_f1_byzantine_view0_changeview() {
    let checker = RealContextDbftModel {
        start_view_1: false,
        allow_change_view: true,
    }
    .checker()
    .threads(4)
    .target_max_depth(6)
    .spawn_bfs()
    .join();

    checker.assert_properties();
    assert!(
        checker.unique_state_count() > 100,
        "expected non-trivial view-0 changeview state graph, got {}",
        checker.unique_state_count()
    );
    eprintln!(
        "real_context view0+changeview+crash BFS explored {} unique states",
        checker.unique_state_count()
    );
}

#[test]
fn stateright_real_context_n4_f1_view1_recovery_finalization() {
    let checker = RealContextDbftModel {
        start_view_1: true,
        allow_change_view: false,
    }
    .checker()
    .threads(4)
    .target_max_depth(12)
    .spawn_bfs()
    .join();

    checker.assert_properties();
    assert!(
        checker.unique_state_count() > 100,
        "expected non-trivial view-1 state graph, got {}",
        checker.unique_state_count()
    );
    eprintln!(
        "real_context view1+crash BFS explored {} unique states",
        checker.unique_state_count()
    );
}
