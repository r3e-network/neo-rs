use super::super::super::proto::neofs_v2;
use super::super::super::{NeoFsAuth, OracleNeoFsProtocol};
use super::shared::{build_signed_request_headers, collect_neofs_stream};
use neo_primitives::OracleResponseCode;
use neo_protocol::payloads::oracle_response::MAX_RESULT_SIZE;
use neo_wallets::KeyPair;
use tonic::transport::Channel;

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
        let mut payload_len = None::<usize>;
        let mut payload = Vec::new();
        let mut offset = 0usize;

        if let Err(code) = collect_neofs_stream!(stream, |body| handle_payload_part(
            body,
            &mut payload_len,
            &mut payload,
            &mut offset,
        )) {
            return (code, String::new());
        }

        if payload_len.is_none() {
            return (OracleResponseCode::Error, String::new());
        }
        match String::from_utf8(payload) {
            Ok(text) => (OracleResponseCode::Success, text),
            Err(_) => (OracleResponseCode::Error, String::new()),
        }
    }
}

/// Consumes one validated Get response body into the accumulating payload.
///
/// The `Init` part announces the object length and allocates the buffer
/// (rejecting anything beyond [`MAX_RESULT_SIZE`]); `Chunk` parts fill it in
/// order. An out-of-order overflow is a `ResponseTooLarge` signal, an
/// over-length chunk is a plain error.
fn handle_payload_part(
    body: neofs_v2::object::get_response::Body,
    payload_len: &mut Option<usize>,
    payload: &mut Vec<u8>,
    offset: &mut usize,
) -> Result<(), OracleResponseCode> {
    match body.object_part {
        Some(neofs_v2::object::get_response::body::ObjectPart::Init(init)) => {
            let Some(header) = init.header else {
                return Err(OracleResponseCode::Error);
            };
            let length = header.payload_length;
            if length > MAX_RESULT_SIZE as u64 {
                return Err(OracleResponseCode::ResponseTooLarge);
            }
            *payload_len = Some(length as usize);
            *payload = vec![0u8; length as usize];
            Ok(())
        }
        Some(neofs_v2::object::get_response::body::ObjectPart::Chunk(chunk)) => {
            let Some(total) = *payload_len else {
                return Err(OracleResponseCode::Error);
            };
            if *offset > total {
                return Err(OracleResponseCode::ResponseTooLarge);
            }
            if *offset + chunk.len() > total {
                return Err(OracleResponseCode::Error);
            }
            payload[*offset..*offset + chunk.len()].copy_from_slice(&chunk);
            *offset += chunk.len();
            Ok(())
        }
        Some(neofs_v2::object::get_response::body::ObjectPart::SplitInfo(_)) => {
            Err(OracleResponseCode::Error)
        }
        None => Err(OracleResponseCode::Error),
    }
}
