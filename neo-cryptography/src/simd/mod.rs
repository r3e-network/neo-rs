//! SIMD-accelerated BLAKE2b hashing helpers for Neo-rs.
//!
//! Runtime ISA feature detection (`AVX-512` -> `AVX2` -> `SSE2` -> scalar fallback)
//! and batch BLAKE2b hashing powered by `blake2b_simd` (with Rayon parallelization
//! for large batches).
//!
//! ## Usage Example
//!
//! ```rust,no_run
//! use neo_cryptography::simd::{blake2b_simd, get_cpu_features, CpuFeatures};
//!
//! let data = b"Merkle Patricia Trie node";
//! let hash = blake2b_simd(data);
//!
//! match get_cpu_features() {
//!     CpuFeatures::AVX512 => println!("Using AVX-512 acceleration"),
//!     CpuFeatures::AVX2 => println!("Using AVX2 acceleration"),
//!     CpuFeatures::SSE2 => println!("Using SSE2 acceleration"),
//!     CpuFeatures::ScalarOnly => println!("Using scalar fallback"),
//! }
//! ```

pub mod blake2b_avx512;

// Re-export main APIs
pub use blake2b_avx512::{
    BLAKE2B_OUT_BYTES, CpuFeatures, batch_blake2b, blake2b_simd, detect_cpu_features,
    get_cpu_features,
};
