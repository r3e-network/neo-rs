use super::super::super::{NeoFsAuth, NeoFsRange, OracleNeoFsProtocol};
use super::super::utils::{hash_response_body, map_neofs_status, range_header_value};
use neo_primitives::OracleResponseCode;

impl OracleNeoFsProtocol {
    pub(super) async fn fetch_hash(
        &self,
        auth: &NeoFsAuth,
        object_url: &str,
        range: Option<NeoFsRange>,
    ) -> (OracleResponseCode, String) {
        let Ok(mut builder) = self.request_builder(reqwest::Method::GET, object_url, auth) else {
            return (OracleResponseCode::Error, String::new());
        };
        if let Some(range) = range {
            let header = match range_header_value(range) {
                Ok(header) => header,
                Err((code, message)) => return (code, message),
            };
            builder = builder.header(reqwest::header::RANGE, header);
        }

        let Ok(response) = builder.send().await else {
            return (OracleResponseCode::Timeout, String::new());
        };

        if let Some(code) = map_neofs_status(response.status()) {
            return (code, String::new());
        }

        let hash = match hash_response_body(response).await {
            Ok(hash) => hash,
            Err(code) => return (code, String::new()),
        };
        (OracleResponseCode::Success, format!("\"{hash}\""))
    }
}
