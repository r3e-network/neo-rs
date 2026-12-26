//! Header chain verification against real mainnet headers.
//!
//! The fixtures were served by a mainnet RPC node (`getblockheader` with
//! `verbose = false` and `getblockhash`); see `fixtures/mainnet_headers.json`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use neo_light_client::{ChainError, HeaderChain, decode_header};
use neo_primitives::{UInt256, Verifiable};
use neo_protocol::protocol_settings::ProtocolSettings;
use serde_json::Value;

struct FixtureHeader {
    raw: Vec<u8>,
    hash: UInt256,
}

fn fixture(index: u32) -> FixtureHeader {
    let json: Value =
        serde_json::from_str(include_str!("fixtures/mainnet_headers.json")).expect("fixture");
    let entry = json["headers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|header| header["index"].as_u64() == Some(u64::from(index)))
        .expect("fixture header");
    FixtureHeader {
        raw: STANDARD
            .decode(entry["raw"].as_str().expect("raw"))
            .expect("base64"),
        hash: UInt256::parse(entry["hash"].as_str().expect("hash")).expect("hash"),
    }
}

/// Starts a chain at the fixture header `index`.
fn chain_at(index: u32) -> HeaderChain {
    let header = fixture(index);
    let chain = HeaderChain::new(
        decode_header(&header.raw).expect("fixture header"),
        ProtocolSettings::mainnet(),
    )
    .expect("anchor");
    assert_eq!(chain.tip().hash, header.hash, "fixture hash");
    chain
}

#[test]
fn genesis_anchor_matches_mainnet() {
    let chain = HeaderChain::genesis(&ProtocolSettings::mainnet()).expect("genesis");
    let genesis = fixture(0);

    assert_eq!(chain.anchor().index, 0);
    assert_eq!(chain.anchor().hash, genesis.hash);
    assert_eq!(
        *decode_header(&genesis.raw)
            .expect("genesis header")
            .next_consensus(),
        chain.anchor().next_consensus
    );
}

#[test]
fn verifies_the_validator_witness_of_header_1000() {
    let mut chain = chain_at(999);
    let header_1000 = fixture(1000);

    chain
        .add_header(decode_header(&header_1000.raw).expect("header"))
        .expect("header 1000 verifies");

    assert_eq!(chain.anchor().index, 999);
    assert_eq!(chain.tip().index, 1000);
    assert_eq!(chain.tip().hash, header_1000.hash);
    assert!(
        chain.header(999).is_none(),
        "the anchor header is trusted, not kept"
    );
    assert_eq!(
        Verifiable::hash(chain.header(1000).expect("kept header")).expect("hash"),
        header_1000.hash
    );
}

#[test]
fn rejects_headers_that_break_the_chain_rules() {
    let header_1000 = fixture(1000).raw;
    // Unsigned header layout: version(4) prev_hash(32) merkle_root(32)
    // timestamp(8) nonce(8) index(4) primary_index(1) next_consensus(20).
    const PRIMARY_INDEX_OFFSET: usize = 4 + 32 + 32 + 8 + 8 + 4;
    let tamper = |offset: usize| {
        let mut raw = header_1000.clone();
        raw[offset] ^= 0x01;
        raw
    };
    let outcome = |raw: Vec<u8>| {
        let mut chain = chain_at(999);
        chain.add_header(decode_header(&raw).expect("tampered header still parses"))
    };
    let timestamp_rewound = {
        let mut raw = header_1000.clone();
        raw[68..76].fill(0);
        raw
    };
    let primary_out_of_range = {
        let mut raw = header_1000.clone();
        raw[PRIMARY_INDEX_OFFSET] = ProtocolSettings::mainnet().validators_count as u8;
        raw
    };

    assert!(matches!(
        outcome(tamper(4)),
        Err(ChainError::PreviousHashMismatch)
    ));
    assert!(matches!(
        outcome(timestamp_rewound),
        Err(ChainError::NonIncreasingTimestamp { .. })
    ));
    assert!(matches!(
        outcome(primary_out_of_range),
        Err(ChainError::InvalidPrimaryIndex {
            actual: 7,
            validators: 7
        })
    ));
    // Every other field is covered by the header hash the validators signed.
    for offset in [36, 76, 89] {
        assert!(
            matches!(outcome(tamper(offset)), Err(ChainError::InvalidSignature)),
            "offset {offset}"
        );
    }

    let mut genesis_chain = HeaderChain::genesis(&ProtocolSettings::mainnet()).expect("genesis");
    assert!(matches!(
        genesis_chain.add_header(decode_header(&header_1000).expect("header")),
        Err(ChainError::NonConsecutiveIndex {
            tip: 0,
            actual: 1000
        })
    ));
    assert_eq!(
        genesis_chain.tip().index,
        0,
        "a rejected header is not kept"
    );
}

#[test]
fn rejects_a_witness_of_another_account() {
    let mut header = decode_header(&fixture(1000).raw).expect("header");
    header.witness = decode_header(&fixture(0).raw).expect("genesis").witness;

    assert!(matches!(
        chain_at(999).add_header(header),
        Err(ChainError::UnexpectedWitnessAccount)
    ));
}

#[test]
fn decode_rejects_malformed_wire_input() {
    let raw = fixture(1000).raw;

    assert!(matches!(
        decode_header(&raw[..raw.len() - 1]),
        Err(ChainError::Io(_))
    ));
    let mut trailing = raw.clone();
    trailing.push(0);
    assert!(matches!(
        decode_header(&trailing),
        Err(ChainError::TrailingBytes)
    ));
}

#[test]
fn prune_below_retains_target_height_and_supports_v1_script_omission() {
    use neo_protocol::contract_scripts::Contract;
    use neo_protocol::get_sign_data_vec;
    use neo_protocol::payloads::{Header, Witness};
    use neo_wallets::KeyPair;

    let settings = ProtocolSettings::mainnet();
    let v1_key = KeyPair::from_private_key(&[0x11u8; 32]).expect("key1");
    let v2_key = KeyPair::from_private_key(&[0x22u8; 32]).expect("key2");
    let script1 =
        Contract::create_multi_sig_redeem_script(1, &[v1_key.get_public_key_point().expect("pk1")]);
    let script2 =
        Contract::create_multi_sig_redeem_script(1, &[v2_key.get_public_key_point().expect("pk2")]);
    let nc1 = neo_primitives::UInt160::from_script(&script1);
    let nc2 = neo_primitives::UInt160::from_script(&script2);

    let sign_header = |header: &mut Header, key: &KeyPair, vscript: Vec<u8>| {
        let sign_data = get_sign_data_vec(header, settings.network).expect("sign data");
        let sig = key.sign(&sign_data).expect("sign");
        let mut invocation = vec![0x0c, sig.len() as u8];
        invocation.extend_from_slice(&sig);
        header.witness = Witness::new_with_scripts(invocation, vscript);
    };

    // Anchor at height 0 (v0) whose next_consensus is nc1.
    let mut anchor = Header::new();
    anchor.set_version(0);
    anchor.set_index(0);
    anchor.set_timestamp(1_000);
    anchor.set_next_consensus(nc1);
    let mut chain = HeaderChain::new(anchor.clone(), settings.clone()).expect("anchor");

    // Height 1: 0 -> 1 transition MUST carry verification script.
    let mut h1 = Header::new();
    h1.set_version(1);
    h1.set_index(1);
    h1.set_prev_hash(chain.tip().hash);
    h1.set_timestamp(2_000);
    h1.set_next_consensus(nc1);
    sign_header(&mut h1, &v1_key, Vec::new());
    assert!(matches!(
        chain.add_header(h1.clone()),
        Err(ChainError::UnsupportedWitness)
    ));
    sign_header(&mut h1, &v1_key, script1.clone());
    chain.add_header(h1).expect("first v1 header with script");

    // Height 2: unchanged committee (nc1 -> nc1) MUST omit verification script.
    let mut h2 = Header::new();
    h2.set_version(1);
    h2.set_index(2);
    h2.set_prev_hash(chain.tip().hash);
    h2.set_timestamp(3_000);
    h2.set_next_consensus(nc2); // rotate committee for height 3
    sign_header(&mut h2, &v1_key, script1.clone());
    assert!(matches!(
        chain.add_header(h2.clone()),
        Err(ChainError::UnsupportedWitness)
    ));
    sign_header(&mut h2, &v1_key, Vec::new());
    chain
        .add_header(h2)
        .expect("second v1 header with omitted script");

    // Height 3: committee changed at height 2 (nc1 -> nc2), so MUST carry script2.
    let mut h3 = Header::new();
    h3.set_version(1);
    h3.set_index(3);
    h3.set_prev_hash(chain.tip().hash);
    h3.set_timestamp(4_000);
    h3.set_next_consensus(nc2);
    sign_header(&mut h3, &v2_key, Vec::new());
    assert!(matches!(
        chain.add_header(h3.clone()),
        Err(ChainError::UnsupportedWitness)
    ));
    sign_header(&mut h3, &v2_key, script2.clone());
    chain
        .add_header(h3)
        .expect("v1 header after committee rotation");

    // Height 4: version downgrade 1 -> 0 must be rejected.
    let mut h4_downgrade = Header::new();
    h4_downgrade.set_version(0);
    h4_downgrade.set_index(4);
    h4_downgrade.set_prev_hash(chain.tip().hash);
    h4_downgrade.set_timestamp(5_000);
    h4_downgrade.set_next_consensus(nc2);
    sign_header(&mut h4_downgrade, &v2_key, script2);
    assert!(matches!(
        chain.add_header(h4_downgrade),
        Err(ChainError::VersionDowngrade { tip: 1, actual: 0 })
    ));

    // Prune strictly below height 2: height 1 is pruned, heights 2 and 3 remain.
    chain.prune_below(2).expect("prune below 2");
    assert_eq!(chain.anchor().index, 1);
    assert!(chain.header(1).is_none());
    assert!(chain.header(2).is_some(), "target height must be retained");
    assert!(chain.header(3).is_some());

    // Height 4 (omitted script under nc2) still verifies even after pruning!
    let mut h4 = Header::new();
    h4.set_version(1);
    h4.set_index(4);
    h4.set_prev_hash(chain.tip().hash);
    h4.set_timestamp(5_000);
    h4.set_next_consensus(nc2);
    sign_header(&mut h4, &v2_key, Vec::new());
    chain
        .add_header(h4)
        .expect("v1 omitted script after prune_below");
}
