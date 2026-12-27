//! Compare the Agent and operator views across the same private network.
use super::{Agent, Network};
use anyhow::{Context, Result};
use serde_json::{Value, json};

const STATUS: &str = "neo_get_devnet_status";
const TX: &str = "neo_get_transaction_status";
const ACTION: &str = "neo_devnet_validator";

pub(crate) struct NetworkClient {
    read: Agent,
    control: Agent,
}

impl NetworkClient {
    pub(crate) async fn start(net: &mut Network) -> Result<Self> {
        let read = Agent::new(net)?;
        let control = Agent::new(net)?;
        net.start_with(|command| {
            read.configure(command);
            control.configure_control(command);
        })
        .await?;
        Ok(Self { read, control })
    }

    pub(crate) async fn before_transfer(
        &self,
        net: &Network,
        live: &Value,
        hash: &str,
    ) -> Result<()> {
        for (agent, can_control) in [(&self.read, false), (&self.control, true)] {
            let tools = agent.list().await?;
            let tools = tools["tools"].as_array().context("devnet tool catalog")?;
            let has = |name: &str| tools.iter().any(|t| t["name"] == name);
            assert!(has(STATUS) && has(TX));
            assert_eq!(has(ACTION), can_control);
            assert_eq!(tools.len(), if can_control { 3 } else { 2 });
        }
        let state = self.read.call(STATUS, json!({})).await?;
        assert_eq!(state["network_magic"], net.magic);
        for key in ["quorum", "running", "revision"] {
            assert_eq!(state[key], live[key], "network field {key}");
        }
        let members = state["nodes"].as_array().context("members")?;
        assert_eq!(members.len(), net.size);
        for member in members {
            for key in ["public_key", "rpc_port", "health_port", "p2p_port"] {
                assert!(member.get(key).is_none(), "{key}");
            }
        }
        let missing = self.read.call(TX, json!({"tx_hash":hash})).await?;
        assert_eq!(missing["status"], "not_found");
        assert_eq!(missing["network_magic"], net.magic);

        let mut action = json!({"network_magic":net.magic, "action":"stop",
                               "revision":state["revision"], "id":1});
        self.read.unavailable(ACTION, action.clone()).await?;
        if net.size == 1 {
            self.refused(action.clone(), "quorum").await?;
        }
        action["network_magic"] = json!(net.magic ^ 1);
        self.refused(action.clone(), "network_mismatch").await?;
        action["network_magic"] = json!(net.magic);
        action["confirm_halt"] = json!(true);
        self.refused(action, "invalid_arguments").await?;
        for action in ["stop_all", "start_all"] {
            self.refused(
                json!({"network_magic":net.magic,"action":action,
                "revision":state["revision"],"id":1}),
                "invalid_arguments",
            )
            .await?;
        }
        let after = self.read.call(STATUS, json!({})).await?;
        assert_eq!(after["revision"], state["revision"]);
        assert_eq!(after["running"], net.size);
        Ok(())
    }

    async fn refused(&self, args: Value, reason: &str) -> Result<()> {
        let error = self.control.invoke(ACTION, args, true).await?;
        assert_eq!(error["reason"], reason, "{error}");
        Ok(())
    }

    pub(crate) async fn check_transfer(&self, net: &Network, hash: &str) -> Result<()> {
        let tx = self.read.call(TX, json!({"tx_hash":hash})).await?;
        assert_eq!(tx["status"], "confirmed", "{tx}");
        assert_eq!(tx["network_magic"], net.magic);
        assert_eq!(tx["vmstate"], "HALT");
        let view = net.lookup(hash).await?;
        assert_eq!(view["kind"], "transaction");
        assert_eq!(view["data"]["hash"], hash);
        assert_eq!(tx["txid"], hash);
        assert_eq!(tx["vmstate"], view["data"]["vmstate"]);
        assert!(matches!(
            tx["execution_evidence"].as_str(),
            Some("consistent" | "log_only")
        ));
        assert_eq!(tx["execution_evidence"], view["data"]["execution_evidence"]);
        assert_eq!(tx["blockhash"], view["data"]["blockhash"]);
        let height = tx["blockindex"].as_u64().context("including block")?;
        let tip = tx["current_height"].as_u64().context("selected tip")?;
        assert!(tip >= height);
        assert_eq!(tx["confirmations"], tip - height + 1);
        for field in ["script", "witnesses", "notifications", "stack"] {
            assert!(tx.get(field).is_none(), "{field}");
        }
        Ok(())
    }

    pub(crate) async fn rejoin(
        &self,
        net: &Network,
        old: &Value,
        live: &Value,
        hash: &str,
    ) -> Result<()> {
        self.check_transfer(net, hash).await?;
        let mut action =
            json!({"network_magic": net.magic, "action":"start", "revision":old, "id":1});
        self.refused(action.clone(), "stale_revision").await?;
        action["revision"] = live["revision"].clone();
        if net.size == 4 {
            for kind in ["restart", "stop"] {
                self.refused(
                    json!({"action":kind,"network_magic":net.magic,
                    "revision":live["revision"],"id":2}),
                    "quorum",
                )
                .await?;
            }
        }
        let accepted = self.control.call(ACTION, action.clone()).await?;
        assert_eq!(accepted["running"], net.size);
        assert_ne!(accepted["revision"], live["revision"]);
        self.refused(action, "stale_revision").await?;
        // The Web console must reject a revision made stale by the Agent.
        net.control(&live["revision"], "stop", Some(1), false, false)
            .await?;
        Ok(())
    }

    pub(crate) async fn unavailable_ledger(&self, hash: &str) -> Result<()> {
        let report = self.read.call(STATUS, json!({})).await?;
        assert_eq!(report["running"], 0);
        assert_eq!(report["ready"], false);
        let error = self.read.invoke(TX, json!({"tx_hash":hash}), true).await?;
        assert!(error["message"].is_string());
        assert_ne!(error["status"], "not_found");
        Ok(())
    }
}
