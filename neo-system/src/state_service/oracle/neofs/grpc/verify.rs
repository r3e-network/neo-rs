use super::super::proto::neofs_v2;
use neo_cryptography::{NEOFS_ECDSA_SHA512_SIGNATURE_LEN, Secp256r1Crypto};
use prost::Message;

pub(super) fn validate_neofs_response<B: Message>(
    body: &B,
    meta: Option<&neofs_v2::session::ResponseMetaHeader>,
    verify: Option<&neofs_v2::session::ResponseVerificationHeader>,
) -> Result<(), String> {
    let meta = meta.ok_or_else(|| "missing meta header".to_string())?;
    let verify = verify.ok_or_else(|| "missing verify header".to_string())?;
    if !verify_neofs_matryoshka(body, meta, verify) {
        return Err("invalid neofs response signature".to_string());
    }
    if let Some(status) = meta.status.as_ref()
        && !is_neofs_status_success(status)
    {
        return Err("neofs response status error".to_string());
    }
    Ok(())
}

const MAX_MATRYOSHKA_DEPTH: usize = 8;

fn verify_neofs_matryoshka<B: Message>(
    body: &B,
    meta: &neofs_v2::session::ResponseMetaHeader,
    verify: &neofs_v2::session::ResponseVerificationHeader,
) -> bool {
    let mut current_meta = meta;
    let mut current_verify = verify;
    for _depth in 0..MAX_MATRYOSHKA_DEPTH {
        let Some(meta_sig) = current_verify.meta_signature.as_ref() else {
            return false;
        };
        if !verify_neofs_signature_bytes(meta_sig, &current_meta.encode_to_vec()) {
            return false;
        }

        let origin_bytes = current_verify
            .origin
            .as_ref()
            .map(prost::Message::encode_to_vec)
            .unwrap_or_default();
        let Some(origin_sig) = current_verify.origin_signature.as_ref() else {
            return false;
        };
        if !verify_neofs_signature_bytes(origin_sig, &origin_bytes) {
            return false;
        }

        let Some(next_verify) = current_verify.origin.as_deref() else {
            let Some(body_sig) = current_verify.body_signature.as_ref() else {
                return false;
            };
            return verify_neofs_signature_bytes(body_sig, &body.encode_to_vec());
        };

        if current_verify.body_signature.is_some() {
            return false;
        }
        let Some(next_meta) = current_meta.origin.as_deref() else {
            return false;
        };
        current_meta = next_meta;
        current_verify = next_verify;
    }
    false
}

pub(super) fn verify_neofs_signature_bytes(
    signature: &neofs_v2::refs::Signature,
    data: &[u8],
) -> bool {
    if signature.key.is_empty() {
        return false;
    }
    match neofs_v2::refs::SignatureScheme::try_from(signature.scheme) {
        Ok(neofs_v2::refs::SignatureScheme::EcdsaSha512) => {
            if signature.sign.len() != NEOFS_ECDSA_SHA512_SIGNATURE_LEN {
                return false;
            }
            Secp256r1Crypto::verify_neofs_sha512(data, &signature.sign, &signature.key)
                .unwrap_or(false)
        }
        Ok(neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256) => {
            let Ok(sig): Result<[u8; 64], _> = signature.sign.as_slice().try_into() else {
                return false;
            };
            Secp256r1Crypto::verify(data, &sig, &signature.key).unwrap_or(false)
        }
        Ok(
            neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256WalletConnect
            | neofs_v2::refs::SignatureScheme::N3,
        )
        | Err(_) => false,
    }
}

fn is_neofs_status_success(status: &neofs_v2::status::Status) -> bool {
    status.code < 1024
}

#[cfg(test)]
mod tests {
    use super::{neofs_v2, verify_neofs_signature_bytes};
    use crate::state_service::oracle::neofs::auth::sign_neofs_sha512;
    use neo_cryptography::Secp256r1Crypto;
    use neo_wallets::KeyPair;

    #[test]
    fn verifies_neofs_signature_from_core_signing_path() {
        let private_key = Secp256r1Crypto::generate_private_key();
        let key = KeyPair::from_private_key(&private_key).expect("test key");
        let data = b"neofs response body";
        let signature = neofs_v2::refs::Signature {
            key: key.compressed_public_key(),
            sign: sign_neofs_sha512(data, &key).expect("neofs signature"),
            scheme: neofs_v2::refs::SignatureScheme::EcdsaSha512 as i32,
        };

        assert!(verify_neofs_signature_bytes(&signature, data));
        assert!(!verify_neofs_signature_bytes(&signature, b"mutated"));
    }

    #[test]
    fn verifies_rfc6979_sha256_and_rejects_mismatched_or_unsupported_schemes() {
        let private_key = Secp256r1Crypto::generate_private_key();
        let key = KeyPair::from_private_key(&private_key).expect("test key");
        let data = b"neofs rfc6979 body";
        let digest = neo_cryptography::Crypto::sha256(data);
        let rfc6979_sig =
            Secp256r1Crypto::sign_prehash_raw(&digest, &private_key).expect("rfc6979 sign");

        let valid = neofs_v2::refs::Signature {
            key: key.compressed_public_key(),
            sign: rfc6979_sig.to_vec(),
            scheme: neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256 as i32,
        };
        assert!(verify_neofs_signature_bytes(&valid, data));
        assert!(!verify_neofs_signature_bytes(&valid, b"tampered"));

        // Scheme-vs-length mismatch must fail closed.
        let wrong_scheme = neofs_v2::refs::Signature {
            key: key.compressed_public_key(),
            sign: rfc6979_sig.to_vec(),
            scheme: neofs_v2::refs::SignatureScheme::EcdsaSha512 as i32,
        };
        assert!(!verify_neofs_signature_bytes(&wrong_scheme, data));

        let sha512_as_sha256 = neofs_v2::refs::Signature {
            key: key.compressed_public_key(),
            sign: sign_neofs_sha512(data, &key).expect("sha512 sig"),
            scheme: neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256 as i32,
        };
        assert!(!verify_neofs_signature_bytes(&sha512_as_sha256, data));

        // Unsupported schemes (N3, WalletConnect, unknown) must fail closed.
        for scheme in [
            neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256WalletConnect as i32,
            neofs_v2::refs::SignatureScheme::N3 as i32,
            99,
        ] {
            let unsupported = neofs_v2::refs::Signature {
                key: key.compressed_public_key(),
                sign: rfc6979_sig.to_vec(),
                scheme,
            };
            assert!(!verify_neofs_signature_bytes(&unsupported, data));
        }
    }
}
