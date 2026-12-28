//! Authenticated operations scoped to this node's pre-consensus queues.

use super::*;

use crate::admin::{
    AdminMempool,
    access::Grant,
    pool::{List, TrialError, hash_from, witness_row},
};
#[cfg(feature = "mcp")]
pub use agent::AgentPool;
use axum::{
    Extension,
    extract::{Path, Query, State},
};
use neo_primitives::{UInt256, VerifyResult, time_provider::unix_millis};
use neo_system::mempool::tx_firewall::WitnessExtensionError;
use serde::Deserialize;
use serde_json::Value;

#[cfg(feature = "mcp")]
mod agent;

#[derive(Clone)]
struct Console {
    pool: Option<AdminMempool>,
    auth: Arc<AdminAuth>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    hash: String,
    review_revision: Option<String>,
    reason: String,
    decision: Decision,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Decision {
    Hold {
        seconds: u32,
    },
    HoldUntilExpiry {},
    Release {
        id: String,
    },
    Recheck {},
    ClearQuarantine {
        created_at_ms: u64,
        episode: u8,
    },
    ReleaseWitnessBan {
        #[serde(deserialize_with = "witness_id")]
        id: u64,
    },
    ExtendWitnessBan {
        #[serde(deserialize_with = "witness_id")]
        id: u64,
        seconds: u32,
    },
}

// A JS number cannot round-trip all record IDs. The Web API uses decimal strings.
fn witness_id<'de, D: serde::Deserializer<'de>>(input: D) -> Result<u64, D::Error> {
    let text = String::deserialize(input)?;
    let id = text.parse::<u64>().map_err(serde::de::Error::custom)?;
    if text != id.to_string() {
        return Err(serde::de::Error::custom("invalid witness isolation id"));
    }
    Ok(id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransactionRef {
    hash: String,
    review_revision: Option<String>,
}

pub(super) fn routes(auth: Arc<AdminAuth>, pool: Option<AdminMempool>) -> Router {
    Router::new()
        .route("/api/mempool", routing::get(list))
        .route("/api/transactions/{hash}", routing::get(outcome))
        .route("/api/mempool/transaction/{hash}", routing::get(detail))
        .route("/api/mempool/review", routing::post(review))
        .route("/api/mempool/simulate", routing::post(simulate))
        .route("/api/mempool/advise", routing::post(advise))
        .with_state(Console { pool, auth })
}

fn error(status: StatusCode, message: &str) -> Response {
    json_error(status, message.to_owned())
}

fn offline() -> Response {
    error(StatusCode::SERVICE_UNAVAILABLE, "live mempool unavailable")
}

fn busy() -> Response {
    error(
        StatusCode::TOO_MANY_REQUESTS,
        "another review is in progress",
    )
}

fn missing() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "transaction is no longer in this node's queues",
    )
}

async fn parse<T: serde::de::DeserializeOwned>(req: Request) -> Result<T, Box<Response>> {
    let body = read_limited_body(req).await?;
    serde_json::from_slice(&body)
        .map_err(|_| Box::new(error(StatusCode::BAD_REQUEST, "invalid review request")))
}

async fn list(State(console): State<Console>, Query(query): Query<List>) -> Response {
    let Some(pool) = console.pool else {
        return offline();
    };
    let Ok(permit) = pool.view_slots.clone().try_acquire_owned() else {
        return busy();
    };
    let allowed = console.auth.access.allow_model();
    match tokio::task::spawn_blocking(move || {
        let _guard = permit;
        pool.list(query)
    })
    .await
    {
        Ok(Ok(mut result)) => {
            result["model_allowed"] = json!(allowed);
            json_ok(result)
        }
        Ok(Err(msg)) => error(StatusCode::BAD_REQUEST, msg),
        Err(_) => offline(),
    }
}

async fn detail(State(console): State<Console>, Path(raw): Path<String>) -> Response {
    let Some(hash) = hash_from(&raw) else {
        return error(StatusCode::BAD_REQUEST, "invalid transaction hash");
    };
    let Some(pool) = console.pool else {
        return offline();
    };
    let Ok(permit) = pool.view_slots.clone().try_acquire_owned() else {
        return busy();
    };
    match tokio::task::spawn_blocking(move || {
        let _guard = permit;
        pool.detail(&hash)
    })
    .await
    {
        Ok(Some(value)) => json_ok(value),
        Ok(None) => missing(),
        Err(_) => offline(),
    }
}

/// Look up a transaction even after it has left the local queue. Take the
/// same view slot as the inspector and release it in the blocking worker.
async fn outcome(State(console): State<Console>, Path(raw): Path<String>) -> Response {
    let Some(hash) = hash_from(&raw) else {
        return error(StatusCode::BAD_REQUEST, "invalid transaction hash");
    };
    let Some(pool) = console.pool else {
        return offline();
    };
    if !pool.transaction_status_enabled {
        return error(StatusCode::FORBIDDEN, "transaction status disabled");
    }
    let Ok(permit) = pool.view_slots.clone().try_acquire_owned() else {
        return busy();
    };
    match tokio::task::spawn_blocking(move || {
        let _guard = permit;
        let (height, tip, rows) =
            crate::exchange_api::inspect_transaction_statuses(&pool.system, &[hash]).ok()?;
        let mut row = rows.into_iter().next()?;
        // No raw exception text, sender, witness, tracking notes or scripts.
        // Keep this projection independent of future fields in the exchange API.
        let mut result = json!({
            "network_magic":pool.system.settings().network,
            "current_height":height,
            "tip_hash":tip.to_string(),
        });
        for field in [
            "txid",
            "status",
            "tracked_for_rebroadcast",
            "valid_until_block",
            "blocks_until_expiry",
            "blockhash",
            "blockindex",
            "blocktime",
            "confirmations",
            "vmstate",
            "execution_evidence",
            "compact_history",
            "witnesses_may_be_incomplete",
            "state_root_validated",
        ] {
            if let Some(value) = row.get_mut(field) {
                result[field] = value.take();
            }
        }
        Some(result)
    })
    .await
    {
        Ok(Some(result)) => json_ok(result),
        Ok(None) | Err(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "transaction status unavailable",
        ),
    }
}

enum Outcome {
    Done(Value),
    Submitted(tokio::sync::oneshot::Receiver<neo_execution::ledger::RelayOutcome>),
}

enum ReviewConflict {
    Message(&'static str),
    Extension(WitnessExtensionError),
}

impl From<&'static str> for ReviewConflict {
    fn from(message: &'static str) -> Self {
        Self::Message(message)
    }
}

impl ReviewConflict {
    fn message(self) -> &'static str {
        match self {
            Self::Message(message) => message,
            Self::Extension(error) => error.message(),
        }
    }
}

fn apply(pool: &AdminMempool, hash: UInt256, review: Review) -> Result<Outcome, ReviewConflict> {
    let system = &pool.system;
    let handle = system.mempool();
    let check = |locked: &mut neo_system::mempool::MemoryPool| {
        pool.check_revision(locked, &hash, review.review_revision.as_deref())
    };
    let checked_pool = || {
        let mut locked = handle.lock();
        check(&mut locked)?;
        Ok::<_, &'static str>(locked)
    };
    match review.decision {
        decision @ (Decision::Hold { .. } | Decision::HoldUntilExpiry {}) => {
            let mut locked = checked_pool()?;
            let hold = if let Decision::Hold { seconds } = decision {
                locked.hold_transaction(
                    &hash,
                    &review.reason,
                    u64::from(seconds) * 1000,
                    unix_millis(),
                )
            } else {
                locked.hold_transaction_until_expiry(
                    &hash,
                    &review.reason,
                    system.current_block_index(),
                    unix_millis(),
                )
            }?;
            Ok(Outcome::Done(json!({
                "outcome":"held","id":hold.id.to_string(),
                "expires_at_ms":hold.expires_at_ms(),
                "expires_at_block":hold.expires_at_block(),
            })))
        }
        Decision::Release { id } => {
            let id = id.parse().map_err(|_| "invalid hold id")?;
            let _guard = checked_pool()?;
            system
                .release_held_transaction(&hash, id)
                .map(Outcome::Submitted)
                .map_err(ReviewConflict::Message)
        }
        Decision::Recheck {} => system
            .recheck_unverified_transaction(&hash, check)
            .map(Outcome::Submitted)
            .map_err(ReviewConflict::Message),
        Decision::ExtendWitnessBan { id, .. } => {
            let record = system
                .tx_firewall()
                .try_extend_witness_ban(&hash, id, unix_millis())
                .map_err(ReviewConflict::Extension)?;
            Ok(Outcome::Done(json!({
                "outcome":"witness_ban_extended","id":id.to_string(),
                "record":witness_row(&record),
            })))
        }
        Decision::ReleaseWitnessBan { id } => {
            // No payload is held here. A future submission still needs full verification.
            if !system
                .tx_firewall()
                .release_witness_ban(&hash, id, unix_millis())
            {
                return Err("witness isolation changed or expired".into());
            }
            Ok(Outcome::Done(
                json!({"outcome":"witness_ban_released","id":id.to_string()}),
            ))
        }
        Decision::ClearQuarantine {
            created_at_ms,
            episode,
        } => {
            let mut locked = checked_pool()?;
            let now = unix_millis();
            let Some((tx, verified)) = locked.try_get_with_verified(&hash) else {
                return Err("transaction left the pool".into());
            };
            if !locked
                .quarantine_metadata(&hash, now)
                .is_some_and(|q| q.created_at_unix_ms == created_at_ms && q.episode == episode)
            {
                return Err("quarantine has changed or expired".into());
            }
            if tx.valid_until_block() <= system.current_block_index()
                || system.tx_firewall().check_transaction(&tx, now).is_some()
            {
                return Err("transaction has expired or a separate policy still applies".into());
            }
            locked.release_quarantine(&hash);
            Ok(Outcome::Done(
                json!({"outcome":"quarantine_cleared","verified":verified}),
            ))
        }
    }
}

async fn admission_report(outcome: Outcome, hash: UInt256) -> Value {
    match outcome {
        Outcome::Done(value) => value,
        Outcome::Submitted(receiver) => {
            // A timeout means unknown, never success. The ordinary admission
            // actor may still finish after this response.
            match tokio::time::timeout(Duration::from_secs(8), receiver).await {
                Ok(Ok(outcome)) if outcome.hash == hash => {
                    let admitted = outcome.result == VerifyResult::Succeed;
                    json!({"outcome":if admitted {"admitted"} else {"not_admitted"},
                        "admission":format!("{:?}",outcome.result)})
                }
                _ => json!({"outcome":"unknown"}),
            }
        }
    }
}

async fn review(
    State(console): State<Console>,
    Extension(grant): Extension<Grant>,
    req: Request,
) -> Response {
    let Some(pool) = console.pool else {
        return offline();
    };
    let command = match parse::<Review>(req).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(hash) = hash_from(&command.hash) else {
        return error(StatusCode::BAD_REQUEST, "invalid transaction hash");
    };
    if command.reason.trim().is_empty()
        || command.reason.len() > 256
        || command.reason.chars().any(char::is_control)
    {
        return error(
            StatusCode::BAD_REQUEST,
            "provide a single-line reason of at most 256 bytes",
        );
    }
    let action = match command.decision {
        Decision::Hold { seconds: 5..=900 } => "hold",
        Decision::Hold { .. } => {
            return error(
                StatusCode::BAD_REQUEST,
                "hold lifetime must be 5 to 900 seconds",
            );
        }
        Decision::HoldUntilExpiry {} => "hold_until_expiry",
        Decision::Release { .. } => "release",
        Decision::ReleaseWitnessBan { .. } | Decision::ExtendWitnessBan { .. }
            if command.review_revision.is_some() =>
        {
            return error(
                StatusCode::BAD_REQUEST,
                "witness isolation requires its own record id",
            );
        }
        Decision::ReleaseWitnessBan { .. } => "release_witness_ban",
        Decision::ExtendWitnessBan { seconds, .. }
            if u64::from(seconds) * 1000
                == neo_system::mempool::tx_firewall::MAX_BLACKLIST_TTL_MS =>
        {
            "extend_witness_ban"
        }
        Decision::ExtendWitnessBan { .. } => {
            return error(
                StatusCode::BAD_REQUEST,
                "witness isolation extension must be 900 seconds",
            );
        }
        Decision::ClearQuarantine { .. } => "clear_quarantine",
        Decision::Recheck {} => "recheck",
    };
    // The note is visible only while the entry is held. Do not export
    // operator-provided free text to log collectors.
    tracing::info!(target:"neo::admin::audit", source=?grant.source, %hash, action, "operator requested local mempool review");
    let mut report = match tokio::task::spawn_blocking(move || apply(&pool, hash, command)).await {
        Ok(Ok(outcome)) => admission_report(outcome, hash).await,
        Ok(Err(ReviewConflict::Extension(reason @ WitnessExtensionError::LimitReached))) => {
            // The reviewed lease is still valid. Keep release available in the console.
            return (
                StatusCode::CONFLICT,
                axum::Json(json!({"error":reason.message(),"reason":"witness_extension_limit"})),
            )
                .into_response();
        }
        Ok(Err(conflict)) => return error(StatusCode::CONFLICT, conflict.message()),
        Err(_) => return offline(),
    };
    report["hash"] = json!(hash.to_string());
    report["action"] = json!(action);
    report["local_only"] = json!(true);
    // Keep witness fingerprints inside the authenticated console.
    let audit = if report.get("record").is_some() {
        &report["outcome"]
    } else {
        &report
    };
    tracing::info!(target:"neo::admin::audit", source=?grant.source, %hash, action, result=%audit, "operator mempool review completed");
    json_ok(report)
}

async fn simulate(
    State(console): State<Console>,
    Extension(grant): Extension<Grant>,
    req: Request,
) -> Response {
    let request = match parse::<TransactionRef>(req).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(hash) = hash_from(&request.hash) else {
        return error(StatusCode::BAD_REQUEST, "invalid transaction hash");
    };
    let Some(pool) = console.pool else {
        return offline();
    };
    let Ok(permit) = pool.simulation_slot.clone().try_acquire_owned() else {
        return busy();
    };
    tracing::info!(target:"neo::admin::audit", source=?grant.source, %hash, "operator requested local VM simulation");
    match tokio::task::spawn_blocking(move || {
        let _guard = permit;
        pool.simulate(&hash, request.review_revision.as_deref())
    })
    .await
    {
        Ok(Ok(report)) => json_ok(report),
        Ok(Err(TrialError::Missing)) => missing(),
        Ok(Err(TrialError::Restricted)) => error(
            StatusCode::CONFLICT,
            "simulation unavailable under current transaction status or policy",
        ),
        _ => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "local simulation unavailable",
        ),
    }
}

async fn advise(
    State(console): State<Console>,
    Extension(grant): Extension<Grant>,
    req: Request,
) -> Response {
    let request = match parse::<TransactionRef>(req).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(hash) = hash_from(&request.hash) else {
        return error(StatusCode::BAD_REQUEST, "invalid transaction hash");
    };
    advisory::run(console.auth, console.pool, move |pool, advisor| {
        tracing::info!(target:"neo::admin::audit", source=?grant.source, %hash, "operator requested redacted model analysis");
        let sampled_at_ms = unix_millis();
        let Some(sample) = pool.review_sample(&hash) else {
            return missing();
        };
        if let Some(expected) = request.review_revision
            && sample.revision != expected
        {
            return error(
                StatusCode::CONFLICT,
                "refresh the transaction to review its new status",
            );
        }
        let advice = match advisor.review(sample.features.clone()) {
            Ok(value) => value,
            Err(response) => return *response,
        };
        let Some(current) = pool.review_sample(&hash) else {
            return missing();
        };
        // The height or the sender's pending count can change during the
        // request. Discard advice if the handling decision itself changed.
        if sample.revision != current.revision {
            return error(
                StatusCode::CONFLICT,
                "refresh the transaction to review its new status",
            );
        }
        json_ok(
            json!({"hash":hash.to_string(),"advisory_only":true,"advice":advice,
            "sampled_at_ms":sampled_at_ms,"observations_changed":current.features != sample.features}),
        )
    }).await
}
