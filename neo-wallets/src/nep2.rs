//! NEP-2 encrypted private key support.
//!
//! NEP-2 describes a passphrase-protected encoding of a Neo private key using
//! scrypt key derivation and AES-256 encryption, shared by
//! [`crate::key_pair::KeyPair`] and the NEP-6 wallet.
//!
//! * scrypt parameters `N = 16384`, `r = 8`, `p = 8`, 64-byte derived key.
//! * NEP-2 payload layout: `0x01 0x42 <flag=0xe0> <addressHash[4]> <encrypted[32]>`
//!   (39 bytes total), written as a 58-character Base58Check string (`6P...`).
//! * The address hash is the first 4 bytes of hash256(address), where the address
//!   comes from the standard signature verification script (`System.Crypto.CheckSig`).
//!   That is the account's own address, so keys interoperate with other NEP-2
//!   wallets.

use crate::wallet::{WalletError, WalletResult};
use aes::Aes256;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use neo_cryptography::{Base58, Crypto, ECC, ECCurve, ct_hash_slice_eq};
use neo_primitives::UInt160;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Length of a P-256 private key scalar in bytes.
pub const PRIVATE_KEY_SIZE: usize = 32;
/// Length of a raw NEP-2 encrypted payload in bytes.
pub const NEP2_PAYLOAD_SIZE: usize = 39;
/// Length of a NEP-2 key string: the payload plus checksum in Base58Check.
pub const NEP2_STRING_SIZE: usize = 58;
/// NEP-2 magic prefix (`0x01 0x42`).
const NEP2_PREFIX: [u8; 2] = [0x01, 0x42];
/// NEP-2 flag byte.
const NEP2_FLAG: u8 = 0xe0;
/// Upper bound on scrypt scratch memory (`128 * N * r` bytes, 64 MiB) to prevent
/// OOM DoS while allowing 4x standard NEP-2 (`16 MiB`).
const MAX_SCRYPT_SCRATCH_BYTES: u64 = 1 << 26;
/// Upper bound on scrypt parallelization parameter `p` to prevent CPU exhaustion.
const MAX_SCRYPT_P: u32 = 16;
/// Upper bound on total scrypt work (`N * r * p`) to prevent CPU exhaustion while
/// accommodating up to 4x standard NEP-2 (`16384 * 8 * 8 = 1_048_576`).
const MAX_SCRYPT_WORK: u64 = 1 << 22;
/// AES block size in bytes: NEP-2 encrypts the key as two independent blocks.
const AES_BLOCK_SIZE: usize = 16;
/// Length of the scrypt derived key (split into two 32-byte halves).
const DERIVED_KEY_SIZE: usize = 64;

/// Scrypt parameters used for NEP-2 encryption (C# `ScryptParameters`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScryptParameters {
    /// CPU/memory cost parameter (must be a power of two).
    pub n: u32,
    /// Block size parameter.
    pub r: u32,
    /// Parallelization parameter.
    pub p: u32,
}

impl ScryptParameters {
    /// Returns the default NEP-6 / NEP-2 scrypt parameters (`n=16384, r=8, p=8`).
    #[must_use]
    pub const fn default_nep6() -> Self {
        Self {
            n: 16384,
            r: 8,
            p: 8,
        }
    }

    /// Validates that these parameters satisfy safety bounds (power-of-two `N`,
    /// bounded scratch memory and work factor, and fit inside SQLite `i32`).
    pub fn validate(self) -> WalletResult<()> {
        let _ = self.to_scrypt_params()?;
        if i32::try_from(self.n).is_err()
            || i32::try_from(self.r).is_err()
            || i32::try_from(self.p).is_err()
        {
            return Err(WalletError::Scrypt(
                "scrypt parameters exceed i32 range".to_string(),
            ));
        }
        Ok(())
    }

    /// Builds the `scrypt::Params` for these settings with a 64-byte output.
    fn to_scrypt_params(self) -> WalletResult<scrypt::Params> {
        if self.n == 0 || !self.n.is_power_of_two() {
            return Err(WalletError::Scrypt(
                "scrypt N must be a non-zero power of two".to_string(),
            ));
        }
        if self.r == 0 || self.p == 0 {
            return Err(WalletError::Scrypt(
                "scrypt r and p must be non-zero".to_string(),
            ));
        }
        if self.p > MAX_SCRYPT_P {
            return Err(WalletError::Scrypt(format!(
                "scrypt p ({}) exceeds maximum {MAX_SCRYPT_P}",
                self.p
            )));
        }
        // scrypt keeps `128 * N * r` bytes of scratch memory; saturating arithmetic
        // prevents u64 wraparound from bypassing the limit.
        let scratch = 128u64
            .saturating_mul(u64::from(self.n))
            .saturating_mul(u64::from(self.r));
        if scratch > MAX_SCRYPT_SCRATCH_BYTES {
            return Err(WalletError::Scrypt(format!(
                "scrypt N and r need more than {MAX_SCRYPT_SCRATCH_BYTES} bytes of memory"
            )));
        }
        let work = u64::from(self.n)
            .saturating_mul(u64::from(self.r))
            .saturating_mul(u64::from(self.p));
        if work > MAX_SCRYPT_WORK {
            return Err(WalletError::Scrypt(format!(
                "scrypt work factor exceeds maximum {MAX_SCRYPT_WORK}"
            )));
        }
        scrypt::Params::new(
            self.n.trailing_zeros() as u8,
            self.r,
            self.p,
            DERIVED_KEY_SIZE,
        )
        .map_err(|e| WalletError::Scrypt(e.to_string()))
    }
}

impl Default for ScryptParameters {
    fn default() -> Self {
        Self::default_nep6()
    }
}

/// Encrypts a private key into a raw 39-byte NEP-2 payload using default parameters.
///
/// # Errors
///
/// Returns [`WalletError`] when the public key cannot be derived, scrypt fails,
/// or AES encryption fails.
pub fn encrypt(
    private_key: &[u8; PRIVATE_KEY_SIZE],
    password: &str,
    address_version: u8,
) -> WalletResult<Vec<u8>> {
    encrypt_with_params(
        private_key,
        password,
        address_version,
        &ScryptParameters::default_nep6(),
    )
}

/// Encrypts a private key into a raw 39-byte NEP-2 payload. The address hash is
/// the one of the account the key controls, which is the form every NEP-2 wallet
/// accepts.
///
/// # Errors
///
/// Returns [`WalletError`] when the public key cannot be derived, scrypt fails,
/// or AES encryption fails.
pub fn encrypt_with_params(
    private_key: &[u8; PRIVATE_KEY_SIZE],
    password: &str,
    address_version: u8,
    params: &ScryptParameters,
) -> WalletResult<Vec<u8>> {
    let public_key = public_key_bytes(private_key)?;
    let address_hash = address_hash(
        &crate::helper::Helper::signature_redeem_script(&public_key),
        address_version,
    );
    encrypt_with_address_hash_bytes(private_key, password.as_bytes(), &address_hash, params)
}

/// Encrypts a private key into a raw 39-byte NEP-2 payload using arbitrary
/// raw key bytes as the scrypt passphrase (used by C# `SQLiteWallet`, which
/// encrypts account keys with the 32-byte binary `MasterKey`).
pub fn encrypt_with_key_bytes(
    private_key: &[u8; PRIVATE_KEY_SIZE],
    key_bytes: &[u8],
    address_version: u8,
    params: &ScryptParameters,
) -> WalletResult<Vec<u8>> {
    let public_key = public_key_bytes(private_key)?;
    let address_hash = address_hash(
        &crate::helper::Helper::signature_redeem_script(&public_key),
        address_version,
    );
    encrypt_with_address_hash_bytes(private_key, key_bytes, &address_hash, params)
}

/// Encrypts a private key against an explicit 4-byte address hash using raw key bytes.
///
/// # Errors
///
/// Returns [`WalletError`] when scrypt or AES encryption fails.
fn encrypt_with_address_hash_bytes(
    private_key: &[u8; PRIVATE_KEY_SIZE],
    key_bytes: &[u8],
    address_hash: &[u8; 4],
    params: &ScryptParameters,
) -> WalletResult<Vec<u8>> {
    let scrypt_params = params.to_scrypt_params()?;
    let mut derived_key = Zeroizing::new([0u8; DERIVED_KEY_SIZE]);
    scrypt::scrypt(
        key_bytes,
        address_hash,
        &scrypt_params,
        derived_key.as_mut(),
    )
    .map_err(|e| WalletError::Scrypt(e.to_string()))?;

    let derived_half1 = &derived_key[0..PRIVATE_KEY_SIZE];
    let derived_half2 = &derived_key[32..DERIVED_KEY_SIZE];

    // XOR the private key with derived_half1, then AES-256 encrypt each 16-byte
    // block on its own (ECB). Chaining the blocks would not match the NEP-2
    // payload other wallets expect.
    let mut encrypted = Zeroizing::new([0u8; PRIVATE_KEY_SIZE]);
    for i in 0..PRIVATE_KEY_SIZE {
        encrypted[i] = private_key[i] ^ derived_half1[i];
    }
    let cipher =
        Aes256::new_from_slice(derived_half2).map_err(|e| WalletError::Aes(e.to_string()))?;
    for block in encrypted.as_chunks_mut::<AES_BLOCK_SIZE>().0 {
        cipher.encrypt_block(GenericArray::from_mut_slice(block));
    }

    let mut result = Vec::with_capacity(NEP2_PAYLOAD_SIZE);
    result.extend_from_slice(&NEP2_PREFIX);
    result.push(NEP2_FLAG);
    result.extend_from_slice(address_hash);
    result.extend_from_slice(encrypted.as_slice());
    Ok(result)
}

/// Decrypts a raw 39-byte NEP-2 payload into a private key using default parameters.
///
/// # Errors
///
/// Returns [`WalletError::InvalidNep2Key`] for malformed payloads,
/// [`WalletError::InvalidPassword`] when the password does not match, and
/// scrypt/AES errors otherwise.
pub fn decrypt(
    encrypted_key: &[u8],
    password: &str,
    address_version: u8,
) -> WalletResult<[u8; PRIVATE_KEY_SIZE]> {
    decrypt_with_params(
        encrypted_key,
        password,
        address_version,
        &ScryptParameters::default_nep6(),
    )
}

/// Decrypts a raw NEP-2 payload into a private key using explicit scrypt parameters.
///
/// # Errors
///
/// Returns [`WalletError::InvalidNep2Key`] for malformed payloads,
/// [`WalletError::InvalidPassword`] when the password does not match, and
/// scrypt/AES errors otherwise.
pub fn decrypt_with_params(
    encrypted_key: &[u8],
    password: &str,
    address_version: u8,
    params: &ScryptParameters,
) -> WalletResult<[u8; PRIVATE_KEY_SIZE]> {
    decrypt_with_key_bytes(encrypted_key, password.as_bytes(), address_version, params)
}

/// Decrypts a raw NEP-2 payload using arbitrary raw key bytes as the scrypt
/// passphrase (used by C# `SQLiteWallet`, which passes its 32-byte `MasterKey`).
pub fn decrypt_with_key_bytes(
    encrypted_key: &[u8],
    key_bytes: &[u8],
    address_version: u8,
    params: &ScryptParameters,
) -> WalletResult<[u8; PRIVATE_KEY_SIZE]> {
    let (private_key, expected_hash) = decrypt_payload_bytes(encrypted_key, key_bytes, params)?;
    // A random key from a wrong password is almost always a valid scalar, so one
    // that is not is treated the same as a hash mismatch.
    let public_key = public_key_bytes(&private_key).map_err(|_| WalletError::InvalidPassword)?;
    let computed_hash = address_hash(
        &crate::helper::Helper::signature_redeem_script(&public_key),
        address_version,
    );
    // Constant-time comparison to prevent a timing oracle on password verification.
    if !ct_hash_slice_eq(computed_hash.as_slice(), expected_hash.as_slice()) {
        return Err(WalletError::InvalidPassword);
    }
    Ok(*private_key)
}

/// Checks the payload shape, runs scrypt and AES, and returns the candidate key
/// together with the address hash it still has to be verified against.
///
/// # Errors
///
/// Returns [`WalletError::InvalidNep2Key`] for malformed payloads and
/// scrypt/AES errors otherwise.
fn decrypt_payload_bytes(
    encrypted_key: &[u8],
    key_bytes: &[u8],
    params: &ScryptParameters,
) -> WalletResult<(Zeroizing<[u8; PRIVATE_KEY_SIZE]>, [u8; 4])> {
    if encrypted_key.len() != NEP2_PAYLOAD_SIZE {
        return Err(WalletError::InvalidNep2Key(
            "invalid NEP-2 key length".to_string(),
        ));
    }
    if encrypted_key[0..2] != NEP2_PREFIX {
        return Err(WalletError::InvalidNep2Key(
            "invalid NEP-2 key prefix".to_string(),
        ));
    }
    if encrypted_key[2] != NEP2_FLAG {
        return Err(WalletError::InvalidNep2Key(
            "invalid NEP-2 flag byte".to_string(),
        ));
    }

    let mut address_hash = [0u8; 4];
    address_hash.copy_from_slice(&encrypted_key[3..7]);
    let encrypted_data = &encrypted_key[7..NEP2_PAYLOAD_SIZE];

    let scrypt_params = params.to_scrypt_params()?;
    let mut derived_key = Zeroizing::new([0u8; DERIVED_KEY_SIZE]);
    scrypt::scrypt(
        key_bytes,
        &address_hash,
        &scrypt_params,
        derived_key.as_mut(),
    )
    .map_err(|e| WalletError::Scrypt(e.to_string()))?;

    let derived_half1 = &derived_key[0..PRIVATE_KEY_SIZE];
    let derived_half2 = &derived_key[32..DERIVED_KEY_SIZE];

    let cipher =
        Aes256::new_from_slice(derived_half2).map_err(|e| WalletError::Aes(e.to_string()))?;
    let mut decrypted = Zeroizing::new(encrypted_data.to_vec());
    for block in decrypted.as_chunks_mut::<AES_BLOCK_SIZE>().0 {
        cipher.decrypt_block(GenericArray::from_mut_slice(block));
    }

    let mut private_key = Zeroizing::new([0u8; PRIVATE_KEY_SIZE]);
    for i in 0..PRIVATE_KEY_SIZE {
        private_key[i] = decrypted[i] ^ derived_half1[i];
    }
    Ok((private_key, address_hash))
}

/// Encrypts a private key and returns its NEP-2 key string (58-character
/// Base58Check, starting with `6P`).
///
/// # Errors
///
/// Propagates any error from [`encrypt_with_params`].
pub fn encrypt_to_string(
    private_key: &[u8; PRIVATE_KEY_SIZE],
    password: &str,
    address_version: u8,
    params: &ScryptParameters,
) -> WalletResult<String> {
    let encrypted = encrypt_with_params(private_key, password, address_version, params)?;
    Ok(Base58::encode_check(&encrypted))
}

/// Encrypts a private key with raw key bytes and returns its Base58Check NEP-2 string.
pub fn encrypt_to_string_with_key_bytes(
    private_key: &[u8; PRIVATE_KEY_SIZE],
    key_bytes: &[u8],
    address_version: u8,
    params: &ScryptParameters,
) -> WalletResult<String> {
    let encrypted = encrypt_with_key_bytes(private_key, key_bytes, address_version, params)?;
    Ok(Base58::encode_check(&encrypted))
}

/// Decrypts a Base58Check NEP-2 key string using raw key bytes.
pub fn decrypt_from_string_with_key_bytes(
    encrypted_key: &str,
    key_bytes: &[u8],
    address_version: u8,
    params: &ScryptParameters,
) -> WalletResult<[u8; PRIVATE_KEY_SIZE]> {
    let text = encrypted_key.trim();
    if text.len() != NEP2_STRING_SIZE {
        return Err(WalletError::InvalidNep2Key(format!(
            "invalid NEP-2 key string length: expected {NEP2_STRING_SIZE} characters"
        )));
    }
    let decoded = Base58::decode_check(text).map_err(|_| {
        WalletError::InvalidNep2Key("invalid NEP-2 key string checksum".to_string())
    })?;
    decrypt_with_key_bytes(&decoded, key_bytes, address_version, params)
}

/// Decrypts a NEP-2 key string (58-character Base58Check).
///
/// # Errors
///
/// Returns [`WalletError::InvalidNep2Key`] when the input is not a NEP-2 key
/// string and [`WalletError::InvalidPassword`] when the password does not match.
pub fn decrypt_from_string(
    encrypted_key: &str,
    password: &str,
    address_version: u8,
    params: &ScryptParameters,
) -> WalletResult<[u8; PRIVATE_KEY_SIZE]> {
    let text = encrypted_key.trim();
    if text.len() != NEP2_STRING_SIZE {
        return Err(WalletError::InvalidNep2Key(format!(
            "invalid NEP-2 key string length: expected {NEP2_STRING_SIZE} characters"
        )));
    }
    let decoded = Base58::decode_check(text).map_err(|_| {
        WalletError::InvalidNep2Key("invalid NEP-2 key string checksum".to_string())
    })?;
    decrypt_with_params(&decoded, password, address_version, params)
}

/// Derives the compressed secp256r1 public key of a private key.
fn public_key_bytes(private_key: &[u8; PRIVATE_KEY_SIZE]) -> WalletResult<Vec<u8>> {
    let public_point = ECC::generate_public_key(private_key, ECCurve::secp256r1())
        .map_err(|e| WalletError::Crypto(format!("Failed to generate public key: {e}")))?;
    ECC::compress_public_key(&public_point)
        .map_err(|e| WalletError::Crypto(format!("Failed to compress public key: {e}")))
}

/// Returns the NEP-2 address hash: the first 4 bytes of hash256(address).
fn address_hash(verification_script: &[u8], address_version: u8) -> [u8; 4] {
    let script_hash = UInt160::from_script(verification_script);
    let address = crate::helper::Helper::to_address(&script_hash, address_version);
    let digest = Crypto::hash256(address.as_bytes());
    let mut hash = [0u8; 4];
    hash.copy_from_slice(&digest[0..4]);
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper::Helper;
    use crate::key_pair::KeyPair;
    use neo_cryptography::Base64;

    const ADDRESS_VERSION: u8 = 0x35;

    /// The account of the neo-go example wallet (`examples/my_wallet.json`):
    /// `(passphrase, NEP-2 key, address, verification script)`.
    const N3_REFERENCE_ACCOUNT: (&str, &str, &str, &str) = (
        "qwerty",
        "6PYMKWG2sqfBJ3imGiDyzhiBMviFYgPGQhgehGALkvySJ9kvn4V4FVsceQ",
        "NbrUYaZgyhSkNoRo9ugRyEMdUZxrhkNaWB",
        "DCEDhEhWuuSSNuCc7nLsxQhI8nFlt+UfY3oP0/UkYmdH7G5BVuezJw==",
    );

    fn sample_key() -> [u8; PRIVATE_KEY_SIZE] {
        let mut key = [0u8; PRIVATE_KEY_SIZE];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(7).wrapping_add(1);
        }
        key
    }

    #[test]
    fn nep2_opens_a_reference_key_written_by_another_wallet() {
        let (passphrase, key, address, verification_script) = N3_REFERENCE_ACCOUNT;
        let params = ScryptParameters::default_nep6();

        // Decrypting proves the address hash, which is the password check. The
        // script and address pin what the hash was derived from.
        let key_pair =
            KeyPair::from_nep2_string_with_params(key, passphrase, ADDRESS_VERSION, &params)
                .unwrap();
        assert_eq!(
            Base64::encode(key_pair.get_verification_script()),
            verification_script
        );
        assert_eq!(
            Helper::to_address(&key_pair.get_script_hash(), ADDRESS_VERSION),
            address
        );
        assert!(matches!(
            KeyPair::from_nep2_string_with_params(key, "no", ADDRESS_VERSION, &params),
            Err(WalletError::InvalidPassword)
        ));

        // Encrypting the key again reproduces the reference string.
        assert_eq!(
            key_pair
                .to_nep2_with_params(passphrase, ADDRESS_VERSION, &params)
                .unwrap(),
            key
        );
    }

    #[test]
    fn nep2_string_is_base58check_and_hashes_the_account_address() {
        let key = sample_key();
        let params = ScryptParameters::default_nep6();
        let encoded = encrypt_to_string(&key, "pw", ADDRESS_VERSION, &params).unwrap();
        assert!(encoded.starts_with("6P"), "{encoded}");
        assert_eq!(encoded.len(), NEP2_STRING_SIZE);
        let payload = Base58::decode_check(&encoded).unwrap();
        assert_eq!(payload.len(), NEP2_PAYLOAD_SIZE);
        assert_eq!(&payload[0..3], &[0x01, 0x42, NEP2_FLAG]);

        // The salt is the address hash of the account the key controls.
        let address = Helper::to_address(
            &KeyPair::from_private_key(&key).unwrap().get_script_hash(),
            ADDRESS_VERSION,
        );
        let mut expected = [0u8; 4];
        expected.copy_from_slice(&Crypto::hash256(address.as_bytes())[0..4]);
        assert_eq!(&payload[3..7], &expected);

        let decrypted = decrypt_from_string(&encoded, "pw", ADDRESS_VERSION, &params).unwrap();
        assert_eq!(decrypted, key);
        assert!(matches!(
            decrypt_from_string(&encoded, "no", ADDRESS_VERSION, &params),
            Err(WalletError::InvalidPassword)
        ));
    }

    #[test]
    fn nep2_round_trip_default_params() {
        let key = sample_key();
        let encrypted = encrypt(&key, "correct horse", ADDRESS_VERSION).unwrap();
        assert_eq!(encrypted.len(), NEP2_PAYLOAD_SIZE);
        assert_eq!(&encrypted[0..2], &NEP2_PREFIX);
        assert_eq!(encrypted[2], NEP2_FLAG);
        let decrypted = decrypt(&encrypted, "correct horse", ADDRESS_VERSION).unwrap();
        assert_eq!(decrypted, key);
    }

    #[test]
    fn nep2_wrong_password_is_rejected() {
        let key = sample_key();
        let encrypted = encrypt(&key, "right", ADDRESS_VERSION).unwrap();
        assert!(matches!(
            decrypt(&encrypted, "wrong", ADDRESS_VERSION),
            Err(WalletError::InvalidPassword)
        ));
    }

    #[test]
    fn nep2_rejects_malformed_payload() {
        assert!(matches!(
            decrypt(&[0u8; 10], "pw", ADDRESS_VERSION),
            Err(WalletError::InvalidNep2Key(_))
        ));
        let mut bad = encrypt(&sample_key(), "pw", ADDRESS_VERSION).unwrap();
        bad[0] = 0x00;
        assert!(matches!(
            decrypt(&bad, "pw", ADDRESS_VERSION),
            Err(WalletError::InvalidNep2Key(_))
        ));

        // A corrupted flag byte is refused before any key derivation.
        let mut bad = encrypt(&sample_key(), "pw", ADDRESS_VERSION).unwrap();
        bad[2] = 0xe1;
        assert!(matches!(
            decrypt(&bad, "pw", ADDRESS_VERSION),
            Err(WalletError::InvalidNep2Key(_))
        ));
    }

    #[test]
    fn nep2_rejects_strings_that_are_not_nep2_keys() {
        let params = ScryptParameters::default_nep6();
        // Base64 text of the right payload size is not a NEP-2 key string.
        let base64 = Base64::encode(encrypt(&sample_key(), "pw", ADDRESS_VERSION).unwrap());
        assert!(matches!(
            decrypt_from_string(&base64, "pw", ADDRESS_VERSION, &params),
            Err(WalletError::InvalidNep2Key(_))
        ));
        // A published key with its last character changed fails the checksum.
        let tampered = "6PYVPVe1fQznphjbUxXP9KZJqPMVnVwCx5s5pr5axRJ8uHkMtZg97eT5kX";
        assert_eq!(tampered.len(), NEP2_STRING_SIZE);
        assert!(matches!(
            decrypt_from_string(tampered, "pw", ADDRESS_VERSION, &params),
            Err(WalletError::InvalidNep2Key(_))
        ));
    }

    #[test]
    fn scrypt_parameters_are_bounded() {
        assert!(ScryptParameters::default_nep6().to_scrypt_params().is_ok());
        let odd = ScryptParameters { n: 3, r: 8, p: 8 };
        assert!(odd.to_scrypt_params().is_err());
        // 128 * N * r bytes of scratch memory: 2 GiB here.
        let huge = ScryptParameters {
            n: 1 << 24,
            r: 8,
            p: 8,
        };
        assert!(matches!(
            huge.to_scrypt_params(),
            Err(WalletError::Scrypt(_))
        ));
        let overflow = ScryptParameters {
            n: 1 << 30,
            r: 1 << 27,
            p: 1,
        };
        assert!(matches!(
            overflow.to_scrypt_params(),
            Err(WalletError::Scrypt(_))
        ));
        let excessive_p = ScryptParameters {
            n: 16384,
            r: 8,
            p: 10_000,
        };
        assert!(matches!(
            excessive_p.to_scrypt_params(),
            Err(WalletError::Scrypt(_))
        ));
    }

    #[test]
    fn scrypt_parameters_default_to_nep2_values() {
        let params = ScryptParameters::default();
        assert_eq!((params.n, params.r, params.p), (16384, 8, 8));
    }
}
