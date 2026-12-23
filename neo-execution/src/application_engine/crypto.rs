//! ApplicationEngine.Crypto - matches C# Neo.SmartContract.ApplicationEngine.Crypto.cs
use super::helper::{vm_pop, vm_pop_bytes, vm_push_boolean};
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
        let mut vm = self.vm_engine.take();
        let result = self.crypto_check_sig_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn crypto_check_sig_with_vm(&mut self, engine: &mut ExecutionEngine) -> Result<bool, String> {
        // Neo VM calling convention: the first parameter is on top of the stack.
        // For standard signature witnesses, the invocation script pushes the signature and
        // the verification script pushes the public key, leaving `pubkey` on top.
        let public_key = vm_pop_bytes(engine)?;
        let signature = vm_pop_bytes(engine)?;
        let message_bytes = self.get_sign_data()?;
        self.verify_signature(&message_bytes, &public_key, &signature)
    }
    /// Verifies multiple signatures (m-of-n multisig)
    /// Pop order matching C# `ApplicationEngine.CheckMultisig(byte[][] pubkeys, byte[][] signatures)`:
    /// pubkeys on top, signatures below.
    pub fn crypto_check_multisig(&mut self) -> Result<bool, String> {
        let mut vm = self.vm_engine.take();
        let result = self.crypto_check_multisig_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn crypto_check_multisig_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
    ) -> Result<bool, String> {
        // Pop public keys first (top of stack), then signatures below without
        // eagerly materializing byte buffers until counts and gas succeed.
        let public_keys = Self::pop_sig_element_items_with_vm(engine)?;
        let signatures = Self::pop_sig_element_items_with_vm(engine)?;
        // C# ApplicationEngine.Crypto.cs:68 calls ScriptContainer.GetSignData before m/n checks and AddFee.
        let message_bytes = self.get_sign_data()?;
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
        // Neo v3.11.6 (`ApplicationEngine.Crypto.cs:82-93`, PR #4824): from `HF_Iara`,
        // decode and validate ALL public keys before signature matching can exit early.
        let decoded_pubkeys: Option<Vec<[u8; 65]>> = if self.is_hardfork_enabled(Hardfork::HfIara) {
            let mut decoded = Vec::with_capacity(n);
            for pk_item in &public_keys {
                let uncompressed = match pk_item {
                    StackItem::ByteString(pk) => Self::decode_secp256r1_uncompressed(pk)?,
                    other => {
                        let pk = other.as_bytes().map_err(|e| e.to_string())?;
                        Self::decode_secp256r1_uncompressed(&pk)?
                    }
                };
                decoded.push(uncompressed);
            }
            Some(decoded)
        } else {
            None
        };
        let mut i = 0;
        let mut j = 0;
        while i < m && j < n {
            let verified = if let Some(ref decoded) = decoded_pubkeys {
                match &signatures[i] {
                    StackItem::ByteString(sig) => Self::verify_signature_strict_uncompressed(
                        &message_bytes,
                        &decoded[j],
                        sig,
                    )?,
                    sig_item => {
                        let sig = sig_item.as_bytes().map_err(|e| e.to_string())?;
                        Self::verify_signature_strict_uncompressed(
                            &message_bytes,
                            &decoded[j],
                            &sig,
                        )?
                    }
                }
            } else {
                // Neo v3.11.6 (PR #4897): CheckMultisig always uses strict VerifySignature
                // (pre-Gorgon VerifySignatureV0 is kept only on CheckSig).
                match (&public_keys[j], &signatures[i]) {
                    (StackItem::ByteString(pk), StackItem::ByteString(sig)) => {
                        let uncompressed = Self::decode_secp256r1_uncompressed(pk)?;
                        Self::verify_signature_strict_uncompressed(
                            &message_bytes,
                            &uncompressed,
                            sig,
                        )?
                    }
                    (pk_item, sig_item) => {
                        let pk = pk_item.as_bytes().map_err(|e| e.to_string())?;
                        let sig = sig_item.as_bytes().map_err(|e| e.to_string())?;
                        let uncompressed = Self::decode_secp256r1_uncompressed(&pk)?;
                        Self::verify_signature_strict_uncompressed(
                            &message_bytes,
                            &uncompressed,
                            &sig,
                        )?
                    }
                }
            };
            if verified {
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
    /// Pop signature element items from stack without copying large byte buffers prematurely.
    fn pop_sig_element_items_with_vm(
        engine: &mut ExecutionEngine,
    ) -> Result<Vec<StackItem>, String> {
        fn validate_sig_item(item: &StackItem) -> Result<(), String> {
            if item.is_null() {
                return Err("The element can't be null.".to_string());
            }
            match item {
                StackItem::ByteString(_)
                | StackItem::Buffer(_)
                | StackItem::Integer(_)
                | StackItem::Boolean(_) => Ok(()),
                other => other.as_bytes().map(|_| ()).map_err(|e| e.to_string()),
            }
        }

        let item = vm_pop(engine)?;
        match item {
            StackItem::Array(arr) => {
                let items = arr.items();
                for elem in &items {
                    validate_sig_item(elem)?;
                }
                Ok(items)
            }
            StackItem::Struct(structure) => {
                let items = structure.items();
                for elem in &items {
                    validate_sig_item(elem)?;
                }
                Ok(items)
            }
            other => {
                // Integer format: pop N items
                let count = other
                    .as_int()
                    .map_err(|e| e.to_string())?
                    .try_into()
                    .map_err(|_| "Count out of range")?;
                let count: usize = count;
                let available = engine
                    .current_context()
                    .map_or(0, |ctx| ctx.evaluation_stack().len());
                let max_stack_size = engine.limits().max_stack_size as usize;
                if count == 0 || count > available || count > max_stack_size {
                    return Err("Invalid element count".to_string());
                }
                let mut result = Vec::with_capacity(count);
                for _ in 0..count {
                    let elem = vm_pop(engine)?;
                    validate_sig_item(&elem)?;
                    result.push(elem);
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
    fn verify_signature_strict_uncompressed(
        message: &[u8],
        uncompressed: &[u8; 65],
        signature: &[u8],
    ) -> Result<bool, String> {
        let signature: &[u8; 64] = signature
            .try_into()
            .map_err(|_| "Signature size should be 64 bytes.".to_string())?;
        match Secp256r1Crypto::verify_uncompressed(message, signature, uncompressed) {
            Ok(verified) => Ok(verified),
            Err(CryptoError::InvalidSignature { .. }) => Ok(false),
            Err(CryptoError::InvalidKey { .. } | CryptoError::InvalidPoint { .. }) => {
                Err("Invalid public key".to_string())
            }
            Err(err) => Err(err.to_string()),
        }
    }

    /// Verifies a signature using secp256r1 (`CheckSig` with pre-Gorgon V0 gate).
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
        Self::verify_signature_strict_uncompressed(message, &uncompressed, signature)
    }
}
// Handler functions for syscall registration
fn crypto_check_sig_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = app
        .crypto_check_sig_with_vm(engine)
        .and_then(|verified| vm_push_boolean(engine, verified));
    interop_service_result("System.Crypto.CheckSig", result)
}
fn crypto_check_multisig_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = app
        .crypto_check_multisig_with_vm(engine)
        .and_then(|verified| vm_push_boolean(engine, verified));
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
