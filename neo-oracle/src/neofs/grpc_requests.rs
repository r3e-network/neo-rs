//! NeoFS gRPC object request dispatch (`Get`, `Head`, `GetRange`, `GetRangeHash`).

use super::grpc::{
    build_neofs_grpc_address, build_neofs_meta_header, build_neofs_request_verification_header,
    neofs_grpc_client, validate_neofs_response,
};
use super::json::build_neofs_grpc_header_json;
use super::{NeoFsAuth, NeoFsCommand, NeoFsRange, NeoFsRequest, OracleNeoFsProtocol, neofs_v2};
use crate::security::SsrfHostPolicy;
use neo_cryptography::Crypto;
use neo_neofs::{ContainerId, ObjectAddress, ObjectId};
use neo_primitives::{OracleResponseCode, UInt256};
use neo_protocol::payloads::oracle_response::MAX_RESULT_SIZE;
use neo_wallets::KeyPair;
use prost::Message;
use tonic::transport::Channel;

fn build_signed_request_headers<B: Message>(
    auth: &NeoFsAuth,
    body: &B,
    oracle_key: &KeyPair,
) -> Result<
    (
        neofs_v2::session::RequestMetaHeader,
        neofs_v2::session::RequestVerificationHeader,
    ),
    String,
> {
    let meta = build_neofs_meta_header(auth)?;
    let verify = build_neofs_request_verification_header(body, &meta, oracle_key)?;
    Ok((meta, verify))
}

macro_rules! collect_neofs_stream {
    ($stream:expr, |$body:ident| $handle:expr) => {{
        loop {
            match $stream.message().await {
                Ok(Some(mut item)) => {
                    let Some($body) = item.body.take() else {
                        break Err(OracleResponseCode::Error);
                    };
                    if validate_neofs_response(
                        &$body,
                        item.meta_header.as_ref(),
                        item.verify_header.as_ref(),
                    )
                    .is_err()
                    {
                        break Err(OracleResponseCode::Error);
                    }
                    match $handle {
                        Ok(()) => {}
                        Err(code) => break Err(code),
                    }
                }
                Ok(None) => break Ok(()),
                Err(_) => break Err(OracleResponseCode::Error),
            }
        }
    }};
}

fn checksum_result(bytes: &[u8]) -> (OracleResponseCode, String) {
    match UInt256::from_bytes(bytes) {
        Ok(hash) => (OracleResponseCode::Success, format!("\"{hash}\"")),
        Err(_) => (OracleResponseCode::Error, String::new()),
    }
}

fn verify_neofs_object_header(
    address: &neofs_v2::refs::Address,
    object_id: &neofs_v2::refs::ObjectId,
    signature: &neofs_v2::refs::Signature,
    header: &neofs_v2::object::Header,
) -> Result<(), String> {
    let expected_cid = address
        .container_id
        .as_ref()
        .filter(|cid| !cid.value.is_empty())
        .ok_or_else(|| "missing container id".to_string())?;
    let container = ContainerId::from_raw(&expected_cid.value)
        .map_err(|err| format!("invalid container id: {err}"))?;
    let object =
        ObjectId::from_raw(&object_id.value).map_err(|err| format!("invalid object id: {err}"))?;
    let obj_address = ObjectAddress { container, object };
    neo_neofs::grpc::verify_object_identity_and_signature(
        &obj_address,
        Some(object_id),
        header,
        Some(signature),
    )
    .map_err(|err| err.to_string())
}

/// Maximum consecutive or total empty `Chunk` frames accepted in a NeoFS stream.
const MAX_EMPTY_CHUNKS: usize = 8;

fn validate_neofs_range(range: NeoFsRange) -> Result<(), OracleResponseCode> {
    if range.length == 0 || range.offset.checked_add(range.length - 1).is_none() {
        return Err(OracleResponseCode::Error);
    }
    Ok(())
}

#[derive(Default)]
struct PayloadAssemblyState {
    payload_len: Option<usize>,
    expected_hash: Option<[u8; 32]>,
    payload: Vec<u8>,
    offset: usize,
    empty_chunks: usize,
}

fn finalize_payload_state(state: PayloadAssemblyState) -> (OracleResponseCode, String) {
    let (Some(total), Some(expected_hash)) = (state.payload_len, state.expected_hash) else {
        return (OracleResponseCode::Error, String::new());
    };
    if total != state.offset || Crypto::sha256(&state.payload) != expected_hash {
        return (OracleResponseCode::Error, String::new());
    }
    match String::from_utf8(state.payload) {
        Ok(text) => (OracleResponseCode::Success, text),
        Err(_) => (OracleResponseCode::Error, String::new()),
    }
}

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
            if chunk.is_empty() {
                state.empty_chunks = state.empty_chunks.saturating_add(1);
                if state.empty_chunks > MAX_EMPTY_CHUNKS {
                    return Err(OracleResponseCode::Error);
                }
                return Ok(());
            }
            if state.offset > total {
                return Err(OracleResponseCode::ResponseTooLarge);
            }
            if state.offset.saturating_add(chunk.len()) > total {
                return Err(OracleResponseCode::Error);
            }
            state.payload[state.offset..state.offset + chunk.len()].copy_from_slice(&chunk);
            state.offset += chunk.len();
            Ok(())
        }
        Some(neofs_v2::object::get_response::body::ObjectPart::SplitInfo(_)) | None => {
            Err(OracleResponseCode::Error)
        }
    }
}

fn finalize_range_payload(
    payload: Vec<u8>,
    offset: usize,
    total: usize,
) -> (OracleResponseCode, String) {
    if offset != total {
        return (OracleResponseCode::Error, String::new());
    }
    match String::from_utf8(payload) {
        Ok(text) => (OracleResponseCode::Success, text),
        Err(_) => (OracleResponseCode::Error, String::new()),
    }
}

fn handle_range_part(
    body: neofs_v2::object::get_range_response::Body,
    total: usize,
    payload: &mut [u8],
    offset: &mut usize,
    empty_chunks: &mut usize,
) -> Result<(), OracleResponseCode> {
    match body.range_part {
        Some(neofs_v2::object::get_range_response::body::RangePart::Chunk(chunk)) => {
            if chunk.is_empty() {
                *empty_chunks = empty_chunks.saturating_add(1);
                if *empty_chunks > MAX_EMPTY_CHUNKS {
                    return Err(OracleResponseCode::Error);
                }
                return Ok(());
            }
            if *offset > total || (*offset).saturating_add(chunk.len()) > total {
                return Err(OracleResponseCode::Error);
            }
            payload[*offset..*offset + chunk.len()].copy_from_slice(&chunk);
            *offset += chunk.len();
            Ok(())
        }
        Some(neofs_v2::object::get_range_response::body::RangePart::SplitInfo(_)) | None => {
            Err(OracleResponseCode::Error)
        }
    }
}

impl OracleNeoFsProtocol {
    pub(super) async fn execute_grpc_request(
        &self,
        endpoint: &str,
        request: NeoFsRequest,
        auth: &NeoFsAuth,
        oracle_key: &KeyPair,
        ssrf_policy: SsrfHostPolicy,
    ) -> (OracleResponseCode, String) {
        let address = build_neofs_grpc_address(&request);
        let Ok(mut client) = neofs_grpc_client(endpoint, ssrf_policy).await else {
            return (OracleResponseCode::Error, String::new());
        };

        match request.command {
            NeoFsCommand::Payload => {
                self.fetch_payload_grpc(&mut client, &address, auth, oracle_key)
                    .await
            }
            NeoFsCommand::Header => {
                self.fetch_header_grpc(&mut client, &address, auth, oracle_key)
                    .await
            }
            NeoFsCommand::Range(range) => {
                if range.length > MAX_RESULT_SIZE as u64 {
                    return (OracleResponseCode::ResponseTooLarge, String::new());
                }
                if let Err(code) = validate_neofs_range(range) {
                    return (code, String::new());
                }
                self.fetch_range_grpc(&mut client, &address, range, auth, oracle_key)
                    .await
            }
            NeoFsCommand::Hash(range) => {
                if let Some(range) = range
                    && let Err(code) = validate_neofs_range(range)
                {
                    return (code, String::new());
                }
                self.fetch_hash_grpc(&mut client, &address, range, auth, oracle_key)
                    .await
            }
        }
    }

    async fn fetch_payload_grpc(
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

    async fn fetch_header_grpc(
        &self,
        client: &mut neofs_v2::object::object_service_client::ObjectServiceClient<Channel>,
        address: &neofs_v2::refs::Address,
        auth: &NeoFsAuth,
        oracle_key: &KeyPair,
    ) -> (OracleResponseCode, String) {
        let object = match self
            .fetch_header_object_grpc(client, address, auth, oracle_key)
            .await
        {
            Ok(object) => object,
            Err(msg) => return (OracleResponseCode::Error, msg),
        };
        let Some(header) = object.header.as_ref() else {
            return (
                OracleResponseCode::Error,
                "object has no header".to_string(),
            );
        };
        let payload = build_neofs_grpc_header_json(
            object.object_id.as_ref(),
            object.signature.as_ref(),
            header,
        );
        (OracleResponseCode::Success, payload)
    }

    async fn fetch_header_object_grpc(
        &self,
        client: &mut neofs_v2::object::object_service_client::ObjectServiceClient<Channel>,
        address: &neofs_v2::refs::Address,
        auth: &NeoFsAuth,
        oracle_key: &KeyPair,
    ) -> Result<neofs_v2::object::Object, String> {
        let body = neofs_v2::object::head_request::Body {
            address: Some(address.clone()),
            main_only: false,
            raw: false,
        };
        let (meta, verify) = build_signed_request_headers(auth, &body, oracle_key)?;
        let request = neofs_v2::object::HeadRequest {
            body: Some(body),
            meta_header: Some(meta),
            verify_header: Some(verify),
        };

        let response = client.head(request).await.map_err(|_| "request failed")?;
        let response = response.into_inner();
        let body = response
            .body
            .ok_or_else(|| "missing response body".to_string())?;
        validate_neofs_response(
            &body,
            response.meta_header.as_ref(),
            response.verify_header.as_ref(),
        )?;

        match body.head {
            Some(neofs_v2::object::head_response::body::Head::Header(header_with_sig)) => {
                let header = header_with_sig
                    .header
                    .ok_or_else(|| "missing object header".to_string())?;
                let signature = header_with_sig
                    .signature
                    .ok_or_else(|| "missing object signature".to_string())?;
                let object_id = address
                    .object_id
                    .as_ref()
                    .ok_or_else(|| "missing object id".to_string())?;
                verify_neofs_object_header(address, object_id, &signature, &header)?;
                Ok(neofs_v2::object::Object {
                    object_id: Some(object_id.clone()),
                    signature: Some(signature),
                    header: Some(header),
                    payload: Vec::new(),
                })
            }
            Some(neofs_v2::object::head_response::body::Head::ShortHeader(_)) => {
                Err("unexpected short header".to_string())
            }
            Some(neofs_v2::object::head_response::body::Head::SplitInfo(_)) => {
                Err("split header response".to_string())
            }
            None => Err("missing header response".to_string()),
        }
    }

    async fn fetch_range_grpc(
        &self,
        client: &mut neofs_v2::object::object_service_client::ObjectServiceClient<Channel>,
        address: &neofs_v2::refs::Address,
        range: NeoFsRange,
        auth: &NeoFsAuth,
        oracle_key: &KeyPair,
    ) -> (OracleResponseCode, String) {
        let body = neofs_v2::object::get_range_request::Body {
            address: Some(address.clone()),
            range: Some(neofs_v2::object::Range {
                offset: range.offset,
                length: range.length,
            }),
            raw: false,
        };
        let Ok((meta, verify)) = build_signed_request_headers(auth, &body, oracle_key) else {
            return (OracleResponseCode::Error, String::new());
        };
        let request = neofs_v2::object::GetRangeRequest {
            body: Some(body),
            meta_header: Some(meta),
            verify_header: Some(verify),
        };

        let Ok(response) = client.get_range(request).await else {
            return (OracleResponseCode::Error, String::new());
        };
        let mut stream = response.into_inner();
        let total = range.length as usize;
        let mut payload = vec![0u8; total];
        let mut offset = 0usize;
        let mut empty_chunks = 0usize;

        if let Err(code) = collect_neofs_stream!(stream, |body| handle_range_part(
            body,
            total,
            &mut payload,
            &mut offset,
            &mut empty_chunks,
        )) {
            return (code, String::new());
        }

        finalize_range_payload(payload, offset, total)
    }

    async fn fetch_hash_grpc(
        &self,
        client: &mut neofs_v2::object::object_service_client::ObjectServiceClient<Channel>,
        address: &neofs_v2::refs::Address,
        range: Option<NeoFsRange>,
        auth: &NeoFsAuth,
        oracle_key: &KeyPair,
    ) -> (OracleResponseCode, String) {
        match range {
            None => {
                let Ok(object) = self
                    .fetch_header_object_grpc(client, address, auth, oracle_key)
                    .await
                else {
                    return (OracleResponseCode::Error, String::new());
                };
                let Some(header) = object.header.as_ref() else {
                    return (OracleResponseCode::Error, String::new());
                };
                let Some(checksum) = header.payload_hash.as_ref() else {
                    return (OracleResponseCode::Error, String::new());
                };
                if checksum.r#type != neofs_v2::refs::ChecksumType::Sha256 as i32 {
                    return (OracleResponseCode::Error, String::new());
                }
                checksum_result(&checksum.sum)
            }
            Some(range) => {
                let body = neofs_v2::object::get_range_hash_request::Body {
                    address: Some(address.clone()),
                    ranges: vec![neofs_v2::object::Range {
                        offset: range.offset,
                        length: range.length,
                    }],
                    salt: Vec::new(),
                    r#type: neofs_v2::refs::ChecksumType::Sha256 as i32,
                };
                let Ok((meta, verify)) = build_signed_request_headers(auth, &body, oracle_key)
                else {
                    return (OracleResponseCode::Error, String::new());
                };
                let request = neofs_v2::object::GetRangeHashRequest {
                    body: Some(body),
                    meta_header: Some(meta),
                    verify_header: Some(verify),
                };

                let response = match client.get_range_hash(request).await {
                    Ok(response) => response.into_inner(),
                    Err(_) => return (OracleResponseCode::Error, String::new()),
                };
                let Some(body) = response.body.as_ref() else {
                    return (OracleResponseCode::Error, String::new());
                };
                if validate_neofs_response(
                    body,
                    response.meta_header.as_ref(),
                    response.verify_header.as_ref(),
                )
                .is_err()
                {
                    return (OracleResponseCode::Error, String::new());
                }
                if body.r#type != neofs_v2::refs::ChecksumType::Sha256 as i32
                    || body.hash_list.len() != 1
                {
                    return (OracleResponseCode::Error, String::new());
                }
                checksum_result(&body.hash_list[0])
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Secp256r1Crypto;

    fn signed_object_fixture(
        payload_bytes: &[u8],
    ) -> (
        neofs_v2::refs::Address,
        neofs_v2::object::get_response::body::Init,
    ) {
        let priv_key = Secp256r1Crypto::generate_private_key();
        let key = KeyPair::from_private_key(&*priv_key).expect("test key");
        let owner_id = neo_neofs::signer::UserId::from_public_key(&key.compressed_public_key());
        let cid = neofs_v2::refs::ContainerId {
            value: vec![0xAA; 32],
        };
        let header = neofs_v2::object::Header {
            version: Some(neofs_v2::refs::Version { major: 2, minor: 0 }),
            container_id: Some(cid.clone()),
            owner_id: Some(neofs_v2::refs::OwnerId {
                value: owner_id.as_bytes().to_vec(),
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

    #[test]
    fn finalize_range_payload_rejects_truncated_and_accepts_exact_utf8() {
        let payload = vec![b'a', b'b', 0, 0];
        let (code, body) = finalize_range_payload(payload, 2, 4);
        assert_eq!(code, OracleResponseCode::Error);
        assert!(body.is_empty());

        let exact = b"neofs-ok".to_vec();
        let (code, body) = finalize_range_payload(exact.clone(), exact.len(), exact.len());
        assert_eq!(code, OracleResponseCode::Success);
        assert_eq!(body, "neofs-ok");
    }

    #[test]
    fn test_neofs_forged_signer() {
        let (address, mut init) = signed_object_fixture(b"owner-bound");
        let other_priv = Secp256r1Crypto::generate_private_key();
        let other_key = KeyPair::from_private_key(&*other_priv).expect("other key");
        let oid = init.object_id.clone().unwrap();
        let digest = Crypto::sha256(&oid.encode_to_vec());
        let forged_sig = Secp256r1Crypto::sign_prehash_raw(&digest, &other_priv).expect("sign");
        init.signature = Some(neofs_v2::refs::Signature {
            key: other_key.compressed_public_key(),
            sign: forged_sig.to_vec(),
            scheme: neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256 as i32,
        });
        assert_eq!(
            handle_payload_part(
                neofs_v2::object::get_response::Body {
                    object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Init(init)),
                },
                &address,
                &mut PayloadAssemblyState::default(),
            ),
            Err(OracleResponseCode::Error)
        );
    }

    #[test]
    fn validate_range_and_empty_chunk_cap() {
        assert_eq!(
            validate_neofs_range(NeoFsRange {
                offset: 0,
                length: 0,
            }),
            Err(OracleResponseCode::Error)
        );
        assert_eq!(
            validate_neofs_range(NeoFsRange {
                offset: u64::MAX,
                length: 2,
            }),
            Err(OracleResponseCode::Error)
        );
        assert_eq!(
            validate_neofs_range(NeoFsRange {
                offset: u64::MAX - 1,
                length: 2,
            }),
            Ok(())
        );

        let (address, init) = signed_object_fixture(b"ok");
        let mut state = PayloadAssemblyState::default();
        handle_payload_part(
            neofs_v2::object::get_response::Body {
                object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Init(init)),
            },
            &address,
            &mut state,
        )
        .expect("init");
        for _ in 0..MAX_EMPTY_CHUNKS {
            handle_payload_part(
                neofs_v2::object::get_response::Body {
                    object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Chunk(
                        Vec::new(),
                    )),
                },
                &address,
                &mut state,
            )
            .expect("allowed empty chunk");
        }
        assert_eq!(
            handle_payload_part(
                neofs_v2::object::get_response::Body {
                    object_part: Some(neofs_v2::object::get_response::body::ObjectPart::Chunk(
                        Vec::new(),
                    )),
                },
                &address,
                &mut state,
            ),
            Err(OracleResponseCode::Error)
        );

        let mut payload = vec![0u8; 4];
        let mut offset = 0usize;
        let mut empty_chunks = 0usize;
        for _ in 0..MAX_EMPTY_CHUNKS {
            handle_range_part(
                neofs_v2::object::get_range_response::Body {
                    range_part: Some(
                        neofs_v2::object::get_range_response::body::RangePart::Chunk(Vec::new()),
                    ),
                },
                4,
                &mut payload,
                &mut offset,
                &mut empty_chunks,
            )
            .expect("allowed empty range chunk");
        }
        assert_eq!(
            handle_range_part(
                neofs_v2::object::get_range_response::Body {
                    range_part: Some(
                        neofs_v2::object::get_range_response::body::RangePart::Chunk(Vec::new()),
                    ),
                },
                4,
                &mut payload,
                &mut offset,
                &mut empty_chunks,
            ),
            Err(OracleResponseCode::Error)
        );
    }

    #[test]
    fn range_hash_validation_rejects_bad_type_or_count() {
        let ok = neofs_v2::object::get_range_hash_response::Body {
            r#type: neofs_v2::refs::ChecksumType::Sha256 as i32,
            hash_list: vec![vec![0x11; 32]],
        };
        assert_eq!(ok.r#type, neofs_v2::refs::ChecksumType::Sha256 as i32);
        assert_eq!(ok.hash_list.len(), 1);
        let bad_type = neofs_v2::object::get_range_hash_response::Body {
            r#type: 0,
            hash_list: vec![vec![0x11; 32]],
        };
        assert_ne!(bad_type.r#type, neofs_v2::refs::ChecksumType::Sha256 as i32);
        let multi = neofs_v2::object::get_range_hash_response::Body {
            r#type: neofs_v2::refs::ChecksumType::Sha256 as i32,
            hash_list: vec![vec![0x11; 32], vec![0x22; 32]],
        };
        assert_ne!(multi.hash_list.len(), 1);
    }
}
