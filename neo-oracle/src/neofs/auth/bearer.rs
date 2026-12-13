use super::super::{NeoFsAuth, OracleServiceSettings};
use super::signing::sign_neofs_bearer;
use neo_cryptography::Hex;
use neo_wallets::KeyPair;

pub(crate) fn build_neofs_auth(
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

pub(crate) fn strip_bearer_prefix(value: &str) -> &str {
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

#[cfg(test)]
mod tests {
    use super::strip_bearer_prefix;

    #[test]
    fn strip_bearer_prefix_handles_multibyte_utf8_without_panicking() {
        assert_eq!(strip_bearer_prefix("BeArEr token123"), "token123");
        assert_eq!(strip_bearer_prefix("  bearer abc  "), "abc");
        // Byte index 7 splits multi-byte code points if sliced carelessly on &str.
        assert_eq!(strip_bearer_prefix("éééé"), "éééé");
        assert_eq!(strip_bearer_prefix("你好世界"), "你好世界");
        assert_eq!(strip_bearer_prefix("🔥abcdef"), "🔥abcdef");
    }
}
