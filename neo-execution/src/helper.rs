//! Helper - matches C# Neo.SmartContract.Helper exactly
//!
//! This module is the canonical home of the script/multisig primitives
//! (`signature_contract_cost`, `is_signature_contract`, `parse_multi_sig_contract`,
//! `get_contract_hash`, ...). `neo-core::smart_contract::helper::Helper` is a thin
//! delegating shim over these, so the logic has a single source of truth.
//!
//! # Not migrated here: `verify_witness` / `verify_witnesses`
//!
//! The engine-driven witness verification entry points stay in `neo-core` because
//! they need types that sit *above* this crate in the dependency graph:
//!
//! - `ContractManagement` lives in `neo-native-contracts`, which depends on
//!   `neo-smart-contract` (importing it here would be a cycle).
//! - `VerifiableExt` (`script_hashes_for_verifying`) lives in `neo-ledger`, which
//!   also depends on `neo-smart-contract` (same cycle).
//! - `default_native_services()` comes from `neo-core`'s native composition layer.
//!
//! Trait bounds cannot break these cycles: the bound would still have to name a
//! trait owned by a downstream crate. Feature-gating does not help either, since
//! the cycle exists at the Cargo graph level regardless of feature selection.
//! Everything those functions call that *is* layer-safe (`is_signature_contract`,
//! `multi_sig_redeem_script`, `MAX_VERIFICATION_GAS`, ...) already lives here.

use crate::application_engine::ApplicationEngine;
use crate::error::{CoreError, CoreResult};
use neo_cryptography::{ECPoint, Secp256r1Crypto};
use neo_primitives::UInt160;
use neo_protocol::hardfork::Hardfork;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use std::sync::LazyLock;

static CHECK_SIG_SYSCALL_HASH: LazyLock<[u8; 4]> =
    LazyLock::new(|| neo_vm::interop_hash("System.Crypto.CheckSig").to_le_bytes());
static CHECK_MULTISIG_SYSCALL_HASH: LazyLock<[u8; 4]> =
    LazyLock::new(|| neo_vm::interop_hash("System.Crypto.CheckMultisig").to_le_bytes());

/// Helper functions for smart contracts (matches C# Helper)
#[derive(Debug)]
pub struct Helper;

/// The parameters captured while parsing a multi-signature verification script
/// (C# `Helper.MultiSigContractParameters`, v3.11.2). `m_opcode`/`n_opcode` are
/// the raw push opcodes that encode the required and provided signature counts;
/// the v3.11.2 fee functions price exactly the opcodes found in the script.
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

impl Helper {
    /// The maximum GAS that can be consumed when verifying witnesses (in datoshi).
    pub const MAX_VERIFICATION_GAS: i64 = 150_000_000;

    /// Calculates the verification fee for a signature address multiplied by the
    /// execution fee factor, in datoshi (C# `Helper.SignatureContractCost`).
    ///
    /// `exec_fee_factor` must carry the `FeeFactor` decimals (C#
    /// `Policy.GetExecFeeFactorWithDecimals`) and `index` is the block the
    /// verification is performed for.
    pub fn signature_contract_cost(
        settings: &ProtocolSettings,
        index: u32,
        exec_fee_factor: i64,
    ) -> i64 {
        let (prices, multiplier) = Self::get_opcode_prices(settings, index);
        let fee = (prices[OpCode::PUSHDATA1.byte() as usize] * 2
            + prices[OpCode::SYSCALL.byte() as usize])
            * multiplier
            + Self::get_check_sig_price(settings, index);
        Self::apply_exec_fee_factor(exec_fee_factor, fee)
    }

    /// Calculates the verification fee for a multi-signature address multiplied
    /// by the execution fee factor, in datoshi (C#
    /// `Helper.MultiSignatureContractCost`).
    pub fn multi_signature_contract_cost(
        settings: &ProtocolSettings,
        index: u32,
        exec_fee_factor: i64,
        parameters: &MultiSigContractParameters,
    ) -> i64 {
        let (prices, multiplier) = Self::get_opcode_prices(settings, index);
        let m = i64::from(parameters.m);
        let n = i64::from(parameters.n);
        let mut fee = prices[OpCode::PUSHDATA1.byte() as usize] * (m + n)
            + prices[parameters.m_opcode as usize]
            + prices[parameters.n_opcode as usize]
            + prices[OpCode::SYSCALL.byte() as usize];
        fee *= multiplier;
        // CheckMultisig charges the price of a single signature check per public key.
        fee += Self::get_check_sig_price(settings, index) * n;
        Self::apply_exec_fee_factor(exec_fee_factor, fee)
    }

    /// The opcode price table and its unit multiplier for fee computation at
    /// `index` (C# `Helper.GetOpCodePrices`). `OpCodePriceTable` is denominated
    /// in datoshi (1e-8 GAS) and scaled by `OpcodePriceMultiplier`; since
    /// `HF_Huyao` the fees use `StaticCoefficients`, already denominated in
    /// 1e-11 GAS.
    fn get_opcode_prices(settings: &ProtocolSettings, index: u32) -> (&'static [i64; 256], i64) {
        if settings.is_hardfork_enabled(Hardfork::HfHuyao, index) {
            (
                &crate::application_engine::op_code_prices_v1::STATIC_COEFFICIENTS,
                1,
            )
        } else {
            (
                &ApplicationEngine::OPCODE_PRICE_TABLE,
                crate::application_engine::OPCODE_PRICE_MULTIPLIER,
            )
        }
    }

    /// The price of one `System.Crypto.CheckSig` verification in 1e-11 GAS
    /// units, selected by hardfork the same way as the syscall itself (C#
    /// `ApplicationEngine.System_Crypto_CheckSig.GetPrice`).
    fn get_check_sig_price(settings: &ProtocolSettings, index: u32) -> i64 {
        if settings.is_hardfork_enabled(Hardfork::HfHuyao, index) {
            crate::application_engine::crypto::CHECK_SIG_PRICE_SINCE_HUYAO
        } else {
            crate::application_engine::CHECK_SIG_PRICE
                * crate::application_engine::OPCODE_PRICE_MULTIPLIER
        }
    }

    /// Applies the execution fee factor (which carries the `FeeFactor` decimals)
    /// to a cost denominated in 1e-11 GAS, rounding up the same way as
    /// `ApplicationEngine.FeeConsumed` does (C# `Helper.ApplyExecFeeFactor`).
    fn apply_exec_fee_factor(exec_fee_factor: i64, cost: i64) -> i64 {
        let divisor = (crate::application_engine::FEE_FACTOR
            * crate::application_engine::OPCODE_PRICE_MULTIPLIER) as i128;
        let product = (exec_fee_factor as i128) * (cost as i128);
        ((product + divisor - 1) / divisor) as i64
    }

    /// Checks if a script is a signature contract
    pub fn is_signature_contract(script: &[u8]) -> bool {
        if script.len() != 40 {
            return false;
        }

        // Check pattern: PUSHDATA1 (33 bytes pubkey) SYSCALL (CheckSig)
        script[0] == OpCode::PUSHDATA1.byte() &&
        script[1] == 33 &&   // 33 bytes
        script[35] == OpCode::SYSCALL.byte() &&
        script[36..40] == Self::check_sig_hash()
    }

    /// Maximum number of public keys allowed in a multi-sig contract (C# neo v3.10.2).
    pub const MAX_PUBLIC_KEYS_PER_MULTISIG: usize = 1024;

    /// Checks if a script is a multi-sig contract.
    ///
    /// This is the only classification path. C# v3.10.2 decodes every public key
    /// before any `IsMultiSigContract` overload returns true; a shape-only check
    /// let a malformed key through the `bool` overload.
    pub fn is_multi_sig_contract(script: &[u8]) -> bool {
        Self::parse_multi_sig_contract(script).is_some()
    }

    /// Creates a signature redeem script
    pub fn signature_redeem_script(public_key: &[u8]) -> Vec<u8> {
        let mut script = Vec::new();
        script.push(OpCode::PUSHDATA1.byte());
        script.push(public_key.len() as u8);
        script.extend_from_slice(public_key);
        script.push(OpCode::SYSCALL.byte());
        script.extend_from_slice(&Self::check_sig_hash());
        script
    }

    /// Creates a multi-sig redeem script.
    ///
    /// # Errors
    ///
    /// Returns `CoreError` if:
    /// - `m` is not in range `1..=1024`
    /// - `public_keys.len()` exceeds 1024
    /// - `m` exceeds `public_keys.len()`
    /// - any key is not a valid secp256r1 point
    ///
    /// Like C# `Contract.CreateMultiSigRedeemScript`, the keys are sorted before
    /// they are embedded, so the account hash does not depend on their order.
    pub fn try_multi_sig_redeem_script(m: usize, public_keys: &[Vec<u8>]) -> CoreResult<Vec<u8>> {
        let mut points = Vec::with_capacity(public_keys.len());
        for key in public_keys {
            if key.len() != 33 {
                return Err(CoreError::invalid_operation(
                    "Invalid public key: expected 33-byte compressed secp256r1 key".to_string(),
                ));
            }
            let point =
                ECPoint::decode_compressed_with_curve(neo_cryptography::ECCurve::Secp256r1, key)
                    .map_err(|e| {
                        CoreError::invalid_operation(format!("Invalid public key: {e}"))
                    })?;
            points.push(point);
        }

        crate::contract::Contract::try_create_multi_sig_redeem_script(m, &points)
    }

    /// Streams the canonical multi-sig redeem script directly into `SHA-256 -> RIPEMD-160`
    /// without allocating a script `Vec<u8>` or re-encoding compressed public keys.
    ///
    /// Matches `UInt160::from_script(&Helper::try_multi_sig_redeem_script(m, public_keys)?)`
    /// identically, including C# `ECPoint.CompareTo` ordering and all bounds checks.
    pub fn try_multi_sig_script_hash(m: usize, public_keys: &[Vec<u8>]) -> CoreResult<UInt160> {
        let n = public_keys.len();
        if n == 0 {
            return Err(CoreError::invalid_operation(
                "No public keys provided for multi-sig contract",
            ));
        }
        if n > 1024 {
            return Err(CoreError::invalid_operation(format!(
                "Too many public keys: {n} (max 1024)"
            )));
        }
        if !(1..=n).contains(&m) {
            return Err(CoreError::invalid_operation(format!(
                "Invalid multi-sig parameters: m={m}, n={n}"
            )));
        }

        let mut hasher = neo_cryptography::Sha256Hasher::new();
        let feed_push_int = |h: &mut neo_cryptography::Sha256Hasher, value: i64| {
            if value == -1 {
                h.update([OpCode::PUSHM1.byte()]);
                return;
            }
            if (0..=16).contains(&value) {
                h.update([OpCode::PUSH0.byte() + (value as u8)]);
                return;
            }
            let (b, len) = neo_vm::encode_integer_fixed(value);
            match len {
                0 | 1 => h.update([OpCode::PUSHINT8.byte(), b[0]]),
                2 => h.update([OpCode::PUSHINT16.byte(), b[0], b[1]]),
                3 | 4 => h.update([OpCode::PUSHINT32.byte(), b[0], b[1], b[2], b[3]]),
                _ => h.update([
                    OpCode::PUSHINT64.byte(),
                    b[0],
                    b[1],
                    b[2],
                    b[3],
                    b[4],
                    b[5],
                    b[6],
                    b[7],
                ]),
            }
        };

        feed_push_int(&mut hasher, m as i64);

        const MAX_STACK_KEYS: usize = 21;
        if n <= MAX_STACK_KEYS {
            let mut sorted: [Option<(ECPoint, &[u8])>; MAX_STACK_KEYS] = [const { None }; MAX_STACK_KEYS];
            for (slot, key) in sorted.iter_mut().zip(public_keys.iter()) {
                if key.len() != 33 {
                    return Err(CoreError::invalid_operation(
                        "Invalid public key: expected 33-byte compressed secp256r1 key".to_string(),
                    ));
                }
                let point = ECPoint::decode_compressed_with_curve(
                    neo_cryptography::ECCurve::Secp256r1,
                    key,
                )
                .map_err(|e| CoreError::invalid_operation(format!("Invalid public key: {e}")))?;
                *slot = Some((point, key.as_slice()));
            }
            let slice = &mut sorted[..n];
            slice.sort_by(|a, b| a.as_ref().unwrap().0.cmp(&b.as_ref().unwrap().0));
            for entry in slice {
                let (_, key_bytes) = entry.as_ref().unwrap();
                hasher.update([OpCode::PUSHDATA1.byte(), 33]);
                hasher.update(key_bytes);
            }
        } else {
            let mut sorted = Vec::with_capacity(n);
            for key in public_keys {
                if key.len() != 33 {
                    return Err(CoreError::invalid_operation(
                        "Invalid public key: expected 33-byte compressed secp256r1 key".to_string(),
                    ));
                }
                let point = ECPoint::decode_compressed_with_curve(
                    neo_cryptography::ECCurve::Secp256r1,
                    key,
                )
                .map_err(|e| CoreError::invalid_operation(format!("Invalid public key: {e}")))?;
                sorted.push((point, key.as_slice()));
            }
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, key_bytes) in sorted {
                hasher.update([OpCode::PUSHDATA1.byte(), 33]);
                hasher.update(key_bytes);
            }
        }

        feed_push_int(&mut hasher, n as i64);
        let syscall_hash = Self::check_multisig_hash();
        hasher.update([
            OpCode::SYSCALL.byte(),
            syscall_hash[0],
            syscall_hash[1],
            syscall_hash[2],
            syscall_hash[3],
        ]);
        let sha = hasher.finalize();
        let hash160 = neo_cryptography::Crypto::ripemd160(&sha);
        Ok(UInt160::from_bytes(&hash160).unwrap_or_default())
    }

    /// Creates a multi-sig redeem script (panics on invalid input).
    ///
    /// Prefer `try_multi_sig_redeem_script` for fallible construction.
    #[inline]
    pub fn multi_sig_redeem_script(m: usize, public_keys: &[Vec<u8>]) -> Vec<u8> {
        Self::try_multi_sig_redeem_script(m, public_keys).expect("Invalid multi-sig parameters")
    }

    /// Gets the 4-byte interop hash of `System.Crypto.CheckSig`.
    ///
    /// This is the canonical CheckSig syscall hash; wallet and HSM script
    /// builders delegate here instead of recomputing `SHA256(name)` themselves.
    #[inline]
    pub fn check_sig_hash() -> [u8; 4] {
        *CHECK_SIG_SYSCALL_HASH
    }

    /// Gets the CheckMultisig syscall hash
    #[inline]
    fn check_multisig_hash() -> [u8; 4] {
        *CHECK_MULTISIG_SYSCALL_HASH
    }

    /// Computes the hash of a deployed contract.
    pub fn get_contract_hash(sender: &UInt160, nef_checksum: u32, name: &str) -> UInt160 {
        let mut builder = ScriptBuilder::new();
        builder.emit_opcode(OpCode::ABORT);
        builder.emit_push(&sender.to_bytes());
        builder.emit_push_int(nef_checksum as i64);
        builder.emit_push_string(name);
        let script = builder.to_array();
        UInt160::from_script(&script)
    }

    /// Parses a multi-signature contract script, returning the required signature count and
    /// the ordered public keys when the script matches the canonical Neo multi-sig format.
    ///
    /// Mirrors C# `Helper.IsMultiSigContract` (v3.10.2): m/n accept `PUSHINT8`/`PUSHINT16`
    /// as well as `PUSH1..PUSH16`, both are bounded by 1..=1024, every 33-byte key must
    /// decode as a secp256r1 point, and the tail must be `n`-push, `SYSCALL`, `CheckMultisig`.
    /// Decoding runs even when the caller only needs a boolean.
    pub fn parse_multi_sig_contract(script: &[u8]) -> Option<(usize, Vec<Vec<u8>>)> {
        Self::parse_multi_sig_contract_full(script)
            .map(|(parameters, public_keys)| (parameters.m as usize, public_keys))
    }

    /// Parses a multi-signature contract script, returning the captured
    /// [`MultiSigContractParameters`] and the ordered public keys when the
    /// script matches the canonical Neo multi-sig format (C#
    /// `IsMultiSigContract(script, out MultiSigContractParameters)`, v3.11.2).
    pub fn parse_multi_sig_contract_full(
        script: &[u8],
    ) -> Option<(MultiSigContractParameters, Vec<Vec<u8>>)> {
        use neo_vm::OpCode;

        let max_keys = Self::MAX_PUBLIC_KEYS_PER_MULTISIG;

        if script.len() < 42 {
            return None;
        }

        let (m, mut offset) = Self::read_multisig_push(script, 0)?;
        if !(1..=max_keys).contains(&m) {
            return None;
        }
        // C# captures the raw opcode before validating the push; for a valid
        // script it is always one of the accepted push opcodes.
        let m_opcode = script[0];

        let mut public_keys = Vec::new();
        let mut n = 0usize;
        while offset < script.len() && script[offset] == OpCode::PUSHDATA1.byte() {
            if n >= max_keys {
                return None;
            }
            // C# requires one byte beyond this push so the next opcode read stays in bounds.
            if script.len() <= offset + 35 {
                return None;
            }
            if script[offset + 1] != 33 {
                return None;
            }
            let key = &script[offset + 2..offset + 35];
            // C# decodes each point on Secp256r1; arbitrary data rejects the script.
            Secp256r1Crypto::decompress_uncompressed(key).ok()?;
            public_keys.push(key.to_vec());
            offset += 35;
            n += 1;
        }

        if n < m || n > max_keys {
            return None;
        }

        // The opcode that encodes `n`, captured right after the key loop.
        let n_opcode = script[offset];
        let (pushed_n, offset_after_n) = Self::read_multisig_push(script, offset)?;
        if pushed_n != n {
            return None;
        }
        offset = offset_after_n;

        if script.len() != offset + 5 {
            return None;
        }
        if script[offset] != OpCode::SYSCALL.byte() {
            return None;
        }
        if script[offset + 1..offset + 5] != Self::check_multisig_hash() {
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

    /// Zero-allocation multi-signature contract parser returning validated
    /// 65-byte uncompressed secp256r1 keys (or skipping key collection when
    /// `collect_uncompressed` is `false`).
    ///
    /// Validates the exact same grammar and curve membership as
    /// [`Self::parse_multi_sig_contract_full`] while avoiding per-key `Vec<u8>`
    /// allocations and `ECPoint` zeroization.
    pub fn parse_multi_sig_contract_uncompressed(
        script: &[u8],
        collect_uncompressed: bool,
    ) -> Option<(MultiSigContractParameters, Vec<[u8; 65]>)> {
        use neo_vm::OpCode;

        let max_keys = Self::MAX_PUBLIC_KEYS_PER_MULTISIG;
        if script.len() < 42 {
            return None;
        }

        let (m, mut offset) = Self::read_multisig_push(script, 0)?;
        if !(1..=max_keys).contains(&m) {
            return None;
        }
        let m_opcode = script[0];

        let mut uncompressed_keys = if collect_uncompressed {
            Vec::with_capacity(m)
        } else {
            Vec::new()
        };
        let mut n = 0usize;
        while offset < script.len() && script[offset] == OpCode::PUSHDATA1.byte() {
            if n >= max_keys {
                return None;
            }
            if script.len() <= offset + 35 {
                return None;
            }
            if script[offset + 1] != 33 {
                return None;
            }
            let key = &script[offset + 2..offset + 35];
            let uncompressed = Secp256r1Crypto::decompress_uncompressed(key).ok()?;
            if collect_uncompressed {
                uncompressed_keys.push(uncompressed);
            }
            offset += 35;
            n += 1;
        }

        if n < m || n > max_keys {
            return None;
        }

        let n_opcode = script[offset];
        let (pushed_n, offset_after_n) = Self::read_multisig_push(script, offset)?;
        if pushed_n != n {
            return None;
        }
        offset = offset_after_n;

        if script.len() != offset + 5
            || script[offset] != OpCode::SYSCALL.byte()
            || script[offset + 1..offset + 5] != Self::check_multisig_hash()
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
            uncompressed_keys,
        ))
    }

    /// Validates a multi-signature invocation script without heap allocation.
    ///
    /// Returns `true` iff `invocation` consists of exactly `required_signatures`
    /// consecutive `PUSHDATA1(64)` signature pushes. Each 64-byte signature
    /// slice starts at `i * 66 + 2`.
    #[inline]
    pub fn is_valid_multi_sig_invocation(invocation: &[u8], required_signatures: usize) -> bool {
        use neo_vm::OpCode;

        let Some(expected_len) = required_signatures.checked_mul(66) else {
            return false;
        };
        if required_signatures == 0 || invocation.len() != expected_len {
            return false;
        }
        let pushdata1 = OpCode::PUSHDATA1.byte();
        for chunk in invocation.as_chunks::<66>().0 {
            if chunk[0] != pushdata1 || chunk[1] != 64 {
                return false;
            }
        }
        true
    }

    /// Reads the `m`/`n` push value of a multi-sig script at `offset`.
    ///
    /// Accepts `PUSHINT8`, `PUSHINT16` (little-endian), and `PUSH1..PUSH16`, mirroring
    /// the C# opcode switch in `Helper.IsMultiSigContract`. Returns the value and the
    /// offset just past the push.
    fn read_multisig_push(script: &[u8], offset: usize) -> Option<(usize, usize)> {
        use neo_vm::OpCode;

        match script.get(offset).copied()? {
            b if b == OpCode::PUSHINT8.byte() => {
                let value = *script.get(offset + 1)?;
                if value == 0 {
                    return None;
                }
                Some((usize::from(value), offset + 2))
            }
            b if b == OpCode::PUSHINT16.byte() => {
                if script.len() < offset + 3 {
                    return None;
                }
                let value = u16::from_le_bytes([script[offset + 1], script[offset + 2]]);
                if value == 0 {
                    return None;
                }
                Some((usize::from(value), offset + 3))
            }
            b if (OpCode::PUSH1.byte()..=OpCode::PUSH16.byte()).contains(&b) => {
                Some(((b - OpCode::PUSH0.byte()) as usize, offset + 1))
            }
            _ => None,
        }
    }

    /// Parses a multi-signature invocation script, returning the list of signatures when the
    /// script pushes the expected number of signatures encoded with `PUSHDATA1` opcodes.
    pub fn parse_multi_sig_invocation(
        invocation: &[u8],
        required_signatures: usize,
    ) -> Option<Vec<Vec<u8>>> {
        use neo_vm::OpCode;

        if required_signatures == 0 || invocation.len() != required_signatures.saturating_mul(66) {
            return None;
        }

        let mut signatures = Vec::with_capacity(required_signatures);
        let mut offset = 0usize;
        while offset < invocation.len() {
            if invocation[offset] != OpCode::PUSHDATA1.byte() {
                return None;
            }
            offset += 1;
            if offset >= invocation.len() {
                return None;
            }
            let len = invocation[offset] as usize;
            offset += 1;
            if len != 64 || offset + len > invocation.len() {
                return None;
            }
            signatures.push(invocation[offset..offset + len].to_vec());
            offset += len;
        }

        if signatures.len() == required_signatures {
            Some(signatures)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Hex;

    // Valid secp256r1 compressed public keys for testing
    fn test_pubkey() -> Vec<u8> {
        Hex::try_decode("02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70")
            .expect("valid hex")
    }

    fn test_pubkey2() -> Vec<u8> {
        Hex::try_decode("024c7b7fb6c310fccf1ba33b082519d82964ea93868d676662d4a59ad548df0e7d")
            .expect("valid hex")
    }

    fn test_pubkey3() -> Vec<u8> {
        Hex::try_decode("02aaec38470f6aad0042c6e877cfd8087d2676b0f516fddd362801b9bd3936399e")
            .expect("valid hex")
    }

    /// Settings without HF_Huyao, so the pre-Huyao pricing path is exercised at
    /// every height. `default_settings` fills every config-managed hardfork at
    /// genesis, including Huyao.
    fn pre_huyao_settings() -> ProtocolSettings {
        let mut settings = ProtocolSettings::default_settings();
        settings.hardforks.remove(&Hardfork::HfHuyao);
        settings
    }

    /// The execution fee factor with `FeeFactor` decimals for the raw policy
    /// factor `raw` (C# `Policy.GetExecFeeFactorWithDecimals`). The Rust
    /// policy getter returns the human-readable factor at every hardfork
    /// height, so the decimal form is always `raw * FEE_FACTOR`.
    fn exec_fee_factor_with_decimals(_settings: &ProtocolSettings, _index: u32, raw: u32) -> i64 {
        i64::from(raw) * crate::application_engine::FEE_FACTOR
    }

    /// Builds parameters the way the C# fee formula derived the push opcodes
    /// before v3.11.2 started capturing them from the script.
    fn multi_sig_parameters(m: i32, n: i32) -> MultiSigContractParameters {
        let mut builder = ScriptBuilder::new();
        builder.emit_push_int(i64::from(m));
        let m_opcode = builder.to_array()[0];
        let mut builder = ScriptBuilder::new();
        builder.emit_push_int(i64::from(n));
        let n_opcode = builder.to_array()[0];
        MultiSigContractParameters {
            m,
            n,
            m_opcode,
            n_opcode,
        }
    }

    #[test]
    fn signature_contract_cost_pre_huyao_matches_legacy_formula() {
        let settings = pre_huyao_settings();
        let exec_fee_factor = exec_fee_factor_with_decimals(&settings, 0, 30);
        let cost = Helper::signature_contract_cost(&settings, 0, exec_fee_factor);
        // The pre-Huyao formula must equal the legacy
        // execFeeFactor * (PUSHDATA1 * 2 + SYSCALL + CheckSigPrice) exactly.
        let legacy = (exec_fee_factor / crate::application_engine::FEE_FACTOR)
            * (ApplicationEngine::get_opcode_price(OpCode::PUSHDATA1.byte()) * 2
                + ApplicationEngine::get_opcode_price(OpCode::SYSCALL.byte())
                + crate::application_engine::CHECK_SIG_PRICE);
        assert_eq!(cost, legacy);
        // 30 * (2 * PUSHDATA1 + SYSCALL + CheckSigPrice) = 30 * 10928 with the
        // v3.10 opcode price table.
        assert_eq!(cost, 983_520);
    }

    #[test]
    fn signature_contract_cost_huyao_uses_static_coefficients() {
        // `default_settings` enables every config-managed hardfork (Huyao and
        // Faun included) at genesis.
        let settings = ProtocolSettings::default_settings();
        let exec_fee_factor = exec_fee_factor_with_decimals(&settings, 0, 30);
        let cost = Helper::signature_contract_cost(&settings, 0, exec_fee_factor);
        // Fee in 1e-11 GAS: two PUSHDATA1 coefficients, the SYSCALL coefficient
        // (zero; the syscall itself is priced by the interop descriptor) and the
        // Huyao CheckSig price, ceiling-divided into datoshi.
        let statics = &crate::application_engine::op_code_prices_v1::STATIC_COEFFICIENTS;
        let fee_1e11 = statics[OpCode::PUSHDATA1.byte() as usize] * 2
            + statics[OpCode::SYSCALL.byte() as usize]
            + crate::application_engine::crypto::CHECK_SIG_PRICE_SINCE_HUYAO;
        let expected =
            ((i128::from(exec_fee_factor) * i128::from(fee_1e11) + 9_999_999) / 10_000_000) as i64;
        assert_eq!(cost, expected);
        assert_eq!(cost, 69_911);
    }

    #[test]
    fn multi_signature_contract_cost_scales_with_m_and_n() {
        let settings = pre_huyao_settings();
        let exec_fee_factor = exec_fee_factor_with_decimals(&settings, 0, 30);
        let cost_2_of_3 = Helper::multi_signature_contract_cost(
            &settings,
            0,
            exec_fee_factor,
            &multi_sig_parameters(2, 3),
        );
        let cost_2_of_5 = Helper::multi_signature_contract_cost(
            &settings,
            0,
            exec_fee_factor,
            &multi_sig_parameters(2, 5),
        );
        let cost_3_of_5 = Helper::multi_signature_contract_cost(
            &settings,
            0,
            exec_fee_factor,
            &multi_sig_parameters(3, 5),
        );

        assert!(cost_2_of_5 > cost_2_of_3, "More keys should cost more");
        assert!(
            cost_3_of_5 > cost_2_of_5,
            "More signatures should cost more"
        );
        // The pre-Huyao formula must equal the legacy
        // execFeeFactor * (PUSHDATA1 * (m + n) + MOpcode + NOpcode + SYSCALL
        //                  + CheckSigPrice * n) exactly.
        let parameters = multi_sig_parameters(2, 3);
        let legacy = (exec_fee_factor / crate::application_engine::FEE_FACTOR)
            * (ApplicationEngine::get_opcode_price(OpCode::PUSHDATA1.byte()) * 5
                + ApplicationEngine::get_opcode_price(parameters.m_opcode)
                + ApplicationEngine::get_opcode_price(parameters.n_opcode)
                + ApplicationEngine::get_opcode_price(OpCode::SYSCALL.byte())
                + crate::application_engine::CHECK_SIG_PRICE * 3);
        assert_eq!(cost_2_of_3, legacy);
    }

    #[test]
    fn multi_signature_contract_cost_huyao_prices_script_opcodes() {
        let settings = ProtocolSettings::default_settings();
        let exec_fee_factor = exec_fee_factor_with_decimals(&settings, 0, 30);
        let parameters = multi_sig_parameters(2, 3);
        let cost =
            Helper::multi_signature_contract_cost(&settings, 0, exec_fee_factor, &parameters);
        let statics = &crate::application_engine::op_code_prices_v1::STATIC_COEFFICIENTS;
        let fee_1e11 = statics[OpCode::PUSHDATA1.byte() as usize] * 5
            + statics[parameters.m_opcode as usize]
            + statics[parameters.n_opcode as usize]
            + statics[OpCode::SYSCALL.byte() as usize]
            + crate::application_engine::crypto::CHECK_SIG_PRICE_SINCE_HUYAO * 3;
        let expected =
            ((i128::from(exec_fee_factor) * i128::from(fee_1e11) + 9_999_999) / 10_000_000) as i64;
        assert_eq!(cost, expected);
    }

    #[test]
    fn parse_multi_sig_contract_full_captures_parameters() {
        let keys = vec![test_pubkey(), test_pubkey2(), test_pubkey3()];
        let script = Helper::multi_sig_redeem_script(2, &keys);
        let (parameters, parsed_keys) =
            Helper::parse_multi_sig_contract_full(&script).expect("canonical script");
        assert_eq!(parameters.m, 2);
        assert_eq!(parameters.n, 3);
        assert_eq!(parsed_keys.len(), 3);
        assert_eq!(parameters.m_opcode, multi_sig_parameters(2, 3).m_opcode);
        assert_eq!(parameters.n_opcode, multi_sig_parameters(2, 3).n_opcode);
    }

    #[test]
    fn multi_sig_redeem_script_orders_the_keys() {
        let sorted = [test_pubkey(), test_pubkey2(), test_pubkey3()];
        let shuffled = [sorted[2].clone(), sorted[0].clone(), sorted[1].clone()];

        // C# orders the keys, so every permutation is the same account.
        for order in [
            [sorted[1].clone(), sorted[2].clone(), sorted[0].clone()],
            shuffled,
        ] {
            assert_eq!(
                Helper::multi_sig_redeem_script(2, &order),
                Helper::multi_sig_redeem_script(2, &sorted)
            );
        }
    }

    #[test]
    fn is_signature_contract_validates_correct_format() {
        let pubkey = test_pubkey();
        let script = Helper::signature_redeem_script(&pubkey);
        assert!(Helper::is_signature_contract(&script));
    }

    #[test]
    fn is_signature_contract_rejects_wrong_length() {
        let short_script = vec![0u8; 39];
        assert!(!Helper::is_signature_contract(&short_script));

        let long_script = vec![0u8; 41];
        assert!(!Helper::is_signature_contract(&long_script));
    }

    #[test]
    fn is_multi_sig_contract_accepts_valid_script() {
        let keys = vec![test_pubkey(), test_pubkey2(), test_pubkey3()];
        let script = Helper::multi_sig_redeem_script(2, &keys);
        assert!(Helper::is_multi_sig_contract(&script));
    }

    #[test]
    fn parse_multi_sig_contract_extracts_m_and_keys() {
        let keys = vec![test_pubkey(), test_pubkey2(), test_pubkey3()];
        let script = Helper::multi_sig_redeem_script(2, &keys);

        let result = Helper::parse_multi_sig_contract(&script);
        assert!(result.is_some());

        let (m, parsed_keys) = result.unwrap();
        assert_eq!(m, 2);
        assert_eq!(parsed_keys.len(), 3);
    }

    #[test]
    fn try_multi_sig_redeem_script_enforces_bounds() {
        let keys = vec![vec![0u8; 33]];

        // m = 0 is invalid
        assert!(Helper::try_multi_sig_redeem_script(0, &keys).is_err());

        // m > n is invalid
        assert!(Helper::try_multi_sig_redeem_script(2, &keys).is_err());
    }

    #[test]
    fn try_multi_sig_redeem_script_validates_key_format() {
        let invalid_key = vec![0xFFu8; 33];
        let keys = vec![invalid_key];
        assert!(Helper::try_multi_sig_redeem_script(1, &keys).is_err());
    }

    #[test]
    fn get_contract_hash_is_deterministic() {
        let sender = UInt160::from_bytes(&[1u8; 20]).expect("sender");
        let hash1 = Helper::get_contract_hash(&sender, 12345, "TestContract");
        let hash2 = Helper::get_contract_hash(&sender, 12345, "TestContract");
        assert_eq!(hash1, hash2);
    }

    #[test]
    fn parse_multi_sig_invocation_valid_signatures() {
        let sig1 = vec![0xAA; 64];
        let sig2 = vec![0xBB; 64];

        let mut invocation = Vec::new();
        invocation.push(OpCode::PUSHDATA1.byte());
        invocation.push(64);
        invocation.extend_from_slice(&sig1);
        invocation.push(OpCode::PUSHDATA1.byte());
        invocation.push(64);
        invocation.extend_from_slice(&sig2);

        let result = Helper::parse_multi_sig_invocation(&invocation, 2);
        assert!(result.is_some());

        let signatures = result.unwrap();
        assert_eq!(signatures.len(), 2);
        assert_eq!(signatures[0], sig1);
        assert_eq!(signatures[1], sig2);
    }

    #[test]
    fn parse_multi_sig_invocation_rejects_wrong_count() {
        let sig = vec![0xAA; 64];

        let mut invocation = Vec::new();
        invocation.push(OpCode::PUSHDATA1.byte());
        invocation.push(64);
        invocation.extend_from_slice(&sig);

        assert!(Helper::parse_multi_sig_invocation(&invocation, 2).is_none());
    }

    #[test]
    fn read_multisig_push_decodes_unsigned_int8_and_int16_like_csharp() {
        // C# Helper.IsMultiSigContract reads PUSHINT8/PUSHINT16 operands unsigned.
        let int8_128 = [OpCode::PUSHINT8.byte(), 0x80];
        assert_eq!(Helper::read_multisig_push(&int8_128, 0), Some((128, 2)));
        let zero_int8 = [OpCode::PUSHINT8.byte(), 0x00];
        assert_eq!(Helper::read_multisig_push(&zero_int8, 0), None);
        let pos_int8 = [OpCode::PUSHINT8.byte(), 0x7F];
        assert_eq!(Helper::read_multisig_push(&pos_int8, 0), Some((127, 2)));

        let int16_32768 = [OpCode::PUSHINT16.byte(), 0x00, 0x80];
        assert_eq!(
            Helper::read_multisig_push(&int16_32768, 0),
            Some((32768, 3))
        );
        let pos_int16 = [OpCode::PUSHINT16.byte(), 0x00, 0x04];
        assert_eq!(Helper::read_multisig_push(&pos_int16, 0), Some((1024, 3)));

        // Verify a full 128-key multisig verification script using PUSHINT8(0x80) parses cleanly.
        let pubkey = test_pubkey();
        let mut script = vec![OpCode::PUSH1.byte()];
        for _ in 0..128 {
            script.push(OpCode::PUSHDATA1.byte());
            script.push(33);
            script.extend_from_slice(&pubkey);
        }
        script.push(OpCode::PUSHINT8.byte());
        script.push(0x80);
        script.push(OpCode::SYSCALL.byte());
        script.extend_from_slice(&Helper::check_multisig_hash());
        let (params, keys) =
            Helper::parse_multi_sig_contract_full(&script).expect("128-key PUSHINT8 multisig");
        assert_eq!((params.m, params.n), (1, 128));
        assert_eq!(keys.len(), 128);
    }

    #[test]
    fn phase2b_multisig_parser_bounds_and_manifest_hashset_validation() {
        // 1. parse_multi_sig_invocation rejects mismatched huge signature counts without OOM.
        let tiny = [OpCode::PUSHDATA1.byte(), 64];
        assert!(Helper::parse_multi_sig_invocation(&tiny, usize::MAX / 2).is_none());

        // 2. parse_multi_sig_contract_full rejects scripts exceeding MAX_PUBLIC_KEYS_PER_MULTISIG.
        let mut too_many = vec![OpCode::PUSH1.byte()];
        let pubkey = test_pubkey();
        for _ in 0..=Helper::MAX_PUBLIC_KEYS_PER_MULTISIG {
            too_many.push(OpCode::PUSHDATA1.byte());
            too_many.push(33);
            too_many.extend_from_slice(&pubkey);
        }
        assert!(Helper::parse_multi_sig_contract_full(&too_many).is_none());

        // 3. Method/event descriptors with >8 parameters still detect duplicates cleanly.
        let params: Vec<_> = (0..12)
            .map(|i| crate::manifest::ContractParameterDefinition {
                name: format!("p{i}"),
                param_type: neo_primitives::ContractParameterType::Integer,
            })
            .collect();
        assert!(
            crate::manifest::ContractEventDescriptor::new("evt".to_string(), params.clone())
                .is_ok()
        );
        let mut dup_params = params;
        dup_params[11].name = "p0".to_string();
        assert!(
            crate::manifest::ContractEventDescriptor::new("evt".to_string(), dup_params).is_err()
        );
    }
}
