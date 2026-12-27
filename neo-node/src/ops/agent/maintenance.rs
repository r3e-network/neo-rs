//! Timed readiness overrides for a load balancer. Never flip NeoSystem's
//! drain flag or the consensus service. Removing an override merely restores
//! the normal readiness checks, which may still be failing.

use super::Server;
use crate::ops::health::{self, HealthState, ReadinessPause};
use neo_cryptography::Hex;
use neo_rpc_server::admin::api::AgentScope;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

pub(super) const GET: &str = "neo_get_readiness";
const PAUSE: &str = "neo_pause_readiness";
const RESUME: &str = "neo_resume_readiness";

pub(super) fn change_name(scope: AgentScope, enabled: bool, name: &str) -> Option<&'static str> {
    if scope != AgentScope::Control || !enabled {
        return None;
    }
    match name {
        PAUSE => Some(PAUSE),
        RESUME => Some(RESUME),
        _ => None,
    }
}

pub(super) fn catalog(scope: AgentScope, enabled: bool) -> Vec<Value> {
    [
        (PAUSE, "Temporarily return 503 on readiness probes for a local maintenance window. The node keeps serving RPC and participating in consensus. Save pause_id to end the pause early."),
        (RESUME, "Remove this exact Agent readiness pause and restore the normal health checks. Cannot override draining or unhealthy status."),
    ].into_iter().filter(|(name,_)| change_name(scope,enabled,name).is_some()).map(|(name,description)| {
        let (param, schema) = if name == PAUSE {
            ("seconds", json!({"type":"integer","minimum":5,"maximum":300}))
        } else {
            ("pause_id", json!({"type":"string","pattern":"^[0-9a-f]{32}$"}))
        };
        json!({"name":name,"description":description,"inputSchema":{"type":"object",
            "properties":{"network_magic":{"type":"integer","minimum":0,"maximum":u32::MAX},(param):schema},
            "required":["network_magic",param],"additionalProperties":false},
            "annotations":{"readOnlyHint":false,"destructiveHint":true,"idempotentHint":false,"openWorldHint":false}})
    }).collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pause {
    network_magic: u32,
    seconds: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resume {
    network_magic: u32,
    pause_id: String,
}

fn change(
    state: &mut HealthState,
    name: &str,
    args: Value,
    network: u32,
    now: Instant,
) -> Result<Value, &'static str> {
    let bad_network = "network_magic does not match this node";
    let pause = state.paused(now);
    if name == PAUSE {
        let input: Pause =
            serde_json::from_value(args).map_err(|_| "expected network_magic and seconds")?;
        if input.network_magic != network {
            return Err(bad_network);
        }
        if !(5..=300).contains(&input.seconds) {
            return Err("seconds must be in 5..=300");
        }
        if pause.is_some() || state.is_draining || state.is_shutting_down || state.fatal_error {
            return Err("readiness already paused or node stopping");
        }
        let id = neo_primitives::random::random_array::<16>();
        state.readiness_pause = Some(ReadinessPause {
            id,
            until: now + Duration::from_secs(u64::from(input.seconds)),
        });
        return Ok(json!({"network_magic":network,"readiness_paused":true,
            "pause_id":Hex::encode(id),"seconds":input.seconds}));
    }
    if name != RESUME {
        return Err("unknown maintenance action");
    }
    let input: Resume =
        serde_json::from_value(args).map_err(|_| "expected network_magic and pause_id")?;
    if input.network_magic != network {
        return Err(bad_network);
    }
    if !pause.is_some_and(|p| Hex::encode(p.id) == input.pause_id) {
        return Err("readiness pause expired or pause_id does not match");
    }
    state.readiness_pause = None;
    Ok(json!({"network_magic":network,"readiness_paused":false}))
}

impl Server {
    pub(super) async fn readiness(&self) -> Value {
        let (status, mut report) = health::readiness_with_role(
            &self.health,
            self.thresholds,
            self.rpc.is_some(),
            super::status::project_role,
        )
        .await;
        report["http_status"] = json!(status.as_u16());
        report["listener_configured"] = json!(self.integrations.health_active);
        report["network_magic"] = json!(self.system.settings().network);
        report["readiness_paused"] = json!(report.get("readiness_pause_ms").is_some());
        report
    }

    pub(super) async fn change_readiness(
        &self,
        action: &'static str,
        args: Value,
    ) -> Result<Value, &'static str> {
        let mut state = self.health.write().await;
        if !self.access.allows(AgentScope::Control) {
            return Err("automation no longer authorized");
        }
        let outcome = change(
            &mut state,
            action,
            args,
            self.system.settings().network,
            Instant::now(),
        );
        drop(state);
        self.access
            .record(action, if outcome.is_ok() { 200 } else { 409 });
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_control_and_a_probe_can_change_readiness() {
        for (scope, configured, count) in [
            (AgentScope::Read, true, 0),
            (AgentScope::Control, false, 0),
            (AgentScope::Control, true, 2),
        ] {
            let entries = catalog(scope, configured);
            assert_eq!(entries.len(), count);
            assert_eq!(change_name(scope, configured, PAUSE).is_some(), count > 0);
            for t in entries {
                let schema = &t["inputSchema"];
                assert_eq!(schema["properties"].as_object().unwrap().len(), 2);
                assert_eq!(t["annotations"]["readOnlyHint"], false);
            }
        }
    }

    #[test]
    fn expiry_is_monotonic_and_one_pause_never_cancels_another() {
        let mut state = HealthState::default();
        let start = Instant::now();
        let pause = |seconds: u32| json!({"network_magic":42,"seconds":seconds});
        for bad in [
            pause(4),
            pause(301),
            pause(u32::MAX),
            json!({"network_magic":43,"seconds":30}),
            json!({"network_magic":42,"seconds":30,"force":true}),
        ] {
            assert!(change(&mut state, PAUSE, bad, 42, start).is_err());
            assert!(state.paused(start).is_none());
        }
        let first = change(&mut state, PAUSE, pause(5), 42, start).unwrap();
        assert!(change(&mut state, PAUSE, pause(300), 42, start).is_err());
        assert!(state.paused(start + Duration::from_millis(4999)).is_some());
        let end = start + Duration::from_secs(5);
        assert!(state.paused(end).is_none());
        let release = |r: &Value| json!({"network_magic":42,"pause_id":r["pause_id"]});
        assert!(change(&mut state, RESUME, release(&first), 42, end).is_err());
        let second = change(&mut state, PAUSE, pause(300), 42, end).unwrap();
        assert!(change(&mut state, RESUME, release(&first), 42, end).is_err());
        assert!(change(&mut state, RESUME, release(&second), 43, end).is_err());
        assert!(state.paused(end).is_some());
        state.is_draining = true;
        change(&mut state, RESUME, release(&second), 42, end).unwrap();
        assert!(state.is_draining);
        assert!(state.paused(end).is_none());
        assert!(change(&mut state, PAUSE, pause(30), 42, end).is_err());
    }
}
