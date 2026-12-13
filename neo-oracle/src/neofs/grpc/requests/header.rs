use super::super::super::json::build_neofs_grpc_header_json;
use super::super::super::proto::neofs_v2;
use super::super::super::{NeoFsAuth, OracleNeoFsProtocol};
use super::super::verify::{validate_neofs_response, verify_neofs_signature_bytes};
use super::shared::build_signed_request_headers;
use neo_primitives::OracleResponseCode;
use neo_wallets::KeyPair;
use prost::Message;
use tonic::transport::Channel;

impl OracleNeoFsProtocol {
    pub(in super::super::super) async fn fetch_header_grpc(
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

    pub(in super::super::super) async fn fetch_header_object_grpc(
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
}

/// Verifies NeoFS content-addressed header integrity and object signature:
/// 1. `header.container_id` matches the requested `address.container_id`.
/// 2. `SHA-256(header.encode_to_vec()) == object_id.value` (32 bytes).
/// 3. `signature` validly signs `object_id.encode_to_vec()`.
pub(super) fn verify_neofs_object_header(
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
    let header_cid = header
        .container_id
        .as_ref()
        .ok_or_else(|| "missing header container id".to_string())?;
    if header_cid.value != expected_cid.value {
        return Err("header container id mismatch".to_string());
    }
    if object_id.value.len() != 32 {
        return Err("invalid object id length".to_string());
    }
    let expected_hash = neo_cryptography::Crypto::sha256(&header.encode_to_vec());
    if expected_hash.as_slice() != object_id.value.as_slice() {
        return Err("header object id hash mismatch".to_string());
    }
    if !verify_neofs_signature_bytes(signature, &object_id.encode_to_vec()) {
        return Err("invalid object signature".to_string());
    }
    Ok(())
}
