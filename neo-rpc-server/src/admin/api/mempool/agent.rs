//! Narrow MCP adapter for this node's mempool. In particular an Agent cannot
//! release a human operator's hold, clear quarantine or force admission.

use super::{
    AdminMempool, Decision, Outcome, Review, ReviewConflict, TrialError, admission_report, apply,
    hash_from,
};
use crate::admin::api::{AgentAccess, AgentScope};
use neo_primitives::{UInt256, time_provider::unix_millis};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};

mod council;

const LIST: &str = "neo_get_mempool";
const DETAIL: &str = "neo_inspect_transaction";
const TRIAL: &str = "neo_simulate_pending_transaction";
const PENDING_COUNCIL: &str = "neo_review_pending_council_transaction";
const HOLD: &str = "neo_hold_transaction";
const RELEASE: &str = "neo_release_transaction";
const RECHECK: &str = "neo_recheck_transaction";
const MAX_HOLDS: usize = 16;
const BUSY: &str = "another mempool operation is in progress";

/// Bounded, process-local ownership records. A restart loses the ability to
/// release old holds early. Their original TTL remains authoritative.
type Holds = HashMap<UInt256, (String, u64)>;

/// Access to redacted transaction views and short, revision-bound changes.
#[derive(Clone, Debug)]
pub struct AgentPool {
    pool: AdminMempool,
    holds: Arc<Mutex<Holds>>,
    council_review: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    tx_hash: String,
    review_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    tx_hash: String,
    review_revision: String,
    reason: String,
    seconds: Option<u32>,
    hold_id: Option<String>,
}

fn revision(value: &str) -> Result<&str, &'static str> {
    if value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(value)
    } else {
        Err("obtain review_revision from neo_inspect_transaction first")
    }
}

impl AgentPool {
    /// The caller supplies the same gas ceiling as the node's RPC service.
    #[must_use]
    pub fn new(pool: AdminMempool) -> Self {
        Self {
            pool,
            holds: Arc::default(),
            council_review: false,
        }
    }

    /// The node opts in only for its resolved Council role. A zero VM
    /// budget disables the tool for discovery and direct calls alike.
    #[must_use]
    pub fn with_council_review(mut self, enabled: bool) -> Self {
        self.council_review = enabled && self.pool.simulation_limit > 0;
        self
    }

    /// Include role-specific tools alongside the original mempool catalog.
    #[must_use]
    pub fn enabled_tools(&self, scope: AgentScope) -> Vec<Value> {
        let mut tools = Self::catalog(scope);
        if self.pool.simulation_limit == 0 {
            tools.retain(|tool| tool["name"] != TRIAL && tool["name"] != PENDING_COUNCIL);
        }
        if self.council_review {
            tools.push(council::tool());
        }
        tools
    }

    /// Resolve a tool under this node's role and the caller's scope.
    #[must_use]
    pub fn resolve_enabled(&self, scope: AgentScope, name: &str) -> Option<&'static str> {
        if self.council_review && name == council::REVIEW {
            return Some(council::REVIEW);
        }
        if self.pool.simulation_limit == 0 && matches!(name, TRIAL | PENDING_COUNCIL) {
            return None;
        }
        Self::resolve(scope, name)
    }

    /// Advertise control operations only to a separately authorized caller.
    #[must_use]
    pub fn catalog(scope: AgentScope) -> Vec<Value> {
        let hash = json!({"type":"string","pattern":"^(0x)?[a-fA-F0-9]{64}$"});
        let rev = json!({"type":"string","pattern":"^[a-f0-9]{64}$"});
        let mut tools = Vec::new();
        let mut tool = |name: &str,
                        description: &str,
                        properties: Value,
                        required: &[&str],
                        read: bool| {
            tools.push(json!({"name":name,"description":description,
                "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},
                "annotations":{"readOnlyHint":read,"destructiveHint":!read,"idempotentHint":read,"openWorldHint":false}}));
        };
        tool(
            LIST,
            "Inspect local mempool counts, review flags, a bounded page and separate process-wide witness and simulation worker loads. Holds are outside the pool. Witness isolations expose only an active count. Optional block_vm_activity identifies the longest tracked block VM run at 30s or more. It includes speculation, recomputation and replay, proves neither confirmation nor rejection and must not trigger operator actions.",
            json!({"status":{"type":"string","enum":["all","verified","unverified","held","quarantined","attention"]},
            "q":{"type":"string","maxLength":66},"limit":{"type":"integer","minimum":1,"maximum":100},
            "offset":{"type":"integer","minimum":0}}),
            &[],
            true,
        );
        tool(
            DETAIL,
            "Get a pending transaction's current review revision, local disposition and anomaly signals. A transfer preview is not proof of settlement.",
            json!({"tx_hash":hash}),
            &["tx_hash"],
            true,
        );
        tool(
            TRIAL,
            "Run the reviewed pending transaction on a disposable snapshot. Local timeouts and gas caps are inconclusive.",
            json!({"tx_hash":hash,"review_revision":rev}),
            &["tx_hash", "review_revision"],
            true,
        );
        tool(
            PENDING_COUNCIL,
            "Review a fully signed, verified Council transaction in this local mempool. Use tx_hash and the current review_revision from neo_inspect_transaction. No arbitrary payload, model, signing or relay. A successful simulation is not a receipt.",
            json!({"tx_hash":hash,"review_revision":rev}),
            &["tx_hash", "review_revision"],
            true,
        );
        if scope == AgentScope::Control {
            for (name, desc) in [
                (
                    HOLD,
                    "Temporarily hold this local transaction for 5-300 seconds. Maximum 16 active Agent holds. No effect on a committed block.",
                ),
                (
                    RELEASE,
                    "Release an Agent-owned hold to ordinary transaction verification. A submission or unknown outcome is not an acceptance.",
                ),
                (
                    RECHECK,
                    "Submit an unverified transaction to normal admission checks. Query status following any ambiguous result.",
                ),
            ] {
                let mut properties = json!({"tx_hash":hash,"review_revision":rev,
                    "reason":{"type":"string","minLength":1,"maxLength":160}});
                let mut required = vec!["tx_hash", "review_revision", "reason"];
                if name == HOLD {
                    properties["seconds"] = json!({"type":"integer","minimum":5,"maximum":300});
                    required.push("seconds");
                } else if name == RELEASE {
                    properties["hold_id"] = json!({"type":"string","minLength":1,"maxLength":128});
                    required.push("hold_id");
                }
                tool(name, desc, properties, &required, false);
            }
        }
        tools
    }

    /// Resolve a fixed audit name without allocating the discovery catalog.
    #[must_use]
    pub fn resolve(scope: AgentScope, name: &str) -> Option<&'static str> {
        match name {
            LIST => Some(LIST),
            DETAIL => Some(DETAIL),
            TRIAL => Some(TRIAL),
            PENDING_COUNCIL => Some(PENDING_COUNCIL),
            HOLD if scope == AgentScope::Control => Some(HOLD),
            RELEASE if scope == AgentScope::Control => Some(RELEASE),
            RECHECK if scope == AgentScope::Control => Some(RECHECK),
            _ => None,
        }
    }

    /// Execute one known tool. Callers must authenticate and validate scope
    /// before listing or invoking any tools.
    ///
    /// # Errors
    /// Returns a bounded diagnostic when a precondition or policy fails.
    pub async fn call(
        &self,
        access: &AgentAccess,
        scope: AgentScope,
        name: &str,
        args: Value,
    ) -> Result<Value, &'static str> {
        let pool = self.clone();
        let access = access.clone();
        let tool = self
            .resolve_enabled(scope, name)
            .ok_or("tool unavailable")?;
        let simulate = matches!(tool, TRIAL | PENDING_COUNCIL | council::REVIEW);
        if simulate || matches!(tool, LIST | DETAIL) {
            let slots = if simulate {
                &self.pool.simulation_slot
            } else {
                &self.pool.view_slots
            };
            let permit = slots.clone().try_acquire_owned().map_err(|_| BUSY)?;
            return tokio::task::spawn_blocking(move || {
                let _guard = permit;
                if !access.allows(scope) {
                    return Err("automation no longer authorized");
                }
                let result = if tool == council::REVIEW {
                    council::review(&pool.pool, &args)
                } else {
                    pool.read(tool, args)
                }?;
                if !access.allows(scope) {
                    return Err("automation no longer authorized");
                }
                Ok(result)
            })
            .await
            .map_err(|_| "mempool read unavailable")?;
        }
        let (outcome, hash) = tokio::task::spawn_blocking(move || {
            let result = pool.change(&access, tool, args);
            access.record(tool, if result.is_ok() { 202 } else { 409 });
            result
        })
        .await
        .map_err(|_| "outcome unknown, check transaction status")??;
        let mut report = admission_report(outcome, hash).await;
        report["tx_hash"] = json!(hash.to_string());
        report["local_only"] = json!(true);
        tracing::info!(target: "neo::admin::audit", %hash, tool, outcome = %report["outcome"], "Agent mempool action completed");
        Ok(report)
    }

    fn read(&self, tool: &str, args: Value) -> Result<Value, &'static str> {
        if tool == LIST {
            if args.get("watch").is_some() {
                return Err("use neo_inspect_transaction for a transaction revision");
            }
            let query: super::List =
                serde_json::from_value(args).map_err(|_| "invalid pool query")?;
            if query.witness_query() {
                return Err("witness isolation records require the Web console");
            }
            return self.pool.list(query);
        }
        if tool == DETAIL && args.get("review_revision").is_some() {
            return Err("inspection requires only tx_hash");
        }
        let query: Reference =
            serde_json::from_value(args).map_err(|_| "invalid transaction reference")?;
        let hash = hash_from(&query.tx_hash).ok_or("invalid transaction hash")?;
        if matches!(tool, TRIAL | PENDING_COUNCIL) {
            let rev = revision(query.review_revision.as_deref().unwrap_or_default())?;
            if tool == PENDING_COUNCIL {
                return council::pending(&self.pool, &hash, rev);
            }
            let mut value = self.pool.simulate(&hash, Some(rev)).map_err(|e| match e {
                TrialError::Missing => "transaction no longer pending",
                TrialError::Restricted => {
                    "transaction changed or local policy disallows simulation"
                }
                TrialError::Unavailable => "local simulation unavailable",
            })?;
            // Contract exception text is not an instruction to the client.
            if let Some(object) = value["simulation"].as_object_mut() {
                object.remove("exception");
            }
            return Ok(value);
        }
        let mut row = self
            .pool
            .detail(&hash)
            .ok_or("transaction no longer pending")?;
        if let Some(object) = row.as_object_mut() {
            object.remove("script_preview");
        }
        for field in ["hold", "quarantine"] {
            if let Some(object) = row[field].as_object_mut() {
                object.remove("reason");
                object.remove("rule");
            }
        }
        let owned = self
            .holds
            .try_lock()
            .ok_or(BUSY)?
            .get(&hash)
            .is_some_and(|(id, expiry)| {
                *expiry > unix_millis() && row["hold"]["id"].as_str() == Some(id)
            });
        row["agent_hold"] = json!(owned);
        Ok(row)
    }

    fn change(
        &self,
        access: &AgentAccess,
        name: &'static str,
        args: Value,
    ) -> Result<(Outcome, UInt256), &'static str> {
        if (name != HOLD && args.get("seconds").is_some())
            || (name != RELEASE && args.get("hold_id").is_some())
        {
            return Err("unexpected control parameters");
        }
        let change: Change = serde_json::from_value(args).map_err(|_| "invalid mempool action")?;
        let hash = hash_from(&change.tx_hash).ok_or("invalid transaction hash")?;
        revision(&change.review_revision)?;
        if change.reason.trim().is_empty()
            || change.reason.len() > 160
            || change.reason.chars().any(char::is_control)
        {
            return Err("a single-line reason of up to 160 bytes is required");
        }
        let mut holds = self.holds.try_lock().ok_or(BUSY)?;
        let now = unix_millis();
        holds.retain(|_, (_, expires)| *expires > now);
        let decision = match (name, change.seconds, change.hold_id) {
            (HOLD, Some(seconds @ 5..=300), None) if holds.len() < MAX_HOLDS => {
                Decision::Hold { seconds }
            }
            (RELEASE, None, Some(id))
                if id.len() <= 128 && holds.get(&hash).is_some_and(|(owned, _)| *owned == id) =>
            {
                Decision::Release { id }
            }
            (RECHECK, None, None) => Decision::Recheck {},
            _ => return Err("check lifetime, hold ownership and the local Agent hold limit"),
        };
        if !access.allows(AgentScope::Control) || self.pool.system.is_draining() {
            return Err("automation no longer authorized or node draining");
        }
        tracing::info!(target: "neo::admin::audit", %hash, name, "Agent requested a local mempool action");
        let result = apply(
            &self.pool,
            hash,
            Review {
                hash: change.tx_hash,
                review_revision: Some(change.review_revision),
                reason: change.reason,
                decision,
            },
        )
        .map_err(ReviewConflict::message)?;
        if let Outcome::Done(value) = &result
            && name == HOLD
        {
            if let (Some(id), Some(expires)) =
                (value["id"].as_str(), value["expires_at_ms"].as_u64())
            {
                holds.insert(hash, (id.to_owned(), expires));
            }
        } else if name == RELEASE {
            holds.remove(&hash);
        }
        Ok((result, hash))
    }
}
