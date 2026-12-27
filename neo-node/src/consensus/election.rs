//! Admission to a signing round for explicit N3 operating roles.

use super::{NativeHelpers, NeoToken, UInt256};
use anyhow::{Context, Result, ensure};
use neo_cryptography::ECPoint;
use neo_execution::LedgerContract;
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::StoreCache;
use neo_system::NeoSystem;

pub(crate) struct Election {
    pub height: u32,
    pub hash: UInt256,
    pub timestamp: u64,
    pub validators: Vec<ECPoint>,
    pub committee: Vec<ECPoint>,
}

impl Election {
    /// The current committee selects the signers of h+1. At a refresh boundary the
    /// newly computed set goes into that block's NextConsensus for h+2.
    pub(crate) fn read(snapshot: &StoreCache, settings: &ProtocolSettings) -> Result<Self> {
        let cache = snapshot.data_cache();
        let ledger = LedgerContract::new();
        let height = ledger.current_index(cache)?;
        let hash = ledger.current_hash(cache)?;
        let tip = ledger
            .get_trimmed_block(cache, &hash)?
            .context("missing tip header")?;
        ensure!(
            tip.header.index() == height && tip.header.hash() == hash,
            "ledger tip mismatch"
        );
        let count = usize::try_from(settings.validators_count)?;
        ensure!((1..=256).contains(&count), "invalid validator count");
        let neo = NeoToken::new();
        let committee = neo
            .committee_from_snapshot(cache)
            .context("missing persisted committee")?;
        let validators = neo.get_next_block_validators_snapshot(cache, count, settings)?;
        ensure!(
            committee.len() >= count
                && validators.len() == count
                && NativeHelpers::get_bft_address(&validators) == *tip.header.next_consensus(),
            "validator set does not match the tip's NextConsensus"
        );
        Ok(Self {
            height,
            hash,
            timestamp: tip.header.timestamp(),
            validators,
            committee,
        })
    }

    pub(super) fn next_consensus(
        &self,
        snapshot: &StoreCache,
        settings: &ProtocolSettings,
        next: u32,
    ) -> Result<UInt160> {
        if NativeHelpers::should_refresh_committee(next, settings.committee_members_count()) {
            let validators = NeoToken::new()
                .compute_next_block_validators_snapshot(snapshot.data_cache(), settings)?;
            ensure!(
                validators.len() == self.validators.len(),
                "incomplete elected validator set"
            );
            return Ok(NativeHelpers::get_bft_address(&validators));
        }
        Ok(NativeHelpers::get_bft_address(&self.validators))
    }
}

/// Future headers can be buffered before the ledger records them. Hydration
/// may also retain historical headers, which do not imply a sync backlog.
pub(crate) fn signing_tip_is_current(system: &NeoSystem, committed: u32) -> bool {
    system.signing_tip_is_current(committed)
}

pub(super) fn at_signing_tip(system: &NeoSystem, next: u32) -> bool {
    next.checked_sub(1)
        .is_some_and(|h| signing_tip_is_current(system, h))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SyncCheck {
    Ready,
    Waiting,
    InsufficientPeers { committed: u32, observed: usize },
}

/// Use a supermajority of connected peers for initial synchronization, as in neo-go.
/// A single advertised future height must not force an indefinite wait on a large network.
fn peer_check(height: u32, minimum: usize, peers: impl Iterator<Item = u32>) -> SyncCheck {
    let (mut total, mut caught_up) = (0usize, 0usize);
    for peer_height in peers {
        total += 1;
        caught_up += usize::from(peer_height <= height);
    }
    if total < minimum {
        SyncCheck::InsufficientPeers {
            committed: height,
            observed: total,
        }
    } else if minimum == 0 || 3 * caught_up > 2 * total {
        SyncCheck::Ready
    } else {
        SyncCheck::Waiting
    }
}

pub(super) async fn sync_check(system: &NeoSystem, minimum: usize) -> SyncCheck {
    let height = system.current_block_index();
    if !height
        .checked_add(1)
        .is_some_and(|h| at_signing_tip(system, h))
    {
        return SyncCheck::Waiting;
    }
    if minimum == 0 {
        return SyncCheck::Ready;
    }
    // Only a successful snapshot establishes the number of connected peers.
    let Ok(peers) = system.remote_node_snapshots().await else {
        return SyncCheck::Waiting;
    };
    peer_check(height, minimum, peers.iter().map(|p| p.last_block_index))
}

pub(crate) async fn synchronized(system: &NeoSystem, minimum: usize) -> bool {
    sync_check(system, minimum).await == SyncCheck::Ready
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_execution::NativeContract;
    use neo_primitives::WitnessScope;
    use neo_protocol::{
        Hardfork,
        contract_scripts::Contract,
        get_sign_data,
        payloads::{Block, Signer, Transaction, Witness},
    };
    use neo_vm::{OpCode, ScriptBuilder};
    use neo_wallets::{KeyPair, MultiSigWitnessBuilder, witness_from_signature};

    fn quorum(contract: &Contract, keys: [&KeyPair; 3], data: &[u8]) -> Result<Witness> {
        let mut builder = MultiSigWitnessBuilder::from_contract(contract)?;
        for key in keys {
            assert!(builder.sign_with(key, data)?);
        }
        Ok(builder.build_witness()?)
    }

    // The first three members keep their seats. Register them alongside the
    // challenger so that voting meets both the turnout and candidate thresholds.
    fn ballot(
        network: u32,
        payer: &Contract,
        candidates: [&KeyPair; 4],
        withdraw: bool,
    ) -> Result<Transaction> {
        let call = |script: &mut ScriptBuilder, name: &str, count: i64| {
            script
                .emit_push_int(count)
                .emit_pack()
                .emit_push_int(15)
                .emit_push_string(name)
                .emit_push(&NeoToken::new().hash().to_bytes())
                .emit_syscall("System.Contract.Call")
                .expect("native call");
        };
        let signer = |account| Signer::new(account, WitnessScope::CALLED_BY_ENTRY);
        let mut signers = vec![signer(payer.script_hash())];
        let mut script = ScriptBuilder::new();
        if withdraw {
            script.emit_opcode(OpCode::PUSHNULL);
        } else {
            script.emit_push_int(100_000_000);
            call(&mut script, "setRegisterPrice", 1);
            for key in candidates {
                signers.push(signer(key.get_script_hash()));
                script.emit_push(&key.compressed_public_key());
                call(&mut script, "registerCandidate", 1);
                script.emit_opcode(OpCode::ASSERT);
            }
            script.emit_push(&candidates[3].compressed_public_key());
        }
        script.emit_push(&payer.script_hash().to_bytes());
        call(&mut script, "vote", 2);
        script.emit_opcode(OpCode::ASSERT);
        let mut tx = Transaction::new();
        tx.set_script(script.to_array());
        tx.set_signers(signers);
        tx.set_valid_until_block(32);
        tx.set_system_fee(600_000_000);
        tx.set_network_fee(30_000_000);
        let data = get_sign_data(&tx, network)?;
        let [a, b, c, _] = candidates;
        tx.add_witness(quorum(payer, [a, b, c], &data)?);
        if !withdraw {
            for key in candidates {
                let account = Contract::create_signature_contract(key.get_public_key_point()?);
                tx.add_witness(witness_from_signature(&key.sign(&data)?, &account.script)?);
            }
        }
        Ok(tx)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ballots_in_refresh_blocks_apply_only_at_the_following_refresh() -> Result<()> {
        let keys: [KeyPair; 5] = std::array::from_fn(|_| KeyPair::generate().unwrap());
        let points = keys
            .each_ref()
            .map(|key| key.get_public_key_point().unwrap());
        let settings = ProtocolSettings {
            network: 0x0123_4411,
            validators_count: 4,
            standby_committee: points[..4].to_vec(),
            ..ProtocolSettings::default_settings()
        };
        let [a, b, c, incumbent, challenger] = keys.each_ref();
        let original = Contract::create_multi_sig_contract(3, &settings.standby_committee);
        let mut members = settings.standby_committee.clone();
        members[3] = points[4].clone();
        let elected = Contract::create_multi_sig_contract(3, &members);
        let system = NeoSystem::new(settings.clone(), None, None)?;

        // At 4 the vote follows OnPersist. At 8 the new committee takes
        // effect before the withdrawal, which can only change it again at 12.
        for height in 1..=13 {
            let snapshot = system.try_read_snapshot()?;
            let election = Election::read(&snapshot, &settings)?;
            assert_eq!(election.height, height - 1);
            let votes =
                NeoToken::new().get_candidate_vote_snapshot(snapshot.data_cache(), &points[4])?;
            let expected_votes = match election.height {
                0..=3 => -1,
                4..=7 => 100_000_000,
                _ => 0,
            };
            assert_eq!(votes, expected_votes.into(), "votes before block {height}");
            let (signers, fourth) = if (9..=12).contains(&height) {
                (&elected, challenger)
            } else {
                (&original, incumbent)
            };
            assert_eq!(
                NativeHelpers::get_bft_address(&election.validators),
                signers.script_hash(),
                "signing committee at {height}"
            );
            let next = election.next_consensus(&snapshot, &settings, height)?;
            let expected = if (8..=11).contains(&height) {
                &elected
            } else {
                &original
            };
            assert_eq!(next, expected.script_hash(), "NextConsensus at {height}");
            drop(snapshot);

            let mut block = Block::new();
            block.header.set_index(height);
            block.header.set_prev_hash(election.hash);
            block
                .header
                .set_timestamp(election.timestamp + u64::from(settings.milliseconds_per_block));
            block.header.set_version(u32::from(
                settings.is_hardfork_enabled(Hardfork::HfIara, height),
            ));
            block.header.set_next_consensus(next);
            if matches!(height, 4 | 8) {
                block.transactions.push(ballot(
                    settings.network,
                    &original,
                    [a, b, c, challenger],
                    height == 8,
                )?);
            }
            block.rebuild_merkle_root();
            let data = get_sign_data(&block.header, settings.network)?;
            block.header.witness = quorum(signers, [a, b, fourth], &data)?;
            system.persist_block(block).map_err(anyhow::Error::msg)?;
        }
        system.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn signing_tip_allows_hydrated_headers_but_waits_for_future_headers() {
        let system = NeoSystem::new(ProtocolSettings::default(), None, None).unwrap();
        let context = system.context();
        let height = system.current_block_index();
        assert!(!at_signing_tip(&system, 0));
        assert!(!signing_tip_is_current(&system, height + 1));
        for lead in [0, 1, 0] {
            let mut header = neo_protocol::payloads::Header::new();
            header.set_index(height + lead);
            context.header_cache().reset_to_tip(Some(header));
            assert_eq!(signing_tip_is_current(&system, height), lead == 0);
            assert_eq!(at_signing_tip(&system, height + 1), lead == 0);
        }
        context.header_cache().reset_to_tip(None);
        assert!(at_signing_tip(&system, height + 1));
        context.enable_fast_sync_mode();
        assert!(!at_signing_tip(&system, height + 1));
        context.disable_fast_sync_mode();
        assert!(at_signing_tip(&system, height + 1));
        system.shutdown().await.unwrap();
    }

    #[test]
    fn peer_gate_requires_the_minimum_and_strict_supermajority() {
        let check = |min, heights: &[u32]| peer_check(100, min, heights.iter().copied());
        assert_eq!(
            check(2, &[100]),
            SyncCheck::InsufficientPeers {
                committed: 100,
                observed: 1,
            }
        );
        assert_eq!(check(2, &[100, 101]), SyncCheck::Waiting);
        assert_eq!(check(2, &[100, 100]), SyncCheck::Ready);
        let ready = |min, heights: &[u32]| check(min, heights) == SyncCheck::Ready;
        assert!(ready(0, &[]));
        assert!(!ready(3, &[99, 100]));
        assert!(!ready(3, &[99, 100, 101]));
        assert!(ready(3, &[99, 100, 100]));
        assert!(ready(3, &[99, 100, 100, u32::MAX]));
        assert!(!ready(3, &[99, 100, 100, 101, 101]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn initial_sync_distinguishes_empty_peers_from_an_unavailable_snapshot() {
        let settings = ProtocolSettings {
            seed_list: Vec::new(),
            ..Default::default()
        };
        let system = NeoSystem::new(settings, None, None).unwrap();
        assert_eq!(
            sync_check(&system, 2).await,
            SyncCheck::InsufficientPeers {
                committed: system.current_block_index(),
                observed: 0,
            }
        );
        system.context().enable_fast_sync_mode();
        assert_eq!(sync_check(&system, 2).await, SyncCheck::Waiting);
        assert!(!synchronized(&system, 0).await);
        system.context().disable_fast_sync_mode();

        // Stopping the peer service leaves the committed tip readable.
        system.clone().shutdown().await.unwrap();
        assert!(system.remote_node_snapshots().await.is_err());
        assert!(synchronized(&system, 0).await);
        assert_eq!(sync_check(&system, 2).await, SyncCheck::Waiting);
        assert!(!synchronized(&system, 2).await);
    }
}
