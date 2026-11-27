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
