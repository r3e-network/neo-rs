//! The elected set for the successor of one committed local tip. This is
//! independent of the node's wallet, synchronization and current dBFT view.

use crate::consensus::Election;
use anyhow::{Context, Result};
use neo_cryptography::Hex;
use neo_system::NeoSystem;
use serde_json::{Value, json};

fn next_round(height: u32, count: usize) -> Result<(u32, u32)> {
    let signing = height.checked_add(1).context("no next signing height")?;
    // ConsensusContext::primary_index at view zero. A view change rotates it.
    let primary = signing
        .checked_rem(u32::try_from(count)?)
        .context("no validators")?;
    Ok((signing, primary))
}

pub(super) fn read(system: &NeoSystem) -> Result<Value> {
    let settings = system.settings();
    // Election::read checks the header and its NextConsensus, and returns
    // the exact seat order used by the actor. Even at a refresh boundary,
    // votes for the following term must not change who signs H + 1.
    let election = Election::read(&system.try_read_snapshot()?, settings)?;
    let count = election.validators.len();
    let (signing, primary) = next_round(election.height, count)?;
    let validators: Vec<_> = election
        .validators
        .iter()
        .enumerate()
        .map(|(index, key)| json!({"index":index, "public_key":Hex::encode(key.as_bytes())}))
        .collect();
    Ok(json!({
        "network_magic":settings.network,
        "current_height":election.height, "tip_hash":election.hash.to_string(),
        "signing_height":signing, "view0_primary":primary,
        "validator_count":count, "quorum":neo_consensus::required_signatures(count),
        "validators":validators,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_consensus::{ConsensusContext, ValidatorInfo};
    use neo_execution::Contract;
    use neo_protocol::ProtocolSettings;

    #[test]
    fn view_zero_matches_dbft_including_rotation_and_last_height() {
        let keys = ProtocolSettings::mainnet().standby_validators();
        for n in [1, 4, 7] {
            let validators = keys
                .iter()
                .take(n)
                .enumerate()
                .map(|(index, key)| ValidatorInfo {
                    index: index as u8,
                    public_key: key.clone(),
                    script_hash: Contract::create_signature_contract(key.clone()).script_hash(),
                })
                .collect();
            let mut ctx = ConsensusContext::new(1, validators, None, None);
            for h in [0, 1, 2, 3, 4, 5, 6, 7, u32::MAX - 1] {
                ctx.block_index = h + 1;
                assert_eq!(
                    next_round(h, n).unwrap(),
                    (h + 1, u32::from(ctx.primary_index()))
                );
            }
        }
        assert!(next_round(u32::MAX, 4).is_err());
        assert!(next_round(0, 0).is_err());
    }

    #[tokio::test]
    async fn requires_a_committed_tip_and_preserves_the_elected_seat_order() -> Result<()> {
        let mut committee = ProtocolSettings::mainnet().standby_validators();
        committee.sort();
        committee.reverse();
        for (count, quorum) in [(4, 3), (7, 5)] {
            // Select the voting leaders first, then order only the elected
            // keys. Sorting the full committee first would pick other seats.
            let mut elected = committee[..count].to_vec();
            elected.sort();
            let settings = ProtocolSettings {
                network: 0x123456,
                validators_count: count as i32,
                standby_committee: committee.clone(),
                ..ProtocolSettings::default_settings()
            };
            let system =
                NeoSystem::new_with_state_service_deferring_genesis(settings, None, None, None)?;
            assert!(read(&system).is_err());
            system.persist_genesis_if_absent()?;
            let report = read(&system)?;
            assert_eq!(report["network_magic"], 0x123456);
            assert_eq!(report["current_height"], 0);
            assert_eq!(
                report["tip_hash"],
                system.genesis_block().hash().to_string()
            );
            assert_eq!(report["signing_height"], 1);
            assert_eq!(report["view0_primary"], 1);
            assert_eq!(report["validator_count"], count);
            assert_eq!(report["quorum"], quorum);
            let rows = report["validators"].as_array().context("validator list")?;
            assert_eq!(rows.len(), count);
            for (index, key) in elected.iter().enumerate() {
                assert_eq!(
                    rows[index],
                    json!({"index":index,"public_key":Hex::encode(key.as_bytes())})
                );
            }
            system.shutdown().await?;
        }
        Ok(())
    }
}
