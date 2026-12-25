//! NCSP wire constants and size limits.

/// Magic bytes identifying an `NCSP v1` compact verifiable sync package.
pub(crate) const NCSP_MAGIC: [u8; 4] = *b"NCSP";
/// Current container format version.
pub(crate) const NCSP_VERSION: u8 = 1;
/// `NCSP v2` state-first container version.
pub(crate) const NCSP_VERSION_V2: u8 = 2;
/// `NCSP v3` verifiable stateful fast-sync container version (verified cutoff
/// state + zero-trust token holder hints + full replayable tail blocks).
pub(crate) const NCSP_VERSION_V3: u8 = 3;
/// Fixed header size on disk in bytes.
pub(crate) const NCSP_HEADER_SIZE: usize = 20;

/// Manifest flag: Section 2 ancient folded frames are present.
pub(crate) const FLAG_HAS_ANCIENT_SECTION: u8 = 1 << 0;
/// Manifest flag: Section 3 traceable residual frames are present.
pub(crate) const FLAG_HAS_TRACEABLE_SECTION: u8 = 1 << 1;
/// Manifest flag: Phase-2 zkVM empty-chain proof is embedded in manifest.
pub(crate) const FLAG_HAS_ZK_PROOF: u8 = 1 << 2;

/// Stream record tag for a Section 2 Zstd-compressed frame.
pub(crate) const TAG_SECTION2_FRAME: u8 = 0x02;
/// Stream record tag for a Section 3 hybrid columnar residual frame.
pub(crate) const TAG_SECTION3_FRAME: u8 = 0x03;
/// Stream record tag for an `NCSP v2` state frame.
pub(crate) const TAG_SECTION4_STATE_FRAME: u8 = 0x04;
/// Stream record tag for an `NCSP v2`/`v3` anchor frame.
pub(crate) const TAG_SECTION5_ANCHOR_FRAME: u8 = 0x05;
/// Stream record tag for an `NCSP v3` untrusted cutoff token holder hint frame.
pub(crate) const TAG_SECTION6_TOKEN_HINTS_FRAME: u8 = 0x06;
/// Stream record tag for an `NCSP v3` full replayable tail blocks frame.
pub(crate) const TAG_SECTION7_TAIL_BLOCKS_FRAME: u8 = 0x07;
/// Stream record tag terminating the package stream cleanly.
pub(crate) const TAG_EOF: u8 = 0xFF;
/// Maximum records packed into one `NCSP v2`/`v3` KV frame.
pub(crate) const V2_FRAME_RECORDS: usize = 65_536;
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

/// Section 2 ancient record tags.
pub(crate) const REC_EMPTY_SPAN: u8 = 0x00;
pub(crate) const REC_GENESIS_BLOCK: u8 = 0x01;
pub(crate) const REC_UNSIGNED_TX_BLOCK: u8 = 0x02;
pub(crate) const REC_EMPTY_SPAN_WITH_HASH: u8 = 0x03;

/// Default epoch `StateRoot` checkpoint interval (blocks).
pub(crate) const DEFAULT_EPOCH_INTERVAL: u32 = 50_000;
/// Default Zstd compression level for manifest and frames.
pub(crate) const DEFAULT_ZSTD_LEVEL: i32 = 3;
/// Maximum blocks packed into one Section 3 traceable residual frame.
pub(crate) const TRACEABLE_FRAME_BLOCKS: u32 = 65_536;
/// Maximum logical blocks covered by one Section 2 frame before flushing.
pub(crate) const ANCIENT_FRAME_MAX_LOGICAL_BLOCKS: u32 = 131_072;
/// Maximum uncompressed byte budget for one Section 2 frame before flushing.
pub(crate) const ANCIENT_FRAME_SOFT_BYTES: usize = 16 * 1024 * 1024;
/// Hard decode cap for manifest or any single compressed frame payload (64 MiB).
pub(crate) const MAX_FRAME_UNCOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
