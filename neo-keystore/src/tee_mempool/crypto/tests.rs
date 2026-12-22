use super::*;
use crate::tee::enclave::EnclaveConfig;
use std::sync::Arc;
use tempfile::tempdir;

fn test_enclave() -> (tempfile::TempDir, Arc<TeeEnclave>) {
    let temp = tempdir().unwrap();
    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: true,
        ..Default::default()
    };
    let enclave = Arc::new(TeeEnclave::new(config));
    enclave.initialize().unwrap();
    (temp, enclave)
}

fn committee_kem(epoch_id: u64) -> KeyEncapsulation {
    KeyEncapsulation::CommitteeKey(CommitteeEpochKey::generate(epoch_id))
}

#[test]
fn committee_mode_round_trip() {
    let tx_hash = [0x11u8; 32];
    let payload = b"committee-roundtrip-payload".to_vec();
    let kem = committee_kem(7);

    let sealed = ContentCipher::seal(&payload, &tx_hash, &kem).unwrap();
    assert_eq!(sealed.version, CIPHERTEXT_VERSION);
    assert_eq!(sealed.mode, MODE_COMMITTEE_KEY);
    assert_eq!(sealed.epoch_id, 7);

    let opened = ContentCipher::open(&sealed, &tx_hash, &kem).unwrap();
    assert_eq!(&*opened, &payload[..]);
}

#[test]
fn tee_sealed_mode_round_trip() {
    let (_temp, enclave) = test_enclave();
    let tx_hash = [0x22u8; 32];
    let payload = b"tee-sealed-roundtrip-payload".to_vec();
    let kem = KeyEncapsulation::TeeSealed(enclave);

    let sealed = ContentCipher::seal(&payload, &tx_hash, &kem).unwrap();
    assert_eq!(sealed.mode, MODE_TEE_SEALED_KEY);
    assert_eq!(sealed.epoch_id, TEE_SEALED_EPOCH_ID);

    let opened = ContentCipher::open(&sealed, &tx_hash, &kem).unwrap();
    assert_eq!(&*opened, &payload[..]);
}

#[test]
fn committee_wrong_key_rejected() {
    let tx_hash = [0x33u8; 32];
    let payload = b"secret-payload".to_vec();

    let sealed = ContentCipher::seal(&payload, &tx_hash, &committee_kem(7)).unwrap();
    // A different committee epoch key must not be able to decapsulate.
    let other = KeyEncapsulation::CommitteeKey(CommitteeEpochKey::generate(7));
    assert!(ContentCipher::open(&sealed, &tx_hash, &other).is_err());
}

#[test]
fn committee_cross_epoch_rejected() {
    let tx_hash = [0x34u8; 32];
    let payload = b"cross-epoch-payload".to_vec();

    let sealed = ContentCipher::seal(&payload, &tx_hash, &committee_kem(7)).unwrap();
    // Same epoch id mismatch: configured epoch differs from header epoch.
    let other_epoch = KeyEncapsulation::CommitteeKey(CommitteeEpochKey::generate(8));
    assert!(ContentCipher::open(&sealed, &tx_hash, &other_epoch).is_err());
}

#[test]
fn hash_substitution_rejected() {
    let tx_hash = [0x44u8; 32];
    let other_hash = [0x55u8; 32];
    let payload = b"bound-payload".to_vec();
    let kem = committee_kem(9);

    let sealed = ContentCipher::seal(&payload, &tx_hash, &kem).unwrap();
    // The tx hash is authenticated: opening under a different hash fails.
    assert!(ContentCipher::open(&sealed, &other_hash, &kem).is_err());
}

#[test]
fn tampered_payload_ciphertext_rejected() {
    let tx_hash = [0x66u8; 32];
    let payload = b"tamper-me".to_vec();
    let kem = committee_kem(11);

    let mut sealed = ContentCipher::seal(&payload, &tx_hash, &kem).unwrap();
    // Flip a bit inside the payload ciphertext (the tag covers it).
    let last = sealed.ciphertext.len() - 1;
    sealed.ciphertext[last] ^= 0xFF;
    assert!(ContentCipher::open(&sealed, &tx_hash, &kem).is_err());
}

#[test]
fn tampered_kem_material_rejected() {
    let tx_hash = [0x77u8; 32];
    let payload = b"tamper-kem".to_vec();
    let kem = committee_kem(12);

    let mut sealed = ContentCipher::seal(&payload, &tx_hash, &kem).unwrap();
    // Flip a bit inside the committee KEM material.
    sealed.encapsulated_key[NONCE_LEN + 1] ^= 0xFF;
    assert!(ContentCipher::open(&sealed, &tx_hash, &kem).is_err());
}

#[test]
fn encode_decode_round_trip_and_layout() {
    let tx_hash = [0x88u8; 32];
    let payload = b"envelope-layout".to_vec();
    let kem = committee_kem(3);

    let sealed = ContentCipher::seal(&payload, &tx_hash, &kem).unwrap();
    let bytes = sealed.encode().unwrap();

    // Layout: version, mode, epoch id, kem length prefix.
    assert_eq!(bytes[0], CIPHERTEXT_VERSION);
    assert_eq!(bytes[1], MODE_COMMITTEE_KEY);
    assert_eq!(u64::from_le_bytes(bytes[2..10].try_into().unwrap()), 3);
    let kem_len = u16::from_le_bytes(bytes[10..12].try_into().unwrap()) as usize;
    assert_eq!(kem_len, sealed.encapsulated_key.len());
    // The payload must not appear anywhere in the envelope.
    assert!(
        !bytes
            .windows(payload.len())
            .any(|w| w == payload.as_slice())
    );

    let decoded = MempoolCiphertext::decode(&bytes).unwrap();
    assert_eq!(decoded, sealed);
}

#[test]
fn decode_fails_closed_on_malformed_envelopes() {
    let tx_hash = [0x99u8; 32];
    let payload = b"decode-check".to_vec();
    let kem = committee_kem(1);
    let bytes = ContentCipher::seal(&payload, &tx_hash, &kem)
        .unwrap()
        .encode()
        .unwrap();

    // Truncated at every boundary must be rejected.
    for cut in [0usize, 1, 11, 12, bytes.len() - 1] {
        assert!(
            MempoolCiphertext::decode(&bytes[..cut]).is_err(),
            "cut {cut}"
        );
    }

    // Unknown version / mode are rejected fail-closed.
    let mut bad_version = bytes.clone();
    bad_version[0] = 0xFF;
    assert!(MempoolCiphertext::decode(&bad_version).is_err());

    let mut bad_mode = bytes.clone();
    bad_mode[1] = 0xEE;
    assert!(MempoolCiphertext::decode(&bad_mode).is_err());

    // Trailing garbage is rejected (strict length check).
    let mut trailing = bytes.clone();
    trailing.push(0x00);
    assert!(MempoolCiphertext::decode(&trailing).is_err());
}

#[test]
fn tee_sealed_floor_rollback_rejects_decapsulation() {
    let (temp, enclave) = test_enclave();
    let tx_hash = [0xAAu8; 32];
    let payload = b"floor-protected-payload".to_vec();
    let kem = KeyEncapsulation::TeeSealed(enclave.clone());

    let sealed = ContentCipher::seal(&payload, &tx_hash, &kem).unwrap();
    // Sanity: decapsulation works before any tampering.
    assert!(ContentCipher::open(&sealed, &tx_hash, &kem).is_ok());

    // Roll the external floor witness back below the blob counter: the
    // blob is no longer covered by floor history -> fail closed.
    let floor_path = rollback_floor::floor_path(temp.path());
    rollback_floor::store(&floor_path, 0).unwrap();

    let error = ContentCipher::open(&sealed, &tx_hash, &kem)
        .expect_err("rolled-back floor must reject decapsulation");
    assert!(matches!(error, TeeError::RollbackProtection(_)));
}

#[test]
fn debug_impl_redacts_committee_secret() {
    let key = CommitteeEpochKey::from_secret(4, [0x5Au8; 32]);
    let rendered = format!("{key:?}");
    assert!(rendered.contains("epoch_id: 4"));
    assert!(rendered.contains("<redacted>"));
    assert!(!rendered.contains("5a5a"));
}

#[test]
fn committee_kem_rejects_mismatched_tx_hash_and_epoch() {
    let tx_hash = [0x12u8; 32];
    let payload = b"sensitive-mempool-tx".to_vec();
    let kem = committee_kem(7);

    let sealed = ContentCipher::seal(&payload, &tx_hash, &kem).unwrap();

    let wrong_tx_hash = [0x34u8; 32];
    assert!(ContentCipher::open(&sealed, &wrong_tx_hash, &kem).is_err());

    let wrong_epoch_kem = committee_kem(8);
    assert!(ContentCipher::open(&sealed, &tx_hash, &wrong_epoch_kem).is_err());

    let mut tampered_header = sealed;
    tampered_header.ciphertext[0] ^= 0x01;
    assert!(ContentCipher::open(&tampered_header, &tx_hash, &kem).is_err());
}

#[test]
fn ml_kem_768_public_key_only_encryption_and_tamper_rejection() {
    let receiver = MlKem768KemKey::generate(9).expect("keygen");
    let pk = *receiver.public_key();
    assert_eq!(pk.len(), 1184);
    let kem = KeyEncapsulation::MlKem768(receiver.clone());
    assert_eq!(kem.public_key_bytes().as_deref(), Some(pk.as_slice()));
    assert!(committee_kem(9).public_key_bytes().is_none());

    let tx_hash = [0x42u8; 32];
    let payload = b"post-quantum-mixed-network-private-tx".to_vec();
    let sealed = ContentCipher::seal_for_ml_kem_768_public_key(9, &pk, &payload, &tx_hash).unwrap();
    let wire = sealed.encode().unwrap();
    let decoded = MempoolCiphertext::decode(&wire).unwrap();
    assert_eq!(decoded.mode, MODE_ML_KEM_768);

    let opened = ContentCipher::open(&decoded, &tx_hash, &kem).unwrap();
    assert_eq!(opened.as_slice(), payload.as_slice());

    // Wrong recipient key, wrong tx_hash, wrong epoch, and tampered ML-KEM ciphertext must fail closed.
    let other = KeyEncapsulation::MlKem768(MlKem768KemKey::generate(9).unwrap());
    assert!(ContentCipher::open(&decoded, &tx_hash, &other).is_err());
    assert!(ContentCipher::open(&decoded, &[0x99u8; 32], &kem).is_err());
    let wrong_epoch =
        KeyEncapsulation::MlKem768(MlKem768KemKey::from_seed(10, [0x07u8; 64]).unwrap());
    assert!(ContentCipher::open(&decoded, &tx_hash, &wrong_epoch).is_err());

    let mut tampered_kem = decoded;
    tampered_kem.encapsulated_key[1] ^= 0x01;
    assert!(ContentCipher::open(&tampered_kem, &tx_hash, &kem).is_err());

    // Debug impl must never leak the private seed.
    assert!(format!("{receiver:?}").contains("[REDACTED]"));
}
