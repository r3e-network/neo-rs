//! A local view of one round. Counts come from the same predicates as the
//! service. They are never combined across observers or used for admission.

use super::DbftRound;
use neo_consensus::{ConsensusContext, ConsensusState};
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RoundSample {
    sampled_at: Instant,
    progress: DbftProgress,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct DbftProgress {
    // Age of the actor publication when read, independent of the health
    // sampler. An older member may not have exposed its round clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_age_ms: Option<u64>,
    pub height: u32,
    pub view: u8,
    pub primary: u8,
    pub seat: Option<u8>,
    // Local seat plus peers observed at this height. The validator list
    // alone says nothing about which members have actually participated.
    pub observed_seats: usize,
    pub quorum: usize,
    pub preparations: usize,
    pub commits: usize,
    // Prior views and buffered commits affect recovery, but do not count
    // towards the signature threshold for this proposal.
    pub height_commits: usize,
    pub change_view_votes: Option<usize>,
    pub requested_view: Option<u8>,
    pub waiting_for_view: bool,
    pub proposal_received: bool,
    pub proposal_rejected: bool,
    pub missing_transactions: Option<usize>,
    pub block_assembled: bool,
}

impl DbftProgress {
    pub(super) fn read(context: &ConsensusContext, missing: Option<usize>, rejected: bool) -> Self {
        let proposal_received = context.proposed_block_hash.is_some();
        let tx_count = if !proposal_received || rejected {
            None
        } else if context.proposed_tx_hashes.is_empty() || context.transactions_available {
            Some(0)
        } else {
            missing
        };

        Self {
            sample_age_ms: None,
            height: context.block_index,
            view: context.view_number,
            primary: context.primary_index(),
            seat: context.my_index,
            observed_seats: context
                .validators
                .iter()
                .filter(|v| {
                    context.my_index == Some(v.index)
                        || context.last_seen_messages.get(&v.index) == Some(&context.block_index)
                })
                .count(),
            quorum: context.m(),
            preparations: context.count_preparations(),
            commits: if proposal_received {
                context.count_commits_for_current_view()
            } else {
                0
            },
            height_commits: context.count_committed(),
            change_view_votes: context
                .view_number
                .checked_add(1)
                .map(|next| context.count_change_views(next)),
            requested_view: context
                .my_index
                .and_then(|id| context.change_views.get(&id))
                .map(|(view, _)| *view)
                .filter(|&view| view > context.view_number),
            waiting_for_view: context.not_accepting_payloads_due_to_view_changing(),
            proposal_received,
            proposal_rejected: rejected,
            missing_transactions: tx_count,
            block_assembled: context.state == ConsensusState::Committed,
        }
    }
}

impl DbftRound {
    pub(super) fn publish(&mut self, progress: DbftProgress, sampled_at: Instant) {
        if let Self::Validating { height, sample } = self
            && *height == progress.height
        {
            *sample = Some(RoundSample {
                sampled_at,
                progress,
            });
        }
    }

    pub(crate) fn progress(self, now: Instant) -> Option<DbftProgress> {
        let Self::Validating {
            height,
            sample: Some(sample),
        } = self
        else {
            return None;
        };
        // A healthy timer continues to report an unchanged round during a stall.
        let (age, fresh) = crate::ops::health::height_sample_age(Some(sample.sampled_at), now);
        if !fresh || sample.progress.height != height {
            return None;
        }
        Some(DbftProgress {
            sample_age_ms: Some(u64::try_from(age?).ok()?),
            ..sample.progress
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_consensus::{ChangeViewReason, ValidatorInfo};
    use neo_execution::contract::Contract;
    use neo_primitives::UInt256;
    use std::time::Duration;

    fn round() -> ConsensusContext {
        let validators = neo_protocol::ProtocolSettings::mainnet()
            .standby_validators()
            .into_iter()
            .enumerate()
            .map(|(index, public_key)| ValidatorInfo {
                index: index as u8,
                script_hash: Contract::create_signature_contract(public_key.clone()).script_hash(),
                public_key,
            })
            .collect::<Vec<_>>();
        assert_eq!(validators.len(), 7);
        ConsensusContext::new(1, validators, Some(0), None)
    }

    #[test]
    fn roster_and_previous_height_do_not_imply_current_participation() {
        let mut ctx = round();
        assert_eq!(DbftProgress::read(&ctx, None, false).observed_seats, 1);
        ctx.last_seen_messages
            .extend([(0, 1), (1, 1), (2, 0), (3, 2), (254, 1)]);
        assert_eq!(DbftProgress::read(&ctx, None, false).observed_seats, 2);
        ctx.my_index = None;
        ctx.last_seen_messages.clear();
        assert_eq!(DbftProgress::read(&ctx, None, false).observed_seats, 0);
    }

    #[test]
    fn progress_separates_view_requests_from_commit_and_preparation_votes() {
        let mut ctx = round();
        ctx.commits.insert(6, vec![1; 64]);
        ctx.commit_view_numbers.insert(6, 0);
        let unknown = DbftProgress::read(&ctx, None, false);
        assert_eq!((unknown.commits, unknown.height_commits), (0, 1));
        assert_eq!(unknown.missing_transactions, None);
        let hash = UInt256::from([3; 32]);
        ctx.proposed_block_hash = Some(hash);
        ctx.preparation_hash = Some(hash);
        ctx.prepare_request_received = true;
        for seat in [0, 1, 2, 5] {
            ctx.prepare_response_hashes.insert(seat, hash);
            ctx.change_views
                .insert(seat, (1, ChangeViewReason::Timeout));
        }
        let stall = DbftProgress::read(&ctx, None, false);
        assert_eq!((stall.primary, stall.quorum), (1, 5));
        assert_eq!((stall.preparations, stall.commits), (4, 1));
        assert_eq!(
            (stall.view, stall.requested_view, stall.change_view_votes),
            (0, Some(1), Some(4))
        );
        assert!(stall.waiting_for_view);
        assert_eq!(stall.missing_transactions, Some(0));
        for (seat, waiting) in [(3, true), (4, false)] {
            ctx.commits.insert(seat, vec![2; 64]);
            ctx.commit_view_numbers.insert(seat, 0);
            assert_eq!(
                DbftProgress::read(&ctx, None, false).waiting_for_view,
                waiting
            );
        }
        ctx.view_number = u8::MAX;
        let future = DbftProgress::read(&ctx, None, false);
        assert_eq!((future.commits, future.height_commits), (0, 3));
        assert_eq!(
            (future.requested_view, future.change_view_votes),
            (None, None)
        );
        let json = serde_json::to_string(&future).unwrap();
        assert!(!json.contains(&hash.to_string()));
        assert_eq!(serde_json::from_str::<DbftProgress>(&json).unwrap(), future);
    }

    #[test]
    fn transaction_count_distinguishes_unknown_rejected_and_verified() {
        let mut ctx = round();
        let hash = UInt256::from([3; 32]);
        ctx.proposed_block_hash = Some(hash);
        ctx.proposed_tx_hashes.push(hash);
        ctx.transactions_available = false;
        assert_eq!(
            DbftProgress::read(&ctx, None, false).missing_transactions,
            None
        );
        assert_eq!(
            DbftProgress::read(&ctx, Some(1), false).missing_transactions,
            Some(1)
        );
        assert_eq!(
            DbftProgress::read(&ctx, Some(1), true).missing_transactions,
            None
        );
        ctx.transactions_available = true;
        assert_eq!(
            DbftProgress::read(&ctx, None, false).missing_transactions,
            Some(0)
        );
    }

    #[test]
    fn progress_expires_by_sample_time_and_cannot_cross_signing_rounds() {
        let now = Instant::now();
        let sample = DbftProgress::read(&round(), None, false);
        for mut state in [
            DbftRound::Waiting,
            DbftRound::SignerUnavailable(1),
            DbftRound::Standby(1),
            DbftRound::Validating {
                height: 2,
                sample: None,
            },
        ] {
            state.publish(sample, now);
            assert_eq!(state.progress(now), None);
        }
        let fresh = DbftRound::Validating {
            height: 1,
            sample: None,
        };
        let mut state = fresh;
        state.publish(sample, now);
        assert_eq!(state.progress(now - Duration::from_secs(1)), None);
        let at_limit = state.progress(now + Duration::from_secs(5)).unwrap();
        assert_eq!(at_limit.sample_age_ms, Some(5000));
        let mut report = serde_json::to_value(at_limit).unwrap();
        assert_eq!(report["sample_age_ms"], 5000);
        report.as_object_mut().unwrap().remove("sample_age_ms");
        assert_eq!(
            serde_json::from_value::<DbftProgress>(report).unwrap(),
            sample
        );
        let later = now + Duration::from_millis(5001);
        assert_eq!(state.progress(later), None);
        state.publish(sample, later);
        assert_eq!(state.progress(later).unwrap().sample_age_ms, Some(0));
        assert_eq!(fresh.progress(later), None);
    }
}
