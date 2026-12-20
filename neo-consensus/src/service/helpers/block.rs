use crate::context::ValidatorInfo;
use neo_primitives::{UInt160, UInt256};

pub(in crate::service) fn compute_merkle_root(hashes: &[UInt256]) -> UInt256 {
    neo_cryptography::MerkleTree::compute_root(hashes).unwrap_or_else(UInt256::zero)
}

pub(crate) fn compute_next_consensus_address(validators: &[ValidatorInfo]) -> UInt160 {
    if validators.is_empty() {
        return UInt160::zero();
    }

    let n = validators.len();
    let m = crate::context::required_signatures(n);
    let keys: Vec<_> = validators.iter().map(|v| v.public_key.clone()).collect();
    let script = neo_protocol::contract_scripts::try_create_multi_sig_redeem_script(m, &keys)
        .expect("validator set must produce a valid multi-sig redeem script");
    UInt160::from_script(&script)
}

pub(in crate::service) fn compute_header_hash(
    version: u32,
    prev_hash: UInt256,
    merkle_root: UInt256,
    timestamp: u64,
    nonce: u64,
    index: u32,
    primary_index: u8,
    next_consensus: UInt160,
) -> UInt256 {
    use neo_primitives::codec::BinaryWriter;

    let mut writer = BinaryWriter::new();
    writer
        .write_u32(version)
        .expect("infallible: in-memory write");
    writer
        .write_serializable(&prev_hash)
        .expect("infallible: in-memory write");
    writer
        .write_serializable(&merkle_root)
        .expect("infallible: in-memory write");
    writer
        .write_u64(timestamp)
        .expect("infallible: in-memory write");
    writer
        .write_u64(nonce)
        .expect("infallible: in-memory write");
    writer
        .write_u32(index)
        .expect("infallible: in-memory write");
    writer
        .write_u8(primary_index)
        .expect("infallible: in-memory write");
    writer
        .write_serializable(&next_consensus)
        .expect("infallible: in-memory write");

    // Matches C# `Verifiable.CalculateHash()` (single SHA-256 over unsigned bytes).
    UInt256::from(neo_cryptography::Crypto::sha256(&writer.into_bytes()))
}
