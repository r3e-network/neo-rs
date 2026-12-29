//! Transfer signing: the installed witness verifies against the sender.

use neo_execution::witness_verification::WitnessExt;
use neo_light_client::Fees;
use neo_light_client::transaction::{build_transfer, sign, stamp};
use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::get_sign_data_vec;
use neo_wallets::KeyPair;
use num_bigint::BigInt;

const NETWORK: u32 = 860_833_102;

#[test]
fn builds_and_signs_a_transfer() {
    let key = KeyPair::from_private_key(&[7u8; 32]).expect("key");
    let sender = key.get_script_hash();
    let (asset, recipient) = (
        UInt160::from_bytes(&[1u8; 20]),
        UInt160::from_bytes(&[9u8; 20]),
    );
    let (asset, recipient) = (asset.expect("asset"), recipient.expect("recipient"));

    let mut tx = build_transfer(
        &asset,
        &sender,
        &recipient,
        &BigInt::from(5),
        Fees {
            system_fee: 1_00000000,
            network_fee: 1_234567,
        },
        1000,
    )
    .expect("transfer");
    assert_eq!(tx.system_fee(), 1_00000000);
    assert_eq!(tx.network_fee(), 1_234567);
    assert_eq!(tx.valid_until_block(), 1000);
    assert_eq!(
        tx.signers(),
        [neo_protocol::payloads::Signer::new(
            sender,
            WitnessScope::CALLED_BY_ENTRY
        )]
    );
    assert!(tx.witnesses().is_empty(), "unsigned until signed");

    sign(&mut tx, &key, NETWORK).expect("sign");

    let witness = tx.witnesses().first().cloned().expect("witness");
    assert_eq!(witness.verification_script(), key.get_verification_script());
    assert_eq!(witness.script_hash(), sender);
    assert!(
        witness
            .verify_signature(
                &get_sign_data_vec(&tx, NETWORK).expect("sign data"),
                &sender
            )
            .expect("standard witness")
    );

    // The signature covers the whole transaction.
    tx.set_network_fee(1_234568);
    assert!(
        !witness
            .verify_signature(
                &get_sign_data_vec(&tx, NETWORK).expect("sign data"),
                &sender
            )
            .expect("standard witness")
    );
}

#[test]
fn stamps_the_witness_a_peer_prices() {
    let key = KeyPair::from_private_key(&[7u8; 32]).expect("key");
    let sender = key.get_script_hash();
    let other = UInt160::from_bytes(&[9u8; 20]).expect("recipient");
    let mut tx = build_transfer(
        &other,
        &sender,
        &other,
        &BigInt::from(5),
        Fees {
            system_fee: 0,
            network_fee: 0,
        },
        1000,
    )
    .expect("transfer");

    stamp(&mut tx, &key).expect("stamp");

    // One witness, for the sender and of the size a real one has, but one that
    // signs nothing.
    let witness = tx.witnesses().first().expect("witness");
    assert_eq!(tx.witnesses().len(), tx.signers().len());
    assert_eq!(witness.script_hash(), sender);
    assert_eq!(witness.verification_script(), key.get_verification_script());
    assert_eq!(witness.invocation_script().len(), 66);
    assert!(
        !witness
            .verify_signature(
                &get_sign_data_vec(&tx, NETWORK).expect("sign data"),
                &sender
            )
            .expect("standard witness")
    );

    // Signing installs the signature of the transaction in its place, of the same size.
    let placeholder_len = witness.invocation_script().len();
    sign(&mut tx, &key, NETWORK).expect("sign");
    let signed = tx.witnesses().first().expect("witness");
    assert_eq!(signed.invocation_script().len(), placeholder_len);
    assert!(
        signed
            .verify_signature(
                &get_sign_data_vec(&tx, NETWORK).expect("sign data"),
                &sender
            )
            .expect("standard witness")
    );
}

#[test]
fn rejects_overflowing_fees_and_non_single_signer_txs() {
    use neo_light_client::TransactionError;
    use neo_protocol::payloads::{Signer, Transaction};

    let key = KeyPair::from_private_key(&[7u8; 32]).expect("key");
    let sender = key.get_script_hash();
    let other = UInt160::from_bytes(&[9u8; 20]).expect("other");

    let err = build_transfer(
        &other,
        &sender,
        &other,
        &BigInt::from(1),
        Fees {
            system_fee: i64::MAX,
            network_fee: 1,
        },
        1000,
    )
    .expect_err("combined fee overflow must fail");
    assert!(matches!(err, TransactionError::InvalidFee));

    let mut zero = Transaction::new();
    assert!(matches!(
        sign(&mut zero, &key, NETWORK),
        Err(TransactionError::UnsupportedSignerCount(0))
    ));
    assert!(matches!(
        stamp(&mut zero, &key),
        Err(TransactionError::UnsupportedSignerCount(0))
    ));

    let mut two = Transaction::new();
    two.set_signers(vec![
        Signer::new(sender, WitnessScope::CALLED_BY_ENTRY),
        Signer::new(other, WitnessScope::NONE),
    ]);
    assert!(matches!(
        sign(&mut two, &key, NETWORK),
        Err(TransactionError::UnsupportedSignerCount(2))
    ));
    assert!(matches!(
        stamp(&mut two, &key),
        Err(TransactionError::UnsupportedSignerCount(2))
    ));
}
