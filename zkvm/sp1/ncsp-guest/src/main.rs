//! SP1 entry point for the NCSP contract-state journal.

#![no_main]

sp1_zkvm::entrypoint!(main);

pub fn main() {
    let input = sp1_zkvm::io::read_vec();
    let journal = neo_zk_ncsp_guest::prove_snapshot(&input)
        .unwrap_or_else(|err| panic!("NCSP contract-state verification failed: {err}"));
    sp1_zkvm::io::commit_slice(&journal);
}
