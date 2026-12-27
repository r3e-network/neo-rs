//! An Agent can inspect the supervisor and request one bounded transition.
//! Only the owner samples the members, checks quorum and touches children.
use super::{Action, Command, Denied, LocalReader, Request, Responder, Snapshot};
use crate::ops::agent::Tools;
use neo_rpc_server::admin::api::{AgentAccess, AgentScope, fresh_status};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, timeout_at},
};

const STATUS: &str = "neo_get_devnet_status";
const CONTROL: &str = "neo_devnet_validator";
// Stay within the stdio adapter's 15s budget. Once started, the supervisor
// still owns a graceful shutdown even if the caller has stopped waiting.
const REPLY_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) struct NetworkTools {
    pub(super) access: AgentAccess,
    pub(super) status: Snapshot,
    pub(super) reader: LocalReader,
    pub(super) sender: mpsc::Sender<Command>,
}

fn fields(source: &Value, names: &[&str]) -> Value {
    if !source.is_object() {
        return Value::Null;
    }
    let mut filtered = serde_json::Map::new();
    for &name in names {
        if let Some(value) = source.get(name) {
            filtered.insert(name.into(), value.clone());
        }
    }
    Value::Object(filtered)
}

// Explicitly omit wallet identities, transport addresses and any future
// console-only fields. Keep unknown measurements null, never zero.
fn summary(report: &Value) -> Value {
    let mut result = fields(
        report,
        &[
            "revision",
            "height",
            "quorum",
            "quorum_eligible",
            "running",
            "validating",
            "ready",
            "busy",
            "consistent",
            "common_height",
            "common_hash",
            "block_time_ms",
            "configured_block_time_ms",
            "observed_block_time_ms",
            "updated_at_unix",
            "stale",
        ],
    );
    result["network_magic"] = report["magic"].clone();
    if report["busy"] == true {
        result["ready"] = Value::Bool(false);
    }
    result["nodes"] = Value::Array(
        report["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|member| {
                let mut node = fields(
                    member,
                    &[
                        "id",
                        "running",
                        "failed",
                        "sample_status",
                        "healthy",
                        "validating",
                        "quorum_eligible",
                        "height",
                        "headers",
                        "header_lag",
                        "dbft_running",
                        "peers",
                        "time_ms",
                    ],
                );
                node["mempool"] =
                    fields(&member["mempool"], &["verified", "unverified", "capacity"]);
                if let Some(sample) = member.get("initial_sync") {
                    node["initial_sync"] = fields(
                        sample,
                        &["sample_age_ms", "initial_sync_peers", "min_sync_peers"],
                    );
                }
                node["consensus"] = fields(
                    &member["consensus"],
                    &[
                        "sample_age_ms",
                        "height",
                        "view",
                        "primary",
                        "seat",
                        "observed_seats",
                        "quorum",
                        "preparations",
                        "commits",
                        "height_commits",
                        "change_view_votes",
                        "requested_view",
                        "waiting_for_view",
                        "proposal_received",
                        "proposal_rejected",
                        "missing_transactions",
                        "block_assembled",
                    ],
                );
                node
            })
            .collect(),
    );
    fresh_status(result)
}

fn failure(reason: &'static str, message: &'static str) -> Value {
    json!({"reason":reason,"message":message})
}

fn denied(cause: &Denied) -> Value {
    match cause {
        Denied::Revision => failure(
            "stale_revision",
            "read neo_get_devnet_status again before retrying",
        ),
        Denied::Member => failure(
            "validator_state",
            "validator state changed, read neo_get_devnet_status",
        ),
        Denied::Quorum => failure(
            "quorum",
            "operation would risk quorum, restore enough eligible validators first",
        ),
        Denied::Unauthorized => failure("unauthorized", "automation no longer authorized"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    network_magic: u32,
    revision: u64,
    id: usize,
    action: Action,
}

fn request(arguments: Value, status: &Value, network: u32) -> Result<Request, Value> {
    let invalid = || {
        failure(
            "invalid_arguments",
            "expected network_magic, revision, id and action (start, stop or restart)",
        )
    };
    if !arguments["action"].is_string() {
        return Err(invalid());
    }
    let change: Change = serde_json::from_value(arguments).map_err(|_| invalid())?;
    if change.network_magic != network || status["magic"] != network {
        return Err(failure(
            "network_mismatch",
            "network_magic does not match this private network",
        ));
    }
    if !matches!(
        change.action,
        Action::Start | Action::Stop | Action::Restart
    ) || change.id == 0
        || change.id > status["nodes"].as_array().map_or(0, Vec::len)
    {
        return Err(invalid());
    }
    if status["busy"] != false {
        return Err(failure(
            "busy",
            "transition in progress, read neo_get_devnet_status before retrying",
        ));
    }
    if status["stale"] != false || status["revision"] != change.revision {
        return Err(denied(&Denied::Revision));
    }
    Ok(Request {
        revision: change.revision,
        action: change.action,
        id: Some(change.id),
        confirm_halt: false,
    })
}

pub(super) struct Pending {
    access: AgentAccess,
    network: u32,
    deadline: Instant,
    reply: oneshot::Sender<Result<Value, Value>>,
}

impl Pending {
    pub(super) fn check(&self, network: u32) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.access.allows(AgentScope::Control),
            Denied::Unauthorized
        );
        anyhow::ensure!(
            self.network == network && Instant::now() < self.deadline && !self.reply.is_closed(),
            Denied::Revision
        );
        Ok(())
    }

    pub(super) fn finish(self, result: anyhow::Result<Value>) {
        let (code, response) = match result {
            Ok(report) => (200, Ok(summary(&report))),
            Err(error) => match error.downcast_ref::<Denied>() {
                Some(why @ Denied::Unauthorized) => (403, Err(denied(why))),
                Some(why) => (409, Err(denied(why))),
                None => (
                    500,
                    Err(failure(
                        "operation_failed",
                        "check neo_get_devnet_status and the supervisor's local diagnostics before retrying",
                    )),
                ),
            },
        };
        self.access.record(CONTROL, code);
        let _ = self.reply.send(response);
    }
}

impl NetworkTools {
    async fn change(&self, arguments: Value) -> Result<Value, Value> {
        let status = fresh_status(self.status.read().report.clone());
        let command = request(arguments, &status, self.reader.magic)
            .inspect_err(|_| self.access.record(CONTROL, 409))?;
        let (reply, outcome) = oneshot::channel();
        let deadline = Instant::now() + REPLY_TIMEOUT;
        let pending = Pending {
            access: self.access.clone(),
            network: self.reader.magic,
            deadline,
            reply,
        };
        if self
            .sender
            .try_send((command, Responder::Agent(pending)))
            .is_err()
        {
            self.access.record(CONTROL, 503);
            return Err(failure(
                "busy",
                "supervisor busy, read neo_get_devnet_status before retrying",
            ));
        }
        match timeout_at(deadline, outcome).await {
            Ok(Ok(result)) => result,
            _ => {
                self.access.record(CONTROL, 504);
                Err(failure(
                    "outcome_unknown",
                    "outcome unknown, read neo_get_devnet_status before retrying",
                ))
            }
        }
    }
}

impl Tools for NetworkTools {
    fn access(&self) -> &AgentAccess {
        &self.access
    }

    fn catalog(&self, scope: AgentScope) -> Result<Vec<Value>, &'static str> {
        let mut entries = vec![
            json!({"name":STATUS,
                "description":"Read the private network and its validators. While busy or stale, values describe the previous observation. Refresh before acting.",
                "inputSchema":{"type":"object","properties":{},"additionalProperties":false},
                "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}}),
            LocalReader::transaction_tool(),
        ];
        if scope == AgentScope::Control {
            entries.push(json!({"name":CONTROL,
                "description":"Start, stop or restart one private validator. Use the latest network_magic, revision and one-based node id. Cannot override quorum. After a timeout, query neo_get_devnet_status before retrying.",
                "inputSchema":{"type":"object","properties":{
                    "network_magic":{"type":"integer","minimum":1,"maximum":u32::MAX},
                    "revision":{"type":"integer","minimum":0},
                    "id":{"type":"integer","minimum":1,"maximum":7},
                    "action":{"type":"string","enum":["start","stop","restart"]}},
                    "required":["network_magic","revision","id","action"],"additionalProperties":false},
                "annotations":{"readOnlyHint":false,"destructiveHint":true,"idempotentHint":false,"openWorldHint":false}}));
        }
        Ok(entries)
    }

    async fn call(&self, scope: AgentScope, name: &str, arguments: Value) -> Result<Value, Value> {
        if !self.access.allows(scope) {
            return Err(denied(&Denied::Unauthorized));
        }
        match name {
            STATUS if arguments.as_object().is_some_and(serde_json::Map::is_empty) => {
                let report = self.status.read().clone().current();
                Ok(summary(&report))
            }
            STATUS => Err(failure("invalid_arguments", "this tool takes no arguments")),
            "neo_get_transaction_status" => self.reader.transaction_status(arguments).await,
            CONTROL if scope == AgentScope::Control => self.change(arguments).await,
            _ => Err(failure("unavailable", "unknown or unavailable tool")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Observation;
    use super::*;

    fn report() -> Value {
        json!({
            "magic":42, "revision":17, "height":25, "quorum":1, "ready":true, "busy":false,
            "updated_at_unix":neo_primitives::time_provider::unix_millis()/1000,
            "diagnostics":"omit", "explorer_port":49341,
            "nodes":[{"id":1,"running":true,"quorum_eligible":true,"sample_status":"fresh",
                "rpc":24111,"public_key":"omit","consensus":{"height":26,"view":1,"detail":"omit"},
                "mempool":{"verified":0,"unverified":1,"capacity":100,"detail":"omit"}}]
        })
    }

    fn change() -> Value {
        json!({"action":"stop","id":1,"revision":17,"network_magic":42})
    }

    fn observation() -> Observation {
        Observation {
            started: Some(std::time::Instant::now()),
            report: report(),
        }
    }

    fn tools() -> (NetworkTools, mpsc::Receiver<Command>) {
        let (sender, rx) = mpsc::channel(1);
        let status = Snapshot::default();
        *status.write() = observation();
        let access = AgentAccess::new(
            Default::default(),
            &"r".repeat(32),
            Some(&"c".repeat(32)),
            None,
        )
        .unwrap();
        (
            NetworkTools {
                access,
                status,
                reader: LocalReader::new(42).unwrap(),
                sender,
            },
            rx,
        )
    }

    #[test]
    fn initial_sync_summary_exposes_only_the_peer_check_and_its_age() {
        let mut latest = report();
        assert!(summary(&latest)["nodes"][0]["initial_sync"].is_null());
        let member = &mut latest["nodes"][0];
        member["consensus"] = Value::Null;
        member["quorum_eligible"] = json!(false);
        member["initial_sync"] = json!({
            "sample_age_ms":320,"initial_sync_peers":0,"min_sync_peers":2,"detail":"omit"
        });
        let projected = summary(&latest);
        assert_eq!(
            projected["nodes"][0]["initial_sync"],
            json!({"sample_age_ms":320,"initial_sync_peers":0,"min_sync_peers":2})
        );
        assert!(!projected.to_string().contains("omit"));
    }

    #[test]
    fn snapshot_only_exposes_selected_measurements_and_expires_like_web() {
        let mut latest = report();
        let value = summary(&latest);
        assert_eq!(value["network_magic"], 42);
        assert_eq!(value["revision"], 17);
        assert_eq!(value["nodes"][0]["consensus"]["view"], 1);
        assert_eq!(value["nodes"][0]["mempool"]["verified"], 0);
        assert!(value["ready"] == true && value["stale"] == false);
        assert!(!value.to_string().contains("omit"));
        assert!(value.get("explorer_port").is_none() && value["nodes"][0].get("rpc").is_none());
        latest["busy"] = json!(true);
        let busy = summary(&latest);
        assert!(busy["busy"] == true && busy["ready"] == false);
        latest["busy"] = json!(false);
        latest["updated_at_unix"] = json!(0);
        let stale = summary(&latest);
        assert!(stale["stale"] == true && stale["ready"] == false);
    }

    #[test]
    fn validator_request_requires_one_member_and_cannot_confirm_a_halt() {
        let mut latest = fresh_status(report());
        let mut command = change();
        for key in ["network_magic", "revision", "action", "id"] {
            let mut missing = change();
            missing.as_object_mut().unwrap().remove(key);
            assert!(request(missing, &latest, 42).is_err());
        }
        for (key, bad) in [
            ("action", json!("start_all")),
            ("action", json!("stop_all")),
            ("action", json!({"stop":null})),
            ("id", json!(0)),
            ("id", json!(2)),
            ("confirm_halt", json!(true)),
            ("confirm_halt", json!(false)),
            ("revision", json!(18)),
            ("network_magic", json!(41)),
        ] {
            let mut invalid = change();
            invalid[key] = bad;
            assert!(request(invalid, &latest, 42).is_err(), "{key}");
        }
        for action in ["start", "stop", "restart"] {
            command["action"] = json!(action);
            let accepted = request(command.clone(), &latest, 42).unwrap();
            assert_eq!(accepted.id, Some(1));
            assert!(!accepted.confirm_halt);
        }
        latest["busy"] = json!(true);
        assert_eq!(
            request(change(), &latest, 42).unwrap_err()["reason"],
            "busy"
        );
        latest["busy"] = json!(false);
        latest["stale"] = json!(true);
        assert_eq!(
            request(change(), &latest, 42).unwrap_err()["reason"],
            "stale_revision"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn only_control_can_enqueue_and_local_errors_stay_private() {
        let (tools, mut rx) = tools();
        assert_eq!(tools.available(AgentScope::Read, STATUS), Some(true));
        assert_eq!(tools.available(AgentScope::Read, CONTROL), Some(false));
        assert_eq!(tools.available(AgentScope::Control, CONTROL), Some(true));
        assert!(
            tools
                .call(AgentScope::Read, STATUS, change())
                .await
                .is_err()
        );
        assert!(
            tools
                .call(AgentScope::Read, CONTROL, change())
                .await
                .is_err()
        );
        assert!(rx.try_recv().is_err());
        for (result, expected) in [
            (Err(Denied::Quorum.into()), "quorum"),
            (Err(Denied::Revision.into()), "stale_revision"),
            (Err(anyhow::anyhow!("omit")), "operation_failed"),
            (Ok(observation()), ""),
        ] {
            let execute = async {
                let (request, reply) = tokio::time::timeout(REPLY_TIMEOUT, rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!request.confirm_halt && matches!(request.action, Action::Stop));
                assert!(reply.check(42).is_ok());
                assert!(reply.check(43).is_err());
                reply.send(result);
            };
            let (response, ()) =
                tokio::join!(tools.call(AgentScope::Control, CONTROL, change()), execute);
            let value = if expected.is_empty() {
                let status = response.unwrap();
                assert_eq!(status["network_magic"], 42);
                status
            } else {
                let error = response.unwrap_err();
                assert_eq!(error["reason"], expected);
                error
            };
            assert!(!value.to_string().contains("omit"));
        }
    }

    #[test]
    fn only_the_other_eligible_members_can_protect_a_stop_or_restart() {
        use crate::ops::devnet::monitor::Member;

        for (count, quorum) in [(1, 1), (4, 3), (7, 5)] {
            let mut latest = fresh_status(report());
            let mut members = Vec::with_capacity(count);
            members.resize_with(count, Member::default);
            for (index, member) in members.iter_mut().enumerate() {
                member.id = index + 1;
                member.running = true;
                member.validating = true;
            }
            latest["nodes"] = json!(members);
            for action in ["stop", "restart", "start"] {
                let mut args = change();
                args["action"] = json!(action);
                let command = request(args, &latest, 42).unwrap();
                for remaining in 0..count {
                    // Node 1 is eligible too, but it is the target. Other
                    // running members may be validating a stale tip.
                    for member in &mut members {
                        member.quorum_eligible = member.id <= remaining + 1;
                    }
                    let result = command.check_quorum(count, &members, &[1]);
                    assert_eq!(
                        result.is_ok(),
                        action == "start" || remaining >= quorum,
                        "{count} validators: {action} with {remaining} remaining"
                    );
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_queued_command_cannot_execute_later() {
        let (tools, mut rx) = tools();
        let err = tools
            .call(AgentScope::Control, CONTROL, change())
            .await
            .unwrap_err();
        assert_eq!(err["reason"], "outcome_unknown");
        assert!(err["message"].as_str().unwrap().contains(STATUS));
        let (_, reply) = rx.try_recv().unwrap();
        assert!(reply.check(42).is_err());
    }
}
