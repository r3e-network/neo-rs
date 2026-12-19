use super::super::super::proto::neofs_v2;
use super::super::super::{NeoFsAuth, OracleNeoFsProtocol};
use super::header::verify_neofs_object_header;
use super::shared::{build_signed_request_headers, collect_neofs_stream};
use neo_cryptography::Crypto;
use neo_primitives::OracleResponseCode;
use neo_protocol::payloads::oracle_response::MAX_RESULT_SIZE;
use neo_wallets::KeyPair;
use tonic::transport::Channel;

#[derive(Default)]
struct PayloadAssemblyState {
    payload_len: Option<usize>,
    expected_hash: Option<[u8; 32]>,
    payload: Vec<u8>,
    offset: usize,
}

impl OracleNeoFsProtocol {
    pub(in super::super::super) async fn fetch_payload_grpc(
        &self,
        client: &mut neofs_v2::object::object_service_client::ObjectServiceClient<Channel>,
        address: &neofs_v2::refs::Address,
        auth: &NeoFsAuth,
        oracle_key: &KeyPair,
    ) -> (OracleResponseCode, String) {
        let body = neofs_v2::object::get_request::Body {
            address: Some(address.clone()),
            raw: false,
        };
        let Ok((meta, verify)) = build_signed_request_headers(auth, &body, oracle_key) else {
            return (OracleResponseCode::Error, String::new());
        };
        let request = neofs_v2::object::GetRequest {
            body: Some(body),
            meta_header: Some(meta),
            verify_header: Some(verify),
        };

        let Ok(response) = client.get(request).await else {
            return (OracleResponseCode::Error, String::new());
        };
        let mut stream = response.into_inner();
        let mut state = PayloadAssemblyState::default();

        if let Err(code) = collect_neofs_stream!(stream, |body| handle_payload_part(
            body, address, &mut state,
        )) {
            return (code, String::new());
        }

        finalize_payload_state(state)
    }
}

fn finalize_payload_state(state: PayloadAssemblyState) -> (OracleResponseCode, String) {
    let (Some(total), Some(expected_hash)) = (state.payload_len, state.expected_hash) else {
        return (OracleResponseCode::Error, String::new());
    };
    if total != state.offset {
        return (OracleResponseCode::Error, String::new());
    }
    if Crypto::sha256(&state.payload) != expected_hash {
        return (OracleResponseCode::Error, String::new());
    }
    match String::from_utf8(state.payload) {
        Ok(text) => (OracleResponseCode::Success, text),
        Err(_) => (OracleResponseCode::Error, String::new()),
    }
}

/// Consumes one validated Get response body into the accumulating payload.
///
/// The `Init` part announces and authenticates the content-addressed object
/// header (matching `address.object_id`, `address.container_id`, signature, and
/// SHA-256 `payload_hash`) before allocating up to [`MAX_RESULT_SIZE`]; `Chunk`
/// parts fill it in order. An out-of-order overflow is a `ResponseTooLarge`
/// signal, an integrity mismatch or over-length chunk is an error.
fn handle_payload_part(
    body: neofs_v2::object::get_response::Body,
    address: &neofs_v2::refs::Address,
    state: &mut PayloadAssemblyState,
) -> Result<(), OracleResponseCode> {
    match body.object_part {
        Some(neofs_v2::object::get_response::body::ObjectPart::Init(init)) => {
            if state.payload_len.is_some() {
                return Err(OracleResponseCode::Error);
            }
            let Some(expected_oid) = address.object_id.as_ref() else {
                return Err(OracleResponseCode::Error);
            };
            let Some(init_oid) = init.object_id.as_ref() else {
                return Err(OracleResponseCode::Error);
            };
            if init_oid.value != expected_oid.value {
                return Err(OracleResponseCode::Error);
            }
            let Some(signature) = init.signature.as_ref() else {
                return Err(OracleResponseCode::Error);
            };
            let Some(header) = init.header.as_ref() else {
                return Err(OracleResponseCode::Error);
            };
            if verify_neofs_object_header(address, init_oid, signature, header).is_err() {
                return Err(OracleResponseCode::Error);
            }
            let Some(checksum) = header.payload_hash.as_ref() else {
                return Err(OracleResponseCode::Error);
            };
            if checksum.r#type != neofs_v2::refs::ChecksumType::Sha256 as i32 {
                return Err(OracleResponseCode::Error);
            }
            let Ok(expected_hash): Result<[u8; 32], _> = checksum.sum.as_slice().try_into() else {
                return Err(OracleResponseCode::Error);
            };
            let length = header.payload_length;
            if length > MAX_RESULT_SIZE as u64 {
                return Err(OracleResponseCode::ResponseTooLarge);
            }
            state.payload_len = Some(length as usize);
            state.expected_hash = Some(expected_hash);
            state.payload = vec![0u8; length as usize];
            Ok(())
        }
        Some(neofs_v2::object::get_response::body::ObjectPart::Chunk(chunk)) => {
            let Some(total) = state.payload_len else {
                return Err(OracleResponseCode::Error);
            };
            if state.offset > total {
                return Err(OracleResponseCode::ResponseTooLarge);
            }
            if state.offset + chunk.len() > total {
                return Err(OracleResponseCode::Error);
            }
            state.payload[state.offset..state.offset + chunk.len()].copy_from_slice(&chunk);
            state.offset += chunk.len();
            Ok(())
        }
        Some(neofs_v2::object::get_response::body::ObjectPart::SplitInfo(_)) => {
            Err(OracleResponseCode::Error)
        }
        None => Err(OracleResponseCode::Error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Secp256r1Crypto;
    use prost::Message as _;

    fn signed_object_fixture(
        payload_bytes: &[u8],
    ) -> (
        neofs_v2::refs::Address,
        neofs_v2::object::get_response::body::Init,
    ) {
        let priv_key = Secp256r1Crypto::generate_private_key();
        let key = KeyPair::from_private_key(&priv_key).expect("test key");
        let cid = neofs_v2::refs::ContainerId {
            value: vec![0xAA; 32],
        };
        let header = neofs_v2::object::Header {
            version: Some(neofs_v2::refs::Version { major: 2, minor: 0 }),
            container_id: Some(cid.clone()),
            owner_id: Some(neofs_v2::refs::OwnerId {
                value: vec![0xBB; 25],
            }),
            creation_epoch: 1,
            payload_length: payload_bytes.len() as u64,
            payload_hash: Some(neofs_v2::refs::Checksum {
                r#type: neofs_v2::refs::ChecksumType::Sha256 as i32,
                sum: Crypto::sha256(payload_bytes).to_vec(),
            }),
            object_type: neofs_v2::object::ObjectType::Regular as i32,
            ..Default::default()
        };
        let oid = neofs_v2::refs::ObjectId {
            value: Crypto::sha256(&header.encode_to_vec()).to_vec(),
        };
        let digest = Crypto::sha256(&oid.encode_to_vec());
        let sig = Secp256r1Crypto::sign_prehash_raw(&digest, &priv_key).expect("sign oid");
        let address = neofs_v2::refs::Address {
            container_id: Some(cid),
            object_id: Some(oid.clone()),
        };
        let init = neofs_v2::object::get_response::body::Init {
            object_id: Some(oid),
            signature: Some(neofs_v2::refs::Signature {
                key: key.compressed_public_key(),
                sign: sig.to_vec(),
                scheme: neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256 as i32,
            }),
            header: Some(header),
        };
        (address, init)
    }

    #[test]
    fn payload_verification_accepts_authentic_content_and_rejects_tampering() {
        let payload_bytes = b"hello neofs integrity";
        let (address, init) = signed_object_fixture(payload_bytes);

        // Authentic Init + Chunk succeeds.
        let mut state = PayloadAssemblyState::default();
        handle_payload_part(
            neofs_v2::object::get_response::Body {
                object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Init(
                    init.clone(),
                )),
            },
            &address,
            &mut state,
        )
        .expect("valid init");
        handle_payload_part(
            neofs_v2::object::get_response::Body {
                object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Chunk(
                    payload_bytes.to_vec(),
                )),
            },
            &address,
            &mut state,
        )
        .expect("valid chunk");
        assert_eq!(
            finalize_payload_state(state),
            (
                OracleResponseCode::Success,
                "hello neofs integrity".to_string()
            )
        );

        // Tampered payload bytes fail checksum verification.
        let mut tampered_state = PayloadAssemblyState::default();
        handle_payload_part(
            neofs_v2::object::get_response::Body {
                object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Init(
                    init.clone(),
                )),
            },
            &address,
            &mut tampered_state,
        )
        .expect("init");
        let mut bad_bytes = payload_bytes.to_vec();
        bad_bytes[0] ^= 0x01;
        handle_payload_part(
            neofs_v2::object::get_response::Body {
                object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Chunk(
                    bad_bytes,
                )),
            },
            &address,
            &mut tampered_state,
        )
        .expect("chunk");
        assert_eq!(
            finalize_payload_state(tampered_state).0,
            OracleResponseCode::Error
        );

        // Tampered container ID fails init.
        let mut wrong_cid = address.clone();
        wrong_cid.container_id = Some(neofs_v2::refs::ContainerId {
            value: vec![0xCC; 32],
        });
        assert_eq!(
            handle_payload_part(
                neofs_v2::object::get_response::Body {
                    object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Init(
                        init.clone(),
                    )),
                },
                &wrong_cid,
                &mut PayloadAssemblyState::default(),
            ),
            Err(OracleResponseCode::Error)
        );

        // Tampered signature fails init.
        let mut bad_sig_init = init.clone();
        bad_sig_init.signature.as_mut().unwrap().sign[0] ^= 0xFF;
        assert_eq!(
            handle_payload_part(
                neofs_v2::object::get_response::Body {
                    object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Init(
                        bad_sig_init,
                    )),
                },
                &address,
                &mut PayloadAssemblyState::default(),
            ),
            Err(OracleResponseCode::Error)
        );

        // Tampered header hash (object_id mismatch) fails init.
        let mut bad_hdr_init = init;
        bad_hdr_init.header.as_mut().unwrap().creation_epoch += 1;
        assert_eq!(
            handle_payload_part(
                neofs_v2::object::get_response::Body {
                    object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Init(
                        bad_hdr_init,
                    )),
                },
                &address,
                &mut PayloadAssemblyState::default(),
            ),
            Err(OracleResponseCode::Error)
        );
    }
}
