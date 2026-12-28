use super::{Block, Header, Transaction};
use neo_cryptography::MerkleTree;
use neo_primitives::UInt256;
use neo_primitives::codec::serializable::helper::{
    get_var_size_serializable_slice, serialize_array,
};
use neo_primitives::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

/// Per-process random seed so offline-mined `UInt256` transaction hashes cannot
/// trigger O(N²) bucket-collision DoS on untrusted P2P `Block::deserialize`.
fn tx_hash_seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| {
        let state = RandomState::new();
        let mut hasher = state.build_hasher();
        hasher.write_u64(0x9E37_79B9_7F4A_7C15);
        hasher.finish()
    })
}

/// Fast seeded `u64`-word mixer for `UInt256` transaction hashes (which hash as
/// 32-byte slices), processing 8-byte chunks per step to eliminate per-byte and
/// SipHash-1-3 overhead during block transaction deduplication while resisting
/// collision DoS and preserving full 32-byte equality checks.
#[derive(Default)]
struct TxHashBuildHasher;

struct TxHashHasher(u64);

impl Hasher for TxHashHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 33;
        h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        h ^ (h >> 33)
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0 ^ i).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for chunk in chunks {
            h = (h ^ u64::from_ne_bytes(*chunk)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
        for &byte in remainder {
            h = (h ^ u64::from(byte)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
        self.0 = h;
    }
}

impl BuildHasher for TxHashBuildHasher {
    type Hasher = TxHashHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        TxHashHasher(tx_hash_seed())
    }
}

/// Wire transaction-count cap, distinct from runtime consensus limits.
pub const BLOCK_MAX_TX_WIRE_LIMIT: usize = u16::MAX as usize;

impl Serializable for Block {
    fn size(&self) -> usize {
        self.header.size() + get_var_size_serializable_slice(&self.transactions)
    }
    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        Serializable::serialize(&self.header, writer)?;
        if self.transactions.len() as u64 > BLOCK_MAX_TX_WIRE_LIMIT as u64 {
            return Err(IoError::invalid_data("Too many transactions"));
        }
        serialize_array(&self.transactions, writer)
    }
    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let header = <Header as Serializable>::deserialize(reader)?;
        // Count-only wire cap: there is deliberately no 2 MiB byte-size cap.
        let count = reader.read_var_int(BLOCK_MAX_TX_WIRE_LIMIT as u64)? as usize;
        let mut seen: HashSet<UInt256, TxHashBuildHasher> =
            HashSet::with_capacity_and_hasher(count.min(1024), TxHashBuildHasher);
        let mut hashes = Vec::with_capacity(count.min(512));
        let mut transactions = Vec::with_capacity(count.min(512));
        for _ in 0..count {
            let (tx, hash) = Transaction::deserialize_with_hash(reader)?;
            if !seen.insert(hash) {
                return Err(IoError::invalid_data(format!(
                    "Duplicate transactions on a block: {hash}"
                )));
            }
            hashes.push(hash);
            transactions.push(tx);
        }
        let computed_root = MerkleTree::compute_root(&hashes).unwrap_or_default();
        if computed_root != *header.merkle_root() {
            return Err(IoError::invalid_data(
                "The computed Merkle root does not match the expected value.",
            ));
        }
        Ok(Self {
            header,
            transactions,
        })
    }
}
