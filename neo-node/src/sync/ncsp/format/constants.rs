//! `NCSP v3` wire constants and size limits.

/// Magic bytes identifying an `NCSP v3` compact verifiable sync package.
pub(crate) const NCSP_MAGIC: [u8; 4] = *b"NCSP";
/// `NCSP v3` verifiable stateful fast-sync container version (verified cutoff
/// state + zero-trust token holder hints + optional full replayable tail blocks).
pub(crate) const NCSP_VERSION_V3: u8 = 3;
/// Fixed header size on disk in bytes.
pub(crate) const NCSP_HEADER_SIZE: usize = 20;

/// Stream record tag for an `NCSP v3` cutoff plain-state frame.
pub(crate) const TAG_SECTION4_STATE_FRAME: u8 = 0x04;
/// Stream record tag for an `NCSP v3` cutoff anchor frame.
pub(crate) const TAG_SECTION5_ANCHOR_FRAME: u8 = 0x05;
/// Stream record tag for an `NCSP v3` untrusted cutoff token holder hint frame.
pub(crate) const TAG_SECTION6_TOKEN_HINTS_FRAME: u8 = 0x06;
/// Stream record tag for an `NCSP v3` full replayable tail blocks frame.
pub(crate) const TAG_SECTION7_TAIL_BLOCKS_FRAME: u8 = 0x07;
/// Stream record tag terminating the package stream cleanly.
pub(crate) const TAG_EOF: u8 = 0xFF;
/// Maximum records packed into one `NCSP v3` KV state frame.
pub(crate) const STATE_FRAME_RECORDS: usize = 65_536;
/// Section 6 hint standard tag: non-native NEP-17 fungible token.
pub(crate) const V3_HINT_STANDARD_NEP17: u8 = 17;
/// Section 6 hint standard tag: non-native NEP-11 indivisible NFT.
pub(crate) const V3_HINT_STANDARD_NEP11_INDIVISIBLE: u8 = 11;
/// Section 6 hint standard tag: non-native NEP-11 divisible NFT.
pub(crate) const V3_HINT_STANDARD_NEP11_DIVISIBLE: u8 = 12;
/// Maximum hint entries packed into one Section 6 frame.
pub(crate) const V3_HINTS_FRAME_RECORDS: usize = 32_768;
/// Maximum full blocks packed into one Section 7 tail frame before flushing.
pub(crate) const V3_TAIL_FRAME_BLOCKS: usize = 512;
/// Soft uncompressed byte cap for one Section 7 tail frame before flushing.
pub(crate) const V3_TAIL_FRAME_SOFT_BYTES: usize = 8 * 1024 * 1024;

/// Default Zstd compression level for manifest and frames.
pub(crate) const DEFAULT_ZSTD_LEVEL: i32 = 3;
/// Hard decode cap for manifest or any single compressed frame payload (64 MiB).
pub(crate) const MAX_FRAME_UNCOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
