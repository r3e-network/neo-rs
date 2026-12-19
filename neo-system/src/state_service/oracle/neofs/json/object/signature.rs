use super::super::super::proto::neofs_v2;
use super::super::helpers::{finish_json, json_string, push_json_field};
use neo_cryptography::Base64;
use std::convert::TryFrom;

pub(crate) fn neofs_json_signature(sig: &neofs_v2::refs::Signature) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if !sig.key.is_empty() {
        let key = Base64::encode(&sig.key);
        push_json_field(&mut out, &mut first, "key", &json_string(&key));
    }
    if !sig.sign.is_empty() {
        let sign = Base64::encode(&sig.sign);
        push_json_field(&mut out, &mut first, "signature", &json_string(&sign));
    }
    if sig.scheme != 0 {
        let scheme = match neofs_v2::refs::SignatureScheme::try_from(sig.scheme) {
            Ok(neofs_v2::refs::SignatureScheme::EcdsaSha512) => json_string("ECDSA_SHA512"),
            Ok(neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256) => {
                json_string("ECDSA_RFC6979_SHA256")
            }
            Ok(neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256WalletConnect) => {
                json_string("ECDSA_RFC6979_SHA256_WALLET_CONNECT")
            }
            Ok(neofs_v2::refs::SignatureScheme::N3) => json_string("N3"),
            Err(_) => sig.scheme.to_string(),
        };
        push_json_field(&mut out, &mut first, "scheme", &scheme);
    }

    finish_json(&mut out, first);
    Some(out)
}
