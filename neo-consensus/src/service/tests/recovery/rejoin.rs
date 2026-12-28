//! A partition has enough members to prepare, but not to commit. Each of
//! those members then times out. The returning validator has missed both
//! the proposal and the change-view messages.
use super::*;
use crate::service::tests::helpers::PersistCompletedHarness;

struct Network {
    nodes: Vec<ConsensusService>,
    queues: Vec<mpsc::Receiver<ConsensusEvent>>,
    quorum: usize,
    finalized: Vec<usize>,
}

impl Network {
    fn prepared_minority(n: usize) -> Self {
        let mut harness = PersistCompletedHarness::new(1234, n);
        // View 0 primary is 1. View 1 primary will be the returning seat 0.
        harness
            .persist_completed_all(n as u32, UInt256::zero(), 1_000)
            .unwrap();
        let (mut nodes, queues) = harness.into_parts();
        let quorum = nodes[0].context().m();
        for node in &mut nodes[1..quorum] {
            // Seat 0 has been away since two blocks ago. The last F seats
            // signed the parent, then went offline before this round.
            for index in 0..n {
                node.context
                    .last_seen_messages
                    .insert(index as u8, n as u32 - u32::from(index == 0));
            }
        }
        let mut network = Self {
            nodes,
            queues,
            quorum,
            finalized: vec![0; n],
        };
        network.nodes[1]
            .on_timer_tick(1_000 + crate::context::BLOCK_TIME_MS + 1)
            .unwrap();
        let messages = network.take(1..quorum);
        network.deliver(&messages, 1..quorum);
        let responses = network.take(1..quorum);
        network.deliver(&responses, 1..quorum);
        for node in &network.nodes[1..quorum] {
            assert_eq!(node.context.count_preparations(), quorum - 1);
            assert!(!node.context.has_sent_commit());
            assert_eq!(node.context.count_failed(), 1);
        }
        network
    }

    fn take(&mut self, from: std::ops::Range<usize>) -> Vec<ConsensusPayload> {
        let mut messages = vec![];
        for i in from {
            while let Ok(event) = self.queues[i].try_recv() {
                match event {
                    ConsensusEvent::RequestTransactions { .. } => {
                        self.nodes[i].on_transactions_received(vec![]).unwrap();
                    }
                    ConsensusEvent::BroadcastMessage(payload) => messages.push(payload),
                    ConsensusEvent::BlockCommitted { .. } => self.finalized[i] += 1,
                    ConsensusEvent::ViewChanged { .. } => {}
                }
            }
        }
        messages
    }

    fn deliver(&mut self, messages: &[ConsensusPayload], to: std::ops::Range<usize>) {
        for message in messages {
            for i in to.clone() {
                if i != usize::from(message.validator_index) {
                    match self.nodes[i].process_message(message.clone()) {
                        Ok(()) | Err(crate::ConsensusError::AlreadyReceived(_)) => {}
                        Err(e) => panic!("delivery to {i} of {:?}: {e}", message.message_type),
                    }
                }
            }
        }
    }

    fn recover_zero(&mut self) -> Vec<ConsensusPayload> {
        self.nodes[0].request_recovery().unwrap();
        let request = self.take(0..1);
        self.deliver(&request, 1..self.quorum);
        let replies = self.take(1..self.quorum);
        assert_eq!(replies.len(), self.nodes[0].context.f() + 1);
        assert!(
            replies
                .iter()
                .all(|p| p.message_type == ConsensusMessageType::RecoveryMessage)
        );
        self.deliver(&replies, 0..1);
        replies
    }
}

#[test]
fn prepared_minority_rejoins_via_an_ordinary_view_change() {
    for n in [4, 7] {
        let mut net = Network::prepared_minority(n);
        let m = net.quorum;
        for node in &mut net.nodes[1..m] {
            node.request_change_view(ChangeViewReason::Timeout, 42_000)
                .unwrap();
        }
        // Vote retries can reach seat 0 later, in either order relative to recovery.
        let changes = net.take(1..m);
        assert_eq!(changes.len(), m - 1);
        net.deliver(&changes, 1..m);
        for node in &net.nodes[1..m] {
            assert_eq!(node.context.view_number, 0);
            assert_eq!(node.context.count_change_views(1), m - 1);
            assert!(node.context.not_accepting_payloads_due_to_view_changing());
        }
        let replies = net.recover_zero();
        assert!(
            !net.nodes[0].context.has_sent_commit(),
            "seat 0 locked onto a view that all other live members are leaving"
        );
        assert_eq!(net.nodes[0].context.view_number, 0);
        for node in &net.nodes[1..m] {
            assert_eq!(node.context.count_failed(), 0);
            assert_eq!(node.context.count_preparations(), m - 1);
            assert!(node.context.not_accepting_payloads_due_to_view_changing());
        }
        // No synthetic votes or timer changes. A normal timeout supplies the
        // last vote, then delayed change-view messages catch up the new primary.
        net.deliver(&replies, 0..1);
        net.nodes[0].on_timer_tick(120_000).unwrap();
        let last = net.take(0..1);
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].message_type, ConsensusMessageType::ChangeView);
        net.deliver(&last, 1..m);
        net.deliver(&changes, 0..1);
        for node in &net.nodes[..m] {
            assert_eq!(node.context.view_number, 1);
            assert!(!node.context.has_sent_commit());
        }
        let now = net.nodes[0].now_ms();
        net.nodes[0].on_timer_tick(now + 120_000).unwrap();
        for _ in 0..8 {
            let messages = net.take(0..m);
            if messages.is_empty() {
                break;
            }
            net.deliver(&messages, 0..m);
        }
        assert_eq!(&net.finalized[..m], vec![1; m]);
        assert_eq!(&net.finalized[m..], vec![0; n - m]);
    }
}

fn assert_complete_replies(replies: &[ConsensusPayload], preparations: usize) {
    for reply in replies {
        let message = RecoveryMessage::deserialize(
            &reply.data,
            reply.block_index,
            reply.view_number,
            reply.validator_index,
        )
        .unwrap();
        assert!(message.prepare_request_message.is_some());
        assert_eq!(message.preparation_messages.len(), preparations);
    }
}

#[test]
fn prepared_minority_still_helps_up_to_f_timeouts() {
    for n in [4, 7] {
        let mut net = Network::prepared_minority(n);
        let m = net.quorum;
        let f = net.nodes[1].context.f();
        for node in &mut net.nodes[1..=f] {
            node.request_change_view(ChangeViewReason::Timeout, 42_000)
                .unwrap();
        }
        let changes = net.take(1..m);
        net.deliver(&changes, 1..m);
        let replies = net.recover_zero();
        assert!(net.nodes[0].context.has_sent_commit());
        assert_complete_replies(&replies, m - 1);
    }
}

#[test]
fn prepared_minority_preserves_evidence_if_a_commit_has_already_arrived() {
    let mut net = Network::prepared_minority(4);
    // The last member received these votes before the others timed out. Its
    // commit is delayed in transit. The remaining members have since voted
    // for a new view, but still have to make the old proposal recoverable.
    let previous = net.nodes[1].build_recovery_message().unwrap();
    let payload = net.nodes[1]
        .create_payload(ConsensusMessageType::RecoveryMessage, previous.serialize())
        .unwrap();
    net.nodes[0].process_message(payload).unwrap();
    let mut commits = net.take(0..1);
    commits.retain(|p| p.message_type == ConsensusMessageType::Commit);
    assert_eq!(commits.len(), 1);
    for node in &mut net.nodes[1..3] {
        node.request_change_view(ChangeViewReason::Timeout, 42_000)
            .unwrap();
    }
    let changes = net.take(1..3);
    net.deliver(&changes, 1..3);
    net.deliver(&commits, 1..3);
    for node in &net.nodes[1..3] {
        assert_eq!(node.context.count_committed(), 1);
        assert!(node.context.not_accepting_payloads_due_to_view_changing());
    }
    let replies = net.recover_zero();
    assert_complete_replies(&replies, 2);
    assert!(net.nodes[0].context.has_sent_commit());
}

// At H=n+2 the primary rotates 2 -> 1 -> 0. Seat zero missed the
// transition to view 1. Seat M goes offline just after voting for it.
fn lagging_view(n: usize, timeouts: usize) -> (Network, Vec<ConsensusPayload>) {
    let mut harness = PersistCompletedHarness::new(1234, n);
    harness
        .persist_completed_all(n as u32 + 1, UInt256::zero(), 1_000)
        .unwrap();
    let (nodes, queues) = harness.into_parts();
    let m = nodes[0].context.m();
    let mut net = Network {
        nodes,
        queues,
        quorum: m,
        finalized: vec![0; n],
    };
    for node in &mut net.nodes[1..=m] {
        node.context.last_seen_messages.insert(0, n as u32);
        node.request_change_view(ChangeViewReason::Timeout, 42_000)
            .unwrap();
    }
    let first = net.take(1..m + 1);
    assert_eq!(first.len(), m);
    net.deliver(&first, 1..m + 1);
    assert_eq!(net.nodes[0].context.view_number, 0);
    assert_eq!(net.nodes[1].context.view_number, 1);
    assert!(net.nodes[1].context.is_primary());
    net.nodes[1].on_timer_tick(u64::MAX).unwrap();
    for _ in 0..2 {
        let messages = net.take(1..m);
        net.deliver(&messages, 1..m);
    }
    for node in &net.nodes[1..m] {
        assert_eq!(node.context.count_preparations(), m - 1);
        assert!(!node.context.has_sent_commit());
    }
    for node in &mut net.nodes[1..=timeouts] {
        node.request_change_view(ChangeViewReason::Timeout, node.now_ms())
            .unwrap();
    }
    let changes = net.take(1..m);
    assert_eq!(changes.len(), timeouts);
    net.deliver(&changes, 1..m);
    (net, changes)
}

#[test]
fn lagging_view_rejoins_without_committing_the_abandoned_intermediate_proposal() {
    for n in [4, 7] {
        let (mut net, changes) = lagging_view(n, crate::context::required_signatures(n) - 1);
        let m = net.quorum;
        for node in &net.nodes[1..m] {
            assert!(node.context.not_accepting_payloads_due_to_view_changing());
            assert_eq!(node.context.count_change_views(2), m - 1);
        }
        net.recover_zero();
        // The same package must prove the transition to view 1 without
        // supplying the partial proposal that the responders are leaving.
        assert_eq!(net.nodes[0].context.view_number, 1);
        assert!(!net.nodes[0].context.has_sent_commit());
        assert_eq!(net.nodes[0].context.count_preparations(), 0);
        // A delayed ChangeAgreement for view 1 also acts as a recovery
        // request at the other seats. Its replies must follow the same rule.
        let agreement = net.take(0..1);
        assert_eq!(agreement.len(), 1);
        assert_eq!(agreement[0].message_type, ConsensusMessageType::ChangeView);
        assert_eq!(agreement[0].view_number, 0);
        net.deliver(&agreement, 1..m);
        let replies = net.take(1..m);
        assert_eq!(replies.len(), net.nodes[0].context.f() + 1);
        net.deliver(&replies, 0..1);
        assert!(!net.nodes[0].context.has_sent_commit());

        net.nodes[0].on_timer_tick(u64::MAX).unwrap();
        let last = net.take(0..1);
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].message_type, ConsensusMessageType::ChangeView);
        assert_eq!(last[0].view_number, 1);
        net.deliver(&last, 1..m);
        net.deliver(&changes, 0..1);
        for node in &net.nodes[..m] {
            assert_eq!(node.context.view_number, 2);
            assert!(!node.context.has_sent_commit());
        }
        net.nodes[0].on_timer_tick(u64::MAX).unwrap();
        for _ in 0..8 {
            let messages = net.take(0..m);
            if messages.is_empty() {
                break;
            }
            net.deliver(&messages, 0..m);
        }
        assert_eq!(&net.finalized[..m], vec![1; m]);
        assert_eq!(&net.finalized[m..], vec![0; n - m]);
    }
}

#[test]
fn seven_seat_rejoin_uses_a_recovery_broadcast_for_another_requester() {
    // Mirror the mixed-client H1 schedule. Seat 1 misses the first transition,
    // and seat 4 leaves after voting. The v1 primary is seat 0.
    let mut harness = PersistCompletedHarness::new(1234, 7);
    harness
        .persist_completed_all(0, UInt256::zero(), 1_000)
        .unwrap();
    let (nodes, queues) = harness.into_parts();
    let mut net = Network {
        quorum: nodes[0].context.m(),
        nodes,
        queues,
        finalized: vec![0; 7],
    };
    let live = [0, 2, 3, 6];
    let relay = |net: &mut Network| {
        let messages = net.take(0..7);
        for i in live {
            net.deliver(&messages, i..i + 1);
        }
        messages
    };
    for i in [0, 2, 3, 4, 6] {
        net.nodes[i]
            .request_change_view(ChangeViewReason::Timeout, 42_000)
            .unwrap();
    }
    let votes = relay(&mut net);
    assert_eq!(votes.len(), net.quorum);
    assert!(net.nodes[0].context.is_primary());
    net.nodes[0].on_timer_tick(u64::MAX).unwrap();
    relay(&mut net); // PrepareRequest
    relay(&mut net); // PrepareResponses
    for i in live {
        let node = &mut net.nodes[i];
        node.request_change_view(ChangeViewReason::Timeout, node.now_ms())
            .unwrap();
    }
    relay(&mut net);
    for i in live {
        let ctx = &net.nodes[i].context;
        assert_eq!(ctx.view_number, 1);
        assert_eq!(ctx.count_preparations(), net.quorum - 1);
        assert_eq!(ctx.count_change_views(2), 4);
        assert!(ctx.not_accepting_payloads_due_to_view_changing());
        assert_eq!(ctx.count_committed(), 0);
    }

    // Deliver concurrent requests to 0 in a fixed order. Its index is outside
    // 1's responder set [2,3,4], but inside 6's wraparound set [0,1,2].
    for i in [1, 6] {
        net.nodes[i].request_recovery().unwrap();
        let request = net.take(i..i + 1);
        assert_eq!(request.len(), 1);
        assert_eq!(
            request[0].message_type,
            ConsensusMessageType::RecoveryRequest
        );
        net.deliver(&request, 0..1);
        if i == 1 {
            assert!(net.take(0..1).is_empty());
        }
    }
    let [reply]: [ConsensusPayload; 1] = net.take(0..1).try_into().unwrap();
    assert_eq!(reply.message_type, ConsensusMessageType::RecoveryMessage);
    assert_eq!(
        (reply.block_index, reply.view_number, reply.validator_index),
        (1, 1, 0)
    );
    let proof = RecoveryMessage::deserialize(&reply.data, 1, 1, 0).unwrap();
    assert!(proof.prepare_request_message.is_none() && proof.preparation_hash.is_none());
    assert!(proof.preparation_messages.is_empty() && proof.commit_messages.is_empty());
    assert_eq!(proof.change_view_messages.len(), net.quorum);
    for vote in votes {
        assert!(proof.change_view_messages.iter().any(|cv| {
            cv.validator_index == vote.validator_index
                && cv.original_view_number == 0
                && cv.invocation_script == invocation_script(&vote.witness)
        }));
    }

    // The broadcast has no recipient field. Seat 1 can verify the signed
    // transition without adopting the abandoned proposal or voting to commit.
    assert_eq!(net.nodes[1].context.view_number, 0);
    net.nodes[1].process_message(reply).unwrap();
    let ctx = &net.nodes[1].context;
    assert_eq!(ctx.view_number, 1);
    assert_eq!(ctx.count_preparations(), 0);
    assert_eq!(ctx.count_change_views(2), 0);
    assert!(!ctx.has_sent_commit());
}

#[test]
fn lagging_view_can_still_use_preparations_at_f_timeouts() {
    for n in [4, 7] {
        let (mut net, _) = lagging_view(n, crate::context::fault_tolerance(n));
        let replies = net.recover_zero();
        assert_complete_replies(&replies, net.quorum - 1);
        assert_eq!(net.nodes[0].context.view_number, 1);
        assert!(net.nodes[0].context.has_sent_commit());
    }
}
