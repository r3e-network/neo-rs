//! Bounded exhaustive Stateright model check of dBFT 2.0 single-height
//! quorum agreement safety (including `f` Byzantine equivocating validators).
//!
//! Complements TLC (`formal/consensus/model/neo_dbft_complete.tla`) and the
//! multi-block chaos DST (`dst_chaos.rs`) by exhaustively exploring every
//! reachable message interleaving for `n = 4, f = 1` inside Cargo tests.

use stateright::{Checker, Model, Property};
use std::collections::BTreeSet;

const N: usize = 4;
const F: usize = 1;
/// Honest quorum threshold `2f + 1 = 3` (matches Neo `M = n - (n - 1) / 3`).
const QUORUM: usize = N - (N - 1) / 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct BlockId(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Msg {
    /// Validator `from` prepares `block` in `view`.
    Prepare { from: u8, view: u8, block: BlockId },
    /// Validator `from` commits `block` in `view` after observing a prepare quorum.
    Commit { from: u8, view: u8, block: BlockId },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct NodeState {
    view: u8,
    /// Single value locked by an honest validator per view once it sends `Prepare`.
    prepared: Option<(u8, BlockId)>,
    /// Single value locked by an honest validator once it sends `Commit`.
    committed: Option<BlockId>,
    /// Distinct prepare senders observed for `(view, block)`.
    prepares_seen: BTreeSet<(u8, BlockId, u8)>,
    /// Distinct commit senders observed for `(view, block)`.
    commits_seen: BTreeSet<(u8, BlockId, u8)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DbftState {
    nodes: [NodeState; N],
    /// Network message bag (asynchronous, arbitrary reordering & duplication).
    network: BTreeSet<Msg>,
    /// Values finalized by honest nodes (`0..N-F`).
    finalized: BTreeSet<(u8, BlockId)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Action {
    /// Primary (or Byzantine node `N-1`) broadcasts a proposal/prepare.
    SendPrepare { from: u8, view: u8, block: BlockId },
    /// Honest node delivers a prepare message and locks/commits upon quorum.
    DeliverPrepare { to: u8, msg: Msg },
    /// Honest node delivers a commit message and finalizes upon quorum.
    DeliverCommit { to: u8, msg: Msg },
    /// Honest node advances view (only if it has not yet committed a block).
    ChangeView { node: u8 },
}

struct DbftQuorumModel {
    max_view: u8,
    blocks: [BlockId; 2],
}

impl DbftQuorumModel {
    #[inline]
    fn is_byzantine(id: u8) -> bool {
        usize::from(id) >= N - F
    }

    fn prepare_quorum(state: &NodeState, view: u8, block: BlockId) -> usize {
        state
            .prepares_seen
            .iter()
            .filter(|&&(v, b, _)| v == view && b == block)
            .count()
    }

    fn commit_quorum(state: &NodeState, view: u8, block: BlockId) -> usize {
        state
            .commits_seen
            .iter()
            .filter(|&&(v, b, _)| v == view && b == block)
            .count()
    }
}

impl Model for DbftQuorumModel {
    type State = DbftState;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        let init_node = NodeState {
            view: 0,
            prepared: None,
            committed: None,
            prepares_seen: BTreeSet::new(),
            commits_seen: BTreeSet::new(),
        };
        vec![DbftState {
            nodes: std::array::from_fn(|_| init_node.clone()),
            network: BTreeSet::new(),
            finalized: BTreeSet::new(),
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        // Byzantine node (index 3) may equivocate both block IDs in view 0.
        for &block in &self.blocks {
            let msg = Msg::Prepare {
                from: (N - 1) as u8,
                view: 0,
                block,
            };
            if !state.network.contains(&msg) {
                actions.push(Action::SendPrepare {
                    from: (N - 1) as u8,
                    view: 0,
                    block,
                });
            }
            let cmsg = Msg::Commit {
                from: (N - 1) as u8,
                view: 0,
                block,
            };
            if !state.network.contains(&cmsg) {
                // Allow Byzantine node to forge arbitrary Commit messages.
                actions.push(Action::DeliverCommit {
                    to: (N - 1) as u8,
                    msg: cmsg,
                });
            }
        }

        // Honest nodes `0..N-F`.
        for id in 0..(N - F) as u8 {
            let node = &state.nodes[usize::from(id)];
            // Primary of current view may propose one block if not yet prepared.
            let primary = (usize::from(node.view) % N) as u8;
            if id == primary && node.prepared.is_none() && node.committed.is_none() {
                for &block in &self.blocks {
                    actions.push(Action::SendPrepare {
                        from: id,
                        view: node.view,
                        block,
                    });
                }
            }
            // View change allowed before committing.
            if node.committed.is_none() && node.view < self.max_view {
                actions.push(Action::ChangeView { node: id });
            }
            // Deliver any in-flight message to this honest node.
            for &msg in &state.network {
                match msg {
                    Msg::Prepare { from, view, block } => {
                        if !node.prepares_seen.contains(&(view, block, from)) {
                            actions.push(Action::DeliverPrepare { to: id, msg });
                        }
                    }
                    Msg::Commit { from, view, block } => {
                        if !node.commits_seen.contains(&(view, block, from)) {
                            actions.push(Action::DeliverCommit { to: id, msg });
                        }
                    }
                }
            }
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        match action {
            Action::SendPrepare { from, view, block } => {
                let msg = Msg::Prepare { from, view, block };
                if !Self::is_byzantine(from) {
                    let node = &mut next.nodes[usize::from(from)];
                    if node.prepared.is_some() || node.committed.is_some() {
                        return None;
                    }
                    node.prepared = Some((view, block));
                    node.prepares_seen.insert((view, block, from));
                }
                next.network.insert(msg);
            }
            Action::DeliverPrepare { to, msg } => {
                let Msg::Prepare { from, view, block } = msg else {
                    return None;
                };
                if Self::is_byzantine(to) {
                    return None;
                }
                let node = &mut next.nodes[usize::from(to)];
                if view != node.view {
                    return None;
                }
                node.prepares_seen.insert((view, block, from));
                // Honest backup locks and echoes Prepare for the first block it sees
                // in this view only if not already locked on a commit or another prepare.
                if node.prepared.is_none() && node.committed.is_none() {
                    node.prepared = Some((view, block));
                    node.prepares_seen.insert((view, block, to));
                    next.network.insert(Msg::Prepare {
                        from: to,
                        view,
                        block,
                    });
                }
                // Once `2f + 1` distinct prepares exist for `(view, block)`, emit Commit.
                if node.committed.is_none() && Self::prepare_quorum(node, view, block) >= QUORUM {
                    node.committed = Some(block);
                    node.commits_seen.insert((view, block, to));
                    next.network.insert(Msg::Commit {
                        from: to,
                        view,
                        block,
                    });
                }
            }
            Action::DeliverCommit { to, msg } => {
                let Msg::Commit { from, view, block } = msg else {
                    return None;
                };
                if Self::is_byzantine(to) {
                    // Byzantine equivocation: injects arbitrary Commit into network.
                    next.network.insert(msg);
                    return Some(next);
                }
                let node = &mut next.nodes[usize::from(to)];
                node.commits_seen.insert((view, block, from));
                if Self::commit_quorum(node, view, block) >= QUORUM {
                    node.committed = Some(block);
                    next.finalized.insert((to, block));
                }
            }
            Action::ChangeView { node: id } => {
                let node = &mut next.nodes[usize::from(id)];
                if node.committed.is_some() || node.view >= self.max_view {
                    return None;
                }
                node.view += 1;
                // Preserve `committed` lock; reset uncommitted `prepared` for the new view.
                node.prepared = None;
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always(
                "agreement: honest nodes never finalize conflicting blocks",
                |_, state| {
                    let mut distinct: BTreeSet<BlockId> = BTreeSet::new();
                    for &(_node, block) in &state.finalized {
                        distinct.insert(block);
                    }
                    distinct.len() <= 1
                },
            ),
            Property::<Self>::sometimes(
                "non-vacuity: an honest node can finalize a block",
                |_, state| !state.finalized.is_empty(),
            ),
        ]
    }
}

#[test]
fn stateright_dbft_n4_f1_single_height_agreement() {
    let checker = DbftQuorumModel {
        max_view: 1,
        blocks: [BlockId(0), BlockId(1)],
    }
    .checker()
    .threads(4)
    .target_max_depth(14)
    .spawn_bfs()
    .join();

    checker.assert_properties();
    assert!(
        checker.unique_state_count() > 100,
        "expected non-trivial state graph, got {}",
        checker.unique_state_count()
    );
}
