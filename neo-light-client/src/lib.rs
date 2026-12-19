#![forbid(unsafe_code)]
//! Light client for Neo N3: a verified header chain, state proof verification
//! and transaction signing without a node, storage or sockets.
//!
//! Every dependency of this crate builds for `wasm32-unknown-unknown`, so it is
//! the core of the browser build (`neo-web`).
//!
//! # Trust model
//!
//! * **Headers** are verified in full. Starting from a trusted [`chain::Anchor`]
//!   (the genesis block or a checkpoint), each header must link to its
//!   predecessor by hash, index and timestamp, and its witness must carry a
//!   valid m-of-n validator signature over the previous header's
//!   `next_consensus` account (the same rules `neo-ledger` applies).
//! * **State** is anchored to the validators designated for `Role::StateValidator`.
//!   A state root is accepted only when a BFT quorum of them signed it
//!   ([`HeaderChain::verify_state_root`]), and every proof is checked against
//!   that root. An RPC peer can withhold state, but cannot forge it: it can
//!   only serve what those validators signed. The designated keys are
//!   governance state the headers do not reveal, so the caller supplies them
//!   ([`HeaderChain::set_state_validators`]) and trusts them like the anchor.
//! * **Fees** are supplied by the caller. Execution and fee pricing need the VM
//!   over chain state, so [`transaction`] takes the fees returned by the peer
//!   (`invokescript` / `calculatenetworkfee`) and never estimates them itself.

pub mod chain;
pub mod error;
pub mod state;
pub mod transaction;

pub use chain::{Anchor, HeaderChain, decode_header};
pub use error::{ChainError, StateError, TransactionError};
pub use transaction::Fees;
