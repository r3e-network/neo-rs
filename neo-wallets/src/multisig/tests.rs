use super::*;
use neo_primitives::{ContractParameterType, UInt160};
use neo_smart_contract::witness_verification::{
    verify_witness_multi_signature, verify_witness_signature,
};

const MESSAGE: &[u8] = b"task-18 multisig witness round trip";

fn generate_keys(count: usize) -> Vec<KeyPair> {
    (0..count)
        .map(|_| KeyPair::generate().expect("test key pair"))
        .collect()
}

/// Deterministically finds a pair whose C# ECPoint order differs from its
/// compressed-byte order. The old verifier used the latter and misaligned
/// signatures for precisely this valid contract shape.
fn keys_with_distinct_orderings() -> Vec<KeyPair> {
    let candidates: Vec<KeyPair> = (1u8..=32)
        .map(|value| KeyPair::from_private_key(&[value; 32]).expect("fixed test key"))
        .collect();
    for (left_index, left) in candidates.iter().enumerate() {
        for right in candidates.iter().skip(left_index + 1) {
            let point_order = left
                .get_public_key_point()
                .expect("left point")
                .cmp(&right.get_public_key_point().expect("right point"));
            let compressed_order = left
                .compressed_public_key()
                .cmp(&right.compressed_public_key());
            if point_order != compressed_order {
                return vec![left.clone(), right.clone()];
            }
        }
    }
    panic!("fixed P-256 key set must contain differing orderings");
}

fn multisig_contract(m: usize, keys: &[KeyPair]) -> Contract {
    let points: Vec<neo_cryptography::ECPoint> = keys
        .iter()
        .map(|key| key.get_public_key_point().expect("test public key"))
        .collect();
    Contract::create_multi_sig_contract(m, &points)
}

/// Extracts the invocation signatures in push order for verifier round trips.
fn invocation_signatures(witness: &Witness) -> Vec<Vec<u8>> {
    witness
        .invocation_script()
        .chunks(2 + SIGNATURE_LENGTH)
        .map(|chunk| chunk[2..].to_vec())
        .collect()
}

#[test]
fn witness_round_trips_against_production_verifier() {
    let keys = generate_keys(3);
    let contract = multisig_contract(2, &keys);
    let account = contract.script_hash();

    let mut builder = MultiSigWitnessBuilder::from_contract(&contract).expect("canonical m-of-n");
    assert_eq!(builder.required(), 2);
    // Sign out of order to prove slots are keyed by public key, not insertion.
    assert!(builder.sign_with(&keys[2], MESSAGE).expect("in-set signer"));
    assert!(builder.sign_with(&keys[1], MESSAGE).expect("in-set signer"));
    assert!(builder.is_complete());
    let witness = builder.build_witness().expect("complete witness");

    // Byte format: exactly m PUSHDATA1 <0x40> <64-byte signature> chunks.
    assert_eq!(
        witness.invocation_script().len(),
        2 * (2 + SIGNATURE_LENGTH)
    );
    for chunk in witness.invocation_script().chunks(2 + SIGNATURE_LENGTH) {
        assert_eq!(chunk[0], OP_PUSHDATA1);
        assert_eq!(chunk[1], SIGNATURE_LENGTH as u8);
    }

    let signatures = invocation_signatures(&witness);
    let public_keys = builder.public_keys().to_vec();
    assert!(
        verify_witness_multi_signature(MESSAGE, &account, 2, &public_keys, &signatures)
            .expect("verifier must not fault")
    );
    assert!(
        !verify_witness_multi_signature(b"tampered", &account, 2, &public_keys, &signatures)
            .expect("verifier must not fault")
    );
}

#[test]
fn externally_collected_signature_fills_its_key_slot() {
    let keys = keys_with_distinct_orderings();
    let contract = multisig_contract(2, &keys);
    let account = contract.script_hash();

    let mut builder = MultiSigWitnessBuilder::from_contract(&contract).expect("canonical m-of-n");
    // Simulate a second signer exporting only the raw signature bytes.
    let remote_signature = keys[1].sign(MESSAGE).expect("remote signing");
    assert!(
        builder
            .add_signature(&keys[1].compressed_public_key(), remote_signature)
            .expect("well-formed signature")
    );
    assert_eq!(builder.collected(), 1);
    assert!(builder.sign_with(&keys[0], MESSAGE).expect("local signer"));
    assert!(builder.is_complete());

    let witness = builder.build_witness().expect("complete witness");
    let signatures = invocation_signatures(&witness);
    let public_keys = builder.public_keys().to_vec();
    assert!(
        verify_witness_multi_signature(MESSAGE, &account, 2, &public_keys, &signatures)
            .expect("verifier must not fault")
    );
}

#[test]
fn build_fails_closed_until_m_signatures_are_collected() {
    let keys = generate_keys(3);
    let contract = multisig_contract(2, &keys);
    let mut builder = MultiSigWitnessBuilder::from_contract(&contract).expect("canonical m-of-n");
    assert!(builder.sign_with(&keys[0], MESSAGE).expect("in-set signer"));
    assert!(!builder.is_complete());
    assert!(builder.build_witness().is_err());
}

#[test]
fn key_outside_the_contract_is_ignored() {
    let keys = generate_keys(2);
    let contract = multisig_contract(2, &keys);
    let mut builder = MultiSigWitnessBuilder::from_contract(&contract).expect("canonical m-of-n");
    let foreign = KeyPair::generate().expect("foreign key pair");
    assert!(
        !builder
            .sign_with(&foreign, MESSAGE)
            .expect("out-of-set signer")
    );
    assert_eq!(builder.collected(), 0);
    let foreign_signature = foreign.sign(MESSAGE).expect("foreign signature");
    assert!(
        !builder
            .add_signature(&foreign.compressed_public_key(), foreign_signature)
            .expect("well-formed signature")
    );
    assert_eq!(builder.collected(), 0);
}

#[test]
fn malformed_signature_length_is_rejected() {
    let keys = generate_keys(2);
    let contract = multisig_contract(1, &keys);
    let mut builder = MultiSigWitnessBuilder::from_contract(&contract).expect("canonical m-of-n");
    assert!(
        builder
            .add_signature(&keys[0].compressed_public_key(), vec![0u8; 63])
            .is_err()
    );
}

#[test]
fn non_multisig_contract_is_rejected() {
    let key = KeyPair::generate().expect("test key pair");
    let single = Contract::create_signature_contract(key.get_public_key_point().expect("point"));
    assert!(MultiSigWitnessBuilder::from_contract(&single).is_err());
}

#[test]
fn context_reads_threshold_from_canonical_push_opcodes() {
    let keys = generate_keys(3);
    let contract = multisig_contract(2, &keys);
    let account = contract.script_hash();
    // The threshold push is PUSH2 (0x12), not the legacy 0x51..=0x60 range.
    assert_eq!(contract.script[0], neo_vm::OpCode::PUSH2.byte());

    let mut context = ContractSignatureContext::from_contract(&contract);
    assert_eq!(context.required(), 2, "2-of-3 must not fall back to one");
    assert_eq!(context.collected(), 0);
    assert!(!context.is_complete());
    assert!(context.build_witness().is_err());

    // Sign out of order: slots are keyed by public key, not arrival order.
    assert_eq!(
        context.sign_with(&keys[2], MESSAGE).expect("in-set signer"),
        SignatureAddOutcome::Added
    );
    assert_eq!(
        context.sign_with(&keys[1], MESSAGE).expect("in-set signer"),
        SignatureAddOutcome::Added
    );
    assert_eq!(context.collected(), 2);
    assert!(context.is_complete());

    let witness = context.build_witness().expect("complete witness");
    assert_eq!(
        witness.invocation_script().len(),
        2 * (2 + SIGNATURE_LENGTH)
    );
    let signatures = invocation_signatures(&witness);
    let public_keys: Vec<Vec<u8>> = context
        .public_keys()
        .iter()
        .map(|key| key.to_vec())
        .collect();
    assert!(
        verify_witness_multi_signature(MESSAGE, &account, 2, &public_keys, &signatures)
            .expect("verifier must not fault")
    );
}

#[test]
fn context_emits_signatures_in_verification_script_order() {
    let keys = keys_with_distinct_orderings();
    let contract = multisig_contract(2, &keys);
    let account = contract.script_hash();
    let (_, script_keys) =
        ContractHelper::parse_multi_sig_contract(&contract.script).expect("canonical script");

    let mut context = ContractSignatureContext::from_contract(&contract);
    // Add the second script key first; the emitted order must still follow the script.
    assert!(
        context
            .add_signature(
                &keys[1].compressed_public_key(),
                keys[1].sign(MESSAGE).expect("remote signing")
            )
            .expect("well-formed signature")
            .is_added()
    );
    assert!(
        context
            .sign_with(&keys[0], MESSAGE)
            .expect("local signer")
            .is_added()
    );

    let public_keys: Vec<&[u8]> = context.public_keys();
    let expected: Vec<&[u8]> = script_keys.iter().map(Vec::as_slice).collect();
    assert_eq!(public_keys, expected);

    let witness = context.build_witness().expect("complete witness");
    let emitted = invocation_signatures(&witness);
    let owned_keys: Vec<Vec<u8>> = public_keys.iter().map(|key| key.to_vec()).collect();
    assert!(
        verify_witness_multi_signature(MESSAGE, &account, 2, &owned_keys, &emitted)
            .expect("verifier must not fault")
    );
}

#[test]
fn context_handles_single_signature_contracts() {
    let key = KeyPair::from_private_key(&[7u8; 32]).expect("test key pair");
    let contract = Contract::create_signature_contract(key.get_public_key_point().expect("point"));
    let account = contract.script_hash();

    let mut context = ContractSignatureContext::from_contract(&contract);
    assert_eq!(context.required(), 1);
    let script_public_key = key.compressed_public_key();
    assert_eq!(
        context.signature_public_key(),
        Some(script_public_key.as_slice())
    );
    assert!(context.build_witness().is_err());
    assert!(
        context
            .sign_with(&key, MESSAGE)
            .expect("local signer")
            .is_added()
    );
    assert!(context.is_complete());

    let witness = context.build_witness().expect("complete witness");
    assert_eq!(witness.invocation_script().len(), 2 + SIGNATURE_LENGTH);
    assert_eq!(witness.verification_script(), contract.script);
    assert!(
        verify_witness_signature(&witness, MESSAGE, &account).expect("verifier must not fault")
    );
}

#[test]
fn context_reports_duplicates_and_foreign_keys() {
    let keys = generate_keys(2);
    let contract = multisig_contract(2, &keys);
    let mut context = ContractSignatureContext::from_contract(&contract);

    assert_eq!(
        context.sign_with(&keys[0], MESSAGE).expect("in-set signer"),
        SignatureAddOutcome::Added
    );
    assert_eq!(
        context.sign_with(&keys[0], MESSAGE).expect("in-set signer"),
        SignatureAddOutcome::Duplicate
    );
    let foreign = KeyPair::generate().expect("foreign key pair");
    assert_eq!(
        context
            .sign_with(&foreign, MESSAGE)
            .expect("out-of-set signer"),
        SignatureAddOutcome::UnknownKey
    );
    assert_eq!(context.collected(), 1);
    assert!(
        context
            .add_signature(&keys[0].compressed_public_key(), vec![0u8; 63])
            .is_err()
    );
}

#[test]
fn context_tracks_scripts_without_recognisable_keys() {
    // A hash-only stub carries no verification script and no parameters.
    let stub = ContractSignatureContext::new(&[], 0);
    assert_eq!(stub.required(), 0);
    assert!(stub.is_complete());
    assert!(
        stub.build_witness()
            .expect("empty witness")
            .invocation_script()
            .is_empty()
    );

    // A deployed contract resolved through RPC only knows its parameter count.
    let contract =
        Contract::create_with_hash(UInt160::zero(), vec![ContractParameterType::Signature]);
    let mut deployed = ContractSignatureContext::from_contract(&contract);
    assert_eq!(deployed.required(), 1);
    assert!(!deployed.is_complete());
    assert_eq!(
        deployed
            .add_signature(&[0x02; 33], vec![0xAB; SIGNATURE_LENGTH])
            .expect("opaque slot"),
        SignatureAddOutcome::Added
    );
    assert!(deployed.is_complete());
    let witness = deployed.build_witness().expect("complete witness");
    assert_eq!(witness.invocation_script().len(), 2 + SIGNATURE_LENGTH);
}
