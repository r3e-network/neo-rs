// Copyright (c) 2024 R3E Network
// Licensed under the MIT License. See LICENSE file for details.

//! Pure Neo N3 contract redeem-script, witness verification, genesis block,
//! and fungible account balance helpers.
//!
//! Lives in `neo-protocol` so lightweight consumers (`neo-light-client`,
//! `neo-web`, core `neo-wallets`) never pull in `neo-execution`, `neo-storage`,
//! `neo-vm`, `blst`, `rayon`, or `zstd-sys`. `neo-execution` re-exports and
//! delegates directly to this single source of truth.

use crate::ProtocolSettings;
use crate::payloads::{Block, Header, Witness};
use neo_cryptography::{Crypto, ECCurve, ECPoint, Secp256r1Crypto, Sha256Hasher};
use neo_primitives::codec::MemoryReader;
use neo_primitives::consensus::required_signatures;
use neo_primitives::constants::GENESIS_TIMESTAMP_MS;
use neo_primitives::{ContractParameterType, UInt160, UInt256};
use num_bigint::BigInt;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

/// NeoVM `PUSHINT8` opcode byte.
pub const OP_PUSHINT8: u8 = 0x00;
/// NeoVM `PUSHINT16` opcode byte.
pub const OP_PUSHINT16: u8 = 0x01;
/// NeoVM `PUSHINT32` opcode byte.
pub const OP_PUSHINT32: u8 = 0x02;
/// NeoVM `PUSHINT64` opcode byte.
pub const OP_PUSHINT64: u8 = 0x03;
/// NeoVM `PUSHDATA1` opcode byte.
pub const OP_PUSHDATA1: u8 = 0x0C;
/// NeoVM `PUSHDATA2` opcode byte.
pub const OP_PUSHDATA2: u8 = 0x0D;
/// NeoVM `PUSHDATA4` opcode byte.
pub const OP_PUSHDATA4: u8 = 0x0E;
/// NeoVM `PUSHM1` opcode byte.
pub const OP_PUSHM1: u8 = 0x0F;
/// NeoVM `PUSH0` opcode byte.
pub const OP_PUSH0: u8 = 0x10;
/// NeoVM `PUSH1` opcode byte.
pub const OP_PUSH1: u8 = 0x11;
/// NeoVM `PUSH16` opcode byte.
pub const OP_PUSH16: u8 = 0x20;
/// NeoVM `SYSCALL` opcode byte.
pub const OP_SYSCALL: u8 = 0x41;

/// Maximum number of public keys allowed in a multi-sig contract (C# neo v3.10.2).
pub const MAX_PUBLIC_KEYS_PER_MULTISIG: usize = 1024;

/// Storage key prefix for fungible-token account records (C# `FungibleToken.Prefix_Account`).
pub const PREFIX_ACCOUNT: u8 = 20;

/// The fixed consensus nonce of the Neo N3 genesis block (C# `GenesisBlock.Nonce`).
const GENESIS_NONCE: u64 = 2_083_236_893;

const NEOVM_ITEM_INTEGER: u8 = 0x21;
const NEOVM_ITEM_BYTESTRING: u8 = 0x28;
const NEOVM_ITEM_STRUCT: u8 = 0x41;
const MAX_INTEGER_SIZE: usize = 32;

/// Parsed multi-signature contract parameters including raw push opcodes
/// (C# `Helper.MultiSigContractParameters`, v3.11.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultiSigContractParameters {
    /// The number of required signatures (`m`).
    pub m: i32,
    /// The number of public keys in the contract (`n`).
    pub n: i32,
    /// The push opcode that encodes `m`.
    pub m_opcode: u8,
    /// The push opcode that encodes `n`.
    pub n_opcode: u8,
}

/// Returns the 4-byte interop hash of `System.Crypto.CheckSig`.
#[inline]
#[must_use]
pub const fn check_sig_hash() -> [u8; 4] {
    [0x56, 0xe7, 0xb3, 0x27]
}

/// Returns the 4-byte interop hash of `System.Crypto.CheckMultisig`.
#[inline]
#[must_use]
pub const fn check_multisig_hash() -> [u8; 4] {
    [0x9e, 0xd0, 0xdc, 0x3a]
}

/// Returns the 4-byte interop hash of `System.Contract.Call`.
#[inline]
#[must_use]
pub const fn contract_call_hash() -> [u8; 4] {
    [0x62, 0x7d, 0x5b, 0x52]
}

const WITNESS_CACHE_SHARDS: usize = 64;
const WITNESS_CACHE_PER_SHARD: usize = 1024;

/// Fast non-cryptographic hasher for keys that are already SHA-256 digests.
#[derive(Default)]
struct WitnessDigestHasher(u64);

impl std::hash::Hasher for WitnessDigestHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            self.0 = u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"));
        } else {
            let mut buf = [0u8; 8];
            buf[..bytes.len()].copy_from_slice(bytes);
            self.0 = u64::from_le_bytes(buf);
        }
    }
}

#[derive(Default)]
struct WitnessDigestBuildHasher;

impl std::hash::BuildHasher for WitnessDigestBuildHasher {
    type Hasher = WitnessDigestHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        WitnessDigestHasher(0)
    }
}

struct WitnessCacheShard {
    set: std::collections::HashSet<[u8; 32], WitnessDigestBuildHasher>,
    ring: std::collections::VecDeque<[u8; 32]>,
}

impl WitnessCacheShard {
    fn new() -> Self {
        Self {
            set: std::collections::HashSet::with_hasher(WitnessDigestBuildHasher),
            ring: std::collections::VecDeque::new(),
        }
    }

    fn contains(&self, key: &[u8; 32]) -> bool {
        self.set.contains(key)
    }

    fn insert(&mut self, key: [u8; 32]) {
        if !self.set.insert(key) {
            return;
        }
        self.ring.push_back(key);
        if self.ring.len() > WITNESS_CACHE_PER_SHARD
            && let Some(evicted) = self.ring.pop_front()
        {
            self.set.remove(&evicted);
        }
    }
}

struct VerifiedWitnessCache {
    shards: [parking_lot::Mutex<WitnessCacheShard>; WITNESS_CACHE_SHARDS],
}

impl VerifiedWitnessCache {
    fn global() -> &'static Self {
        static CACHE: OnceLock<VerifiedWitnessCache> = OnceLock::new();
        CACHE.get_or_init(|| Self {
            shards: std::array::from_fn(|_| parking_lot::Mutex::new(WitnessCacheShard::new())),
        })
    }

    #[inline]
    fn contains(&self, key: &[u8; 32]) -> bool {
        let shard = usize::from(key[0]) & (WITNESS_CACHE_SHARDS - 1);
        self.shards[shard].lock().contains(key)
    }

    #[inline]
    fn insert(&self, key: [u8; 32]) {
        let shard = usize::from(key[0]) & (WITNESS_CACHE_SHARDS - 1);
        self.shards[shard].lock().insert(key);
    }
}

fn single_sig_cache_key(
    hash_data: &[u8],
    account: &UInt160,
    signature: &[u8; 64],
    public_key: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"neo-wit-single-v1:");
    hasher.update((hash_data.len() as u64).to_le_bytes());
    hasher.update(hash_data);
    hasher.update(account.as_byte_slice());
    hasher.update(signature);
    hasher.update((public_key.len() as u64).to_le_bytes());
    hasher.update(public_key);
    hasher.finalize()
}

fn multi_sig_cache_key(
    message: &[u8],
    account: &UInt160,
    required_signatures: usize,
    public_keys: &[Vec<u8>],
    signatures: &[Vec<u8>],
) -> [u8; 32] {
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"neo-wit-multi-v1:");
    hasher.update((message.len() as u64).to_le_bytes());
    hasher.update(message);
    hasher.update(account.as_byte_slice());
    hasher.update((required_signatures as u64).to_le_bytes());
    hasher.update((public_keys.len() as u64).to_le_bytes());
    for pk in public_keys {
        hasher.update((pk.len() as u64).to_le_bytes());
        hasher.update(pk);
    }
    hasher.update((signatures.len() as u64).to_le_bytes());
    for sig in signatures {
        hasher.update((sig.len() as u64).to_le_bytes());
        hasher.update(sig);
    }
    hasher.finalize()
}

/// Encodes a signed `i64` as NeoVM push-integer bytecode matching
/// `ScriptBuilder::emit_push_int`.
#[inline]
pub fn feed_push_int(value: i64, mut emit: impl FnMut(&[u8])) {
    if value == -1 {
        emit(&[OP_PUSHM1]);
        return;
    }
    if (0..=16).contains(&value) {
        emit(&[OP_PUSH0 + (value as u8)]);
        return;
    }
    if let Ok(v) = i8::try_from(value) {
        emit(&[OP_PUSHINT8, v as u8]);
    } else if let Ok(v) = i16::try_from(value) {
        let b = v.to_le_bytes();
        emit(&[OP_PUSHINT16, b[0], b[1]]);
    } else if let Ok(v) = i32::try_from(value) {
        let b = v.to_le_bytes();
        emit(&[OP_PUSHINT32, b[0], b[1], b[2], b[3]]);
    } else {
        let b = value.to_le_bytes();
        emit(&[OP_PUSHINT64, b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    }
}

/// Returns `true` when `script` is a canonical single-signature contract.
#[must_use]
pub fn is_signature_contract(script: &[u8]) -> bool {
    script.len() == 40
        && script[0] == OP_PUSHDATA1
        && script[1] == 33
        && script[35] == OP_SYSCALL
        && script[36..40] == check_sig_hash()
}

/// Creates a canonical single-signature redeem script for `public_key`.
#[must_use]
pub fn signature_redeem_script(public_key: &[u8]) -> Vec<u8> {
    let mut script = Vec::with_capacity(2 + public_key.len() + 5);
    script.push(OP_PUSHDATA1);
    script.push(public_key.len() as u8);
    script.extend_from_slice(public_key);
    script.push(OP_SYSCALL);
    script.extend_from_slice(&check_sig_hash());
    script
}

/// Encodes `data` as a NeoVM `PUSHDATA1`/`PUSHDATA2`/`PUSHDATA4` push script,
/// matching `ScriptBuilder::emit_push`.
#[must_use]
pub fn push_data_script(data: &[u8]) -> Vec<u8> {
    let len = data.len();
    if len <= 0xFF {
        let mut script = Vec::with_capacity(2 + len);
        script.push(OP_PUSHDATA1);
        script.push(len as u8);
        script.extend_from_slice(data);
        script
    } else if len <= 0xFFFF {
        let mut script = Vec::with_capacity(3 + len);
        script.push(OP_PUSHDATA2);
        script.extend_from_slice(&(len as u16).to_le_bytes());
        script.extend_from_slice(data);
        script
    } else {
        let mut script = Vec::with_capacity(5 + len);
        script.push(OP_PUSHDATA4);
        script.extend_from_slice(&(len as u32).to_le_bytes());
        script.extend_from_slice(data);
        script
    }
}

/// Extracts the 64-byte signature slice from a canonical single-signature
/// invocation script (`PUSHDATA1 0x40 <64-byte sig>`).
#[inline]
#[must_use]
pub fn parse_single_signature_invocation(invocation: &[u8]) -> Option<&[u8]> {
    if invocation.len() == 66 && invocation[0] == OP_PUSHDATA1 && invocation[1] == 64 {
        Some(&invocation[2..66])
    } else {
        None
    }
}

/// Reads the `m`/`n` push value of a multi-sig script at `offset`.
///
/// Matches Neo `v3.11.6` (`Helper.IsMultiSigContract`, PR #4867): `PUSHINT8`
/// and `PUSHINT16` operands are decoded as signed little-endian integers, so
/// non-positive (`<= 0`) values are rejected.
#[must_use]
pub fn read_multisig_push(script: &[u8], offset: usize) -> Option<(usize, usize)> {
    match script.get(offset).copied()? {
        OP_PUSHINT8 => {
            let value = *script.get(offset + 1)? as i8;
            (value > 0).then_some((value as usize, offset + 2))
        }
        OP_PUSHINT16 => {
            let lo = *script.get(offset + 1)?;
            let hi = *script.get(offset + 2)?;
            let value = i16::from_le_bytes([lo, hi]);
            (value > 0).then_some((value as usize, offset + 3))
        }
        b if (OP_PUSH1..=OP_PUSH16).contains(&b) => Some(((b - OP_PUSH0) as usize, offset + 1)),
        _ => None,
    }
}

/// Returns `true` when `script` is a canonical multi-sig contract.
#[must_use]
pub fn is_multi_sig_contract(script: &[u8]) -> bool {
    parse_multi_sig_contract_full(script).is_some()
}

/// Parses a canonical multi-signature contract script, returning `(m, public_keys)`.
#[must_use]
pub fn parse_multi_sig_contract(script: &[u8]) -> Option<(usize, Vec<Vec<u8>>)> {
    parse_multi_sig_contract_full(script).map(|(p, keys)| (p.m as usize, keys))
}

/// Parses a canonical multi-signature contract script, returning the captured
/// parameters and ordered public keys.
#[must_use]
pub fn parse_multi_sig_contract_full(
    script: &[u8],
) -> Option<(MultiSigContractParameters, Vec<Vec<u8>>)> {
    let max_keys = MAX_PUBLIC_KEYS_PER_MULTISIG;
    if script.len() < 42 {
        return None;
    }

    let (m, mut offset) = read_multisig_push(script, 0)?;
    if !(1..=max_keys).contains(&m) {
        return None;
    }
    let m_opcode = script[0];

    let mut public_keys = Vec::new();
    let mut n = 0usize;
    while offset < script.len() && script[offset] == OP_PUSHDATA1 {
        if n >= max_keys || script.len() <= offset + 35 || script[offset + 1] != 33 {
            return None;
        }
        let key = &script[offset + 2..offset + 35];
        Secp256r1Crypto::decompress_uncompressed(key).ok()?;
        public_keys.push(key.to_vec());
        offset += 35;
        n += 1;
    }

    if n < m || n > max_keys {
        return None;
    }

    let n_opcode = *script.get(offset)?;
    let (pushed_n, offset_after_n) = read_multisig_push(script, offset)?;
    if pushed_n != n {
        return None;
    }
    offset = offset_after_n;

    if script.len() != offset + 5
        || script[offset] != OP_SYSCALL
        || script[offset + 1..offset + 5] != check_multisig_hash()
    {
        return None;
    }

    Some((
        MultiSigContractParameters {
            m: m as i32,
            n: n as i32,
            m_opcode,
            n_opcode,
        },
        public_keys,
    ))
}

const MULTISIG_SCRIPT_CACHE_CAPACITY: usize = 64;

fn empty_uncompressed_keys() -> std::sync::Arc<[[u8; 65]]> {
    static EMPTY: OnceLock<std::sync::Arc<[[u8; 65]]>> = OnceLock::new();
    std::sync::Arc::clone(EMPTY.get_or_init(|| std::sync::Arc::from([])))
}

struct CachedMultiSigEntry {
    script_hash: UInt160,
    parameters: MultiSigContractParameters,
    uncompressed_keys: Arc<[[u8; 65]]>,
}

struct MultiSigCacheInner {
    entries: HashMap<Arc<[u8]>, CachedMultiSigEntry>,
    order: VecDeque<Arc<[u8]>>,
}

struct MultiSigScriptCache {
    inner: parking_lot::RwLock<MultiSigCacheInner>,
}

impl MultiSigScriptCache {
    fn global() -> &'static Self {
        static CACHE: OnceLock<MultiSigScriptCache> = OnceLock::new();
        CACHE.get_or_init(Self::new)
    }

    fn new() -> Self {
        Self {
            inner: parking_lot::RwLock::new(MultiSigCacheInner {
                entries: HashMap::with_capacity(MULTISIG_SCRIPT_CACHE_CAPACITY),
                order: VecDeque::with_capacity(MULTISIG_SCRIPT_CACHE_CAPACITY),
            }),
        }
    }

    fn get(&self, script: &[u8]) -> Option<(MultiSigContractParameters, UInt160, Arc<[[u8; 65]]>)> {
        let inner = self.inner.read();
        inner.entries.get(script).map(|entry| {
            (
                entry.parameters,
                entry.script_hash,
                Arc::clone(&entry.uncompressed_keys),
            )
        })
    }

    fn get_params(&self, script: &[u8]) -> Option<(MultiSigContractParameters, UInt160)> {
        let inner = self.inner.read();
        inner
            .entries
            .get(script)
            .map(|entry| (entry.parameters, entry.script_hash))
    }

    fn insert(
        &self,
        script: &[u8],
        script_hash: UInt160,
        parameters: MultiSigContractParameters,
        uncompressed_keys: &Arc<[[u8; 65]]>,
    ) {
        let mut inner = self.inner.write();
        if inner.entries.contains_key(script) {
            return;
        }
        if inner.order.len() >= MULTISIG_SCRIPT_CACHE_CAPACITY
            && let Some(evicted) = inner.order.pop_front()
        {
            inner.entries.remove(evicted.as_ref());
        }
        let key: Arc<[u8]> = Arc::from(script);
        inner.order.push_back(Arc::clone(&key));
        inner.entries.insert(
            key,
            CachedMultiSigEntry {
                script_hash,
                parameters,
                uncompressed_keys: Arc::clone(uncompressed_keys),
            },
        );
    }
}

/// Zero-allocation multi-signature contract parser returning validated
/// 65-byte uncompressed secp256r1 keys (or an empty shared slice when
/// `collect_uncompressed` is `false`).
///
/// Validates the exact same grammar and curve membership as
/// [`parse_multi_sig_contract_full`] while avoiding per-key `Vec<u8>`
/// allocations, `ECPoint` zeroization, and per-hit vector clones.
#[must_use]
pub fn parse_multi_sig_contract_uncompressed(
    script: &[u8],
    collect_uncompressed: bool,
) -> Option<(MultiSigContractParameters, std::sync::Arc<[[u8; 65]]>)> {
    parse_multi_sig_contract_uncompressed_with_hash(script, collect_uncompressed)
        .map(|(params, _, keys)| (params, keys))
}

/// Zero-allocation multi-signature contract parser returning `(parameters, script_hash, keys)`.
///
/// On cache hits this also avoids recomputing `HASH160(script)`.
#[must_use]
pub fn parse_multi_sig_contract_uncompressed_with_hash(
    script: &[u8],
    collect_uncompressed: bool,
) -> Option<(
    MultiSigContractParameters,
    UInt160,
    std::sync::Arc<[[u8; 65]]>,
)> {
    let max_keys = MAX_PUBLIC_KEYS_PER_MULTISIG;
    if script.len() < 42 {
        return None;
    }

    // Validator/committee multisig scripts repeat across millions of headers and
    // transactions; skip secp256r1 curve decompression and HASH160 on exact matches.
    let cache = MultiSigScriptCache::global();
    if script.len() <= 2048 {
        if collect_uncompressed {
            if let Some(hit) = cache.get(script) {
                return Some(hit);
            }
        } else if let Some((params, hash)) = cache.get_params(script) {
            return Some((params, hash, empty_uncompressed_keys()));
        }
    }

    let (m, mut offset) = read_multisig_push(script, 0)?;
    if !(1..=max_keys).contains(&m) {
        return None;
    }
    let m_opcode = script[0];

    let should_cache = script.len() <= 2048;
    let mut uncompressed_keys = if collect_uncompressed || should_cache {
        Vec::with_capacity(m)
    } else {
        Vec::new()
    };
    let mut n = 0usize;
    while offset < script.len() && script[offset] == OP_PUSHDATA1 {
        if n >= max_keys || script.len() <= offset + 35 || script[offset + 1] != 33 {
            return None;
        }
        let key = &script[offset + 2..offset + 35];
        let uncompressed = Secp256r1Crypto::decompress_uncompressed(key).ok()?;
        if collect_uncompressed || should_cache {
            uncompressed_keys.push(uncompressed);
        }
        offset += 35;
        n += 1;
    }

    if n < m || n > max_keys {
        return None;
    }

    let n_opcode = *script.get(offset)?;
    let (pushed_n, offset_after_n) = read_multisig_push(script, offset)?;
    if pushed_n != n {
        return None;
    }
    offset = offset_after_n;

    if script.len() != offset + 5
        || script[offset] != OP_SYSCALL
        || script[offset + 1..offset + 5] != check_multisig_hash()
    {
        return None;
    }

    let params = MultiSigContractParameters {
        m: m as i32,
        n: n as i32,
        m_opcode,
        n_opcode,
    };
    let script_hash = UInt160::from_script(script);
    let shared_keys: std::sync::Arc<[[u8; 65]]> = if uncompressed_keys.is_empty() {
        empty_uncompressed_keys()
    } else {
        std::sync::Arc::from(uncompressed_keys)
    };
    if should_cache {
        cache.insert(script, script_hash, params, &shared_keys);
    }
    let out_keys = if collect_uncompressed {
        shared_keys
    } else {
        empty_uncompressed_keys()
    };

    Some((params, script_hash, out_keys))
}

/// Validates a multi-signature invocation script without heap allocation.
///
/// Returns `true` iff `invocation` consists of exactly `required_signatures`
/// consecutive `PUSHDATA1(64)` signature pushes. Each 64-byte signature
/// slice starts at `i * 66 + 2`.
#[inline]
#[must_use]
pub fn is_valid_multi_sig_invocation(invocation: &[u8], required_signatures: usize) -> bool {
    let Some(expected_len) = required_signatures.checked_mul(66) else {
        return false;
    };
    if required_signatures == 0 || invocation.len() != expected_len {
        return false;
    }
    for chunk in invocation.as_chunks::<66>().0 {
        if chunk[0] != OP_PUSHDATA1 || chunk[1] != 64 {
            return false;
        }
    }
    true
}

/// Builds a canonical multi-sig redeem script from raw 33-byte compressed
/// secp256r1 public keys, sorted by `ECPoint::cmp`.
pub fn try_multi_sig_redeem_script_bytes(
    m: usize,
    public_keys: &[Vec<u8>],
) -> Result<Vec<u8>, String> {
    let mut points = Vec::with_capacity(public_keys.len());
    for key in public_keys {
        if key.len() != 33 {
            return Err(
                "Invalid public key: expected 33-byte compressed secp256r1 key".to_string(),
            );
        }
        let point = ECPoint::decode_compressed_with_curve(ECCurve::Secp256r1, key)
            .map_err(|e| format!("Invalid public key: {e}"))?;
        points.push(point);
    }
    try_create_multi_sig_redeem_script(m, &points)
}

/// Parses a multi-signature invocation script pushing exactly
/// `required_signatures` 64-byte signatures via `PUSHDATA1`.
#[must_use]
pub fn parse_multi_sig_invocation(
    invocation: &[u8],
    required_signatures: usize,
) -> Option<Vec<Vec<u8>>> {
    if required_signatures == 0 || invocation.len() != required_signatures.saturating_mul(66) {
        return None;
    }
    let mut signatures = Vec::with_capacity(required_signatures);
    let mut offset = 0usize;
    while offset < invocation.len() {
        if invocation[offset] != OP_PUSHDATA1 {
            return None;
        }
        offset += 1;
        let len = *invocation.get(offset)? as usize;
        offset += 1;
        if len != 64 || offset + len > invocation.len() {
            return None;
        }
        signatures.push(invocation[offset..offset + len].to_vec());
        offset += len;
    }
    (signatures.len() == required_signatures).then_some(signatures)
}

/// Builds a canonical multi-sig redeem script sorted by `ECPoint::cmp`.
pub fn try_create_multi_sig_redeem_script(
    m: usize,
    public_keys: &[ECPoint],
) -> Result<Vec<u8>, String> {
    let n = public_keys.len();
    if n == 0 {
        return Err("No public keys provided for multi-sig contract".to_string());
    }
    if n > MAX_PUBLIC_KEYS_PER_MULTISIG {
        return Err(format!(
            "Too many public keys: {n} (max {MAX_PUBLIC_KEYS_PER_MULTISIG})"
        ));
    }
    if !(1..=n).contains(&m) {
        return Err(format!("Invalid multi-sig parameters: m={m}, n={n}"));
    }

    let mut script = Vec::with_capacity(1 + n * 35 + 6);
    feed_push_int(m as i64, |b| script.extend_from_slice(b));

    let mut sorted_keys = public_keys.to_vec();
    sorted_keys.sort();
    for key in &sorted_keys {
        let encoded = key.encode_point(true).unwrap_or_else(|_| key.to_bytes());
        script.push(OP_PUSHDATA1);
        script.push(encoded.len() as u8);
        script.extend_from_slice(&encoded);
    }

    feed_push_int(n as i64, |b| script.extend_from_slice(b));
    script.push(OP_SYSCALL);
    script.extend_from_slice(&check_multisig_hash());
    Ok(script)
}

fn stream_multi_sig_script_hash(
    m: usize,
    public_keys: &[Vec<u8>],
    sort_keys: bool,
) -> Result<UInt160, String> {
    let n = public_keys.len();
    if n == 0 {
        return Err("No public keys provided for multi-sig contract".to_string());
    }
    if n > MAX_PUBLIC_KEYS_PER_MULTISIG {
        return Err(format!(
            "Too many public keys: {n} (max {MAX_PUBLIC_KEYS_PER_MULTISIG})"
        ));
    }
    if !(1..=n).contains(&m) {
        return Err(format!("Invalid multi-sig parameters: m={m}, n={n}"));
    }

    let mut hasher = Sha256Hasher::new();
    feed_push_int(m as i64, |b| hasher.update(b));

    if sort_keys {
        const MAX_STACK_KEYS: usize = 21;
        if n <= MAX_STACK_KEYS {
            let mut sorted: [Option<(ECPoint, &[u8])>; MAX_STACK_KEYS] =
                [const { None }; MAX_STACK_KEYS];
            for (slot, key) in sorted.iter_mut().zip(public_keys.iter()) {
                if key.len() != 33 {
                    return Err(
                        "Invalid public key: expected 33-byte compressed secp256r1 key".to_string(),
                    );
                }
                let point = ECPoint::decode_compressed_with_curve(ECCurve::Secp256r1, key)
                    .map_err(|e| format!("Invalid public key: {e}"))?;
                *slot = Some((point, key.as_slice()));
            }
            let slice = &mut sorted[..n];
            slice.sort_by(|a, b| a.as_ref().unwrap().0.cmp(&b.as_ref().unwrap().0));
            for entry in slice {
                let (_, key_bytes) = entry.as_ref().unwrap();
                hasher.update([OP_PUSHDATA1, 33]);
                hasher.update(key_bytes);
            }
        } else {
            let mut sorted = Vec::with_capacity(n);
            for key in public_keys {
                if key.len() != 33 {
                    return Err(
                        "Invalid public key: expected 33-byte compressed secp256r1 key".to_string(),
                    );
                }
                let point = ECPoint::decode_compressed_with_curve(ECCurve::Secp256r1, key)
                    .map_err(|e| format!("Invalid public key: {e}"))?;
                sorted.push((point, key.as_slice()));
            }
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, key_bytes) in sorted {
                hasher.update([OP_PUSHDATA1, 33]);
                hasher.update(key_bytes);
            }
        }
    } else {
        for key in public_keys {
            if key.len() != 33 {
                return Err(
                    "Invalid public key: expected 33-byte compressed secp256r1 key".to_string(),
                );
            }
            let _ = ECPoint::decode_compressed_with_curve(ECCurve::Secp256r1, key)
                .map_err(|e| format!("Invalid public key: {e}"))?;
            hasher.update([OP_PUSHDATA1, 33]);
            hasher.update(key.as_slice());
        }
    }

    feed_push_int(n as i64, |b| hasher.update(b));
    let syscall_hash = check_multisig_hash();
    hasher.update([
        OP_SYSCALL,
        syscall_hash[0],
        syscall_hash[1],
        syscall_hash[2],
        syscall_hash[3],
    ]);
    let sha = hasher.finalize();
    let hash160 = Crypto::ripemd160(&sha);
    Ok(UInt160::from_bytes(&hash160).unwrap_or_default())
}

/// Computes the `HASH160` script hash of a canonical multi-sig redeem script
/// directly via streaming SHA-256 without materializing the script buffer.
pub fn try_multi_sig_script_hash(m: usize, public_keys: &[Vec<u8>]) -> Result<UInt160, String> {
    stream_multi_sig_script_hash(m, public_keys, true)
}

/// Computes the `HASH160` script hash of a multi-sig redeem script preserving
/// the caller-supplied `public_keys` order.
fn try_multi_sig_script_hash_exact_order(
    m: usize,
    public_keys: &[Vec<u8>],
) -> Result<UInt160, String> {
    stream_multi_sig_script_hash(m, public_keys, false)
}

/// Verifies a single-signature witness against `hash_data` and `account`.
pub fn verify_witness_signature(
    witness: &Witness,
    hash_data: &[u8],
    account: &UInt160,
) -> Result<bool, String> {
    if !is_signature_contract(witness.verification_script()) {
        return Err("Unsupported verification script format".to_string());
    }
    let public_key = &witness.verification_script()[2..35];
    if public_key[0] != 0x02 && public_key[0] != 0x03 {
        return Err("Invalid compressed public key format".to_string());
    }
    let signature = parse_single_signature_invocation(witness.invocation_script())
        .ok_or_else(|| "Invalid invocation script format".to_string())?;
    if UInt160::from_script(witness.verification_script()) != *account {
        return Ok(false);
    }
    let signature_bytes: [u8; 64] = signature
        .try_into()
        .map_err(|_| "Invalid signature length".to_string())?;
    let cache_key = single_sig_cache_key(hash_data, account, &signature_bytes, public_key);
    let cache = VerifiedWitnessCache::global();
    if cache.contains(&cache_key) {
        return Ok(true);
    }
    let valid = Secp256r1Crypto::verify(hash_data, &signature_bytes, public_key)
        .map_err(|e| format!("ECDSA verification failed: {e}"))?;
    if valid {
        cache.insert(cache_key);
    }
    Ok(valid)
}

/// Verifies `signatures` monotonically against `public_keys` in their exact
/// script order without re-deriving `account`. Callers must separately verify
/// that the verification script hashes to `account`.
pub fn verify_multi_sig_signatures(
    message: &[u8],
    account: &UInt160,
    required_signatures: usize,
    public_keys: &[Vec<u8>],
    signatures: &[Vec<u8>],
) -> Result<bool, String> {
    if required_signatures == 0
        || public_keys.is_empty()
        || public_keys.len() > MAX_PUBLIC_KEYS_PER_MULTISIG
        || required_signatures > public_keys.len()
        || signatures.len() != required_signatures
    {
        return Ok(false);
    }
    for key in public_keys {
        if key.len() != 33 {
            return Ok(false);
        }
        if ECPoint::decode_compressed_with_curve(ECCurve::Secp256r1, key).is_err() {
            return Ok(false);
        }
    }
    let cache_key = multi_sig_cache_key(
        message,
        account,
        required_signatures,
        public_keys,
        signatures,
    );
    let cache = VerifiedWitnessCache::global();
    if cache.contains(&cache_key) {
        return Ok(true);
    }

    let total_keys = public_keys.len();
    let mut sig_index = 0usize;
    let mut key_index = 0usize;

    while sig_index < required_signatures && key_index < total_keys {
        let signature = &signatures[sig_index];
        if signature.len() != 64 {
            return Ok(false);
        }
        let signature_bytes: [u8; 64] = signature
            .as_slice()
            .try_into()
            .map_err(|_| "Invalid signature length".to_string())?;
        let verified = Secp256r1Crypto::verify(message, &signature_bytes, &public_keys[key_index])
            .map_err(|e| format!("ECDSA verification failed: {e}"))?;
        if verified {
            sig_index += 1;
        }
        key_index += 1;
        if required_signatures - sig_index > total_keys - key_index {
            return Ok(false);
        }
    }

    let valid = sig_index == required_signatures;
    if valid {
        cache.insert(cache_key);
    }
    Ok(valid)
}

/// Verifies a multi-signature witness against `message` and `account` in the
/// exact order of `public_keys`.
pub fn verify_witness_multi_signature(
    message: &[u8],
    account: &UInt160,
    required_signatures: usize,
    public_keys: &[Vec<u8>],
    signatures: &[Vec<u8>],
) -> Result<bool, String> {
    if required_signatures == 0
        || public_keys.is_empty()
        || required_signatures > public_keys.len()
        || signatures.len() != required_signatures
    {
        return Ok(false);
    }
    let Ok(expected_account) =
        try_multi_sig_script_hash_exact_order(required_signatures, public_keys)
    else {
        return Ok(false);
    };
    if expected_account != *account {
        return Ok(false);
    }
    verify_multi_sig_signatures(
        message,
        account,
        required_signatures,
        public_keys,
        signatures,
    )
}

/// Computes a domain-separated cache key for a standard single- or multi-sig
/// transaction witness verification outcome.
#[must_use]
pub fn standard_witness_cache_key(
    sign_data: &[u8],
    account: &UInt160,
    invocation_script: &[u8],
    verification_script: &[u8],
) -> [u8; 32] {
    const DOMAIN: &[u8] = b"neo-tx-witness-v1";
    let total_len = DOMAIN.len()
        + 8
        + sign_data.len()
        + 20
        + 8
        + invocation_script.len()
        + 8
        + verification_script.len();
    if total_len <= 256 {
        let mut buf = [0u8; 256];
        let mut pos = 0usize;
        buf[pos..pos + DOMAIN.len()].copy_from_slice(DOMAIN);
        pos += DOMAIN.len();
        buf[pos..pos + 8].copy_from_slice(&(sign_data.len() as u64).to_le_bytes());
        pos += 8;
        buf[pos..pos + sign_data.len()].copy_from_slice(sign_data);
        pos += sign_data.len();
        buf[pos..pos + 20].copy_from_slice(account.as_byte_slice());
        pos += 20;
        buf[pos..pos + 8].copy_from_slice(&(invocation_script.len() as u64).to_le_bytes());
        pos += 8;
        buf[pos..pos + invocation_script.len()].copy_from_slice(invocation_script);
        pos += invocation_script.len();
        buf[pos..pos + 8].copy_from_slice(&(verification_script.len() as u64).to_le_bytes());
        pos += 8;
        buf[pos..pos + verification_script.len()].copy_from_slice(verification_script);
        pos += verification_script.len();
        return neo_cryptography::Crypto::sha256(&buf[..pos]);
    }
    let mut hasher = Sha256Hasher::new();
    hasher.update(DOMAIN);
    hasher.update((sign_data.len() as u64).to_le_bytes());
    hasher.update(sign_data);
    hasher.update(account.as_byte_slice());
    hasher.update((invocation_script.len() as u64).to_le_bytes());
    hasher.update(invocation_script);
    hasher.update((verification_script.len() as u64).to_le_bytes());
    hasher.update(verification_script);
    hasher.finalize()
}

/// Returns `true` if `key` was previously verified and retained in the bounded
/// global witness verification cache.
#[must_use]
pub fn is_verified_witness_cached(key: &[u8; 32]) -> bool {
    VerifiedWitnessCache::global().contains(key)
}

/// Records a cryptographically verified witness key in the bounded global cache.
pub fn record_verified_witness(key: [u8; 32]) {
    VerifiedWitnessCache::global().insert(key);
}

/// Represents a contract verification script and parameter list (matches C# `Contract`).
#[derive(Clone, Debug)]
pub struct Contract {
    /// The script of the contract.
    pub script: Vec<u8>,
    /// The parameters of the contract.
    pub parameter_list: Vec<ContractParameterType>,
    /// Cached script hash.
    script_hash_cache: OnceLock<UInt160>,
}

impl Contract {
    /// Creates a new contract instance.
    #[must_use]
    pub fn create(parameter_list: Vec<ContractParameterType>, redeem_script: Vec<u8>) -> Self {
        Self {
            script: redeem_script,
            parameter_list,
            script_hash_cache: OnceLock::new(),
        }
    }

    /// Constructs a special contract with empty script and pre-populated hash.
    #[must_use]
    pub fn create_with_hash(
        script_hash: UInt160,
        parameter_list: Vec<ContractParameterType>,
    ) -> Self {
        let contract = Self {
            script: Vec::new(),
            parameter_list,
            script_hash_cache: OnceLock::new(),
        };
        let _ = contract.script_hash_cache.set(script_hash);
        contract
    }

    /// Returns the script hash of this contract.
    pub fn script_hash(&self) -> UInt160 {
        *self
            .script_hash_cache
            .get_or_init(|| UInt160::from(Crypto::hash160(&self.script)))
    }

    /// Creates a multi-sig contract (panics on invalid parameters).
    pub fn create_multi_sig_contract(m: usize, public_keys: &[ECPoint]) -> Self {
        let script = Self::create_multi_sig_redeem_script(m, public_keys);
        Self::create(vec![ContractParameterType::Signature; m], script)
    }

    /// Creates a multi-sig contract, returning an error on invalid parameters.
    pub fn try_create_multi_sig_contract(
        m: usize,
        public_keys: &[ECPoint],
    ) -> Result<Self, String> {
        let script = Self::try_create_multi_sig_redeem_script(m, public_keys)?;
        Ok(Self::create(
            vec![ContractParameterType::Signature; m],
            script,
        ))
    }

    /// Creates the redeem script of a multi-sig contract.
    pub fn try_create_multi_sig_redeem_script(
        m: usize,
        public_keys: &[ECPoint],
    ) -> Result<Vec<u8>, String> {
        try_create_multi_sig_redeem_script(m, public_keys)
    }

    /// Creates the redeem script of a multi-sig contract (panics on invalid input).
    #[inline]
    pub fn create_multi_sig_redeem_script(m: usize, public_keys: &[ECPoint]) -> Vec<u8> {
        Self::try_create_multi_sig_redeem_script(m, public_keys)
            .expect("Invalid multi-sig parameters")
    }

    /// Creates a single-signature contract.
    pub fn create_signature_contract(public_key: ECPoint) -> Self {
        let script = Self::create_signature_redeem_script(public_key);
        Self::create(vec![ContractParameterType::Signature], script)
    }

    /// Creates the redeem script of a single-signature contract.
    pub fn create_signature_redeem_script(public_key: ECPoint) -> Vec<u8> {
        let encoded = public_key
            .encode_point(true)
            .unwrap_or_else(|_| public_key.to_bytes());
        signature_redeem_script(&encoded)
    }

    /// Returns the Base58Check address for this contract using default settings.
    pub fn get_address(&self) -> String {
        self.script_hash()
            .to_address_with_version(ProtocolSettings::default_settings().address_version)
    }
}

/// Computes the BFT multi-signature address for a validator set.
#[must_use]
pub fn get_bft_address(validators: &[ECPoint]) -> UInt160 {
    let m = required_signatures(validators.len());
    let script = try_create_multi_sig_redeem_script(m, validators)
        .expect("standby validators must form a valid BFT multi-sig contract");
    UInt160::from_script(&script)
}

/// Creates the deterministic Neo N3 genesis block for `settings`.
#[must_use]
pub fn create_genesis_block(settings: &ProtocolSettings) -> Block {
    let validators = settings.standby_validators();
    let next_consensus = if validators.is_empty() {
        UInt160::zero()
    } else {
        get_bft_address(&validators)
    };

    let mut header = Header::new();
    header.set_version(0);
    header.set_prev_hash(UInt256::zero());
    header.set_merkle_root(UInt256::zero());
    header.set_timestamp(GENESIS_TIMESTAMP_MS);
    header.set_nonce(GENESIS_NONCE);
    header.set_index(0);
    header.set_primary_index(0);
    header.set_next_consensus(next_consensus);
    header.witness = Witness::new_with_scripts(Vec::new(), vec![OP_PUSH1]);

    Block {
        header,
        transactions: Vec::new(),
    }
}

/// Reads the balance out of a serialized fungible-token account record or a
/// legacy bare little-endian signed balance without linking `neo-vm`.
pub fn decode_account_balance(bytes: &[u8]) -> Result<BigInt, String> {
    if bytes.is_empty() {
        return Ok(BigInt::from(0));
    }
    if bytes[0] == NEOVM_ITEM_STRUCT {
        let mut reader = MemoryReader::new(&bytes[1..]);
        if let Ok(count) = reader.read_var_int(2048)
            && count >= 1
            && let Ok(first_tag) = reader.read_byte()
        {
            match first_tag {
                NEOVM_ITEM_INTEGER => {
                    if let Ok(raw) = reader.read_var_bytes(MAX_INTEGER_SIZE) {
                        return Ok(BigInt::from_signed_bytes_le(&raw));
                    }
                }
                NEOVM_ITEM_BYTESTRING => {
                    if let Ok(raw) = reader.read_var_bytes(1024)
                        && raw.len() <= MAX_INTEGER_SIZE
                    {
                        return Ok(BigInt::from_signed_bytes_le(&raw));
                    }
                }
                _ => {}
            }
        }
        return Err("malformed account state struct".to_string());
    }
    if bytes.len() > MAX_INTEGER_SIZE {
        return Err("legacy account balance exceeds maximum integer size".to_string());
    }
    Ok(BigInt::from_signed_bytes_le(bytes))
}

#[cfg(test)]
mod decode_balance_tests {
    use super::*;

    #[test]
    fn test_decode_account_balance_fail_closed() {
        assert!(decode_account_balance(&[NEOVM_ITEM_STRUCT, 0x00]).is_err());
        assert!(decode_account_balance(&[NEOVM_ITEM_STRUCT, 0x01]).is_err());
        assert!(decode_account_balance(&[0x01; MAX_INTEGER_SIZE + 1]).is_err());
        assert_eq!(decode_account_balance(&[42]).unwrap(), BigInt::from(42));
    }

    #[test]
    fn test_multisig_cache_eviction() {
        let cache = MultiSigScriptCache::new();
        let params = MultiSigContractParameters {
            m: 1,
            n: 1,
            m_opcode: OP_PUSH1,
            n_opcode: OP_PUSH1,
        };
        let keys = empty_uncompressed_keys();
        for i in 0..=MULTISIG_SCRIPT_CACHE_CAPACITY {
            let script = [i as u8; 4];
            let hash = UInt160::from([i as u8; 20]);
            cache.insert(&script, hash, params, &keys);
            assert_eq!(cache.get_params(&script).unwrap().1, hash);
            assert_eq!(cache.get(&script).unwrap().1, hash);
        }
        // Oldest entry evicted; newest retained.
        assert!(cache.get(&[0u8; 4]).is_none());
        let last = [MULTISIG_SCRIPT_CACHE_CAPACITY as u8; 4];
        assert!(cache.get(&last).is_some());
    }
}

#[cfg(test)]
mod multi_sig_order_tests {
    use super::*;

    #[test]
    fn test_multisig_key_order() {
        let sk1 = [0x01u8; 32];
        let sk2 = [0x02u8; 32];
        let pk1 = Secp256r1Crypto::derive_public_key(&sk1).unwrap();
        let pk2 = Secp256r1Crypto::derive_public_key(&sk2).unwrap();
        let (low_pk, low_sk, high_pk, high_sk) = if pk1 < pk2 {
            (pk1, sk1, pk2, sk2)
        } else {
            (pk2, sk2, pk1, sk1)
        };
        let msg = b"multisig-order";
        let sig_low = Secp256r1Crypto::sign(msg, &low_sk).unwrap();
        let sig_high = Secp256r1Crypto::sign(msg, &high_sk).unwrap();

        let sorted_keys = vec![low_pk.clone(), high_pk.clone()];
        let unsorted_keys = vec![high_pk, low_pk];
        let sorted_account = try_multi_sig_script_hash(2, &sorted_keys).unwrap();
        let unsorted_account = try_multi_sig_script_hash_exact_order(2, &unsorted_keys).unwrap();
        assert_ne!(sorted_account, unsorted_account);

        // Matching unsorted order passes.
        assert!(
            verify_witness_multi_signature(
                msg,
                &unsorted_account,
                2,
                &unsorted_keys,
                &[sig_high.to_vec(), sig_low.to_vec()],
            )
            .unwrap()
        );
        // Permuted keys + out-of-order sigs against canonical sorted account must fail.
        assert!(
            !verify_witness_multi_signature(
                msg,
                &sorted_account,
                2,
                &unsorted_keys,
                &[sig_high.to_vec(), sig_low.to_vec()],
            )
            .unwrap()
        );
    }
}
