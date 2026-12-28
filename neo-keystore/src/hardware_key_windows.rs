//! Native Windows CNG TPM 2.0 / Microsoft Pluton P-256 [`HardwareKeyProvider`].
//!
//! Uses `MS_PLATFORM_CRYPTO_PROVIDER` via `ncrypt.dll` (`windows-sys`):
//! - Private keys are generated and stored **inside** TPM 2.0 / Pluton with
//!   non-exportable policy (private key bytes never enter `neo-node` memory).
//! - Signing runs `NCryptSignHash` over 32-byte SHA-256 digests and yields the
//!   raw 64-byte IEEE P1363 `r || s` signature matching Neo N3 natively.
//! - Zero silent downgrade: if no TPM/PCP is present or the key is missing,
//!   calls fail closed with structured [`SignError`].

#![allow(unsafe_code)]

use std::ptr;

use p256::ecdsa::Signature as P256Signature;
use parking_lot::Mutex;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDSA_P256_ALGORITHM, MS_PLATFORM_CRYPTO_PROVIDER,
    NCRYPT_KEY_HANDLE, NCRYPT_PERSIST_FLAG, NCRYPT_PROV_HANDLE, NCryptCreatePersistedKey,
    NCryptExportKey, NCryptFinalizeKey, NCryptFreeObject, NCryptOpenKey, NCryptOpenStorageProvider,
    NCryptSetProperty, NCryptSignHash,
};

use crate::hardware_key::{HardwareKeyCapabilities, HardwareKeyKind, HardwareKeyProvider};
use crate::signing::{SignError, SignErrorCode, SignResult};

const BCRYPT_ECDSA_PUBLIC_P256_MAGIC: u32 = 0x3153_4345; // "ECS1"
const P256_ECCPUBLIC_BLOB_LEN: usize = 8 + 32 + 32;

struct ProviderHandle(NCRYPT_PROV_HANDLE);

// SAFETY: `ProviderHandle` is stored exclusively inside `parking_lot::Mutex`,
// serializing every Windows CNG call against the handle, and is freed only in
// `Drop` when no references remain.
unsafe impl Send for ProviderHandle {}

impl Drop for ProviderHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: `self.0` is an owned handle returned by `NCryptOpenStorageProvider`.
            unsafe {
                let _ = NCryptFreeObject(self.0);
            }
        }
    }
}

/// Normalizes a raw 64-byte IEEE P1363 `(r || s)` ECDSA P-256 signature to the
/// canonical Low-S form (`s <= n / 2`) required by Neo N3 and `p256::ecdsa`.
fn normalize_ecdsa_p256_low_s(raw: [u8; 64]) -> SignResult<[u8; 64]> {
    let parsed = P256Signature::from_slice(&raw).map_err(|err| {
        SignError::new(
            SignErrorCode::VerificationFailed,
            format!("Windows CNG returned malformed ECDSA P-256 signature: {err}"),
        )
    })?;
    let normalized = parsed.normalize_s();
    normalized.to_bytes().as_slice().try_into().map_err(|_| {
        SignError::new(
            SignErrorCode::VerificationFailed,
            "normalized ECDSA P-256 signature length mismatch",
        )
    })
}

struct KeyHandle(NCRYPT_KEY_HANDLE);

impl Drop for KeyHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: `self.0` is an owned handle returned by `NCryptOpenKey`/`NCryptCreatePersistedKey`.
            unsafe {
                let _ = NCryptFreeObject(self.0);
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn ncrypt_err(op: &str, status: i32) -> SignError {
    SignError::new(
        SignErrorCode::ProviderFailure,
        format!(
            "Windows CNG TPM {op} failed with NTSTATUS/HRESULT 0x{:08x}",
            status as u32
        ),
    )
}

fn open_pcp() -> SignResult<ProviderHandle> {
    let mut handle: NCRYPT_PROV_HANDLE = 0;
    // SAFETY: `handle` is valid out-pointer; `MS_PLATFORM_CRYPTO_PROVIDER` is a static wide NUL string.
    let status = unsafe { NCryptOpenStorageProvider(&mut handle, MS_PLATFORM_CRYPTO_PROVIDER, 0) };
    if status != 0 || handle == 0 {
        return Err(ncrypt_err("NCryptOpenStorageProvider", status));
    }
    Ok(ProviderHandle(handle))
}

fn open_existing_key(prov: &ProviderHandle, key_label: &str) -> SignResult<KeyHandle> {
    let wide = to_wide_null(key_label);
    let mut key: NCRYPT_KEY_HANDLE = 0;
    // SAFETY: `prov.0` is a live provider handle; `wide` is NUL-terminated UTF-16; `key` is valid out-ptr.
    let status = unsafe { NCryptOpenKey(prov.0, &mut key, wide.as_ptr(), 0, 0) };
    if status != 0 || key == 0 {
        return Err(ncrypt_err("NCryptOpenKey", status));
    }
    Ok(KeyHandle(key))
}

fn export_compressed_pubkey(key: &KeyHandle) -> SignResult<[u8; 33]> {
    let mut blob = [0u8; P256_ECCPUBLIC_BLOB_LEN];
    let mut written: u32 = 0;
    // SAFETY: `key.0` is live; `blob` is writable and sized to `P256_ECCPUBLIC_BLOB_LEN`.
    let status = unsafe {
        NCryptExportKey(
            key.0,
            0,
            BCRYPT_ECCPUBLIC_BLOB,
            ptr::null(),
            blob.as_mut_ptr(),
            blob.len() as u32,
            &mut written,
            0,
        )
    };
    if status != 0 || (written as usize) != P256_ECCPUBLIC_BLOB_LEN {
        return Err(ncrypt_err("NCryptExportKey(ECCPUBLICBLOB)", status));
    }
    let magic = u32::from_le_bytes(blob[0..4].try_into().unwrap());
    let cb_key = u32::from_le_bytes(blob[4..8].try_into().unwrap());
    if magic != BCRYPT_ECDSA_PUBLIC_P256_MAGIC || cb_key != 32 {
        return Err(SignError::new(
            SignErrorCode::VerificationFailed,
            format!("Windows CNG key is not ECDSA P-256 (magic=0x{magic:08x}, cbKey={cb_key})"),
        ));
    }
    let mut compressed = [0u8; 33];
    compressed[0] = if (blob[71] & 1) == 0 { 0x02 } else { 0x03 };
    compressed[1..].copy_from_slice(&blob[8..40]);
    Ok(compressed)
}

/// Native Windows TPM 2.0 / Pluton P-256 key provider via CNG Platform Crypto Provider.
///
/// Reuses the opened `MS_PLATFORM_CRYPTO_PROVIDER` handle across calls behind a
/// mutex and normalizes every ECDSA P-256 signature to canonical Low-S form.
pub struct WindowsCngTpmProvider {
    provider: Mutex<Option<ProviderHandle>>,
}

impl std::fmt::Debug for WindowsCngTpmProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsCngTpmProvider")
            .field("provider_open", &self.provider.lock().is_some())
            .finish()
    }
}

impl Default for WindowsCngTpmProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsCngTpmProvider {
    /// Creates a handle to the Windows Platform Crypto Provider (TPM 2.0 / Pluton).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            provider: parking_lot::const_mutex(None),
        }
    }

    fn with_provider<T>(&self, op: impl FnOnce(&ProviderHandle) -> SignResult<T>) -> SignResult<T> {
        let mut slot = self.provider.lock();
        if slot.is_none() {
            *slot = Some(open_pcp()?);
        }
        let prov = slot.as_ref().expect("provider initialized above");
        let res = op(prov);
        if res.is_err() {
            // Re-open the platform crypto provider after TPM reset or resume errors.
            *slot = None;
        }
        res
    }

    /// Probes whether `MS_PLATFORM_CRYPTO_PROVIDER` can be opened on this host.
    #[must_use]
    pub fn probe_provider_open(&self) -> bool {
        self.with_provider(|_| Ok(())).is_ok()
    }

    /// Creates a new non-exportable persisted ECDSA P-256 key inside TPM 2.0 / Pluton.
    pub fn create_persisted_p256_key(&self, key_label: &str) -> SignResult<[u8; 33]> {
        self.with_provider(|prov| {
            let wide = to_wide_null(key_label);
            let mut key: NCRYPT_KEY_HANDLE = 0;
            // SAFETY: `prov.0` is live; `wide` is NUL-terminated UTF-16; default export policy is non-exportable.
            let create_status = unsafe {
                NCryptCreatePersistedKey(
                    prov.0,
                    &mut key,
                    BCRYPT_ECDSA_P256_ALGORITHM,
                    wide.as_ptr(),
                    0,
                    0,
                )
            };
            if create_status != 0 || key == 0 {
                return Err(ncrypt_err("NCryptCreatePersistedKey", create_status));
            }
            let handle = KeyHandle(key);
            // Explicitly enforce non-exportable key policy (0 = disallow export) before finalizing.
            let export_policy = 0u32.to_le_bytes();
            let prop_name = to_wide_null("Export Policy");
            // SAFETY: `handle.0` is an unfinalized persisted key handle, `prop_name` is NUL-terminated UTF-16, and `export_policy` is a 4-byte DWORD.
            let policy_status = unsafe {
                NCryptSetProperty(
                    handle.0,
                    prop_name.as_ptr(),
                    export_policy.as_ptr(),
                    export_policy.len() as u32,
                    NCRYPT_PERSIST_FLAG,
                )
            };
            if policy_status != 0 {
                return Err(ncrypt_err(
                    "NCryptSetProperty(Export Policy)",
                    policy_status,
                ));
            }
            // SAFETY: `handle.0` is a freshly created unfinalized persisted key handle.
            let finalize_status = unsafe { NCryptFinalizeKey(handle.0, 0) };
            if finalize_status != 0 {
                return Err(ncrypt_err("NCryptFinalizeKey", finalize_status));
            }
            export_compressed_pubkey(&handle)
        })
    }
}

impl HardwareKeyProvider for WindowsCngTpmProvider {
    fn kind(&self) -> HardwareKeyKind {
        HardwareKeyKind::Tpm2Cng
    }

    fn capabilities(&self) -> HardwareKeyCapabilities {
        let available = self.probe_provider_open();
        HardwareKeyCapabilities {
            kind: HardwareKeyKind::Tpm2Cng,
            os_supported: true,
            available_in_build: available,
            notes: if available {
                "Windows CNG MS_PLATFORM_CRYPTO_PROVIDER (TPM 2.0 / Pluton) opened successfully"
                    .to_string()
            } else {
                "Windows CNG binding compiled in, but Platform Crypto Provider failed to open on this host"
                    .to_string()
            },
        }
    }

    fn public_key_compressed(&self, key_label: &str) -> SignResult<[u8; 33]> {
        self.with_provider(|prov| {
            let key = open_existing_key(prov, key_label)?;
            export_compressed_pubkey(&key)
        })
    }

    fn sign_prehash(&self, key_label: &str, digest32: &[u8; 32]) -> SignResult<[u8; 64]> {
        let raw_sig = self.with_provider(|prov| {
            let key = open_existing_key(prov, key_label)?;
            let mut sig = [0u8; 64];
            let mut written: u32 = 0;
            // SAFETY: `key.0` is live; `digest32` is 32 readable bytes; `sig` is 64 writable bytes.
            let status = unsafe {
                NCryptSignHash(
                    key.0,
                    ptr::null(),
                    digest32.as_ptr(),
                    digest32.len() as u32,
                    sig.as_mut_ptr(),
                    sig.len() as u32,
                    &mut written,
                    0,
                )
            };
            if status != 0 || written != 64 {
                return Err(ncrypt_err("NCryptSignHash", status));
            }
            Ok(sig)
        })?;
        normalize_ecdsa_p256_low_s(raw_sig)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::Scalar;
    use p256::ecdsa::signature::hazmat::{PrehashSigner, PrehashVerifier};
    use p256::ecdsa::{SigningKey, VerifyingKey};
    use p256::elliptic_curve::PrimeField;

    #[test]
    fn windows_cng_tpm_provider_probes_honestly_and_fails_closed_for_missing_key() {
        let provider = WindowsCngTpmProvider::new();
        let caps = provider.capabilities();
        assert_eq!(caps.kind, HardwareKeyKind::Tpm2Cng);
        assert!(caps.os_supported);
        // Never silently fall back to software for a non-existent TPM key label.
        assert!(
            provider
                .public_key_compressed("neo-rs-nonexistent-tpm-key-0000")
                .is_err()
        );
    }

    #[test]
    fn normalize_ecdsa_p256_low_s_canonicalizes_high_s_signatures() {
        let sk = SigningKey::from_bytes(&[0x42u8; 32].into()).expect("signing key");
        let vk = VerifyingKey::from(&sk);
        let digest = [0x17u8; 32];
        let raw_sig: P256Signature = sk.sign_prehash(&digest).expect("sign");
        let low_sig = raw_sig.normalize_s();
        let low_bytes: [u8; 64] = low_sig.to_bytes().as_slice().try_into().unwrap();
        assert!(
            low_bytes[32] <= 0x7f,
            "Low-S must sit in lower half of P-256 order"
        );
        assert_eq!(normalize_ecdsa_p256_low_s(low_bytes).unwrap(), low_bytes);

        // Construct the malleable High-S counterpart (r, n - s) and confirm normalization restores Low-S.
        let r_bytes = &low_bytes[0..32];
        let s_bytes: [u8; 32] = low_bytes[32..64].try_into().unwrap();
        let s_scalar = Scalar::from_repr(s_bytes.into())
            .into_option()
            .expect("valid scalar s");
        let high_s = -s_scalar;
        let mut high_bytes = [0u8; 64];
        high_bytes[0..32].copy_from_slice(r_bytes);
        high_bytes[32..64].copy_from_slice(&high_s.to_bytes());
        assert_ne!(high_bytes, low_bytes);
        assert!(high_bytes[32] >= 0x80, "negated Low-S must be High-S");

        let normalized = normalize_ecdsa_p256_low_s(high_bytes).expect("normalize high-s");
        assert_eq!(normalized, low_bytes);
        let verified = P256Signature::from_slice(&normalized).unwrap();
        vk.verify_prehash(&digest, &verified)
            .expect("normalized low-s verifies");
    }
}
