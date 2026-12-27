//! The approval cannot replace the transaction the operator reviewed.

use super::*;
use crate::admin::{
    SigningStage,
    access::{AccessError, Grant},
    council_analysis::CouncilSample,
};
use axum::{Extension, extract::State};
use zeroize::Zeroizing;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    challenge: String,
    wallet_password: Zeroizing<String>,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum CouncilRequest {
    List { offset: u32 },
    Detail { id: u32 },
    Submit { ticket: String },
}

pub(super) fn routes(state: Arc<AdminState>) -> Router {
    let mut api = Router::new()
        .route("/api/signing/preview", routing::post(preview))
        .route("/api/signing/approve", routing::post(approve));
    if state.sources.actions.mempool.is_some() {
        // Ordinary operators can inspect a verified entry already in this
        // node. Only Council hosts can supply drafts or site proposals.
        api = api
            .route(
                "/api/council/inspect-pending",
                routing::post(inspect::<true>),
            )
            .route("/api/council/advise", routing::post(advise));
        if state.is_council() {
            api = api.route("/api/council/inspect", routing::post(inspect::<false>));
        }
    }
    if state.is_council() && state.sources.actions.council.is_some() {
        api = api.route("/api/council", routing::post(council));
    }
    api.with_state(state)
}

fn otp(req: &Request) -> Zeroizing<String> {
    Zeroizing::new(
        req.headers()
            .get("x-neo-otp")
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default()
            .to_owned(),
    )
}

async fn council(
    State(state): State<Arc<AdminState>>,
    Extension(grant): Extension<Grant>,
    req: Request,
) -> Response {
    let Some(action) = state.sources.actions.council.clone() else {
        return session::failure(AccessError::Forbidden);
    };
    let code = otp(&req);
    let bytes = match read_limited_body(req).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Ok(request) = serde_json::from_slice::<CouncilRequest>(&bytes) else {
        return session::failure(AccessError::Invalid("invalid Council request"));
    };
    tokio::task::spawn_blocking(move || {
        // Only an opaque ticket can be submitted. Never accept a client-built
        // signature packet or a new transaction through this route.
        if let CouncilRequest::Submit { ticket } = &request {
            if ticket.trim().is_empty() || state.sources.actions.transaction_signing.is_none() {
                return session::failure(AccessError::Forbidden);
            }
            let access = &state.auth.access;
            if let Err(err) = access.authorize_council_submission(&grant, ticket, &code, unix_now())
            {
                if err == AccessError::Unauthorized {
                    access.credential_result(grant.source, false, unix_now());
                }
                return session::failure(err);
            }
        }
        match action(json!(request)) {
            Ok(data) => json_ok(data),
            Err(error) => json_error(StatusCode::BAD_REQUEST, error),
        }
    })
    .await
    .unwrap_or_else(|_| session::failure(AccessError::Storage))
}

async fn preview(
    State(signing): State<Arc<AdminState>>,
    Extension(grant): Extension<Grant>,
    req: Request,
) -> Response {
    let Some(signer) = signing.sources.actions.transaction_signing.clone() else {
        return session::failure(AccessError::Forbidden);
    };
    let bytes = match read_limited_body(req).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Ok(context) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return session::failure(AccessError::Invalid("invalid transaction context"));
    };
    if (context["kind"] == "council") != signing.is_council() {
        return session::failure(AccessError::Forbidden);
    }
    tokio::task::spawn_blocking(move || {
        let tx = match signer(SigningStage::Preview, &context, None) {
            Ok(value) => value,
            Err(error) => return json_error(StatusCode::BAD_REQUEST, error),
        };
        match signing
            .auth
            .access
            .prepare_signature(&grant, context, &tx, unix_now())
        {
            Ok(mut review) => {
                review["transaction"] = tx;
                json_ok(review)
            }
            Err(err) => session::failure(err),
        }
    })
    .await
    .unwrap_or_else(|_| session::failure(AccessError::Storage))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingRequest {
    hash: String,
    review_revision: String,
}

enum ReviewSource {
    Local(serde_json::Value),
    Pool(neo_primitives::UInt256, String),
}

impl ReviewSource {
    fn parse(body: &[u8], pending: bool) -> Option<Self> {
        if pending {
            let request: PendingRequest = serde_json::from_slice(body).ok()?;
            let hash = crate::admin::pool::hash_from(&request.hash)?;
            Some(Self::Pool(hash, request.review_revision))
        } else {
            Some(Self::Local(serde_json::from_slice(body).ok()?))
        }
    }

    fn inspect(
        self,
        pool: &crate::admin::AdminMempool,
    ) -> Result<(serde_json::Value, CouncilSample), Box<Response>> {
        use crate::admin::pool::{PendingReviewError, TrialError};

        let invalid = |reason| Box::new(json_error(StatusCode::BAD_REQUEST, reason));
        let (tx, pending) = match self {
            Self::Local(value) => {
                let tx = crate::RpcServerWallet::inspect_council(
                    &pool.system,
                    &value,
                    pool.simulation_limit,
                )
                .map_err(invalid)?;
                (tx, None)
            }
            Self::Pool(hash, revision) => {
                let tx = pool
                    .inspect_pending_council(&hash, &revision)
                    .map_err(|err| {
                        let (status, message) = match err {
                            PendingReviewError::Invalid(reason) => return invalid(reason),
                            PendingReviewError::Access(TrialError::Missing) => {
                                (StatusCode::NOT_FOUND, "transaction left the local pool")
                            }
                            PendingReviewError::Access(TrialError::Restricted)
                                if pool.simulation_limit == 0 =>
                            {
                                (StatusCode::CONFLICT, "local VM simulation is disabled")
                            }
                            PendingReviewError::Access(TrialError::Restricted) => {
                                return Box::new(changed());
                            }
                            PendingReviewError::Access(TrialError::Unavailable) => (
                                StatusCode::SERVICE_UNAVAILABLE,
                                "local simulation unavailable",
                            ),
                        };
                        Box::new(json_error(status, message.to_owned()))
                    })?;
                (tx, Some((hash, revision)))
            }
        };
        let mut sample = CouncilSample::from_preview(&tx)
            .ok_or_else(|| invalid("invalid Council review".to_owned()))?;
        sample.pending = pending;
        Ok((tx, sample))
    }
}

fn changed() -> Response {
    json_error(
        StatusCode::CONFLICT,
        "transaction or local policy changed. Refresh the transaction and review it again"
            .to_owned(),
    )
}

// A read-only review has no signing callback, approval grant or delivery
// ticket. It shares the live simulation slot and cap with the pool inspector.
async fn inspect<const PENDING: bool>(
    State(state): State<Arc<AdminState>>,
    Extension(grant): Extension<Grant>,
    req: Request,
) -> Response {
    let Some(pool) = state.sources.actions.mempool.clone() else {
        return session::failure(AccessError::Forbidden);
    };
    let body = match read_limited_body(req).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(source) = ReviewSource::parse(&body, PENDING) else {
        return session::failure(AccessError::Invalid("invalid Council transaction"));
    };
    let Ok(permit) = pool.simulation_slot.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "another simulation is in progress".to_owned(),
        );
    };
    tokio::task::spawn_blocking(move || {
        let _guard = permit;
        let (tx, sample) = match source.inspect(&pool) {
            Ok(data) => data,
            Err(response) => return *response,
        };
        match state
            .auth
            .access
            .prepare_inspection(&grant, sample, unix_now())
        {
            Ok(mut review) => {
                review["transaction"] = tx;
                json_ok(review)
            }
            Err(err) => session::failure(err),
        }
    })
    .await
    .unwrap_or_else(|_| session::failure(AccessError::Storage))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Consultation {
    review_id: String,
}

async fn advise(
    State(state): State<Arc<AdminState>>,
    Extension(grant): Extension<Grant>,
    req: Request,
) -> Response {
    let bytes = match read_limited_body(req).await {
        Ok(bytes) => bytes,
        Err(response) => return *response,
    };
    let Ok(Consultation { review_id }) = serde_json::from_slice(&bytes) else {
        return session::failure(AccessError::Invalid("expected only a Council review ID"));
    };
    let auth = Arc::clone(&state.auth);
    let pool = state.sources.actions.mempool.clone();
    advisory::run(Arc::clone(&auth), pool, move |pool, advisor| {
        let current = || auth.access.council_sample(&grant, &review_id, unix_now());
        let sample = match current() {
            Ok(value) => value,
            Err(err) => return session::failure(err),
        };
        if !sample.is_current(&pool) {
            return changed();
        }
        tracing::info!(target:"neo::admin::audit", source=?grant.source, height=sample.height, hash=%sample.hash, "operator requested redacted Council analysis");
        let advice = match advisor.review(sample.evidence.clone()) {
            Ok(value) => value,
            Err(response) => return *response,
        };
        if let Err(err) = current() {
            return session::failure(err);
        }
        if !sample.is_current(&pool) {
            return changed();
        }
        let height = pool.system.current_block_index();
        json_ok(json!({
            "advisory_only":true, "hash":sample.hash, "network_magic":sample.network,
            "block_hash":sample.block_hash, "block_height":sample.height,
            "observations_changed":height != sample.height,"advice":advice
        }))
    }).await
}

async fn approve(
    State(signing): State<Arc<AdminState>>,
    Extension(grant): Extension<Grant>,
    req: Request,
) -> Response {
    let Some(signer) = signing.sources.actions.transaction_signing.clone() else {
        return session::failure(AccessError::Forbidden);
    };
    let code = otp(&req);
    let bytes = match read_limited_body(req).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Ok(approval) = serde_json::from_slice::<Approval>(&bytes) else {
        return session::failure(AccessError::Invalid(
            "expected a preview challenge and wallet password",
        ));
    };
    if approval.wallet_password.is_empty() {
        return session::failure(AccessError::Invalid("enter the wallet password"));
    }
    tokio::task::spawn_blocking(move || {
        let access = &signing.auth.access;
        let (stage, context) = match access.take_signature(&grant, &approval.challenge, &code, unix_now()) {
            Ok(context) => context,
            Err(err) => {
                if err == AccessError::Unauthorized {
                    access.credential_result(grant.source, false, unix_now());
                }
                return session::failure(err);
            }
        };
        match signer(
            stage,
            &context,
            Some(approval.wallet_password.as_str()),
        ) {
            Ok(mut report) => {
                // An approval may already have produced a signature even if
                // the session can no longer submit it. Preserve that result.
                if let Some(ticket) = report.get("submission_ticket").and_then(|v| v.as_str())
                    && (!signing.is_council()
                        || signing.sources.actions.council.is_none()
                        || context["source"] != "neo3scan"
                        || ticket.is_empty()
                        || access.bind_council_ticket(&grant, ticket, unix_now()).is_err())
                {
                    report["submission_ticket"] = serde_json::Value::Null;
                }
                tracing::info!(target:"neo::admin::audit", hash=?report.pointer("/transaction/hash").and_then(|h|h.as_str()), source=?grant.source, "operator approved transaction signature");
                json_ok(report)
            }
            Err(error) => json_error(StatusCode::BAD_REQUEST, error),
        }
    })
    .await
    .unwrap_or_else(|_| session::failure(AccessError::Storage))
}
