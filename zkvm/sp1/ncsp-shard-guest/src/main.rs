//! SP1 entry point for an NCSP contract-state shard.

#![no_main]

sp1_zkvm::entrypoint!(main);

pub fn main() {
    let input = sp1_zkvm::io::read_vec();
    let journal = neo_zk_ncsp_shard_guest::prove_shard(&input)
        .unwrap_or_else(|err| panic!("NCSP shard verification failed: {err}"));
    sp1_zkvm::io::commit_slice(&journal);
}
