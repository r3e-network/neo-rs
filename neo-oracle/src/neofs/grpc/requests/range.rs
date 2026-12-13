use super::super::super::proto::neofs_v2;
use super::super::super::{NeoFsAuth, NeoFsRange, OracleNeoFsProtocol};
use super::shared::{build_signed_request_headers, collect_neofs_stream};
use neo_primitives::OracleResponseCode;
use neo_wallets::KeyPair;
use tonic::transport::Channel;

impl OracleNeoFsProtocol {
    pub(in super::super::super) async fn fetch_range_grpc(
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

        if let Err(code) = collect_neofs_stream!(stream, |body| handle_range_part(
            body,
            total,
            &mut payload,
            &mut offset,
        )) {
            return (code, String::new());
        }

        finalize_range_payload(payload, offset, total)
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

/// Consumes one validated GetRange response body into the accumulating
/// buffer. A chunk may never write past the requested range.
fn handle_range_part(
    body: neofs_v2::object::get_range_response::Body,
    total: usize,
    payload: &mut [u8],
    offset: &mut usize,
) -> Result<(), OracleResponseCode> {
    match body.range_part {
        Some(neofs_v2::object::get_range_response::body::RangePart::Chunk(chunk)) => {
            if *offset > total || *offset + chunk.len() > total {
                return Err(OracleResponseCode::Error);
            }
            payload[*offset..*offset + chunk.len()].copy_from_slice(&chunk);
            *offset += chunk.len();
            Ok(())
        }
        Some(neofs_v2::object::get_range_response::body::RangePart::SplitInfo(_)) => {
            Err(OracleResponseCode::Error)
        }
        None => Err(OracleResponseCode::Error),
    }
}

#[cfg(test)]
mod tests {
    use super::finalize_range_payload;
    use neo_primitives::OracleResponseCode;

    #[test]
    fn finalize_range_payload_rejects_truncated_stream() {
        let payload = vec![b'a', b'b', 0, 0];
        let (code, body) = finalize_range_payload(payload, 2, 4);
        assert_eq!(code, OracleResponseCode::Error);
        assert!(body.is_empty());
    }

    #[test]
    fn finalize_range_payload_accepts_exact_utf8_stream() {
        let payload = b"neofs-ok".to_vec();
        let (code, body) = finalize_range_payload(payload.clone(), payload.len(), payload.len());
        assert_eq!(code, OracleResponseCode::Success);
        assert_eq!(body, "neofs-ok");
    }
}
