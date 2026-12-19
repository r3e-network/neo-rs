//! SP1 zkVM guest program for `zkNeo` stateless MPT state-transition proofs.
//!
//! Reads a raw `NZKI` guest frame from the prover stdin, verifies the
//! content-addressed `NBSW` pre-state witness and applies every state mutation
//! via [`neo_zk_guest::prove_transition`], then commits the canonical 112-byte
//! `NZKJ` [`neo_zk_guest::ZkPublicJournal`] as public proof output.
//!
//! Any corrupt frame, tampered node body, missing witness node, or invalid MPT
//! transition aborts execution via `panic!`, so no valid proof can be produced
//! for an invalid state transition.

#![no_main]
sp1_zkvm::entrypoint!(main);

pub fn main() {
    let raw_input = sp1_zkvm::io::read_vec();
    let journal = neo_zk_guest::prove_any_transition(&raw_input)
        .unwrap_or_else(|err| panic!("zkNeo transition verification failed: {err:?}"));
    sp1_zkvm::io::commit_slice(&journal);
}
