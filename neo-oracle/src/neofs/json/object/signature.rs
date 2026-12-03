use super::super::super::proto::neofs_v2;

pub fn neofs_json_signature(sig: &neofs_v2::refs::Signature) -> Option<String> {
    use neo_cryptography::Base64;
    use std::convert::TryFrom;
    let key = Base64::encode(&sig.key);
    let sign = Base64::encode(&sig.sign);
    let scheme = match neofs_v2::refs::SignatureScheme::try_from(sig.scheme) {
        Ok(neofs_v2::refs::SignatureScheme::EcdsaSha512) => "ECDSA_SHA512",
        Ok(neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256) => "ECDSA",
        Ok(neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256WalletConnect) => "WALLET_CONNECT",
        _ => "UNKNOWN",
    };
    Some(format!(
        "{{ \"key\": \"{key}\", \"signature\": \"{sign}\", \"scheme\": \"{scheme}\" }}"
    ))
}
