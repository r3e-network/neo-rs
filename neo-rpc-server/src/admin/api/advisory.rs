//! One bounded provider lane for all operator-initiated transaction reviews.
//! The signer and model never share a callback. Evidence comes from the live
//! transaction pool or an immutable server-side Council preview.
use super::*;
use crate::admin::AdminMempool;
use serde_json::Value;

pub(super) struct Advisor {
    auth: Arc<AdminAuth>,
    invoke: AdminAction,
}

fn disabled() -> Response {
    json_error(
        StatusCode::FORBIDDEN,
        "model analysis is disabled by the access policy".to_owned(),
    )
}

fn unavailable() -> Response {
    json_error(
        StatusCode::BAD_GATEWAY,
        "model unavailable or returned an invalid report. Local analysis remains available"
            .to_owned(),
    )
}

impl Advisor {
    pub(super) fn review(&self, evidence: Value) -> Result<Value, Box<Response>> {
        if !self.auth.access.allow_model() {
            return Err(Box::new(disabled()));
        }
        let advice = (self.invoke)(evidence).map_err(|_| Box::new(unavailable()))?;
        if !self.auth.access.allow_model() {
            return Err(Box::new(disabled()));
        }
        Ok(advice)
    }
}

pub(super) async fn run(
    auth: Arc<AdminAuth>,
    pool: Option<AdminMempool>,
    task: impl FnOnce(AdminMempool, Advisor) -> Response + Send + 'static,
) -> Response {
    if !auth.access.allow_model() {
        return disabled();
    }
    let Some(pool) = pool else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "live mempool unavailable".to_owned(),
        );
    };
    let Some(invoke) = pool.advisor.clone() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no advisory model is configured".to_owned(),
        );
    };
    let Ok(permit) = pool.model_slot.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "another review is in progress".to_owned(),
        );
    };
    let work = tokio::task::spawn_blocking(move || {
        // If the HTTP request is abandoned, retain the permit until inference ends.
        let _guard = permit;
        task(pool, Advisor { auth, invoke })
    });
    match tokio::time::timeout(Duration::from_secs(30), work).await {
        Ok(Ok(response)) => response,
        _ => unavailable(),
    }
}
