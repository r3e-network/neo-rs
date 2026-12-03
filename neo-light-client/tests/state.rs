//! State proof verification over a trie built like the state service stores it,
//! and the validator signature a state root needs before it is trusted.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use neo_cryptography::ECPoint;
use neo_cryptography::mpt_trie::{MptResult, MptStoreSnapshot, StateProof, Trie};
use neo_light_client::{ChainError, HeaderChain, StateError, state};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::{Header, Witness};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_smart_contract::binary_serializer::BinarySerializer;
use neo_smart_contract::helper::Helper;
use neo_vm::{ExecutionEngineLimits, OpCode, StackValue};
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

const NEO_ID: i32 = -5;
const GAS_ID: i32 = -6;

#[derive(Default)]
struct MemStore {
    data: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
}

impl MptStoreSnapshot for MemStore {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        Ok(self.data.lock().get(key).cloned())
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.data.lock().insert(key, value);
        Ok(())
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.data.lock().remove(&key);
        Ok(())
    }
}

/// The stored value of a `NeoAccountState`: balance first, then the fields the
/// hardforks added (`NeoAccountState::to_stack_value`).
fn account_state(balance: i64) -> Vec<u8> {
    BinarySerializer::serialize_stack_value(
        &StackValue::Struct(vec![
            StackValue::BigInteger(BigInt::from(balance).to_signed_bytes_le()),
            StackValue::Integer(7),
            StackValue::Null,
            StackValue::Integer(0),
        ]),
        &ExecutionEngineLimits::default(),
    )
    .expect("account state")
}

fn storage_key(contract_id: i32, account: &UInt160) -> Vec<u8> {
    let mut key = contract_id.to_le_bytes().to_vec();
    key.extend_from_slice(&state::nep17_balance_key(account));
    key
}

/// Commits a trie with the given entries and returns its root and store.
fn trie_with(entries: &[(Vec<u8>, Vec<u8>)]) -> (UInt256, Arc<MemStore>) {
    let store = Arc::new(MemStore::default());
    let mut trie = Trie::new(store.clone(), None, false);
    for (key, value) in entries {
        trie.put(key, value).expect("put");
    }
    trie.commit().expect("commit");
    (trie.root_hash().expect("root"), store)
}

/// Serves a proof for `key` the way `getproof` does.
fn proof_for(store: &Arc<MemStore>, root: UInt256, key: &[u8]) -> Vec<u8> {
    let mut trie = Trie::new(Arc::clone(store), Some(root), false);
    let nodes = trie
        .try_get_proof(key)
        .expect("proof")
        .expect("key present");
    StateProof::new(key.to_vec(), nodes.into_iter().collect())
        .expect("proof")
        .encode()
}

fn account(byte: u8) -> UInt160 {
    UInt160::from_bytes(&[byte; 20]).expect("account")
}

#[test]
fn proof_yields_the_neo_balance() {
    let (alice, bob) = (account(1), account(2));
    let (root, store) = trie_with(&[
        (storage_key(NEO_ID, &alice), account_state(100)),
        (storage_key(NEO_ID, &bob), account_state(-5)),
    ]);

    for (owner, balance) in [(&alice, 100), (&bob, -5)] {
        let key = storage_key(NEO_ID, owner);
        let proof = proof_for(&store, root, &key);
        let value = state::verify_storage_proof(&root, &proof, &NEO_ID.to_le_bytes(), &key[4..])
            .expect("proof verifies");

        assert_eq!(value, account_state(balance));
        assert_eq!(
            state::decode_balance(&value).expect("balance"),
            BigInt::from(balance)
        );
    }
}

#[test]
fn proof_covers_a_legacy_bare_balance() {
    let holder = account(3);
    let bare = BigInt::from(1_50000000).to_signed_bytes_le();
    let (root, store) = trie_with(&[
        (storage_key(GAS_ID, &holder), bare.clone()),
        (storage_key(GAS_ID, &account(4)), vec![]),
    ]);

    for (owner, stored, expected) in [
        (&holder, bare, BigInt::from(1_50000000)),
        (&account(4), Vec::new(), BigInt::from(0)),
    ] {
        let key = storage_key(GAS_ID, owner);
        let proof = proof_for(&store, root, &key);
        let value = state::verify_storage_proof(&root, &proof, &GAS_ID.to_le_bytes(), &key[4..])
            .expect("proof verifies");

        assert_eq!(value, stored);
        assert_eq!(state::decode_balance(&value).expect("balance"), expected);
    }
}

#[test]
fn rejects_a_proof_for_another_key_or_root() {
    let (alice, bob) = (account(1), account(2));
    let (root, store) = trie_with(&[
        (storage_key(NEO_ID, &alice), account_state(100)),
        (storage_key(NEO_ID, &bob), account_state(200)),
    ]);
    let alice_proof = proof_for(&store, root, &storage_key(NEO_ID, &alice));

    // A valid proof of Alice's balance must not answer a request for Bob's.
    assert!(matches!(
        state::verify_storage_proof(
            &root,
            &alice_proof,
            &NEO_ID.to_le_bytes(),
            &state::nep17_balance_key(&bob)
        ),
        Err(StateError::KeyMismatch { .. })
    ));
    assert!(matches!(
        state::verify_storage_proof(
            &root,
            &alice_proof,
            &GAS_ID.to_le_bytes(),
            &state::nep17_balance_key(&alice)
        ),
        Err(StateError::KeyMismatch { .. })
    ));
    assert!(matches!(
        state::verify_proof(&UInt256::from([0x11; 32]), &alice_proof),
        Err(StateError::Trie(_))
    ));
    assert!(state::verify_proof(&root, &alice_proof[..alice_proof.len() - 1]).is_err());
}

/// A key per seed.
fn key(seed: u8) -> KeyPair {
    KeyPair::from_private_key(&[seed; 32]).expect("key")
}

/// The multisig witness of `required` of `keys` over `data`, with the keys and
/// the signatures in the order the redeem script lists them.
fn signed_by(required: usize, keys: &[KeyPair], data: &[u8]) -> Witness {
    let mut signers: Vec<(&KeyPair, ECPoint)> = keys
        .iter()
        .map(|key| (key, key.get_public_key_point().expect("public key")))
        .collect();
    signers.sort_by(|(_, left), (_, right)| left.cmp(right));
    let mut invocation = Vec::new();
    for (signer, _) in signers.iter().take(required) {
        let signature = signer.sign(data).expect("sign");
        invocation.extend([OpCode::PUSHDATA1.byte(), signature.len() as u8]);
        invocation.extend(signature);
    }
    let public_keys: Vec<_> = signers
        .iter()
        .map(|(signer, _)| signer.compressed_public_key())
        .collect();
    Witness::new_with_scripts(
        invocation,
        Helper::multi_sig_redeem_script(required, &public_keys),
    )
}

/// The data the state validators sign for a state root.
fn state_root_sign_data(chain: &HeaderChain, root: &state::StateRoot) -> Vec<u8> {
    let mut data = chain.settings().network.to_le_bytes().to_vec();
    data.extend(root.hash().as_bytes());
    data
}

/// The public keys of `keys`.
fn public_keys(keys: &[KeyPair]) -> Vec<ECPoint> {
    keys.iter()
        .map(|key| key.get_public_key_point().expect("public key"))
        .collect()
}

#[test]
fn state_root_needs_the_quorum_of_the_state_validators() {
    let keys = [key(7), key(8), key(9), key(10)];
    let mut chain = HeaderChain::genesis(&ProtocolSettings::mainnet()).expect("genesis");
    let unsigned = state::StateRoot::new(0, 0, UInt256::from([0x33; 32]), None);

    // Without the validators' signature the root is not trusted at all.
    assert!(matches!(
        chain.verify_state_root(&unsigned),
        Err(ChainError::MissingStateRootWitness)
    ));

    // Nothing is signed by "the validators" until the designated ones are named.
    let mut signed = unsigned.clone();
    signed.witness = Some(signed_by(3, &keys, &state_root_sign_data(&chain, &signed)));
    assert!(matches!(
        chain.verify_state_root(&signed),
        Err(ChainError::MissingStateValidators)
    ));
    assert!(matches!(
        chain.set_state_validators(&[]),
        Err(ChainError::MissingStateValidators)
    ));

    chain
        .set_state_validators(&public_keys(&keys))
        .expect("validators");
    chain
        .verify_state_root(&signed)
        .expect("a BFT quorum of the four validators");

    // Two of four is short of the quorum `n - (n - 1) / 3`: a 2-of-4 script is
    // another account, and two signatures under the 3-of-4 script do not open it.
    let mut short = unsigned.clone();
    short.witness = Some(signed_by(2, &keys, &state_root_sign_data(&chain, &short)));
    assert!(matches!(
        chain.verify_state_root(&short),
        Err(ChainError::UnexpectedWitnessAccount)
    ));
    let quorum = signed_by(3, &keys, &state_root_sign_data(&chain, &short));
    // One 64-byte signature with its `PUSHDATA1` prefix.
    const SIGNATURE: usize = 66;
    let invocation = &quorum.invocation_script()[..quorum.invocation_script().len() - SIGNATURE];
    short.witness = Some(Witness::new_with_scripts(
        invocation.to_vec(),
        quorum.verification_script().to_vec(),
    ));
    assert!(matches!(
        chain.verify_state_root(&short),
        Err(ChainError::InvalidSignature)
    ));

    // The signature covers the block and the root hash: neither can be swapped.
    let swapped = state::StateRoot::new(0, 0, UInt256::from([0x44; 32]), signed.witness.clone());
    assert!(matches!(
        chain.verify_state_root(&swapped),
        Err(ChainError::InvalidSignature)
    ));

    // The validators of the blocks (the consensus account) are not the ones
    // that sign state roots.
    let consensus = [key(11)];
    let mut forged = signed.clone();
    forged.witness = Some(signed_by(
        1,
        &consensus,
        &state_root_sign_data(&chain, &forged),
    ));
    assert!(matches!(
        chain.verify_state_root(&forged),
        Err(ChainError::UnexpectedWitnessAccount)
    ));

    // Only blocks the chain covers are accepted.
    let mut ahead = unsigned.clone();
    ahead.index = 1;
    ahead.witness = Some(signed_by(3, &keys, &state_root_sign_data(&chain, &ahead)));
    assert!(matches!(
        chain.verify_state_root(&ahead),
        Err(ChainError::StateRootOutsideChain { .. })
    ));

    // A chain that starts at a later block covers the anchor block, and nothing below it.
    let mut header = Header::new();
    header.set_index(1);
    header.set_timestamp(1);
    header.set_next_consensus(chain.anchor().next_consensus);
    let mut anchored = HeaderChain::new(header, ProtocolSettings::mainnet()).expect("anchor");
    anchored
        .set_state_validators(&public_keys(&keys))
        .expect("validators");
    anchored.verify_state_root(&ahead).expect("anchor block");
    assert!(matches!(
        anchored.verify_state_root(&signed),
        Err(ChainError::StateRootOutsideChain { .. })
    ));
}

/// The state validators designated for mainnet block 15243965
/// (`RoleManagement.getDesignatedByRole`), and the state root of that block as
/// `getstateroot` serves it.
const MAINNET_BLOCK: u32 = 15243965;
const MAINNET_STATE_VALIDATORS: [&str; 4] = [
    "A0Xiu9qNPZ4k0enuYd8V1PQ19ppE/gEthunPk3e6qkLN",
    "A1NmPY2o1sNEqt4BaMHPtlHbhZF1pgxIxr1AAMnmgtD1",
    "A5L70dgJo8Yvfc3o8lRUoVcIMKIeSwFLPzYqebr0E+EV",
    "A5tFBAzFKZZhZe9d/z0EaklgUgzmFq4XDiZdZp4OLef0",
];
const MAINNET_STATE_ROOT: &str =
    "0x3b5a1bd65cb81c20b1a94ca33aea77bf0abd390c45e089e5d8f5c31fd883c871";
/// The hash of that state root, as `UInt256` prints it (its bytes reversed):
/// the single SHA-256 of `version ++ index ++ root hash` the validators signed.
const MAINNET_STATE_ROOT_HASH: &str =
    "0xdd448665446525e7bf7a087d53e8767f90e1f45094ae84dfa8d016047a72c59d";
const MAINNET_INVOCATION: &str = "DEBWXgNPab7FKwFrps2QcjVDYmPyq4NwWa0s4+bhNEglzimoqRnKNh2G43sTot6khEIdE2+lUMu9QRcYiiWOYKtRDED90LDoXa4b3wT99iY7OVm/7bTDYDZYEfFU+F6ld851GTaTTN6JW9Bt7wWUliyRtKoBF6ufAQ+BTObgZn1wCxqADEAJZ5O2AWGAhFinBEmfdCSSJQbEptdKBpKmQYNHEWWO1aFZFI+tPN/Y88lB3xox8aPfa37kF/qPT8snvm4GZOme";
const MAINNET_VERIFICATION: &str = "EwwhA0Xiu9qNPZ4k0enuYd8V1PQ19ppE/gEthunPk3e6qkLNDCEDU2Y9jajWw0Sq3gFowc+2UduFkXWmDEjGvUAAyeaC0PUMIQOS+9HYCaPGL33N6PJUVKFXCDCiHksBSz82Knm69BPhFQwhA5tFBAzFKZZhZe9d/z0EaklgUgzmFq4XDiZdZp4OLef0FEGe0Nw6";

/// Decodes base64, as an RPC peer serves scripts and public keys.
fn base64(text: &str) -> Vec<u8> {
    STANDARD.decode(text).expect("base64")
}

#[test]
fn verifies_a_state_root_signed_on_mainnet() {
    // The tests above sign roots with neo-rs itself, so they cannot tell a
    // rule apart from the bug it may share. This root was signed by the
    // validators of the real chain, over the single SHA-256 of the payload.
    let keys = MAINNET_STATE_VALIDATORS
        .iter()
        .map(|key| ECPoint::decode_secp256r1(&base64(key)).expect("public key"))
        .collect::<Vec<_>>();
    let root = state::StateRoot::new(
        0,
        MAINNET_BLOCK,
        UInt256::parse(MAINNET_STATE_ROOT).expect("root hash"),
        Some(Witness::new_with_scripts(
            base64(MAINNET_INVOCATION),
            base64(MAINNET_VERIFICATION),
        )),
    );
    assert_eq!(
        root.hash(),
        UInt256::parse(MAINNET_STATE_ROOT_HASH).expect("hash")
    );

    let mut anchor = Header::new();
    anchor.set_index(MAINNET_BLOCK);
    anchor.set_timestamp(1);
    let mut chain = HeaderChain::new(anchor.clone(), ProtocolSettings::mainnet()).expect("anchor");
    chain.set_state_validators(&keys).expect("validators");

    chain
        .verify_state_root(&root)
        .expect("signed by a quorum of the designated validators");

    // The same root is not signed by a set it does not belong to.
    let mut other = HeaderChain::new(anchor, ProtocolSettings::mainnet()).expect("anchor");
    other.set_state_validators(&keys[..3]).expect("validators");
    assert!(matches!(
        other.verify_state_root(&root),
        Err(ChainError::UnexpectedWitnessAccount)
    ));
}
