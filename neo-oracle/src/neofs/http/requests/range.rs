use super::super::super::{NeoFsAuth, NeoFsRange, OracleNeoFsProtocol};
use super::super::utils::{finish_get, range_header_value};
use neo_primitives::OracleResponseCode;

impl OracleNeoFsProtocol {
    pub(super) async fn fetch_range(
        &self,
        auth: &NeoFsAuth,
        object_url: &str,
        range: NeoFsRange,
    ) -> (OracleResponseCode, String) {
        let header = match range_header_value(range) {
            Ok(header) => header,
            Err((code, message)) => return (code, message),
        };
        let Ok(builder) = self.request_builder(reqwest::Method::GET, object_url, auth) else {
            return (OracleResponseCode::Error, String::new());
        };
        finish_get(builder.header(reqwest::header::RANGE, header)).await
    }
}
