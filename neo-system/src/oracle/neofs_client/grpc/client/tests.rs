use super::*;

/// The numeric search predicate targets `MatchType.NUM_GE` (wire 6) so
/// servers compare block indexes as integers, not strings.
#[test]
fn number_ge_filter_uses_the_numeric_match_type() {
    let filter = number_ge_filter("Block", "1000000");
    assert_eq!(filter.match_type, MATCH_TYPE_NUM_GE);
    assert_eq!(filter.key, "Block");
    assert_eq!(filter.value, "1000000");
}

#[test]
fn string_eq_filter_uses_the_exact_string_match_type() {
    let filter = string_eq_filter("FileName", "manifest.json");
    assert_eq!(filter.match_type, MATCH_TYPE_STRING_EQUAL);
    assert_eq!(filter.key, "FileName");
    assert_eq!(filter.value, "manifest.json");
}

/// Container attribute lookup drives the fetchers' container magic
/// check (SDK `Container.Attribute`).
#[test]
fn container_attribute_lookup_matches_by_key() {
    let mut proto = container::Container::default();
    proto.attributes.push(container::container::Attribute {
        key: "Magic".to_string(),
        value: "860833102".to_string(),
    });
    let container = NeoFsContainer {
        container_id: ContainerId::from_base58("C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc")
            .expect("sdk container vector"),
        container: proto,
    };
    assert_eq!(container.attribute("Magic"), Some("860833102"));
    assert_eq!(container.attribute("missing"), None);
}

#[test]
fn verify_payload_checksum_requires_valid_sha256_digest() {
    let payload = b"neo-fs verified payload".to_vec();
    let digest = Crypto::sha256(&payload);

    let valid = NeoFsObject {
        object_id: None,
        signature: None,
        header: Some(object::Header {
            payload_hash: Some(refs::Checksum {
                r#type: CHECKSUM_TYPE_SHA256,
                sum: digest.to_vec(),
            }),
            ..Default::default()
        }),
        payload: payload.clone(),
    };
    assert!(verify_payload_checksum(&valid).is_ok());

    let missing_header = NeoFsObject {
        object_id: None,
        signature: None,
        header: None,
        payload: payload.clone(),
    };
    assert!(verify_payload_checksum(&missing_header).is_err());

    let non_sha256 = NeoFsObject {
        object_id: None,
        signature: None,
        header: Some(object::Header {
            payload_hash: Some(refs::Checksum {
                r#type: 1, // Tz instead of SHA256 (2)
                sum: digest.to_vec(),
            }),
            ..Default::default()
        }),
        payload: payload.clone(),
    };
    assert!(verify_payload_checksum(&non_sha256).is_err());

    let mut bad_sum = digest.to_vec();
    bad_sum[0] ^= 0xff;
    let mismatch = NeoFsObject {
        object_id: None,
        signature: None,
        header: Some(object::Header {
            payload_hash: Some(refs::Checksum {
                r#type: CHECKSUM_TYPE_SHA256,
                sum: bad_sum,
            }),
            ..Default::default()
        }),
        payload,
    };
    assert!(verify_payload_checksum(&mismatch).is_err());
}

#[test]
fn verify_object_identity_and_signature_enforces_header_hash_and_sig() {
    let priv_key = [0x11u8; 32];
    let signer = NeoFsSigner::new(&priv_key).expect("signer");
    let owner_id = UserId::from_public_key(signer.public_key());
    let container_id = ContainerId::from_raw(&[0x42u8; 32]).expect("container id");
    let header = object::Header {
        container_id: Some(refs::ContainerId {
            value: container_id.as_bytes().to_vec(),
        }),
        owner_id: Some(refs::OwnerId {
            value: owner_id.as_bytes().to_vec(),
        }),
        creation_epoch: 10,
        payload_length: 12,
        ..Default::default()
    };
    let header_hash = Crypto::sha256(&header.encode_to_vec());
    let object_id = ObjectId::from_raw(&header_hash).expect("object id");
    let address = ObjectAddress {
        container: container_id,
        object: object_id,
    };
    let signed_bytes = refs::ObjectId {
        value: object_id.as_bytes().to_vec(),
    }
    .encode_to_vec();

    let rfc6979_sig = refs::Signature {
        key: signer.public_key().to_vec(),
        sign: Secp256r1Crypto::sign(&signed_bytes, &priv_key)
            .unwrap()
            .to_vec(),
        scheme: SCHEME_ECDSA_RFC6979_SHA256,
    };
    assert!(
        verify_object_identity_and_signature(
            &address,
            Some(&refs::ObjectId {
                value: object_id.as_bytes().to_vec(),
            }),
            &header,
            Some(&rfc6979_sig),
        )
        .is_ok()
    );

    let sha512_sig = refs::Signature {
        key: signer.public_key().to_vec(),
        sign: Secp256r1Crypto::sign_neofs_sha512(&signed_bytes, &priv_key)
            .unwrap()
            .to_vec(),
        scheme: SCHEME_ECDSA_SHA512,
    };
    assert!(
        verify_object_identity_and_signature(
            &address,
            Some(&refs::ObjectId {
                value: object_id.as_bytes().to_vec(),
            }),
            &header,
            Some(&sha512_sig),
        )
        .is_ok()
    );

    // Tampered header breaks SHA-256(header) == address.object.
    let mut tampered_header = header.clone();
    tampered_header.payload_length = 99;
    assert!(
        verify_object_identity_and_signature(
            &address,
            Some(&refs::ObjectId {
                value: object_id.as_bytes().to_vec(),
            }),
            &tampered_header,
            Some(&rfc6979_sig),
        )
        .is_err()
    );

    // Missing or wrong signature or unsupported scheme is rejected.
    assert!(
        verify_object_identity_and_signature(
            &address,
            Some(&refs::ObjectId {
                value: object_id.as_bytes().to_vec(),
            }),
            &header,
            None,
        )
        .is_err()
    );
    let mut bad_sig = rfc6979_sig.clone();
    bad_sig.sign[0] ^= 0xff;
    assert!(
        verify_object_identity_and_signature(
            &address,
            Some(&refs::ObjectId {
                value: object_id.as_bytes().to_vec(),
            }),
            &header,
            Some(&bad_sig),
        )
        .is_err()
    );
    let mut unsupported_scheme = rfc6979_sig;
    unsupported_scheme.scheme = 99;
    assert!(
        verify_object_identity_and_signature(
            &address,
            Some(&refs::ObjectId {
                value: object_id.as_bytes().to_vec(),
            }),
            &header,
            Some(&unsupported_scheme),
        )
        .is_err()
    );
}

#[test]
fn verify_container_id_enforces_sha256_hash() {
    let mut proto = container::Container::default();
    proto.attributes.push(container::container::Attribute {
        key: "Magic".to_string(),
        value: "860833102".to_string(),
    });
    let expected = ContainerId::from_raw(&Crypto::sha256(&proto.encode_to_vec())).unwrap();
    assert!(verify_container_id(&expected, &proto).is_ok());

    let mut tampered = proto;
    tampered.attributes[0].value = "1".to_string();
    assert!(verify_container_id(&expected, &tampered).is_err());
}

#[test]
fn verify_object_identity_enforces_owner_and_session_token_authority() {
    let owner_key = [0x11u8; 32];
    let owner_signer = NeoFsSigner::new(&owner_key).expect("owner signer");
    let owner_id = UserId::from_public_key(owner_signer.public_key());

    let delegate_key = [0x22u8; 32];
    let delegate_signer = NeoFsSigner::new(&delegate_key).expect("delegate signer");

    let container_id = ContainerId::from_raw(&[0x44u8; 32]).expect("container id");

    let build_signed = |header: object::Header, key: &[u8; 32], pubkey: &[u8]| {
        let obj_id = ObjectId::from_raw(&Crypto::sha256(&header.encode_to_vec())).unwrap();
        let address = ObjectAddress {
            container: container_id,
            object: obj_id,
        };
        let signed_bytes = refs::ObjectId {
            value: obj_id.as_bytes().to_vec(),
        }
        .encode_to_vec();
        let sig = refs::Signature {
            key: pubkey.to_vec(),
            sign: Secp256r1Crypto::sign(&signed_bytes, key).unwrap().to_vec(),
            scheme: SCHEME_ECDSA_RFC6979_SHA256,
        };
        (address, obj_id, header, sig)
    };

    // Missing owner_id fails.
    let no_owner = object::Header {
        container_id: Some(refs::ContainerId {
            value: container_id.as_bytes().to_vec(),
        }),
        ..Default::default()
    };
    let (addr, oid, hdr, sig) = build_signed(no_owner, &owner_key, owner_signer.public_key());
    assert!(
        verify_object_identity_and_signature(
            &addr,
            Some(&refs::ObjectId {
                value: oid.as_bytes().to_vec(),
            }),
            &hdr,
            Some(&sig),
        )
        .is_err()
    );

    // Forged key that does not match header.owner_id fails without session token.
    let claimed_owner = object::Header {
        container_id: Some(refs::ContainerId {
            value: container_id.as_bytes().to_vec(),
        }),
        owner_id: Some(refs::OwnerId {
            value: owner_id.as_bytes().to_vec(),
        }),
        creation_epoch: 5,
        ..Default::default()
    };
    let (addr, oid, hdr, forged_sig) =
        build_signed(claimed_owner, &delegate_key, delegate_signer.public_key());
    assert!(
        verify_object_identity_and_signature(
            &addr,
            Some(&refs::ObjectId {
                value: oid.as_bytes().to_vec(),
            }),
            &hdr,
            Some(&forged_sig),
        )
        .is_err()
    );

    // Helper building a session_token v1 signed by `owner_key` delegating Put on `container_id`.
    let make_token = |nbf: u64, exp: u64, verb: i32, tgt_container: ContainerId| {
        let body = session::session_token::Body {
            id: vec![1u8; 16],
            owner_id: Some(refs::OwnerId {
                value: owner_id.as_bytes().to_vec(),
            }),
            lifetime: Some(session::session_token::body::TokenLifetime { nbf, exp, iat: nbf }),
            session_key: delegate_signer.public_key().to_vec(),
            context: Some(session::session_token::body::Context::Object(
                session::ObjectSessionContext {
                    verb,
                    target: Some(session::object_session_context::Target {
                        container: Some(refs::ContainerId {
                            value: tgt_container.as_bytes().to_vec(),
                        }),
                        objects: Vec::new(),
                    }),
                },
            )),
        };
        let body_bytes = body.encode_to_vec();
        let token_sig = refs::Signature {
            key: owner_signer.public_key().to_vec(),
            sign: Secp256r1Crypto::sign(&body_bytes, &owner_key)
                .unwrap()
                .to_vec(),
            scheme: SCHEME_ECDSA_RFC6979_SHA256,
        };
        session::SessionToken {
            body: Some(body),
            signature: Some(token_sig),
        }
    };

    // Valid delegation succeeds.
    let valid_token = make_token(
        1,
        10,
        session::object_session_context::Verb::Put as i32,
        container_id,
    );
    let delegated_hdr = object::Header {
        container_id: Some(refs::ContainerId {
            value: container_id.as_bytes().to_vec(),
        }),
        owner_id: Some(refs::OwnerId {
            value: owner_id.as_bytes().to_vec(),
        }),
        creation_epoch: 5,
        session_token: Some(valid_token),
        ..Default::default()
    };
    let (addr, oid, hdr, sig) =
        build_signed(delegated_hdr, &delegate_key, delegate_signer.public_key());
    assert!(
        verify_object_identity_and_signature(
            &addr,
            Some(&refs::ObjectId {
                value: oid.as_bytes().to_vec(),
            }),
            &hdr,
            Some(&sig),
        )
        .is_ok()
    );

    // Expired token rejected.
    let expired_token = make_token(
        1,
        4,
        session::object_session_context::Verb::Put as i32,
        container_id,
    );
    let expired_hdr = object::Header {
        container_id: Some(refs::ContainerId {
            value: container_id.as_bytes().to_vec(),
        }),
        owner_id: Some(refs::OwnerId {
            value: owner_id.as_bytes().to_vec(),
        }),
        creation_epoch: 5,
        session_token: Some(expired_token),
        ..Default::default()
    };
    let (addr, oid, hdr, sig) =
        build_signed(expired_hdr, &delegate_key, delegate_signer.public_key());
    assert!(
        verify_object_identity_and_signature(
            &addr,
            Some(&refs::ObjectId {
                value: oid.as_bytes().to_vec(),
            }),
            &hdr,
            Some(&sig),
        )
        .is_err()
    );

    // Wrong container rejected.
    let other_container = ContainerId::from_raw(&[0x55u8; 32]).expect("other container");
    let wrong_ctr_token = make_token(
        1,
        10,
        session::object_session_context::Verb::Put as i32,
        other_container,
    );
    let wrong_ctr_hdr = object::Header {
        container_id: Some(refs::ContainerId {
            value: container_id.as_bytes().to_vec(),
        }),
        owner_id: Some(refs::OwnerId {
            value: owner_id.as_bytes().to_vec(),
        }),
        creation_epoch: 5,
        session_token: Some(wrong_ctr_token),
        ..Default::default()
    };
    let (addr, oid, hdr, sig) =
        build_signed(wrong_ctr_hdr, &delegate_key, delegate_signer.public_key());
    assert!(
        verify_object_identity_and_signature(
            &addr,
            Some(&refs::ObjectId {
                value: oid.as_bytes().to_vec(),
            }),
            &hdr,
            Some(&sig),
        )
        .is_err()
    );

    // Wrong verb (Get instead of Put) rejected.
    let wrong_verb_token = make_token(
        1,
        10,
        session::object_session_context::Verb::Get as i32,
        container_id,
    );
    let wrong_verb_hdr = object::Header {
        container_id: Some(refs::ContainerId {
            value: container_id.as_bytes().to_vec(),
        }),
        owner_id: Some(refs::OwnerId {
            value: owner_id.as_bytes().to_vec(),
        }),
        creation_epoch: 5,
        session_token: Some(wrong_verb_token),
        ..Default::default()
    };
    let (addr, oid, hdr, sig) =
        build_signed(wrong_verb_hdr, &delegate_key, delegate_signer.public_key());
    assert!(
        verify_object_identity_and_signature(
            &addr,
            Some(&refs::ObjectId {
                value: oid.as_bytes().to_vec(),
            }),
            &hdr,
            Some(&sig),
        )
        .is_err()
    );

    // session_token_v2 fails closed.
    let v2_hdr = object::Header {
        container_id: Some(refs::ContainerId {
            value: container_id.as_bytes().to_vec(),
        }),
        owner_id: Some(refs::OwnerId {
            value: owner_id.as_bytes().to_vec(),
        }),
        creation_epoch: 5,
        session_token_v2: Some(session::SessionTokenV2::default()),
        ..Default::default()
    };
    let (addr, oid, hdr, sig) = build_signed(v2_hdr, &delegate_key, delegate_signer.public_key());
    assert!(
        verify_object_identity_and_signature(
            &addr,
            Some(&refs::ObjectId {
                value: oid.as_bytes().to_vec(),
            }),
            &hdr,
            Some(&sig),
        )
        .is_err()
    );
}
