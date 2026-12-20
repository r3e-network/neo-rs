use super::super::super::{NeoFsAuth, OracleNeoFsProtocol};
use super::super::utils::finish_get;
use neo_primitives::OracleResponseCode;

impl OracleNeoFsProtocol {
    pub(super) async fn fetch_payload(
        &self,
        auth: &NeoFsAuth,
        object_url: &str,
    ) -> (OracleResponseCode, String) {
        let Ok(builder) = self.request_builder(reqwest::Method::GET, object_url, auth) else {
            return (OracleResponseCode::Error, String::new());
        };
        finish_get(builder).await
    }
}
