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
use neo_primitives::UInt160;
use neo_protocol::hardfork::Hardfork;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;

/// Helper functions for smart contracts (matches C# Helper)
#[derive(Debug)]
pub struct Helper;

pub use neo_protocol::contract_scripts::MultiSigContractParameters;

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
    #[inline]
    pub fn is_signature_contract(script: &[u8]) -> bool {
        neo_protocol::contract_scripts::is_signature_contract(script)
    }

    /// Maximum number of public keys allowed in a multi-sig contract (C# neo v3.10.2).
    pub const MAX_PUBLIC_KEYS_PER_MULTISIG: usize =
        neo_protocol::contract_scripts::MAX_PUBLIC_KEYS_PER_MULTISIG;

    /// Checks if a script is a multi-sig contract.
    #[inline]
    pub fn is_multi_sig_contract(script: &[u8]) -> bool {
        neo_protocol::contract_scripts::is_multi_sig_contract(script)
    }

    /// Creates a signature redeem script
    #[inline]
    pub fn signature_redeem_script(public_key: &[u8]) -> Vec<u8> {
        neo_protocol::contract_scripts::signature_redeem_script(public_key)
    }

    /// Creates a multi-sig redeem script.
    pub fn try_multi_sig_redeem_script(m: usize, public_keys: &[Vec<u8>]) -> CoreResult<Vec<u8>> {
        neo_protocol::contract_scripts::try_multi_sig_redeem_script_bytes(m, public_keys)
            .map_err(CoreError::invalid_operation)
    }

    /// Streams the canonical multi-sig redeem script directly into `SHA-256 -> RIPEMD-160`
    /// without allocating a script `Vec<u8>` or re-encoding compressed public keys.
    pub fn try_multi_sig_script_hash(m: usize, public_keys: &[Vec<u8>]) -> CoreResult<UInt160> {
        neo_protocol::contract_scripts::try_multi_sig_script_hash(m, public_keys)
            .map_err(CoreError::invalid_operation)
    }

    /// Creates a multi-sig redeem script (panics on invalid input).
    #[inline]
    pub fn multi_sig_redeem_script(m: usize, public_keys: &[Vec<u8>]) -> Vec<u8> {
        Self::try_multi_sig_redeem_script(m, public_keys).expect("Invalid multi-sig parameters")
    }

    /// Gets the 4-byte interop hash of `System.Crypto.CheckSig`.
    #[inline]
    pub fn check_sig_hash() -> [u8; 4] {
        neo_protocol::contract_scripts::check_sig_hash()
    }

    /// Computes the hash of a deployed contract.
    pub fn get_contract_hash(sender: &UInt160, nef_checksum: u32, name: &str) -> UInt160 {
        let mut builder = ScriptBuilder::new();
        builder.emit_opcode(OpCode::ABORT);
        builder.emit_push(sender.as_byte_slice());
        builder.emit_push_int(nef_checksum as i64);
        builder.emit_push_string(name);
        let script = builder.to_array();
        UInt160::from_script(&script)
    }

    /// Parses a multi-signature contract script, returning `(m, public_keys)`.
    #[inline]
    pub fn parse_multi_sig_contract(script: &[u8]) -> Option<(usize, Vec<Vec<u8>>)> {
        neo_protocol::contract_scripts::parse_multi_sig_contract(script)
    }

    /// Parses a multi-signature contract script, returning captured parameters and ordered keys.
    #[inline]
    pub fn parse_multi_sig_contract_full(
        script: &[u8],
    ) -> Option<(MultiSigContractParameters, Vec<Vec<u8>>)> {
        neo_protocol::contract_scripts::parse_multi_sig_contract_full(script)
    }

    /// Zero-allocation multi-signature contract parser returning validated 65-byte uncompressed keys.
    #[inline]
    pub fn parse_multi_sig_contract_uncompressed(
        script: &[u8],
        collect_uncompressed: bool,
    ) -> Option<(MultiSigContractParameters, std::sync::Arc<[[u8; 65]]>)> {
        neo_protocol::contract_scripts::parse_multi_sig_contract_uncompressed(
            script,
            collect_uncompressed,
        )
    }

    /// Zero-allocation multi-signature contract parser returning `(parameters, script_hash, keys)`.
    #[inline]
    pub fn parse_multi_sig_contract_uncompressed_with_hash(
        script: &[u8],
        collect_uncompressed: bool,
    ) -> Option<(
        MultiSigContractParameters,
        UInt160,
        std::sync::Arc<[[u8; 65]]>,
    )> {
        neo_protocol::contract_scripts::parse_multi_sig_contract_uncompressed_with_hash(
            script,
            collect_uncompressed,
        )
    }

    /// Validates a multi-signature invocation script without heap allocation.
    #[inline]
    pub fn is_valid_multi_sig_invocation(invocation: &[u8], required_signatures: usize) -> bool {
        neo_protocol::contract_scripts::is_valid_multi_sig_invocation(
            invocation,
            required_signatures,
        )
    }

    /// Parses a multi-signature invocation script, returning the list of signatures when the
    /// script pushes the expected number of signatures encoded with `PUSHDATA1` opcodes.
    #[inline]
    pub fn parse_multi_sig_invocation(
        invocation: &[u8],
        required_signatures: usize,
    ) -> Option<Vec<Vec<u8>>> {
        neo_protocol::contract_scripts::parse_multi_sig_invocation(invocation, required_signatures)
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
    fn read_multisig_push_decodes_signed_int8_and_int16_like_csharp() {
        use neo_protocol::contract_scripts::{check_multisig_hash, read_multisig_push};

        // Neo v3.11.6 (`Helper.IsMultiSigContract`, PR #4867): PUSHINT8 and PUSHINT16
        // operands are decoded as signed `i8` / `i16`, so high-bit negative values are rejected.
        let int8_neg128 = [OpCode::PUSHINT8.byte(), 0x80];
        assert_eq!(read_multisig_push(&int8_neg128, 0), None);
        let zero_int8 = [OpCode::PUSHINT8.byte(), 0x00];
        assert_eq!(read_multisig_push(&zero_int8, 0), None);
        let pos_int8 = [OpCode::PUSHINT8.byte(), 0x7F];
        assert_eq!(read_multisig_push(&pos_int8, 0), Some((127, 2)));

        let int16_neg32768 = [OpCode::PUSHINT16.byte(), 0x00, 0x80];
        assert_eq!(read_multisig_push(&int16_neg32768, 0), None);
        let pos_int16 = [OpCode::PUSHINT16.byte(), 0x00, 0x04];
        assert_eq!(read_multisig_push(&pos_int16, 0), Some((1024, 3)));

        // A 128-key multisig verification script using PUSHINT16(128) parses cleanly,
        // whereas PUSHINT8(0x80) (signed -128) is rejected.
        let pubkey = test_pubkey();
        let mut script = vec![OpCode::PUSH1.byte()];
        for _ in 0..128 {
            script.push(OpCode::PUSHDATA1.byte());
            script.push(33);
            script.extend_from_slice(&pubkey);
        }
        let mut invalid_script = script.clone();
        invalid_script.push(OpCode::PUSHINT8.byte());
        invalid_script.push(0x80);
        invalid_script.push(OpCode::SYSCALL.byte());
        invalid_script.extend_from_slice(&check_multisig_hash());
        assert!(Helper::parse_multi_sig_contract_full(&invalid_script).is_none());

        script.push(OpCode::PUSHINT16.byte());
        script.extend_from_slice(&128i16.to_le_bytes());
        script.push(OpCode::SYSCALL.byte());
        script.extend_from_slice(&check_multisig_hash());
        let (params, keys) =
            Helper::parse_multi_sig_contract_full(&script).expect("128-key PUSHINT16 multisig");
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
