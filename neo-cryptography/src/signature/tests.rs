use super::ecdsa_compat::verify_ecdsa_raw64_with_hash;
use super::secp256k1::{SECP256K1_ORDER, secp256k1_context};
use super::{ECDsa, Ed25519Crypto, NEOFS_ECDSA_SHA512_PREFIX, Secp256k1Crypto, Secp256r1Crypto};
use crate::{Crypto, ECCurve, HashAlgorithm};
use secp256k1::{Message, SecretKey as Secp256k1SecretKey};

/// Half of the secp256r1 group order; an ECDSA signature is low-S when
/// its s component (last 32 bytes, big-endian) is <= this value.
const SECP256R1_HALF_ORDER: [u8; 32] = [
    0x7F, 0xFF, 0xFF, 0xFF, 0x80, 0x00, 0x00, 0x00, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0xDE, 0x73, 0x7D, 0x56, 0xD3, 0x8B, 0xCF, 0x42, 0x79, 0xDC, 0xE5, 0x61, 0x7E, 0x31, 0x92, 0xA8,
];

fn is_low_s(signature: &[u8; 64]) -> bool {
    let s: &[u8] = &signature[32..];
    let half_order: &[u8] = &SECP256R1_HALF_ORDER;
    s <= half_order
}

#[test]
fn secp256r1_signatures_are_low_s() {
    // RFC 6979 nonces are deterministic, so a high-S result would be a
    // fixed property of (key, message). Sample several pairs to make the
    // low-S guarantee explicit.
    for seed in 0u8..16 {
        let mut private_key = [0u8; 32];
        private_key[0] = seed.wrapping_mul(37).wrapping_add(1);
        private_key[31] = seed.wrapping_add(1);

        let message = format!("low-s sample {seed}");
        let signature = Secp256r1Crypto::sign(message.as_bytes(), &private_key).unwrap();
        assert!(
            is_low_s(&signature),
            "sign() produced high-S for seed {seed}"
        );

        let mut digest = Crypto::sha256(message.as_bytes());
        digest.reverse();
        let signature = Secp256r1Crypto::sign_prehash(&digest, &private_key).unwrap();
        assert!(
            is_low_s(&signature),
            "sign_prehash() produced high-S for seed {seed}"
        );
    }
}

#[test]
fn test_secp256k1_operations() {
    let private_key = Secp256k1Crypto::generate_private_key().unwrap();
    let public_key = Secp256k1Crypto::derive_public_key(&private_key).unwrap();
    let message = b"test message";

    let signature = Secp256k1Crypto::sign(message, &private_key).unwrap();
    let is_valid = Secp256k1Crypto::verify(message, &signature, &public_key).unwrap();

    assert!(is_valid);
}

#[test]
fn secp256k1_recovery_matches_the_signer_key_on_both_versions() {
    for seed in 0u8..4 {
        let mut private_key = [0u8; 32];
        private_key[31] = seed.wrapping_add(11);
        let public_key = Secp256k1Crypto::derive_public_key(&private_key).unwrap();
        let message = format!("recovery sample {seed}");
        let message_hash = Crypto::sha256(message.as_bytes());
        let signature = Secp256k1Crypto::sign(message.as_bytes(), &private_key).unwrap();

        // Huyao (V1) and pre-Huyao (V0) agree on well-formed signatures.
        // The 65-byte r||s||v form with v = 27/28 probes both R parities:
        // the two versions must recover identical keys and exactly one
        // parity hits the signer. (The raw 64-byte compact form cannot be
        // used directly: without the parity bit it only decodes to the
        // signer key for even recovery ids.)
        let mut sig65 = [0u8; 65];
        sig65[..64].copy_from_slice(&signature);
        let mut matched = false;
        for v in [27u8, 28] {
            sig65[64] = v;
            let recovered_v1 = Secp256k1Crypto::recover_public_key(&message_hash, &sig65).unwrap();
            let recovered_v0 =
                Secp256k1Crypto::recover_public_key_v0(&message_hash, &sig65).unwrap();
            assert_eq!(recovered_v1, recovered_v0, "seed {seed}");
            matched |= recovered_v1.as_slice() == public_key;
        }
        assert!(matched, "seed {seed}");

        // 64-byte compact form with the parity fused into the top bit of s:
        // exactly one of the two parities recovers the signer key.
        let mut compact = signature;
        let mut matched = false;
        for parity in [0u8, 1] {
            compact[32] = signature[32] | (parity << 7);
            let recovered_v1 =
                Secp256k1Crypto::recover_public_key(&message_hash, &compact).unwrap();
            let recovered_v0 =
                Secp256k1Crypto::recover_public_key_v0(&message_hash, &compact).unwrap();
            assert_eq!(recovered_v1, recovered_v0, "seed {seed}");
            matched |= recovered_v1.as_slice() == public_key;
        }
        assert!(matched, "seed {seed}");
    }
}

#[test]
fn secp256k1_recovery_v1_rejects_invalid_r_s_and_v0_wraps_s() {
    let message = b"order-size probe";
    let mut private_key = [0u8; 32];
    private_key[31] = 23;
    let message_hash = Crypto::sha256(message);
    let signature = Secp256k1Crypto::sign(message, &private_key).unwrap();

    // 65-byte carrier so the raw s bytes reach the R/S validation.
    let mut sig65 = [0u8; 65];
    sig65[..64].copy_from_slice(&signature);
    sig65[64] = 27;

    // Huyao (V1) rejects zero and order-size R/S outright.
    let mut zero_s = sig65;
    zero_s[32..64].fill(0);
    assert!(Secp256k1Crypto::recover_public_key(&message_hash, &zero_s).is_err());

    let mut order_s = sig65;
    order_s[32..64].copy_from_slice(&SECP256K1_ORDER);
    assert!(Secp256k1Crypto::recover_public_key(&message_hash, &order_s).is_err());

    let mut order_r = sig65;
    order_r[..32].copy_from_slice(&SECP256K1_ORDER);
    assert!(Secp256k1Crypto::recover_public_key(&message_hash, &order_r).is_err());

    // Pre-Huyao (V0) wraps order-size S through the modular arithmetic:
    // s = N behaves exactly like s = 0 (srInv = 0) and still yields a key.
    let wrapped = Secp256k1Crypto::recover_public_key_v0(&message_hash, &order_s).unwrap();
    let zeroed = Secp256k1Crypto::recover_public_key_v0(&message_hash, &zero_s).unwrap();
    assert_eq!(wrapped, zeroed);
    assert_eq!(wrapped.len(), 33);
    assert!(wrapped[0] == 2 || wrapped[0] == 3);

    // ...while the order-size r stays unrecoverable (not invertible).
    assert!(Secp256k1Crypto::recover_public_key_v0(&message_hash, &order_r).is_err());
}

#[test]
fn secp256k1_recovery_rejects_bad_lengths_and_recovery_ids() {
    let message_hash = Crypto::sha256(b"length probe");
    assert!(Secp256k1Crypto::recover_public_key(&message_hash, &[0u8; 63]).is_err());
    assert!(Secp256k1Crypto::recover_public_key(&message_hash, &[0u8; 66]).is_err());
    assert!(Secp256k1Crypto::recover_public_key(&[0u8; 31], &[0u8; 65]).is_err());
    assert!(Secp256k1Crypto::recover_public_key_v0(&message_hash, &[0u8; 63]).is_err());
    assert!(Secp256k1Crypto::recover_public_key_v0(&[0u8; 31], &[0u8; 65]).is_err());

    let mut sig = [0u8; 65];
    sig[64] = 31; // normalized recId 4
    assert!(Secp256k1Crypto::recover_public_key(&message_hash, &sig).is_err());
    assert!(Secp256k1Crypto::recover_public_key_v0(&message_hash, &sig).is_err());
    sig[64] = 26; // below the Ethereum range without wrapping to 0..3
    assert!(Secp256k1Crypto::recover_public_key(&message_hash, &sig).is_err());
    assert!(Secp256k1Crypto::recover_public_key_v0(&message_hash, &sig).is_err());
}

#[test]
fn secp256r1_prehash_signs_keccak_digest() {
    let private_key = Secp256r1Crypto::generate_private_key();
    let public_key = Secp256r1Crypto::derive_public_key(&private_key).unwrap();
    let message = b"prehash payload";
    let digest = Crypto::keccak256(message);

    let signature = Secp256r1Crypto::sign_prehash(&digest, &private_key).unwrap();

    assert!(
        verify_ecdsa_raw64_with_hash(
            message,
            &signature,
            &public_key,
            ECCurve::Secp256r1,
            HashAlgorithm::Keccak256,
        )
        .unwrap()
    );
}

#[test]
fn neofs_p256_sha512_signs_and_verifies() {
    let private_key = Secp256r1Crypto::generate_private_key();
    let public_key = Secp256r1Crypto::derive_public_key(&private_key).unwrap();
    let message = b"neofs bearer token";

    let signature = Secp256r1Crypto::sign_neofs_sha512(message, &private_key).unwrap();

    assert_eq!(signature.len(), 65);
    assert_eq!(signature[0], NEOFS_ECDSA_SHA512_PREFIX);
    assert!(Secp256r1Crypto::verify_neofs_sha512(message, &signature, &public_key).unwrap());
}

#[test]
fn neofs_p256_sha512_rejects_mutated_inputs() {
    let private_key = Secp256r1Crypto::generate_private_key();
    let public_key = Secp256r1Crypto::derive_public_key(&private_key).unwrap();
    let message = b"neofs bearer token";
    let signature = Secp256r1Crypto::sign_neofs_sha512(message, &private_key).unwrap();

    assert!(
        !Secp256r1Crypto::verify_neofs_sha512(b"different message", &signature, &public_key)
            .unwrap()
    );

    let mut mutated = signature;
    mutated[64] ^= 0x01;
    assert!(!Secp256r1Crypto::verify_neofs_sha512(message, &mutated, &public_key).unwrap());

    assert!(Secp256r1Crypto::verify_neofs_sha512(message, &signature[..64], &public_key).is_err());
    assert!(Secp256r1Crypto::verify_neofs_sha512(message, &signature, &[0x02]).is_err());
}

#[test]
fn neofs_p256_sha512_preserves_ignored_prefix_behavior() {
    let private_key = Secp256r1Crypto::generate_private_key();
    let public_key = Secp256r1Crypto::derive_public_key(&private_key).unwrap();
    let message = b"neofs bearer token";
    let mut signature = Secp256r1Crypto::sign_neofs_sha512(message, &private_key).unwrap();
    signature[0] = 0xff;

    assert!(Secp256r1Crypto::verify_neofs_sha512(message, &signature, &public_key).unwrap());
}

#[test]
fn neofs_p256_sha512_rejects_regular_p256_signature() {
    let private_key = Secp256r1Crypto::generate_private_key();
    let public_key = Secp256r1Crypto::derive_public_key(&private_key).unwrap();
    let message = b"neofs bearer token";
    let signature = Secp256r1Crypto::sign(message, &private_key).unwrap();
    let mut neofs_shaped_signature = [0u8; 65];
    neofs_shaped_signature[0] = NEOFS_ECDSA_SHA512_PREFIX;
    neofs_shaped_signature[1..].copy_from_slice(&signature);

    assert!(
        !Secp256r1Crypto::verify_neofs_sha512(message, &neofs_shaped_signature, &public_key)
            .unwrap()
    );
}

#[test]
fn p256_verify_uses_decompression_cache_and_matches_verify_prehash() {
    let private_key = Secp256r1Crypto::generate_private_key();
    let public_key = Secp256r1Crypto::derive_public_key(&private_key).unwrap();
    let message = b"neo-n3 cached p256 verification";
    let digest = Crypto::sha256(message);
    let low_s_sig = Secp256r1Crypto::sign(message, &private_key).unwrap();
    let raw_sig = Secp256r1Crypto::sign_prehash_raw(&digest, &private_key).unwrap();

    // First call populates compressed->uncompressed cache; second hits it.
    assert!(Secp256r1Crypto::verify(message, &low_s_sig, &public_key).unwrap());
    assert!(Secp256r1Crypto::verify(message, &low_s_sig, &public_key).unwrap());
    assert!(Secp256r1Crypto::verify(message, &raw_sig, &public_key).unwrap());
    assert_eq!(
        Secp256r1Crypto::verify(message, &raw_sig, &public_key).unwrap(),
        Secp256r1Crypto::verify_prehash(&digest, &raw_sig, &public_key).unwrap()
    );
    assert!(Crypto::verify_signature_secp256r1(
        message,
        &raw_sig,
        &public_key
    ));
    let mut off_curve_pk = [0xFFu8; 33];
    off_curve_pk[0] = 0x02;
    assert!(Secp256r1Crypto::verify(message, &low_s_sig, &off_curve_pk).is_err());
}

#[test]
fn verify_ecdsa_supports_65_byte_secp256k1_and_rejects_unsupported_hash() {
    let priv_key = Secp256k1Crypto::generate_private_key().unwrap();
    let secp = secp256k1::Secp256k1::new();
    let sk = secp256k1::SecretKey::from_slice(&priv_key).unwrap();
    let pk65 = secp256k1::PublicKey::from_secret_key(&secp, &sk).serialize_uncompressed();
    let message = b"secp256k1-uncompressed";
    let sig = Secp256k1Crypto::sign(message, &priv_key).unwrap();

    assert!(Crypto::verify_signature_with_curve(
        message,
        &sig,
        &pk65,
        &ECCurve::Secp256k1,
        HashAlgorithm::Sha256,
    ));
    assert!(
        verify_ecdsa_raw64_with_hash(
            message,
            &sig,
            &pk65,
            ECCurve::Secp256k1,
            HashAlgorithm::Sha512,
        )
        .is_err()
    );
}

#[test]
fn secp256k1_verify_accepts_high_s_signatures_on_sha256_and_keccak256() {
    use k256::elliptic_curve::PrimeField;
    let priv_key = Secp256k1Crypto::generate_private_key().unwrap();
    let pub_key = Secp256k1Crypto::derive_public_key(&priv_key).unwrap();
    let message = b"neo-secp256k1-high-s";

    let flip_high_s = |sig: [u8; 64]| -> [u8; 64] {
        let s_bytes: [u8; 32] = sig[32..64].try_into().unwrap();
        let s_scalar = Option::<k256::Scalar>::from(k256::Scalar::from_repr(s_bytes.into()))
            .expect("valid scalar");
        let high_s = (-s_scalar).to_bytes();
        let mut flipped = sig;
        flipped[32..64].copy_from_slice(&high_s);
        flipped
    };

    let sha_sig = flip_high_s(Secp256k1Crypto::sign(message, &priv_key).unwrap());
    assert!(Secp256k1Crypto::verify(message, &sha_sig, &pub_key).unwrap());
    assert!(
        verify_ecdsa_raw64_with_hash(
            message,
            &sha_sig,
            &pub_key,
            ECCurve::Secp256k1,
            HashAlgorithm::Sha256,
        )
        .unwrap()
    );

    let keccak_digest = Crypto::keccak256(message);
    let msg = Message::from_digest_slice(&keccak_digest).unwrap();
    let sk = Secp256k1SecretKey::from_slice(&priv_key).unwrap();
    let keccak_sig = flip_high_s(
        secp256k1_context()
            .sign_ecdsa(&msg, &sk)
            .serialize_compact(),
    );
    assert!(
        verify_ecdsa_raw64_with_hash(
            message,
            &keccak_sig,
            &pub_key,
            ECCurve::Secp256k1,
            HashAlgorithm::Keccak256,
        )
        .unwrap()
    );
}

#[test]
fn ed25519_verify_matches_bouncycastle_speccheck_vectors() {
    let decode_32 = |h: &str| -> [u8; 32] { hex::decode(h).unwrap().try_into().unwrap() };
    let decode_64 = |h: &str| -> [u8; 64] { hex::decode(h).unwrap().try_into().unwrap() };

    // C# `ed25519-speccheck.json` vectors #0..#11 evaluated against BouncyCastle 2.7.0.
    // Vector #0 & #1: small-order public key -> Err
    assert!(
        Ed25519Crypto::verify(
            &hex::decode("8c93255d71dcab10e8f379c26200f3c7bd5f09d9bc3068d3ef4edeb4853022b6")
                .unwrap(),
            &decode_64(
                "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a\
                 0000000000000000000000000000000000000000000000000000000000000000"
            ),
            &decode_32("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa"),
        )
        .is_err()
    );

    // Vector #2: small-order R accepted by BouncyCastle -> Ok(true)
    let msg =
        hex::decode("aebf3f2601a0c8c5d39cc7d8911642f740b78168218da8471772b35f9d35b9ab").unwrap();
    let pk = decode_32("f7badec5b8abeaf699583992219b7b223f1df3fbbea919844e3f7c554a43dd43");
    let sig = decode_64(
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa\
         8c4bd45aecaca5b24fb97bc10ac27ac8751a7dfe1baff8b953ec9f5833ca260e",
    );
    assert!(Ed25519Crypto::verify(&msg, &sig, &pk).unwrap());
    assert!(crate::ecc::verify_ed25519(&pk, &msg, &sig).unwrap());

    // Vectors #3, #4, #5: mixed-order public key A accepted via cofactored check -> Ok(true)
    let mixed_pk = decode_32("cdb267ce40c5cd45306fa5d2f29731459387dbf9eb933b7bd5aed9a765b88d4d");
    for (m, s) in [
        (
            "9bd9f44f4dcc75bd531b56b2cd280b0bb38fc1cd6d1230e14861d861de092e79",
            "9046a64750444938de19f227bb80485e92b83fdb4b6506c160484c016cc1852f\
             87909e14428a7a1d62e9f22f3d3ad7802db02eb2e688b6c52fcd6648a98bd009",
        ),
        (
            "e47d62c63f830dc7a6851a0b1f33ae4bb2f507fb6cffec4011eaccd55b53f56c",
            "160a1cb0dc9c0258cd0a7d23e94d8fa878bcb1925f2c64246b2dee1796bed512\
             5ec6bc982a269b723e0668e540911a9a6a58921d6925e434ab10aa7940551a09",
        ),
        (
            "e47d62c63f830dc7a6851a0b1f33ae4bb2f507fb6cffec4011eaccd55b53f56c",
            "21122a84e0b5fca4052f5b1235c80a537878b38f3142356b2c2384ebad4668b7\
             e40bc836dac0f71076f9abe3a53f9c03c1ceeeddb658d0030494ace586687405",
        ),
    ] {
        assert!(Ed25519Crypto::verify(&hex::decode(m).unwrap(), &decode_64(s), &mixed_pk).unwrap());
    }

    // Vector #8 & #9: non-canonical R (x == 0, sign == 1) -> Ok(false)
    for s in [
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\
         03be9678ac102edcd92b0210bb34d7428d12ffc5df5f37e359941266a4e35f0f",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\
         ca8c5b64cd208982aa38d4936621a4775aa233aa0505711d8fdcfdaa943d4908",
    ] {
        let m8 = hex::decode("9bedc267423725d473888631ebf45988bad3db83851ee85c85e241a07d148b41")
            .unwrap();
        assert!(!Ed25519Crypto::verify(&m8, &decode_64(s), &pk).unwrap());
    }

    // Non-canonical R (y >= p) -> Ok(false)
    let mut non_canonical_r_sig = [0u8; 64];
    non_canonical_r_sig[0] = 0xf0;
    non_canonical_r_sig[1..31].fill(0xff);
    non_canonical_r_sig[31] = 0x7f;
    assert!(!Ed25519Crypto::verify(b"msg", &non_canonical_r_sig, &pk).unwrap());

    // S >= L -> Ok(false)
    let mut big_s_sig = sig;
    big_s_sig[32..].fill(0xff);
    assert!(!Ed25519Crypto::verify(&msg, &big_s_sig, &pk).unwrap());

    // Vector #10 & #11: non-canonical public key -> Err
    let non_canon_a = decode_32("ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");
    let sig10 = decode_64(
        "a9d55260f765261eb9b84e106f665e00b867287a761990d7135963ee0a7d59dc\
         a5bb704786be79fc476f91d3f3f89b03984d8068dcf1bb7dfc6637b45450ac04",
    );
    assert!(Ed25519Crypto::verify(b"m", &sig10, &non_canon_a).is_err());

    // C# `UT_CryptoLib.TestVerifyWithEd25519`: small-order public key must be Err.
    let small_order_pk =
        decode_32("d65a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
    assert!(Ed25519Crypto::verify(b"msg", &[0u8; 64], &small_order_pk).is_err());

    // Non-canonical y = p + 3 (2^255 - 16) must be Err.
    let mut non_canonical_pk = [0xffu8; 32];
    non_canonical_pk[0] = 0xf0;
    non_canonical_pk[31] = 0x7f;
    assert!(Ed25519Crypto::verify(b"msg", &[0u8; 64], &non_canonical_pk).is_err());
}

#[test]
fn secp256_rejects_compact_sec1_tag_0x05_everywhere() {
    let compressed_r1 = [
        0x02, 0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87,
        0x0b, 0x07, 0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16,
        0xf8, 0x17, 0x98,
    ];
    let mut compact_r1 = compressed_r1;
    compact_r1[0] = 0x05;

    assert!(crate::ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &compact_r1).is_err());
    assert!(crate::ECPoint::from_bytes_with_curve(ECCurve::Secp256k1, &compact_r1).is_err());
    assert!(crate::ecc::verify_signature_secp256r1(&compact_r1, b"m", &[1u8; 64]).is_err());
    assert!(crate::ecc::verify_signature_secp256k1(&compact_r1, b"m", &[1u8; 64]).is_err());
    assert!(Secp256r1Crypto::verify_prehash(&[0u8; 32], &[1u8; 64], &compact_r1).is_err());
    assert!(
        verify_ecdsa_raw64_with_hash(
            b"m",
            &[1u8; 64],
            &compact_r1,
            ECCurve::Secp256r1,
            HashAlgorithm::Keccak256,
        )
        .is_err()
    );
}

#[test]
fn secp256k1_verify_rejects_hybrid_sec1_public_keys() {
    let priv_key = Secp256k1Crypto::generate_private_key().unwrap();
    let pub_key = Secp256k1Crypto::derive_public_key(&priv_key).unwrap();
    let message = b"neo-secp256k1-hybrid";
    let sig = Secp256k1Crypto::sign(message, &priv_key).unwrap();

    let uncompressed = crate::ECPoint::from_bytes_with_curve(ECCurve::Secp256k1, &pub_key)
        .unwrap()
        .encode_point(false)
        .unwrap();
    let mut hybrid = uncompressed.clone();
    hybrid[0] = if (uncompressed[64] & 1) == 1 {
        0x07
    } else {
        0x06
    };

    assert!(!Crypto::verify_signature_with_curve(
        message,
        &sig,
        &hybrid,
        &ECCurve::Secp256k1,
        HashAlgorithm::Sha256,
    ));
}

#[test]
fn secp256k1_verify_accepts_uncompressed_65_byte_public_key() {
    let priv_key = Secp256k1Crypto::generate_private_key().unwrap();
    let pub_key = Secp256k1Crypto::derive_public_key(&priv_key).unwrap();
    let message = b"neo-secp256k1-uncompressed";
    let sig = Secp256k1Crypto::sign(message, &priv_key).unwrap();

    let uncompressed = crate::ECPoint::from_bytes_with_curve(ECCurve::Secp256k1, &pub_key)
        .unwrap()
        .encode_point(false)
        .unwrap();
    assert_eq!(uncompressed.len(), 65);
    assert_eq!(uncompressed[0], 0x04);

    assert!(
        ECDsa::verify(message, &sig, &uncompressed, ECCurve::Secp256k1).unwrap(),
        "ECDsa::verify must accept valid 65-byte uncompressed secp256k1 public keys"
    );
}

#[test]
fn secp256r1_verify_rejects_zero_and_out_of_range_scalars() {
    let priv_key = Secp256r1Crypto::generate_private_key();
    let pub_key = Secp256r1Crypto::derive_public_key(&priv_key).unwrap();
    let message = b"neo-secp256r1-scalar-bounds";
    let valid = Secp256r1Crypto::sign(message, &priv_key).unwrap();
    assert!(Secp256r1Crypto::verify(message, &valid, &pub_key).unwrap());

    let p256_order_be: [u8; 32] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xBC, 0xE6, 0xFA, 0xAD, 0xA7, 0x17, 0x9E, 0x84, 0xF3, 0xB9, 0xCA, 0xC2, 0xFC, 0x63,
        0x25, 0x51,
    ];

    let mut zero_r = valid;
    zero_r[..32].fill(0);
    assert!(Secp256r1Crypto::verify(message, &zero_r, &pub_key).is_err());

    let mut zero_s = valid;
    zero_s[32..].fill(0);
    assert!(Secp256r1Crypto::verify(message, &zero_s, &pub_key).is_err());

    let mut order_r = valid;
    order_r[..32].copy_from_slice(&p256_order_be);
    assert!(Secp256r1Crypto::verify(message, &order_r, &pub_key).is_err());

    let mut order_s = valid;
    order_s[32..].copy_from_slice(&p256_order_be);
    assert!(Secp256r1Crypto::verify(message, &order_s, &pub_key).is_err());
}
