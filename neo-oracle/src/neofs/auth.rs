//! NeoFS bearer token normalization and SHA-512 / WalletConnect signing.

use super::{NeoFsAuth, OracleServiceSettings};
use neo_cryptography::{Base64, Crypto, Hex, Secp256r1Crypto};
use neo_primitives::codec::BinaryWriter;
use neo_wallets::KeyPair;

pub(super) fn build_neofs_auth(
    settings: &OracleServiceSettings,
    oracle_key: Option<&KeyPair>,
) -> NeoFsAuth {
    let token = settings
        .neofs_bearer_token
        .as_ref()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let mut signature = settings
        .neofs_bearer_signature
        .as_ref()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let mut signature_key = settings
        .neofs_bearer_signature_key
        .as_ref()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    if settings.neofs_auto_sign_bearer
        && signature.is_none()
        && signature_key.is_none()
        && token.as_deref().map(strip_bearer_prefix).is_some()
        && let (Some(token_value), Some(key)) = (token.as_deref(), oracle_key)
        && let Some((sig, key_bytes)) = sign_neofs_bearer(
            strip_bearer_prefix(token_value),
            key,
            settings.neofs_wallet_connect,
        )
    {
        signature = Some(Hex::encode(sig));
        signature_key = Some(Hex::encode(key_bytes));
    }

    NeoFsAuth {
        token,
        signature,
        signature_key,
        wallet_connect: settings.neofs_wallet_connect,
    }
}

pub(super) fn strip_bearer_prefix(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer "))
    {
        &trimmed[7..]
    } else {
        trimmed
    }
}

fn sign_neofs_bearer(
    token: &str,
    key: &KeyPair,
    wallet_connect: bool,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let data = Base64::try_decode(token).ok()?;
    if data.is_empty() {
        return None;
    }
    let signature = if wallet_connect {
        sign_neofs_wallet_connect(&data, key).ok()?
    } else {
        sign_neofs_sha512(&data, key).ok()?
    };
    Some((signature, key.compressed_public_key()))
}

pub(super) fn sign_neofs_sha512(data: &[u8], key: &KeyPair) -> Result<Vec<u8>, String> {
    Secp256r1Crypto::sign_neofs_sha512(data, key.private_key())
        .map(|signature| signature.to_vec())
        .map_err(|err| format!("failed to sign bearer token: {err}"))
}

fn sign_neofs_wallet_connect(data: &[u8], key: &KeyPair) -> Result<Vec<u8>, String> {
    let b64 = Base64::encode(data);
    let salt = neo_primitives::random::random_array::<16>();
    let message = salt_message_wallet_connect(b64.as_bytes(), &salt);
    let signature = Secp256r1Crypto::sign_prehash(&Crypto::sha256(&message), key.private_key())
        .map_err(|err| format!("invalid neofs key: {err}"))?;
    let mut output = signature.to_vec();
    output.extend_from_slice(&salt);
    Ok(output)
}

pub(super) fn salt_message_wallet_connect(data: &[u8], salt: &[u8; 16]) -> Vec<u8> {
    let salt_hex = Hex::encode(salt);
    let salted_len = salt_hex.len() + data.len();
    let mut writer = BinaryWriter::new();
    writer
        .write_bytes(&[0x01, 0x00, 0x01, 0xf0])
        .expect("write prefix");
    writer
        .write_var_uint(salted_len as u64)
        .expect("write length");
    writer.write_bytes(salt_hex.as_bytes()).expect("write salt");
    writer.write_bytes(data).expect("write data");
    writer.write_bytes(&[0x00, 0x00]).expect("write suffix");
    writer.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_bearer_prefix_handles_multibyte_utf8_without_panicking() {
        assert_eq!(strip_bearer_prefix("BeArEr token123"), "token123");
        assert_eq!(strip_bearer_prefix("  bearer abc  "), "abc");
        assert_eq!(strip_bearer_prefix("éééé"), "éééé");
        assert_eq!(strip_bearer_prefix("你好世界"), "你好世界");
        assert_eq!(strip_bearer_prefix("🔥abcdef"), "🔥abcdef");
    }

    #[test]
    fn wallet_connect_signature_uses_shared_p256_signer() {
        let key = KeyPair::from_private_key(&[7u8; 32]).expect("test key");
        let data = b"wallet-connect payload";

        let output = sign_neofs_wallet_connect(data, &key).expect("wallet connect signature");

        assert_eq!(output.len(), 80);
        let signature: [u8; 64] = output[..64].try_into().expect("signature length");
        let salt: [u8; 16] = output[64..].try_into().expect("salt length");
        let b64 = Base64::encode(data);
        let message = salt_message_wallet_connect(b64.as_bytes(), &salt);

        assert!(
            Secp256r1Crypto::verify_prehash(
                &Crypto::sha256(&message),
                &signature,
                &key.compressed_public_key()
            )
            .expect("wallet connect signature verification")
        );
    }
}
