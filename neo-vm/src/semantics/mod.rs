//! ABI-level NeoVM opcode semantics shared by host runtimes.
//!
//! These helpers intentionally operate on public ABI [`crate::StackValue`]
//! values so compiled runtimes can reuse them instead of maintaining private
//! opcode rule tables.

pub mod arithmetic;
pub mod collections;
pub mod comparison;
pub mod conversion;
pub(crate) mod numeric;
pub mod splice;
