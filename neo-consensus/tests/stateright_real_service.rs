//! Exhaustive Stateright model check driving the real
//! [`ConsensusService::process_message`] handler (not just [`ConsensusContext`])
//! with real `secp256r1` ECDSA signatures on every payload.
//!
//! Specifically covers the `484d7e882` pre-proposal self-`Commit` reconciliation
//! path, Byzantine primary equivocation (`A` vs `B`), out-of-order
//! `PrepareResponse` / `Commit` delivery, and dropped messages under `N = 4, F = 1`.

use neo_consensus::messages::{
    CommitMessage, ConsensusPayload, PrepareRequestMessage, PrepareResponseMessage,
};
use neo_consensus::{
    ConsensusEvent, ConsensusMessageType, ConsensusResult, ConsensusService, ConsensusSignContext,
    ConsensusSigner, ValidatorInfo,
};
use neo_cryptography::{Crypto, ECCurve, ECPoint, Secp256r1Crypto};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::UnsignedHeader;
use stateright::{Checker, Model, Property};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use tokio::sync::mpsc;

struct TestSigner {
    script_hash: UInt160,
    key: [u8; 32],
}

impl ConsensusSigner for TestSigner {
    fn can_sign(&self, script_hash: &UInt160) -> bool {
        *script_hash == self.script_hash
    }

    fn sign(
        &self,
        data: &[u8],
        _script_hash: &UInt160,
        _context: &ConsensusSignContext,
    ) -> ConsensusResult<Vec<u8>> {
        Secp256r1Crypto::sign_prehash(&Crypto::sha256(data), &self.key)
            .map(|sig| sig.to_vec())
            .map_err(|e| neo_consensus::ConsensusError::state_error(e.to_string()))
    }
}

const NETWORK: u32 = 0x4E454F;
const N: usize = 4;
/// Block index chosen so view-0 primary is `(3 - 0) % 4 = 3` (Byzantine!).
const BLOCK_INDEX: u32 = 3;
const PREV_TIMESTAMP_MS: u64 = 1_000;
const PROPOSAL_TS_MS: u64 = 1_500;
const NONCE_A: u64 = 101;
const NONCE_B: u64 = 202;

struct TestCluster {
    validators: Vec<ValidatorInfo>,
    keys: Vec<[u8; 32]>,
    next_consensus: UInt160,
    hash_a: UInt256,
    hash_b: UInt256,
    /// Pre-signed wire payloads indexed by [`MsgId`].
    payloads: BTreeMap<MsgId, ConsensusPayload>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum MsgId {
    PreReqA,
    PreReqB,
    PreRespFrom { from: u8, proposal_b: bool },
    CommitFrom { from: u8, proposal_b: bool },
}

fn script_hash_from_pubkey(pubkey: &[u8]) -> UInt160 {
    let mut script = Vec::with_capacity(pubkey.len() + 6);
    script.push(0x0C);
    script.push(pubkey.len() as u8);
    script.extend_from_slice(pubkey);
    script.push(0x41);
    let syscall_hash = Crypto::sha256(b"System.Crypto.CheckSig");
    script.extend_from_slice(&syscall_hash[..4]);
    UInt160::from_bytes(&Crypto::hash160(&script)).expect("script hash")
}

fn dbft_payload_hash_of(payload: &ConsensusPayload, sender: UInt160) -> UInt256 {
    use neo_primitives::codec::BinaryWriter;
    let message_bytes = payload.to_message_bytes();
    let mut writer = BinaryWriter::new();
    writer.write_var_string("dBFT").expect("category");
    writer.write_u32(0).expect("valid_block_start");
    writer
        .write_u32(payload.block_index)
        .expect("valid_block_end");
    writer.write_bytes(sender.as_byte_slice()).expect("sender");
    writer.write_var_bytes(&message_bytes).expect("data");
    UInt256::from_bytes(&Crypto::sha256(&writer.into_bytes())).expect("payload hash")
}

fn sign_extensible(payload: &mut ConsensusPayload, sender: UInt160, key: &[u8; 32]) {
    let payload_hash = dbft_payload_hash_of(payload, sender);
    let mut sign_data = Vec::with_capacity(4 + 32);
    sign_data.extend_from_slice(&NETWORK.to_le_bytes());
    sign_data.extend_from_slice(payload_hash.as_byte_slice());
    let sig =
        Secp256r1Crypto::sign_prehash(&Crypto::sha256(&sign_data), key).expect("sign payload");
    payload.set_witness(sig.to_vec());
}

fn sign_commit_hash(block_hash: &UInt256, key: &[u8; 32]) -> Vec<u8> {
    let mut data = Vec::with_capacity(4 + 32);
    data.extend_from_slice(&NETWORK.to_le_bytes());
    data.extend_from_slice(block_hash.as_byte_slice());
    Secp256r1Crypto::sign_prehash(&Crypto::sha256(&data), key)
        .expect("sign commit")
        .to_vec()
}

fn header_hash_for(next_consensus: UInt160, nonce: u64) -> UInt256 {
    let hdr = UnsignedHeader {
        version: 0,
        previous_hash: UInt256::zero(),
        merkle_root: UInt256::zero(),
        timestamp: PROPOSAL_TS_MS,
        nonce,
        index: BLOCK_INDEX,
        primary_index: 3,
        next_consensus,
    };
    hdr.hash()
}

fn cluster() -> &'static TestCluster {
    static CLUSTER: OnceLock<TestCluster> = OnceLock::new();
    CLUSTER.get_or_init(|| {
        let mut validators = Vec::with_capacity(N);
        let mut keys = Vec::with_capacity(N);
        for i in 0..N {
            let key = [i as u8 + 1; 32];
            let pubkey = Secp256r1Crypto::derive_public_key(&key).expect("pubkey");
            let point = ECPoint::new(ECCurve::Secp256r1, pubkey.clone()).expect("ecpoint");
            let script_hash = script_hash_from_pubkey(&pubkey);
            validators.push(ValidatorInfo {
                index: i as u8,
                public_key: point,
                script_hash,
            });
            keys.push(key);
        }
        let (tx, _rx) = mpsc::channel(16);
        let mut tmp =
            ConsensusService::new(NETWORK, validators.clone(), Some(0), keys[0].to_vec(), tx);
        tmp.start(BLOCK_INDEX, PREV_TIMESTAMP_MS, UInt256::zero(), 0)
            .expect("start");
        let next_consensus = tmp.context().next_consensus_address();
        let hash_a = header_hash_for(next_consensus, NONCE_A);
        let hash_b = header_hash_for(next_consensus, NONCE_B);

        let mut payloads = BTreeMap::new();
        for (id, nonce) in [(MsgId::PreReqA, NONCE_A), (MsgId::PreReqB, NONCE_B)] {
            let msg = PrepareRequestMessage::new(
                BLOCK_INDEX,
                0,
                3,
                0,
                UInt256::zero(),
                PROPOSAL_TS_MS,
                nonce,
                vec![],
            );
            let mut p = ConsensusPayload::new(
                NETWORK,
                BLOCK_INDEX,
                3,
                0,
                ConsensusMessageType::PrepareRequest,
                msg.serialize(),
            );
            sign_extensible(&mut p, validators[3].script_hash, &keys[3]);
            payloads.insert(id, p);
        }

        let prep_hash_a =
            dbft_payload_hash_of(&payloads[&MsgId::PreReqA], validators[3].script_hash);
        let prep_hash_b =
            dbft_payload_hash_of(&payloads[&MsgId::PreReqB], validators[3].script_hash);

        for from in 0..N as u8 {
            for (proposal_b, h, prep_h) in
                [(false, hash_a, prep_hash_a), (true, hash_b, prep_hash_b)]
            {
                let mut pr = ConsensusPayload::new(
                    NETWORK,
                    BLOCK_INDEX,
                    from,
                    0,
                    ConsensusMessageType::PrepareResponse,
                    PrepareResponseMessage::new(BLOCK_INDEX, 0, from, prep_h).serialize(),
                );
                sign_extensible(
                    &mut pr,
                    validators[from as usize].script_hash,
                    &keys[from as usize],
                );
                payloads.insert(MsgId::PreRespFrom { from, proposal_b }, pr);

                let sig = sign_commit_hash(&h, &keys[from as usize]);
                let mut cm = ConsensusPayload::new(
                    NETWORK,
                    BLOCK_INDEX,
                    from,
                    0,
                    ConsensusMessageType::Commit,
                    CommitMessage::new(BLOCK_INDEX, 0, from, sig).serialize(),
                );
                sign_extensible(
                    &mut cm,
                    validators[from as usize].script_hash,
                    &keys[from as usize],
                );
                payloads.insert(MsgId::CommitFrom { from, proposal_b }, cm);
            }
        }

        TestCluster {
            validators,
            keys,
            next_consensus,
            hash_a,
            hash_b,
            payloads,
        }
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ServiceState {
    /// Exact sequence of messages delivered to honest validator `0`'s
    /// real [`ConsensusService::process_message`] (capped so BFS stays tiny
    /// while covering every permutation of pre-proposal commit + equivocation).
    delivered: Vec<MsgId>,
    /// Derived observation flags recomputed directly from real service execution.
    emitted_prepare_resp: bool,
    emitted_commit_count: usize,
    saw_pre_proposal_self_commit: bool,
    reconciled_pre_proposal_self_commit: bool,
    duplicate_commit_after_reconcile: bool,
    finalized_hash_tag: Option<u8>,
}

fn replay_on_real_service(seq: &[MsgId]) -> ServiceState {
    let c = cluster();
    let (tx, mut rx) = mpsc::channel(64);
    let mut service = ConsensusService::new(NETWORK, c.validators.clone(), Some(0), Vec::new(), tx);
    service.set_signer(Some(Arc::new(TestSigner {
        script_hash: c.validators[0].script_hash,
        key: c.keys[0],
    })));
    service
        .start(BLOCK_INDEX, PREV_TIMESTAMP_MS, UInt256::zero(), 0)
        .expect("start service");
    while rx.try_recv().is_ok() {}

    let mut emitted_prepare_resp = false;
    let mut emitted_commit_count = 0usize;
    let mut saw_pre_proposal_self_commit = false;
    let mut saw_matching_req_after_self_commit = false;
    let mut finalized_hash_tag = None;

    for &msg_id in seq {
        if matches!(
            msg_id,
            MsgId::CommitFrom {
                from: 0,
                proposal_b: false
            }
        ) && !service.context().prepare_request_received
        {
            saw_pre_proposal_self_commit = true;
        }
        let payload = c.payloads[&msg_id].clone();
        let req_accepted = service.process_message(payload).is_ok();
        if matches!(msg_id, MsgId::PreReqA) && req_accepted && saw_pre_proposal_self_commit {
            saw_matching_req_after_self_commit = true;
        }
        while let Ok(ev) = rx.try_recv() {
            match ev {
                ConsensusEvent::BroadcastMessage(p) => match p.message_type {
                    ConsensusMessageType::PrepareResponse => emitted_prepare_resp = true,
                    ConsensusMessageType::Commit => emitted_commit_count += 1,
                    _ => {}
                },
                ConsensusEvent::BlockCommitted { block_data, .. } => {
                    let h = header_hash_for(c.next_consensus, block_data.nonce);
                    finalized_hash_tag = if h == c.hash_a {
                        Some(0xA)
                    } else if h == c.hash_b {
                        Some(0xB)
                    } else {
                        Some(0xFF)
                    };
                }
                _ => {}
            }
        }
    }

    let reconciled_pre_proposal_self_commit =
        !saw_matching_req_after_self_commit || emitted_prepare_resp;
    let duplicate_commit_after_reconcile =
        saw_matching_req_after_self_commit && emitted_commit_count > 0;

    ServiceState {
        delivered: seq.to_vec(),
        emitted_prepare_resp,
        emitted_commit_count,
        saw_pre_proposal_self_commit,
        reconciled_pre_proposal_self_commit,
        duplicate_commit_after_reconcile,
        finalized_hash_tag,
    }
}

struct RealServiceModel;

impl Model for RealServiceModel {
    type State = ServiceState;
    type Action = MsgId;

    fn init_states(&self) -> Vec<Self::State> {
        vec![replay_on_real_service(&[])]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.delivered.len() >= 4 {
            return;
        }
        let candidates = [
            MsgId::PreReqA,
            MsgId::PreReqB,
            MsgId::CommitFrom {
                from: 0,
                proposal_b: false,
            },
            MsgId::CommitFrom {
                from: 1,
                proposal_b: false,
            },
            MsgId::CommitFrom {
                from: 3,
                proposal_b: true,
            },
            MsgId::PreRespFrom {
                from: 1,
                proposal_b: false,
            },
            MsgId::PreRespFrom {
                from: 2,
                proposal_b: false,
            },
        ];
        for c in candidates {
            if !state.delivered.contains(&c) {
                actions.push(c);
            }
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut seq = state.delivered.clone();
        seq.push(action);
        Some(replay_on_real_service(&seq))
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always("never double-signs own commit", |_, s| {
                s.emitted_commit_count <= 1
            }),
            Property::<Self>::always("never commits on invalid hash", |_, s| {
                s.finalized_hash_tag != Some(0xFF)
            }),
            Property::<Self>::always(
                "pre-proposal self-commit reconciles and emits PrepareResponse without duplicate Commit",
                |_, s| s.reconciled_pre_proposal_self_commit && !s.duplicate_commit_after_reconcile,
            ),
        ]
    }
}

#[test]
fn stateright_real_consensus_service_process_message_bfs() {
    let checker = RealServiceModel.checker().spawn_bfs().join();
    checker.assert_properties();
    let states = checker.unique_state_count();
    assert!(
        states >= 100,
        "expected substantial real-service BFS exploration, got {states}"
    );
}
