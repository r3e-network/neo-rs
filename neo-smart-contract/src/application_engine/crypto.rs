//! ApplicationEngine.Crypto - matches C# Neo.SmartContract.ApplicationEngine.Crypto.cs
use super::*;
use neo_cryptography::{CryptoError, Secp256r1Crypto};
/// The base price of CheckMultisig is zero (matches C# InteropDescriptor).
/// The syscall charges `CHECK_SIG_PRICE * n` where `n` is the number of public keys.
///
/// `CHECK_SIG_PRICE` itself is defined once on the engine module (`super`) so the
/// value stays a single consensus authority; this leaf only adds the multisig base.
pub const CHECK_MULTISIG_PRICE: i64 = 0;
/// The price of a single signature verification since `HF_Huyao`, in 1e-11 GAS
/// (C# `ApplicationEngine.Crypto.CheckSigPriceSinceHuyao`).
pub const CHECK_SIG_PRICE_SINCE_HUYAO: i64 = 2_326_967;
impl ApplicationEngine {
    /// Verifies a signature using secp256r1 (NIST P-256)
    pub fn crypto_check_sig(&mut self) -> Result<bool, String> {
        // Neo VM calling convention: the first parameter is on top of the stack.
        // For standard signature witnesses, the invocation script pushes the signature and
        // the verification script pushes the public key, leaving `pubkey` on top.
        let public_key = self.pop_bytes()?;
        let signature = self.pop_bytes()?;
        let message_bytes = self.get_sign_data()?;
        self.verify_signature(&message_bytes, &public_key, &signature)
    }
    /// Verifies multiple signatures (m-of-n multisig)
    /// Pop order matching C# `ApplicationEngine.CheckMultisig(byte[][] pubkeys, byte[][] signatures)`:
    /// pubkeys on top, signatures below.
    pub fn crypto_check_multisig(&mut self) -> Result<bool, String> {
        // Pop public keys first (top of stack), then signatures below.
        let public_keys = self.pop_sig_elements()?;
        let signatures = self.pop_sig_elements()?;
        let n = public_keys.len();
        let m = signatures.len();
        if n == 0 {
            return Err("Invalid public key count".to_string());
        }
        if m == 0 || m > n {
            return Err("Invalid signature count".to_string());
        }
        // C# v3.11.2 charges fees after validating `n > 0` and `0 < m <= n`.
        if self.is_hardfork_enabled(Hardfork::HfHuyao) {
            let femto = CHECK_SIG_PRICE_SINCE_HUYAO
                .checked_mul(n as i64)
                .and_then(|price| price.checked_mul(i64::from(self.exec_fee_factor)))
                .ok_or_else(|| "CheckMultisig fee overflow".to_string())?;
            self.add_femto_gas(femto, true).map_err(|e| e.to_string())?;
        } else {
            // Matches C# ApplicationEngine.CheckMultisig: AddFee(CheckSigPrice * n * ExecFeeFactor)
            self.add_cpu_fee(CHECK_SIG_PRICE.saturating_mul(n as i64))
                .map_err(|e| e.to_string())?;
        }
        let message_bytes = self.get_sign_data()?;
        let mut i = 0;
        let mut j = 0;
        while i < m && j < n {
            if self.verify_signature(&message_bytes, &public_keys[j], &signatures[i])? {
                i += 1;
            }
            j += 1;
            if m - i > n - j {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn get_sign_data(&self) -> Result<Vec<u8>, String> {
        let container = self
            .get_script_container()
            .ok_or_else(|| "No script container available".to_string())?;
        let hash = container.hash().map_err(|e| e.to_string())?;
        let network = self.protocol_settings().network;
        let mut sign_data = Vec::with_capacity(36);
        sign_data.extend_from_slice(&network.to_le_bytes());
        sign_data.extend_from_slice(&hash.as_bytes());
        Ok(sign_data)
    }
    /// Pop signature elements from stack - handles Array/Struct and N+items format
    fn pop_sig_elements(&mut self) -> Result<Vec<Vec<u8>>, String> {
        let item = self.pop()?;
        match &item {
            StackItem::Array(arr) => {
                let items = arr.items();
                let mut result = Vec::with_capacity(items.len());
                for item in items {
                    if item.is_null() {
                        return Err("The element can't be null.".to_string());
                    }
                    result.push(item.as_bytes().map_err(|e| e.to_string())?);
                }
                Ok(result)
            }
            StackItem::Struct(structure) => {
                let items = structure.items();
                let mut result = Vec::with_capacity(items.len());
                for item in items {
                    if item.is_null() {
                        return Err("The element can't be null.".to_string());
                    }
                    result.push(item.as_bytes().map_err(|e| e.to_string())?);
                }
                Ok(result)
            }
            _ => {
                // Integer format: pop N items
                let count = item
                    .as_int()
                    .map_err(|e| e.to_string())?
                    .try_into()
                    .map_err(|_| "Count out of range")?;
                let count: usize = count;
                let available = self
                    .vm_engine
                    .engine()
                    .current_context()
                    .map_or(0, |ctx| ctx.evaluation_stack().len());
                let max_stack_size = self.vm_engine.engine().limits().max_stack_size as usize;
                if count == 0 || count > available || count > max_stack_size {
                    return Err("Invalid element count".to_string());
                }
                let mut result = Vec::with_capacity(count);
                for _ in 0..count {
                    result.push(self.pop_bytes()?);
                }
                Ok(result)
            }
        }
    }
    fn decode_secp256r1_uncompressed(public_key: &[u8]) -> Result<[u8; 65], String> {
        if public_key.len() != 33 && public_key.len() != 65 {
            return Err("Invalid public key length".to_string());
        }
        Secp256r1Crypto::decompress_uncompressed(public_key)
            .map_err(|_| "Invalid public key".to_string())
    }
    /// SHA256 hash
    pub fn crypto_sha256(&mut self) -> Result<(), String> {
        let data = self.pop_bytes()?;
        self.push_bytes(Crypto::sha256(&data).to_vec())
    }
    /// RIPEMD160 hash
    pub fn crypto_ripemd160(&mut self) -> Result<(), String> {
        let data = self.pop_bytes()?;
        self.push_bytes(Crypto::ripemd160(&data).to_vec())
    }
    /// Verifies a signature using secp256r1.
    ///
    /// Returns an error when the public key is not a valid SEC1 encoding, matching
    /// the C# `CheckSig` semantics (invalid public key formats fault the syscall).
    fn verify_signature(
        &self,
        message: &[u8],
        public_key: &[u8],
        signature: &[u8],
    ) -> Result<bool, String> {
        let uncompressed = Self::decode_secp256r1_uncompressed(public_key)?;
        if signature.len() != 64 {
            if self.is_hardfork_enabled(Hardfork::HfGorgon) {
                return Err("Signature size should be 64 bytes.".to_string());
            }
            return Ok(false);
        }
        let signature: &[u8; 64] = signature
            .try_into()
            .expect("signature length checked before conversion");
        match Secp256r1Crypto::verify_uncompressed(message, signature, &uncompressed) {
            Ok(verified) => Ok(verified),
            Err(CryptoError::InvalidSignature { .. }) => Ok(false),
            Err(CryptoError::InvalidKey { .. } | CryptoError::InvalidPoint { .. }) => {
                Err("Invalid public key".to_string())
            }
            Err(err) => Err(err.to_string()),
        }
    }
}
// Handler functions for syscall registration
fn crypto_check_sig_handler(
    app: &mut ApplicationEngine,
    _engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = app
        .crypto_check_sig()
        .and_then(|verified| app.push_boolean(verified));
    interop_service_result("System.Crypto.CheckSig", result)
}
fn crypto_check_multisig_handler(
    app: &mut ApplicationEngine,
    _engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = app
        .crypto_check_multisig()
        .and_then(|verified| app.push_boolean(verified));
    interop_service_result("System.Crypto.CheckMultisig", result)
}
/// Registers crypto-related interop services
pub(crate) fn register_crypto_interops(
    engine: &mut dyn super::state::InteropRegistration,
) -> VmResult<()> {
    engine.register_host_service_huyao(
        "System.Crypto.CheckSig",
        CHECK_SIG_PRICE,
        CHECK_SIG_PRICE_SINCE_HUYAO,
        CallFlags::NONE,
        crypto_check_sig_handler,
    )?;
    engine.register_host_service(
        "System.Crypto.CheckMultisig",
        CHECK_MULTISIG_PRICE,
        CallFlags::NONE,
        crypto_check_multisig_handler,
    )?;
    Ok(())
}
