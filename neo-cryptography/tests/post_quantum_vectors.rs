//! Integration tests verifying Falcon-padded-1024, SQIsign-I, and UOV-Is-pkc
//! against official Neo v3.11.6 post-quantum test vectors.

#![cfg(feature = "post-quantum")]

use base64::Engine as _;
use neo_cryptography::post_quantum::{
    FALCON_1024_PUBLIC_KEY_LEN, FALCON_1024_SIGNATURE_LEN, SQISIGN_I_PUBLIC_KEY_LEN,
    SQISIGN_I_SIGNATURE_LEN, UOV_IS_PKC_PUBLIC_KEY_LEN, UOV_IS_PKC_SIGNATURE_LEN,
    verify_falcon_padded_1024, verify_sqisign_i, verify_uov_is_pkc,
};
use serde_json::Value;
use std::path::PathBuf;

const OFFICIAL_VECTORS_JSON: &str = include_str!("fixtures/post-quantum.json");

fn load_hex_vector(root: &Value, name: &str) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let v = &root[name];
    let msg = hex::decode(v["message"].as_str().expect("message")).expect("msg hex");
    let pk = hex::decode(v["pubkey"].as_str().expect("pubkey")).expect("pk hex");
    let sig = hex::decode(v["signature"].as_str().expect("signature")).expect("sig hex");
    (msg, pk, sig)
}

#[test]
fn official_post_quantum_vectors_all_three_algorithms() {
    let root: Value = serde_json::from_str(OFFICIAL_VECTORS_JSON).expect("valid fixture json");

    // 1. Falcon-padded-1024
    {
        let (msg, pk, mut sig) = load_hex_vector(&root, "verifyWithFalconPadded1024");
        assert_eq!(pk.len(), FALCON_1024_PUBLIC_KEY_LEN);
        assert_eq!(sig.len(), FALCON_1024_SIGNATURE_LEN);
        assert!(verify_falcon_padded_1024(&msg, &pk, &sig));

        // Mutating message, key, or signature must fail.
        let mut bad_msg = msg.clone();
        bad_msg[0] ^= 1;
        assert!(!verify_falcon_padded_1024(&bad_msg, &pk, &sig));

        let mut bad_pk = pk.clone();
        bad_pk[1] ^= 1;
        assert!(!verify_falcon_padded_1024(&msg, &bad_pk, &sig));

        // Canonical zero padding check (last byte must be 0).
        let last = sig.len() - 1;
        sig[last] = 1;
        assert!(!verify_falcon_padded_1024(&msg, &pk, &sig));
        sig[41..].fill(0);
        assert!(!verify_falcon_padded_1024(&msg, &pk, &sig));
    }

    // 2. SQIsign-I (primary + all 4 basis variants)
    for name in [
        "verifyWithSQIsignI",
        "sqisignBasis1",
        "sqisignBasis2",
        "sqisignBasis3",
        "sqisignBasis4",
    ] {
        let (msg, mut pk, mut sig) = load_hex_vector(&root, name);
        assert_eq!(pk.len(), SQISIGN_I_PUBLIC_KEY_LEN);
        assert_eq!(sig.len(), SQISIGN_I_SIGNATURE_LEN);
        assert!(verify_sqisign_i(&msg, &pk, &sig), "failed vector {name}");

        // Flip challenge byte -> reject.
        sig[182] ^= 1;
        assert!(!verify_sqisign_i(&msg, &pk, &sig));
        sig[182] ^= 1;

        // Direct hints consensus rule: hints 0 and 1 must be rejected.
        let orig_pub_hint = pk[82];
        for hint in [0u8, 1u8] {
            pk[82] = hint;
            assert!(!verify_sqisign_i(&msg, &pk, &sig));
        }
        pk[82] = orig_pub_hint;

        let orig_aux_hint = sig[198];
        for hint in [0u8, 1u8] {
            sig[198] = hint;
            assert!(!verify_sqisign_i(&msg, &pk, &sig));
        }
        sig[198] = orig_aux_hint;

        let orig_chal_hint = sig[199];
        for hint in [0u8, 1u8] {
            sig[199] = hint;
            assert!(!verify_sqisign_i(&msg, &pk, &sig));
        }
        sig[199] = orig_chal_hint;

        // Canonical field check: p = [0xFF; 40] || [0x2F] must be rejected.
        let saved_re = pk[..41].to_vec();
        pk[..40].fill(0xFF);
        pk[40] = 0x2F;
        assert!(!verify_sqisign_i(&msg, &pk, &sig));
        pk[40] = 0x30;
        assert!(!verify_sqisign_i(&msg, &pk, &sig));
        pk[..41].copy_from_slice(&saved_re);
        assert!(verify_sqisign_i(&msg, &pk, &sig));
    }

    // 3. UOV-Is-pkc
    {
        let (msg, mut pk, mut sig) = load_hex_vector(&root, "verifyWithUovIsPkc");
        assert_eq!(pk.len(), UOV_IS_PKC_PUBLIC_KEY_LEN);
        assert_eq!(sig.len(), UOV_IS_PKC_SIGNATURE_LEN);
        assert!(verify_uov_is_pkc(&msg, &pk, &sig));

        // Flip seed, stored P3, signature, salt, message boundaries.
        for idx in [0usize, 15, 16, pk.len() - 1] {
            pk[idx] ^= 1;
            assert!(!verify_uov_is_pkc(&msg, &pk, &sig));
            pk[idx] ^= 1;
        }
        for idx in [0usize, 79, 80, sig.len() - 1] {
            sig[idx] ^= 1;
            assert!(!verify_uov_is_pkc(&msg, &pk, &sig));
            sig[idx] ^= 1;
        }
        let mut bad_msg = msg.clone();
        bad_msg[31] ^= 1;
        assert!(!verify_uov_is_pkc(&bad_msg, &pk, &sig));
    }
}

#[test]
fn official_v3116_full_sweeps_if_present() {
    // Use the same reference checkout as tools/parity-oracle. An explicit
    // override must be usable, even when the default checkout is absent.
    let configured = std::env::var_os("NeoCoreSrc");
    let checkout = configured.as_ref().map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../neo-core-v3.11.6"),
        PathBuf::from,
    );
    let base = checkout.join("tests/Neo.UnitTests/SmartContract/Native/TestFile");
    if configured.is_none() && !base.exists() {
        return;
    }
    assert!(
        base.is_dir(),
        "missing NeoCoreSrc reference fixtures at {}",
        base.display()
    );

    // 1. Boundary 4096 / 4097 byte signatures
    let boundary: Value = serde_json::from_str(
        &std::fs::read_to_string(base.join("post-quantum-boundary.json")).expect("boundary"),
    )
    .expect("boundary json");
    for (name, verify_fn) in [
        ("uov", verify_uov_is_pkc as fn(&[u8], &[u8], &[u8]) -> bool),
        (
            "sqisign",
            verify_sqisign_i as fn(&[u8], &[u8], &[u8]) -> bool,
        ),
    ] {
        let pk = hex::decode(boundary[name]["pubkey"].as_str().unwrap()).unwrap();
        for (len, field) in [
            (4096usize, "signatureAtCap"),
            (4097usize, "signatureAboveCap"),
        ] {
            let msg: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let sig = hex::decode(boundary[name][field].as_str().unwrap()).unwrap();
            assert!(verify_fn(&msg, &pk, &sig), "{name} {field} failed");
        }
    }

    // 2. Full SQIsign-I sweep (KnownAnswers + Extra)
    let sqi: Value = serde_json::from_str(
        &std::fs::read_to_string(base.join("sqisign-p324-3.json")).expect("sqisign json"),
    )
    .expect("sqisign parse");
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut sqi_checked = 0usize;
    for section in ["KnownAnswers", "Messages", "Extra"] {
        if let Some(arr) = sqi.get(section).and_then(Value::as_array) {
            for (idx, item) in arr.iter().enumerate() {
                let msg_b64 = item
                    .get("Message")
                    .or_else(|| item.get("Digest"))
                    .and_then(Value::as_str)
                    .expect("msg");
                let msg = b64.decode(msg_b64).expect("msg b64");
                let pk = b64
                    .decode(item["PublicKey"].as_str().expect("pk"))
                    .expect("pk b64");
                let sig = b64
                    .decode(item["Signature"].as_str().expect("sig"))
                    .expect("sig b64");
                assert!(
                    verify_sqisign_i(&msg, &pk, &sig),
                    "SQIsign-I failed {section}[{idx}]"
                );
                sqi_checked += 1;
            }
        }
    }
    assert!(
        sqi_checked >= 100,
        "expected >= 100 SQIsign vectors, got {sqi_checked}"
    );

    // 3. Full UOV-Is-pkc sweep (16 cross-implementation vectors)
    let uov: Value = serde_json::from_str(
        &std::fs::read_to_string(base.join("uov-is-pkc.json")).expect("uov json"),
    )
    .expect("uov parse");
    let uov_arr = uov.as_array().expect("uov array");
    assert_eq!(uov_arr.len(), 16);
    for (idx, item) in uov_arr.iter().enumerate() {
        let msg = b64.decode(item["Digest"].as_str().unwrap()).unwrap();
        let pk = b64.decode(item["PublicKey"].as_str().unwrap()).unwrap();
        let sig = b64.decode(item["Signature"].as_str().unwrap()).unwrap();
        assert!(
            verify_uov_is_pkc(&msg, &pk, &sig),
            "UOV-Is-pkc failed [{idx}]"
        );
    }
}
