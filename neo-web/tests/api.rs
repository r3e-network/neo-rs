//! The JSON requests of the module, exercised natively through the same C
//! functions the page calls.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use neo_cryptography::Hex;
use neo_execution::helper::Helper;
use neo_execution::witness_verification::WitnessExt;
use neo_light_client::state;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::{UInt160, UInt256, Verifiable};
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::Transaction;
use neo_wallets::KeyPair;
use serde_json::{Value, json};

const NETWORK: u32 = 860_833_102;
const NEO_HASH: &str = "0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5";

/// The handle table of the module is shared by every test of this binary, and a
/// closed handle is handed on at once: asked for again after another test has
/// opened a chain, it names that chain. The tests that work with chains hold
/// this lock, so that they run one at a time.
static HANDLE_TABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Taken even if an earlier test panicked while holding it.
fn lock_handle_table() -> std::sync::MutexGuard<'static, ()> {
    HANDLE_TABLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Sends a request through the C ABI, the way the page does.
fn call(request: &Value) -> Value {
    let bytes = request.to_string().into_bytes();
    // SAFETY: the request buffer is filled before the call and every buffer
    // is released with the length it was created with.
    unsafe {
        let ptr = neo_web::neo_web_alloc(bytes.len());
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        let out = neo_web::neo_web_call(ptr, bytes.len());
        neo_web::neo_web_free(ptr, bytes.len());

        let len = *out.cast::<u32>() as usize;
        let text = std::str::from_utf8(std::slice::from_raw_parts(out.add(4), len))
            .expect("response is UTF-8");
        let response = serde_json::from_str(text).expect("response is JSON");
        neo_web::neo_web_free(out, 4 + len);
        response
    }
}

fn ok(request: Value) -> Value {
    let response = call(&request);
    assert!(response.get("error").is_none(), "{response}");
    response["ok"].clone()
}

fn error(request: Value) -> Value {
    let response = call(&request);
    assert!(response.get("ok").is_none(), "{response}");
    assert!(response["error"]["code"].is_string(), "{response}");
    response["error"].clone()
}

fn fixture(index: u64) -> Value {
    // The same mainnet headers neo-light-client verifies; see that file.
    let json: Value = serde_json::from_str(include_str!(
        "../../neo-light-client/tests/fixtures/mainnet_headers.json"
    ))
    .expect("fixture");
    json["headers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|header| header["index"] == index)
        .cloned()
        .expect("fixture header")
}

fn decode_transaction(b64: &str) -> Transaction {
    decode(b64, Transaction::deserialize)
}

/// The built transaction has no witness yet, so it is read the way the
/// node reads an unsigned transaction.
fn decode_unsigned(b64: &str) -> Transaction {
    decode(b64, Transaction::deserialize_unsigned)
}

fn decode(
    b64: &str,
    read: fn(&mut MemoryReader) -> neo_primitives::codec::IoResult<Transaction>,
) -> Transaction {
    let wire = STANDARD.decode(b64).expect("base64 transaction");
    let mut reader = MemoryReader::new(&wire);
    let tx = read(&mut reader).expect("wire transaction");
    assert_eq!(reader.position(), wire.len());
    tx
}

#[test]
fn creates_a_key_that_imports_back() {
    let created = ok(json!({ "method": "account_create" }));
    let address = created["address"].as_str().expect("address");
    assert_eq!(
        ok(json!({ "method": "script_hash", "account": address }))["scriptHash"],
        created["scriptHash"],
        "the script hash of an address is resolved without a key"
    );

    assert!(
        created["privateKey"]
            .as_str()
            .is_some_and(|key| key.starts_with("0x") && key.len() == 66)
    );
    assert_eq!(address.len(), 34, "mainnet addresses are 34 characters");
    // A mainnet WIF starts with 0x80, which base58 encodes as `K` or `L`.
    assert!(
        created["wif"]
            .as_str()
            .is_some_and(|wif| wif.len() == 52 && (wif.starts_with('K') || wif.starts_with('L')))
    );

    for request in [
        json!({ "method": "account_import", "privateKey": created["privateKey"] }),
        json!({ "method": "account_import", "wif": created["wif"] }),
    ] {
        let imported = ok(request);
        assert_eq!(imported["address"], address);
        assert_eq!(imported["scriptHash"], created["scriptHash"]);
        assert_eq!(imported["publicKey"], created["publicKey"]);
        assert!(
            imported.get("privateKey").is_none(),
            "the key is not echoed"
        );
    }
    // Both networks share the address version, so the same key gives the same
    // address on testnet; the network is a signing parameter, not an encoding one.
    let testnet = ok(json!({
        "method": "account_import",
        "wif": created["wif"],
        "network": "testnet",
    }));
    assert_eq!(testnet["address"], address);
    let rejected =
        error(json!({ "method": "account_import", "wif": created["wif"], "network": "main" }));
    assert_eq!(rejected["code"], "invalid_request");

    let rejected = error(json!({ "method": "account_import", "privateKey": "0x01" }));
    assert_eq!(rejected["code"], "wallet");
}

#[test]
fn chain_verifies_mainnet_headers_through_the_abi() {
    let _handle_table = lock_handle_table();
    let opened = ok(json!({ "method": "chain_open", "anchor": fixture(999)["raw"] }));
    let chain = opened["chain"].clone();

    assert_eq!(opened["index"], 999);
    assert_eq!(opened["hash"], fixture(999)["hash"]);
    let added = ok(json!({
        "method": "chain_add_header",
        "chain": chain,
        "header": fixture(1000)["raw"],
    }));
    assert_eq!(
        added,
        json!({ "index": 1000, "hash": fixture(1000)["hash"] })
    );
    assert_eq!(
        ok(json!({ "method": "chain_tip", "chain": chain })),
        added,
        "the tip is the header just added"
    );

    // A header whose hash-covered nonce differs fails the validator signature.
    let mut forged = STANDARD
        .decode(fixture(1000)["raw"].as_str().unwrap())
        .unwrap();
    forged[76] ^= 0x01;
    let rejected = error(json!({
        "method": "chain_add_header",
        "chain": chain,
        "header": STANDARD.encode(forged),
    }));
    assert_eq!(rejected["code"], "chain");
    assert_eq!(
        ok(json!({ "method": "chain_tip", "chain": chain })),
        added,
        "a rejected header does not move the tip"
    );
    let rejected = error(json!({
        "method": "chain_add_header",
        "chain": chain,
        "header": "!!!!",
    }));
    assert_eq!(rejected["code"], "invalid_request");

    ok(json!({ "method": "chain_close", "chain": chain }));
    let rejected = error(json!({ "method": "chain_tip", "chain": chain }));
    assert_eq!(rejected["code"], "invalid_request");
    // A closed handle is reused, and a chain without an anchor starts at genesis.
    let reopened = ok(json!({ "method": "chain_open" }));
    assert_eq!(reopened["chain"], chain);
    assert_eq!(reopened["index"], 0);
}

#[test]
fn rejects_broken_proofs_and_requests() {
    let root = format!("0x{}", "11".repeat(32));
    for (request, code) in [
        (
            json!({ "method": "proof_verify", "root": root, "proof": "!!!!" }),
            "invalid_request",
        ),
        (
            json!({ "method": "proof_verify", "root": "0x11", "proof": "AAAA" }),
            "invalid_request",
        ),
        (
            json!({ "method": "proof_verify", "root": root, "proof": STANDARD.encode([0u8; 8]) }),
            "state",
        ),
        (
            json!({ "method": "balance", "root": root }),
            "invalid_request",
        ),
        (json!({ "method": "mint" }), "invalid_request"),
    ] {
        assert_eq!(error(request)["code"], code);
    }
    let rejected = call(&json!("not an object"));
    assert_eq!(rejected["error"]["code"], "invalid_request");
}

/// `root` (index, roothash) with the 1-of-1 multisig witness of `signer`,
/// the state validator of a chain opened with that one key.
fn state_root_signed_by(root: &Value, signer: &KeyPair) -> Value {
    let root_hash = root["roothash"].as_str().expect("root hash");
    let index = u32::try_from(root["index"].as_u64().expect("index")).expect("index");
    let root = state::StateRoot::new(
        0,
        index,
        UInt256::parse(root_hash).expect("root hash"),
        None,
    );
    let mut data = NETWORK.to_le_bytes().to_vec();
    data.extend(root.hash().as_bytes());
    let signature = signer.sign(&data).expect("sign");
    let mut invocation = vec![0x0c, signature.len() as u8];
    invocation.extend(signature);
    json!({
        "version": 0,
        "index": index,
        "roothash": root_hash,
        "witnesses": [{
            "invocation": STANDARD.encode(invocation),
            "verification": STANDARD.encode(Helper::multi_sig_redeem_script(
                1,
                &[signer.compressed_public_key()],
            )),
        }],
    })
}

#[test]
fn verifies_only_state_roots_the_designated_validators_signed() {
    let _handle_table = lock_handle_table();
    let validator = KeyPair::from_private_key(&[7u8; 32]).expect("key");
    let public_key = format!("0x{}", Hex::encode(validator.compressed_public_key()));
    let root_hash = format!("0x{}", "22".repeat(32));
    let unsigned = json!({
        "version": 0, "index": 0, "roothash": root_hash, "witnesses": [],
    });
    let signed = state_root_signed_by(&unsigned, &validator);

    // A root the validators have not signed yet is refused, as is one above the tip.
    let chain =
        ok(json!({ "method": "chain_open", "stateValidators": [public_key] }))["chain"].clone();
    for root in [
        &unsigned,
        &state_root_signed_by(
            &json!({
                "version": 0, "index": 1, "roothash": root_hash, "witnesses": [],
            }),
            &validator,
        ),
    ] {
        assert_eq!(
            error(json!({ "method": "state_root_verify", "chain": chain, "stateRoot": root }))["code"],
            "chain"
        );
    }
    assert_eq!(
        ok(json!({ "method": "state_root_verify", "chain": chain, "stateRoot": signed })),
        json!({ "root": root_hash })
    );

    // The signature covers the root hash, and has to come from the designated
    // validators: the keys that sign the blocks are not the ones for state roots.
    let mut swapped = signed.clone();
    swapped["roothash"] = json!(format!("0x{}", "44".repeat(32)));
    assert_eq!(
        error(json!({ "method": "state_root_verify", "chain": chain, "stateRoot": swapped }))["code"],
        "chain"
    );
    let stranger = KeyPair::from_private_key(&[8u8; 32]).expect("key");
    let forged = state_root_signed_by(&unsigned, &stranger);
    for request in [
        json!({ "method": "state_root_verify", "chain": chain, "stateRoot": forged }),
        json!({
            "method": "balance",
            "chain": chain,
            "stateRoot": forged,
            "proof": "AAAA",
            "contract": -5,
            "account": UInt160::from_bytes(&[1u8; 20]).unwrap().to_string(),
        }),
    ] {
        assert_eq!(error(request)["code"], "chain");
    }

    let rejected = error(json!({
        "method": "balance",
        "chain": chain,
        "stateRoot": signed,
        "proof": "AAAA",
        "contract": "0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5",
        "account": UInt160::from_bytes(&[1u8; 20]).unwrap().to_string(),
    }));
    assert_eq!(rejected["code"], "invalid_request");
    assert!(rejected["message"].as_str().unwrap().contains("i32"));

    // Until the state validators are named, no root can be verified at all.
    let bare = ok(json!({ "method": "chain_open" }))["chain"].clone();
    let rejected =
        error(json!({ "method": "state_root_verify", "chain": bare, "stateRoot": signed }));
    assert_eq!(rejected["code"], "chain");
    assert!(
        rejected["message"]
            .as_str()
            .unwrap()
            .contains("state validators")
    );

    let reject = |keys: Value| {
        assert_eq!(
            error(json!({ "method": "chain_open", "stateValidators": keys }))["code"],
            "invalid_request"
        );
    };
    reject(json!(public_key));
    reject(json!(["zz"]));
    reject(json!([format!("0x{}", "01".repeat(33))]));
    assert_eq!(
        error(json!({ "method": "chain_open", "stateValidators": [] }))["code"],
        "chain"
    );
    // The key is accepted bare, without `0x`.
    ok(json!({ "method": "chain_open", "stateValidators": [public_key.trim_start_matches("0x")] }));

    let rejected = error(json!({
        "method": "state_root_verify",
        "chain": chain,
        "stateRoot": { "version": 0, "index": 0, "roothash": "0x22", "witnesses": [] },
    }));
    assert_eq!(rejected["code"], "invalid_request");
}

#[test]
fn builds_and_signs_a_transfer() {
    let private_key = format!("0x{}", "07".repeat(32));
    let sender = ok(json!({ "method": "account_import", "privateKey": private_key }));
    let recipient = UInt160::parse(NEO_HASH).expect("neo hash");
    let mut request = json!({
        "method": "transfer_build",
        "asset": NEO_HASH,
        "sender": sender["address"],
        "recipient": recipient.to_string(),
        "amount": "123",
        "systemFee": "9000",
        "networkFee": 100000,
        "validUntilBlock": 1001,
    });
    let built = ok(request.clone());

    let tx = decode_unsigned(built["transaction"].as_str().unwrap());
    assert_eq!(tx.system_fee(), 9000);
    assert_eq!(tx.network_fee(), 100000);
    assert!(
        tx.witnesses().is_empty(),
        "the built transaction is unsigned"
    );
    assert_eq!(built["hash"], Verifiable::hash(&tx).unwrap().to_string());
    assert_eq!(built["script"], STANDARD.encode(tx.script()));
    assert!(
        built.get("skeleton").is_none(),
        "nothing to price without a key"
    );

    // With the sender's key the same transaction also comes in its signed form,
    // with a placeholder witness: the shape an RPC peer prices.
    request["privateKey"] = json!(private_key);
    let stamped = ok(request);
    // Every build draws a new nonce, so the two forms are compared within one
    // response.
    let unsigned = decode_unsigned(stamped["transaction"].as_str().unwrap());
    let skeleton = decode_transaction(stamped["skeleton"].as_str().unwrap());
    assert_eq!(
        skeleton.try_get_hash_data().unwrap(),
        unsigned.try_get_hash_data().unwrap(),
        "the skeleton carries the transaction it was built from"
    );
    assert_eq!(
        stamped["hash"],
        Verifiable::hash(&skeleton).unwrap().to_string(),
        "the witness is not signed"
    );
    assert_eq!(skeleton.witnesses().len(), skeleton.signers().len());
    let sign_data = get_sign_data_vec(&skeleton, NETWORK).unwrap();
    let account = UInt160::parse(sender["scriptHash"].as_str().unwrap()).unwrap();
    assert_eq!(skeleton.witnesses()[0].script_hash(), account);
    assert_eq!(skeleton.witnesses()[0].invocation_script().len(), 66);
    assert!(
        !skeleton.witnesses()[0]
            .verify_signature(&sign_data, &account)
            .unwrap(),
        "the placeholder does not sign the transaction"
    );

    let signed = ok(json!({
        "method": "transfer_sign",
        "transaction": built["transaction"],
        "privateKey": private_key,
    }));
    let tx = decode_transaction(signed["transaction"].as_str().unwrap());
    let sign_data = get_sign_data_vec(&tx, NETWORK).unwrap();
    assert_eq!(tx.witnesses().len(), 1);
    assert_eq!(
        tx.witnesses()[0].verification_script(),
        skeleton.witnesses()[0].verification_script(),
        "signing replaces the placeholder of the priced witness"
    );
    assert!(
        tx.witnesses()[0]
            .verify_signature(&sign_data, &account)
            .unwrap(),
        "the witness is the sender's"
    );

    // Another key produces a witness of that key, which does not open the sender's account.
    let other = ok(json!({
        "method": "transfer_sign",
        "transaction": built["transaction"],
        "privateKey": format!("0x{}", "08".repeat(32)),
    }));
    let tx = decode_transaction(other["transaction"].as_str().unwrap());
    assert!(
        !tx.witnesses()[0]
            .verify_signature(&sign_data, &account)
            .unwrap()
    );

    let rejected = error(json!({
        "method": "transfer_sign",
        "transaction": built["transaction"],
        "privateKey": "0x01",
    }));
    assert_eq!(rejected["code"], "wallet");
    let rejected = error(json!({
        "method": "transfer_build",
        "asset": NEO_HASH,
        "sender": sender["address"],
        "recipient": recipient.to_string(),
        "amount": "-1",
        "systemFee": 1,
        "networkFee": 1,
        "validUntilBlock": 1,
    }));
    assert_eq!(rejected["code"], "invalid_request");
}

#[test]
fn rejects_oversized_state_validators_and_witness_scripts() {
    let _handle_table = lock_handle_table();
    let too_many: Vec<String> = vec![format!("0x{}", "02".repeat(33)); 1025];
    let rejected = error(json!({
        "method": "chain_open",
        "stateValidators": too_many,
    }));
    assert_eq!(rejected["code"], "invalid_request");

    let chain = ok(json!({ "method": "chain_open" }))["chain"].clone();
    let oversized_script = STANDARD.encode(vec![0u8; 1025]);
    let rejected = error(json!({
        "method": "state_root_verify",
        "chain": chain,
        "stateRoot": {
            "version": 0,
            "index": 0,
            "roothash": format!("0x{}", "22".repeat(32)),
            "witnesses": [{
                "invocation": oversized_script,
                "verification": "AA==",
            }],
        },
    }));
    assert_eq!(rejected["code"], "invalid_request");
    ok(json!({ "method": "chain_close", "chain": chain }));
}

#[test]
fn chain_open_accepts_matching_committee_validators_for_v1_anchor() {
    let _handle_table = lock_handle_table();
    let key = KeyPair::from_private_key(&[0x19u8; 32]).expect("key");
    let pub_hex = format!("0x{}", Hex::encode(key.compressed_public_key()));
    let script = neo_protocol::contract_scripts::Contract::try_create_multi_sig_redeem_script(
        1,
        &[key.get_public_key_point().expect("point")],
    )
    .expect("multisig script");
    let next_consensus = UInt160::from_script(&script);

    let mut header = neo_protocol::payloads::Header::new();
    header.set_version(1);
    header.set_index(10);
    header.set_next_consensus(next_consensus);
    header.witness = neo_protocol::payloads::Witness::new();
    let mut writer = neo_primitives::codec::BinaryWriter::new();
    header.serialize(&mut writer).expect("serialize header");
    let anchor_b64 = STANDARD.encode(writer.into_bytes());

    let opened = ok(json!({
        "method": "chain_open",
        "anchor": anchor_b64,
        "committeeValidators": [pub_hex],
    }));
    ok(json!({ "method": "chain_close", "chain": opened["chain"] }));

    let empty = error(json!({
        "method": "chain_open",
        "anchor": anchor_b64,
        "committeeValidators": [],
    }));
    assert_eq!(empty["code"], "invalid_request");

    let other = KeyPair::from_private_key(&[0x29u8; 32]).expect("other");
    let mismatch = error(json!({
        "method": "chain_open",
        "anchor": anchor_b64,
        "committeeValidators": [format!("0x{}", Hex::encode(other.compressed_public_key()))],
    }));
    assert_eq!(mismatch["code"], "chain");
}
