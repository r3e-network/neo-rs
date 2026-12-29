//! The two secp256r1 verification entry points of `neo-cryptography` must accept
//! exactly the same signatures: `verify` checks with `ring` and needs the
//! message, `verify_prehash` checks with the p256 crate and needs its digest.

use neo_cryptography::{Crypto, Secp256r1Crypto};

/// P-256 group order.
const ORDER: [u8; 32] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0xBC, 0xE6, 0xFA, 0xAD, 0xA7, 0x17, 0x9E, 0x84, 0xF3, 0xB9, 0xCA, 0xC2, 0xFC, 0x63, 0x25, 0x51,
];

fn key_pair() -> ([u8; 32], Vec<u8>) {
    let private_key = Secp256r1Crypto::generate_private_key();
    let public_key = Secp256r1Crypto::derive_public_key(&private_key).expect("derive public key");
    (*private_key, public_key)
}

fn sign(message: &[u8], private_key: &[u8; 32]) -> [u8; 64] {
    Secp256r1Crypto::sign(message, private_key).expect("sign")
}

/// `(order - s) mod order`, the high-S twin of a low-S signature.
fn high_s(signature: &[u8; 64]) -> [u8; 64] {
    use num_bigint::{BigInt, Sign};
    let modulus = BigInt::from_bytes_be(Sign::Plus, &ORDER);
    let s = BigInt::from_bytes_be(Sign::Plus, &signature[32..]);
    let high = (&modulus - &s) % &modulus;
    let (_, bytes) = high.to_bytes_be();
    let mut out = *signature;
    out[32..].fill(0);
    out[64 - bytes.len()..].copy_from_slice(&bytes);
    out
}

fn assert_backends_agree(message: &[u8], signature: &[u8; 64], public_key: &[u8], expected: bool) {
    let via_ring = Secp256r1Crypto::verify(message, signature, public_key);
    let via_p256 = Secp256r1Crypto::verify_prehash(&Crypto::sha256(message), signature, public_key);
    assert_eq!(via_ring, Ok(expected), "ring backend");
    assert_eq!(via_p256, Ok(expected), "p256 backend");
}

#[test]
fn backends_agree_on_valid_signatures() {
    for length in [0, 1, 36, 1_000] {
        let (private_key, public_key) = key_pair();
        let message = vec![7u8; length];
        assert_backends_agree(&message, &sign(&message, &private_key), &public_key, true);
    }
}

#[test]
fn backends_agree_on_random_inputs() {
    use rand::RngCore;
    let mut rng = rand::thread_rng();
    for _ in 0..32 {
        let (private_key, public_key) = key_pair();
        let mut message = vec![0u8; (rng.next_u32() % 200) as usize];
        rng.fill_bytes(&mut message);
        let signature = sign(&message, &private_key);
        assert_backends_agree(&message, &signature, &public_key, true);

        for _ in 0..8 {
            let mut garbage = [0u8; 64];
            rng.fill_bytes(&mut garbage);
            assert_backends_match(&message, &garbage, &public_key);
        }
    }
}

#[test]
fn backends_agree_on_rejected_signatures() {
    let (private_key, public_key) = key_pair();
    let (_, stranger) = key_pair();
    let message = b"neo-rs secp256r1 verification backend";
    let signature = sign(message, &private_key);

    // Another message.
    assert_backends_agree(b"another message", &signature, &public_key, false);
    // Another key.
    assert_backends_agree(message, &signature, &stranger, false);
    // Every byte of `r` and `s` flipped.
    for byte in [0usize, 31, 32, 63] {
        let mut tampered = signature;
        tampered[byte] ^= 1;
        assert_backends_agree(message, &tampered, &public_key, false);
    }
    // Zero and order-size components: a signature that is not even
    // well-formed. Both entry points report it the same way, and neither
    // accepts it.
    let mut zero = signature;
    zero[..32].fill(0);
    assert_backends_match(message, &zero, &public_key);
    let mut oversized = signature;
    oversized[..32].copy_from_slice(&ORDER);
    assert_backends_match(message, &oversized, &public_key);
    let mut all_ones = [0xff; 64];
    all_ones[..32].copy_from_slice(&signature[..32]);
    assert_backends_match(message, &all_ones, &public_key);
}

/// Both entry points return the same verdict, and it is not a verification.
fn assert_backends_match(message: &[u8], signature: &[u8; 64], public_key: &[u8]) {
    let via_ring = Secp256r1Crypto::verify(message, signature, public_key);
    let via_p256 = Secp256r1Crypto::verify_prehash(&Crypto::sha256(message), signature, public_key);
    assert_eq!(via_ring, via_p256, "ring and p256 backends");
    assert_ne!(via_ring, Ok(true), "malformed signature verified");
}

#[test]
fn backends_agree_on_high_s_signature() {
    let (private_key, public_key) = key_pair();
    let message = b"malleable twin";
    let low = sign(message, &private_key);
    let high = high_s(&low);
    assert_ne!(low, high);

    let expected = Secp256r1Crypto::verify_prehash(&Crypto::sha256(message), &high, &public_key)
        .expect("high-S is a well-formed signature");
    assert_backends_agree(message, &high, &public_key, expected);

    // The high-S twin of an unrelated signature stays invalid.
    let (_, stranger) = key_pair();
    assert_backends_agree(message, &high, &stranger, false);
}

#[test]
fn backends_agree_on_uncompressed_keys() {
    use p256::elliptic_curve::sec1::ToSec1Point;
    let (private_key, public_key) = key_pair();
    let uncompressed = p256::PublicKey::from_sec1_bytes(&public_key)
        .expect("decode")
        .to_sec1_point(false)
        .as_bytes()
        .to_vec();
    let message = b"uncompressed public key";
    let signature = sign(message, &private_key);

    assert_eq!(
        Secp256r1Crypto::verify(message, &signature, &uncompressed),
        Ok(true)
    );
    assert_eq!(
        Secp256r1Crypto::verify_prehash(&Crypto::sha256(message), &signature, &uncompressed),
        Ok(true)
    );
}

#[test]
fn backends_report_unusable_keys_the_same_way() {
    let (private_key, public_key) = key_pair();
    let message = b"key encoding";
    let signature = sign(message, &private_key);

    // A compressed encoding whose x coordinate is not on the curve.
    let mut off_curve = public_key.clone();
    off_curve[1..].fill(0xff);
    assert!(
        p256::PublicKey::from_sec1_bytes(&off_curve).is_err(),
        "x = 2^256 - 1 is not on the curve"
    );
    let mut hybrid = vec![0x06];
    hybrid.extend_from_slice(&public_key[1..]);

    for key in [
        Vec::new(),
        vec![0x00; 33],
        vec![0x01; 33],
        vec![0x04; 65],
        off_curve,
        hybrid,
        public_key[..32].to_vec(),
    ] {
        assert!(
            matches!(
                Secp256r1Crypto::verify(message, &signature, &key),
                Err(neo_cryptography::CryptoError::InvalidKey { .. })
            ),
            "ring backend must reject key {key:x?} as a key error"
        );
        assert!(
            matches!(
                Secp256r1Crypto::verify_prehash(&Crypto::sha256(message), &signature, &key),
                Err(neo_cryptography::CryptoError::InvalidKey { .. })
            ),
            "p256 backend must reject key {key:x?} as a key error"
        );
    }
}

/// Timing of both backends.
///
/// `cargo test --release -p neo-cryptography --test ecdsa_verify_backends -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_secp256r1_verify_backends() {
    fn time(label: &str, iterations: usize, mut operation: impl FnMut()) {
        let started = std::time::Instant::now();
        for _ in 0..iterations {
            operation();
        }
        let micros = started.elapsed().as_secs_f64() / iterations as f64 * 1e6;
        println!("{label}: {micros:.1} us");
    }

    let (private_key, public_key) = key_pair();
    let (_, stranger) = key_pair();
    let message = [3u8; 36];
    let signature = sign(&message, &private_key);

    time("verify (ring), valid", 5_000, || {
        let _ = Secp256r1Crypto::verify(&message, &signature, &public_key);
    });
    time("verify (ring), wrong key", 5_000, || {
        let _ = Secp256r1Crypto::verify(&message, &signature, &stranger);
    });
    time("verify_prehash (p256), valid", 2_000, || {
        let _ = Secp256r1Crypto::verify_prehash(&Crypto::sha256(&message), &signature, &public_key);
    });
    time("verify_prehash (p256), wrong key", 2_000, || {
        let _ = Secp256r1Crypto::verify_prehash(&Crypto::sha256(&message), &signature, &stranger);
    });
}
