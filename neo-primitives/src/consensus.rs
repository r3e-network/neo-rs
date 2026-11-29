//! dBFT quorum arithmetic shared by consensus, the state service, the oracle
//! service and the light client.

/// Number of Byzantine validators dBFT tolerates for `validator_count` nodes:
/// `f = (n - 1) / 3` (C# `ConsensusContext.F`).
#[must_use]
pub fn fault_tolerance(validator_count: usize) -> usize {
    validator_count.saturating_sub(1) / 3
}

/// Signatures a dBFT block needs from `validator_count` validators:
/// `M = n - f` with `f = (n - 1) / 3` (C# `ConsensusContext.M`).
///
/// This is the quorum used for the multi-sig witness, so block-size accounting
/// and witness construction must both take it from here.
#[must_use]
pub fn required_signatures(validator_count: usize) -> usize {
    validator_count - fault_tolerance(validator_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quorum_helpers_follow_the_dbft_threshold() {
        assert_eq!((fault_tolerance(0), required_signatures(0)), (0, 0));
        assert_eq!((fault_tolerance(1), required_signatures(1)), (0, 1));
        assert_eq!((fault_tolerance(4), required_signatures(4)), (1, 3));
        assert_eq!((fault_tolerance(7), required_signatures(7)), (2, 5));
        assert_eq!((fault_tolerance(10), required_signatures(10)), (3, 7));
        assert_eq!((fault_tolerance(21), required_signatures(21)), (6, 15));
    }
}
