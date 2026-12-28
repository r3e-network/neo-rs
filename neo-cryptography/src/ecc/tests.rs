use super::ordering::compare_compressed_short_weierstrass;
use super::point::{VALIDATED_P256_POINT_CAP, validated_p256_points};
use super::{ECCurve, ECPoint, generate_keypair, verify_signature, verify_signature_secp256r1};
#[cfg(feature = "extra-curves")]
use super::{verify_ed25519, verify_signature_secp256k1};
#[cfg(feature = "extra-curves")]
use ed25519_dalek::SigningKey as Ed25519SigningKey;
#[cfg(feature = "extra-curves")]
use k256::ecdsa::{Signature as K256Signature, SigningKey as K256SigningKey};
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature as P256Signature, SigningKey as P256SigningKey};
use p256::elliptic_curve::sec1::ToSec1Point as _;
use std::cmp::Ordering;

fn scalar(value: u8) -> [u8; 32] {
    let mut bytes = [0u8; 32];
    bytes[31] = value;
    bytes
}

fn p256_signing_key() -> P256SigningKey {
    P256SigningKey::from_bytes(&p256::FieldBytes::from(scalar(1))).unwrap()
}

#[cfg(feature = "extra-curves")]
fn k256_signing_key() -> K256SigningKey {
    K256SigningKey::from_bytes(&k256::FieldBytes::from(scalar(2))).unwrap()
}

#[cfg(feature = "extra-curves")]
fn ed25519_signing_key() -> Ed25519SigningKey {
    Ed25519SigningKey::from_bytes(&[7u8; 32])
}

#[test]
fn test_ec_curve_sizes() {
    assert_eq!(ECCurve::Secp256r1.compressed_size(), 33);
    assert_eq!(ECCurve::Secp256k1.compressed_size(), 33);
    assert_eq!(ECCurve::Ed25519.compressed_size(), 32);

    assert_eq!(ECCurve::Secp256r1.uncompressed_size(), 65);
    assert_eq!(ECCurve::Secp256k1.uncompressed_size(), 65);
    assert_eq!(ECCurve::Ed25519.uncompressed_size(), 32);
}

static VALIDATED_P256_POINTS_TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[test]
fn validated_p256_point_is_reused_and_matches_the_decoded_form() {
    let _guard = VALIDATED_P256_POINTS_TEST_LOCK.lock();
    validated_p256_points().clear();
    let signing_key = p256_signing_key();
    let affine = *signing_key.verifying_key().as_affine();
    let uncompressed = affine.to_sec1_point(false);
    let compressed = affine.to_sec1_point(true);

    // The first decode validates the uncompressed form and stores its
    // compressed encoding.
    let first = ECPoint::new(ECCurve::Secp256r1, uncompressed.as_bytes().to_vec()).unwrap();
    assert_eq!(first.as_bytes(), compressed.as_bytes());
    let compressed_key: [u8; 33] = compressed.as_bytes().try_into().unwrap();
    assert!(validated_p256_points().contains_key(&compressed_key));

    // Both input forms now take the remembered path and decode identically.
    for raw in [
        uncompressed.as_bytes().to_vec(),
        compressed.as_bytes().to_vec(),
    ] {
        let point = ECPoint::new(ECCurve::Secp256r1, raw).unwrap();
        assert_eq!(point, first);
        assert_eq!(point.as_bytes(), compressed.as_bytes());
        assert!(point.is_on_curve());
    }
}

#[test]
fn invalid_p256_points_are_never_remembered() {
    let _guard = VALIDATED_P256_POINTS_TEST_LOCK.lock();
    validated_p256_points().clear();
    let valid = p256_signing_key()
        .verifying_key()
        .to_sec1_point(true)
        .as_bytes()
        .to_vec();
    // The tag is kept but X is replaced by a value with no curve point.
    let mut invalid = valid.clone();
    invalid[1..].fill(0xFF);

    assert!(ECPoint::new(ECCurve::Secp256r1, invalid.clone()).is_err());
    assert!(ECPoint::new(ECCurve::Secp256r1, invalid.clone()).is_err());
    let invalid_arr: [u8; 33] = invalid.as_slice().try_into().unwrap();
    assert!(!validated_p256_points().contains_key(&invalid_arr));

    let mut bad_tag = valid.clone();
    bad_tag[0] = 0x04;
    assert!(ECPoint::new(ECCurve::Secp256r1, bad_tag.clone()).is_err());
    let bad_tag_arr: [u8; 33] = bad_tag.as_slice().try_into().unwrap();
    assert!(!validated_p256_points().contains_key(&bad_tag_arr));
}

#[test]
fn validated_p256_point_set_stays_bounded() {
    let _guard = VALIDATED_P256_POINTS_TEST_LOCK.lock();
    validated_p256_points().clear();
    let mut bytes = [0u8; 32];
    for scalar_value in 1..=(VALIDATED_P256_POINT_CAP as u32 + 3) {
        bytes[28..].copy_from_slice(&scalar_value.to_be_bytes());
        let compressed = P256SigningKey::from_bytes(&p256::FieldBytes::from(bytes))
            .unwrap()
            .verifying_key()
            .to_sec1_point(true);
        let point = ECPoint::new(ECCurve::Secp256r1, compressed.as_bytes().to_vec()).unwrap();
        assert_eq!(point.as_bytes(), compressed.as_bytes());
        assert!(validated_p256_points().len() <= VALIDATED_P256_POINT_CAP);
    }
}

#[test]
fn test_ec_point_creation() {
    let signing_key = p256_signing_key();
    let pub_bytes = signing_key
        .verifying_key()
        .to_sec1_point(true)
        .as_bytes()
        .to_vec();
    let point = ECPoint::new(ECCurve::Secp256r1, pub_bytes.clone()).unwrap();
    assert_eq!(point.curve(), ECCurve::Secp256r1);
    assert_eq!(point.as_bytes(), pub_bytes.as_slice());
    assert!(point.is_on_curve());
}

#[test]
fn test_ec_point_invalid_prefix() {
    let mut data = vec![0x04]; // Invalid prefix for compressed
    data.extend_from_slice(&[0xAA; 32]);
    let result = ECPoint::new(ECCurve::Secp256r1, data);
    assert!(result.is_err());
}

#[test]
fn test_ec_point_invalid_size() {
    let data = vec![0x02; 20]; // Wrong size
    let result = ECPoint::new(ECCurve::Secp256r1, data);
    assert!(result.is_err());
}

#[test]
fn test_ec_point_infinity() {
    let infinity = ECPoint::infinity(ECCurve::Secp256r1);
    assert!(infinity.is_infinity());
    assert!(!infinity.is_on_curve());
}

#[test]
fn test_ec_point_decode_compressed() {
    let signing_key = p256_signing_key();
    let compressed = signing_key
        .verifying_key()
        .to_sec1_point(true)
        .as_bytes()
        .to_vec();
    let point = ECPoint::from_bytes(&compressed).unwrap();
    assert_eq!(point.curve(), ECCurve::Secp256r1);
    assert!(point.is_on_curve());
}

#[test]
fn test_ec_point_from_uncompressed() {
    let signing_key = p256_signing_key();
    let uncompressed = signing_key
        .verifying_key()
        .to_sec1_point(false)
        .as_bytes()
        .to_vec();
    let point = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &uncompressed).unwrap();
    assert_eq!(point.as_bytes().len(), ECCurve::Secp256r1.compressed_size());
    assert!(point.is_on_curve());
}

#[test]
fn test_ec_point_ordering() {
    let first = p256_signing_key();
    let second = P256SigningKey::from_bytes(&p256::FieldBytes::from(scalar(3))).unwrap();

    let point1 = ECPoint::new(
        ECCurve::Secp256r1,
        first
            .verifying_key()
            .to_sec1_point(true)
            .as_bytes()
            .to_vec(),
    )
    .unwrap();
    let point2 = ECPoint::new(
        ECCurve::Secp256r1,
        second
            .verifying_key()
            .to_sec1_point(true)
            .as_bytes()
            .to_vec(),
    )
    .unwrap();

    assert_ne!(point1, point2);
    assert_eq!(
        point1.cmp(&point2),
        point1.as_bytes().cmp(point2.as_bytes())
    );
}

#[test]
fn test_ec_point_ordering_matches_x_then_y_for_negated_pairs() {
    // Every pair (x, y) and (x, p - y) shares X and differs only in the tag,
    // which is the one case the compressed form cannot order on its own.
    let mut points = Vec::new();
    for scalar_value in 1..=40u8 {
        let signing_key =
            P256SigningKey::from_bytes(&p256::FieldBytes::from(scalar(scalar_value))).unwrap();
        let affine = *signing_key.verifying_key().as_affine();
        for candidate in [affine, -affine] {
            let uncompressed = candidate.to_sec1_point(false);
            let raw = uncompressed.as_bytes().to_vec();
            let point = ECPoint::new(ECCurve::Secp256r1, raw.clone()).unwrap();
            points.push((point, raw));
        }
    }
    assert!(points.windows(2).any(|pair| {
        pair[0].1[1..33] == pair[1].1[1..33] && pair[0].0.cmp(&pair[1].0) != Ordering::Equal
    }));

    for (left, left_raw) in &points {
        for (right, right_raw) in &points {
            let reference = left_raw[1..33]
                .cmp(&right_raw[1..33])
                .then_with(|| left_raw[33..65].cmp(&right_raw[33..65]));
            assert_eq!(left.cmp(right), reference, "{left:?} vs {right:?}");
        }
    }

    let infinity = ECPoint::infinity(ECCurve::Secp256r1);
    assert_eq!(infinity.cmp(&points[0].0), Ordering::Less);
    assert_eq!(infinity.cmp(&infinity), Ordering::Equal);
}

#[test]
fn test_compressed_ordering_defers_what_it_cannot_decide() {
    let key = |value: u8| {
        P256SigningKey::from_bytes(&p256::FieldBytes::from(scalar(value)))
            .unwrap()
            .verifying_key()
            .to_sec1_point(true)
            .as_bytes()
            .to_vec()
    };
    let first = key(1);
    let second = key(2);
    let negated = {
        let mut bytes = first.clone();
        bytes[0] ^= 0x01;
        bytes
    };

    assert_eq!(
        compare_compressed_short_weierstrass(&first, &second),
        Some(first[1..].cmp(&second[1..]))
    );
    assert_eq!(
        compare_compressed_short_weierstrass(&first, &first),
        Some(Ordering::Equal)
    );
    // Same X, different parity: only the decompressing comparison knows Y.
    assert_eq!(compare_compressed_short_weierstrass(&first, &negated), None);
    // Infinity and non-canonical storage forms are never decided here.
    assert_eq!(compare_compressed_short_weierstrass(&[0x00], &[0x00]), None);
    let mut uncompressed_prefix = first.clone();
    uncompressed_prefix[0] = 0x04;
    assert_eq!(
        compare_compressed_short_weierstrass(&uncompressed_prefix, &first),
        None
    );
}

#[test]
fn test_verify_secp256r1_signature() {
    let signing_key = p256_signing_key();
    let pub_bytes = signing_key
        .verifying_key()
        .to_sec1_point(true)
        .as_bytes()
        .to_vec();
    let message = b"neo-secp256r1";
    let signature: P256Signature = signing_key.sign(message);
    let signature_bytes = signature.to_bytes();

    assert!(verify_signature_secp256r1(&pub_bytes, message, signature_bytes.as_slice()).unwrap());

    // Ensure a valid 64-byte raw signature whose first byte happens to be 0x30
    // is NOT misparsed as ASN.1 DER.
    let mut found_0x30 = false;
    for i in 0u32..4096 {
        let msg = format!("neo-0x30-probe-{i}");
        let sig: P256Signature = signing_key.sign(msg.as_bytes());
        let raw = sig.to_bytes();
        if raw[0] == 0x30 {
            assert!(
                verify_signature_secp256r1(&pub_bytes, msg.as_bytes(), raw.as_slice()).unwrap()
            );
            found_0x30 = true;
            break;
        }
    }
    assert!(
        found_0x30,
        "expected at least one 0x30-prefixed raw signature"
    );

    let mut bad_sig = signature_bytes;
    bad_sig[0] ^= 0x01;
    assert!(!verify_signature_secp256r1(&pub_bytes, message, &bad_sig).unwrap());
}

#[cfg(feature = "extra-curves")]
#[test]
fn test_verify_secp256k1_signature() {
    let signing_key = k256_signing_key();
    let pub_bytes = signing_key
        .verifying_key()
        .to_sec1_point(true)
        .as_bytes()
        .to_vec();
    let message = b"neo-secp256k1";
    let signature: K256Signature = signing_key.sign(message);
    let signature_bytes = signature.to_bytes();

    assert!(verify_signature_secp256k1(&pub_bytes, message, signature_bytes.as_slice()).unwrap());

    let mut bad_sig = signature_bytes;
    bad_sig[0] ^= 0x01;
    assert!(!verify_signature_secp256k1(&pub_bytes, message, &bad_sig).unwrap());

    let s_bytes: [u8; 32] = signature_bytes[32..64].try_into().unwrap();
    let s_scalar =
        Option::<k256::Scalar>::from(k256::elliptic_curve::PrimeField::from_repr(s_bytes.into()))
            .expect("valid scalar");
    let high_s = (-s_scalar).to_bytes();
    let mut high_s_sig = signature_bytes;
    high_s_sig[32..64].copy_from_slice(&high_s);
    assert!(verify_signature_secp256k1(&pub_bytes, message, high_s_sig.as_slice()).unwrap());
}

#[cfg(feature = "extra-curves")]
#[test]
fn test_verify_ed25519_signature() {
    let signing_key = ed25519_signing_key();
    let verifying_key = signing_key.verifying_key();
    let message = b"neo-ed25519";
    let signature = signing_key.sign(message);

    assert!(verify_ed25519(&verifying_key.to_bytes(), message, &signature.to_bytes()).unwrap());

    let mut bad_sig = signature.to_bytes();
    bad_sig[0] ^= 0x01;
    assert!(!verify_ed25519(&verifying_key.to_bytes(), message, &bad_sig).unwrap());
}

#[cfg(feature = "extra-curves")]
#[test]
fn test_ed25519_identity_and_small_order() {
    let id = ECPoint::infinity(ECCurve::Ed25519);
    assert!(id.is_infinity());
    let mut expected = [0u8; 32];
    expected[0] = 0x01;
    assert_eq!(id.as_bytes(), &expected);
    assert!(ECPoint::from_bytes_with_curve(ECCurve::Ed25519, &expected).is_err());
    assert!(ECPoint::from_bytes_with_curve(ECCurve::Ed25519, &[0u8; 32]).is_err());
    let mut non_canon = [0xffu8; 32];
    non_canon[31] = 0x7f;
    assert!(ECPoint::from_bytes_with_curve(ECCurve::Ed25519, &non_canon).is_err());
}

#[test]
fn test_generate_keypair_roundtrip() {
    let (private_key, public_point) = generate_keypair(ECCurve::Secp256r1).unwrap();
    assert_eq!(
        public_point.as_bytes().len(),
        ECCurve::Secp256r1.compressed_size()
    );

    let private_array: [u8; 32] = private_key.as_slice().try_into().unwrap();
    let signing_key = P256SigningKey::from_bytes(&p256::FieldBytes::from(private_array)).unwrap();
    let message = b"keygen-roundtrip";
    let signature: P256Signature = signing_key.sign(message);
    let signature_bytes = signature.to_bytes();

    assert!(
        verify_signature(
            ECCurve::Secp256r1,
            public_point.as_bytes(),
            message,
            signature_bytes.as_slice()
        )
        .unwrap()
    );
}

#[test]
fn ec_point_validates_serde_deserialize_and_infinity_is_non_empty() {
    let empty = ECPoint::from_inline(ECCurve::Secp256r1, &[]);
    assert!(!empty.is_infinity());

    let off_curve_json = serde_json::json!({
        "curve": "Secp256r1",
        "data": std::iter::once(0x02u8).chain(std::iter::repeat_n(0xFFu8, 32)).collect::<Vec<_>>(),
    });
    assert!(serde_json::from_value::<ECPoint>(off_curve_json).is_err());

    let inf = ECPoint::infinity(ECCurve::Secp256r1);
    let serialized = serde_json::to_value(&inf).unwrap();
    let roundtrip: ECPoint = serde_json::from_value(serialized).unwrap();
    assert!(roundtrip.is_infinity());
    assert_eq!(inf.encode_point(true).unwrap(), vec![0x00]);
    assert_eq!(inf.encode_point(false).unwrap(), vec![0x00]);
    assert_eq!(
        ECPoint::infinity(ECCurve::Secp256k1)
            .encode_point(false)
            .unwrap(),
        vec![0x00]
    );
}

#[test]
fn verify_prehash_uses_cached_verifying_key_and_rejects_forged_uncompressed_y() {
    use crate::{Crypto, Secp256r1Crypto};

    let _guard = VALIDATED_P256_POINTS_TEST_LOCK.lock();
    validated_p256_points().clear();

    let signing_key = p256_signing_key();
    let affine = *signing_key.verifying_key().as_affine();
    let compressed = affine.to_sec1_point(true).as_bytes().to_vec();
    let uncompressed = affine.to_sec1_point(false).as_bytes().to_vec();
    let msg = b"cached-verifying-key-prehash";
    let digest = Crypto::sha256(msg);
    let sig: P256Signature = signing_key.sign(msg);
    let sig_raw: [u8; 64] = sig.to_bytes().into();

    // Cold and warm calls on both compressed and uncompressed SEC1 encodings must match.
    assert!(Secp256r1Crypto::verify_prehash(&digest, &sig_raw, &compressed).unwrap());
    assert!(Secp256r1Crypto::verify_prehash(&digest, &sig_raw, &compressed).unwrap());
    assert!(Secp256r1Crypto::verify_prehash(&digest, &sig_raw, &uncompressed).unwrap());
    assert!(Secp256r1Crypto::verify_prehash(&digest, &sig_raw, &uncompressed).unwrap());

    // Forge an off-curve uncompressed point sharing the exact same X and Y-parity bit.
    let mut forged = uncompressed.clone();
    forged[33] ^= 0x01; // Alters Y while preserving lowest parity bit forged[64] & 1.
    assert!(Secp256r1Crypto::verify_prehash(&digest, &sig_raw, &forged).is_err());
    assert!(ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &forged).is_err());
}
