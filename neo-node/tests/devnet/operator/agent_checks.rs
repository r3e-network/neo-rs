//! Compare the read and control credentials with an independent Web session
//! and ordinary node RPC. Pending transactions never leave this node.
use super::{Network, get, review};
use crate::agent::Agent;
use anyhow::{Context, Result, ensure};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::process::Command;

const HOLD: &str = "neo_hold_transaction";
const RELEASE: &str = "neo_release_transaction";
const RECHECK: &str = "neo_recheck_transaction";

pub(super) struct Agents {
    pub(super) read: Agent,
    control: Agent,
}

fn change(row: &Value) -> Value {
    json!({"tx_hash":row["hash"],"review_revision":row["review_revision"],"reason":"local Agent test"})
}

fn release(row: &Value, id: &str) -> Value {
    let mut args = change(row);
    args["hold_id"] = json!(id);
    args
}

impl Agents {
    pub(super) fn new(net: &Network) -> Result<Self> {
        Ok(Self {
            read: Agent::new(net)?,
            control: Agent::new(net)?,
        })
    }

    pub(super) fn configure(&self, cmd: &mut Command) {
        self.read.configure(cmd);
        self.control.configure_control(cmd);
    }

    async fn inspect(&self, hash: &str) -> Result<Value> {
        let row = self
            .read
            .call("neo_inspect_transaction", json!({"tx_hash":hash}))
            .await?;
        assert_eq!(row["hash"], hash);
        assert_eq!(
            row["review_revision"]
                .as_str()
                .context("review revision")?
                .len(),
            64
        );
        assert!(row.get("script_preview").is_none());
        assert!(row["hold"].get("reason").is_none());
        Ok(row)
    }

    pub(super) async fn check_council(&self, row: &Value, web: Option<&Value>) -> Result<()> {
        const TOOL: &str = "neo_review_pending_council_transaction";
        let hash = row["hash"].as_str().context("Council hash")?;
        let observed = self.inspect(hash).await?;
        assert_eq!(row["review_revision"], observed["review_revision"]);
        let args = json!({"tx_hash":hash,"review_revision":observed["review_revision"]});
        let Some(tx) = web else {
            return self
                .read
                .rejected(TOOL, args, "Council review incomplete")
                .await;
        };
        assert_eq!(observed["council_candidate"], true);
        let review = self.read.call(TOOL, args).await?;
        assert_eq!(review["read_only"], true);
        for field in [
            "hash",
            "source",
            "review_revision",
            "network_magic",
            "block_height",
            "block_hash",
            "committee_hash",
            "threshold",
            "signature_count",
            "calls",
            "issuance",
            "total_fees",
        ] {
            assert_eq!(review[field], tx[field], "{field}");
        }
        assert_eq!(review["simulation"]["vmstate"], "HALT");
        for private in [
            "script",
            "unsigned_tx",
            "members",
            "review_id",
            "challenge",
            "context",
        ] {
            assert!(review.get(private).is_none(), "{private}");
        }
        Ok(())
    }

    pub(super) async fn preserve_web_hold(
        &self,
        net: &Network,
        hash: &str,
        id: &str,
        former_agent_id: Option<&str>,
    ) -> Result<()> {
        let row = self.inspect(hash).await?;
        assert_eq!(row["status"], "held");
        assert_eq!(row["agent_hold"], false);
        assert_eq!(row["hold"]["id"], id);
        // Use the current ID and revision so only the ownership check can refuse release.
        self.control
            .rejected(RELEASE, release(&row, id), "hold ownership")
            .await?;
        if let Some(old) = former_agent_id {
            // The Web session released the last Agent hold. Even if the
            // Agent remembers its ID, the actual hold at this hash changed.
            assert_ne!(old, id);
            self.control
                .rejected(RELEASE, release(&row, old), "hold")
                .await?;
        }
        self.control
            .rejected(RECHECK, change(&row), "no longer pending verification")
            .await?;
        let after = get(net, &format!("mempool/transaction/{hash}")).await?;
        assert_eq!(after["hold"]["id"], id);
        assert_eq!(after["hold"]["reason"], super::NOTE);
        assert_eq!(after["review_revision"], row["review_revision"]);
        Ok(())
    }

    pub(super) async fn exercise(&self, net: &Network, hash: &str, raw: &str) -> Result<String> {
        for (agent, may_change) in [(&self.read, false), (&self.control, true)] {
            let catalog = agent.list().await?;
            let tools = catalog["tools"].as_array().context("MCP catalog")?;
            assert!(tools.iter().any(|entry| entry["name"]
                == "neo_review_pending_council_transaction"
                && entry["annotations"]["readOnlyHint"] == true));
            assert!(
                !tools
                    .iter()
                    .any(|entry| entry["name"] == "neo_review_council_transaction")
            );
            for name in [HOLD, RELEASE, RECHECK] {
                let entry = tools.iter().find(|e| e["name"] == name);
                assert_eq!(entry.is_some(), may_change, "{name}");
                if let Some(entry) = entry {
                    assert_eq!(entry["annotations"]["readOnlyHint"], false);
                }
            }
        }
        let initial = self.inspect(hash).await?;
        assert_eq!(initial["status"], "verified");
        let trial = self
            .read
            .call(
                "neo_simulate_pending_transaction",
                json!({
                    "tx_hash":hash, "review_revision":initial["review_revision"]
                }),
            )
            .await?;
        assert_eq!(trial["read_only"], true);
        assert_eq!(trial["simulation"]["vmstate"], "HALT");
        self.read.unavailable(RECHECK, change(&initial)).await?;
        self.control
            .rejected(RECHECK, change(&initial), "no longer pending verification")
            .await?;

        let hold = |row: &Value, seconds: u32| {
            let mut args = change(row);
            args["seconds"] = json!(seconds);
            args
        };
        self.read.unavailable(HOLD, hold(&initial, 300)).await?;
        for seconds in [4, 301] {
            self.control
                .rejected(HOLD, hold(&initial, seconds), "lifetime")
                .await?;
        }
        let first = self.control.call(HOLD, hold(&initial, 300)).await?;
        let id = first["id"].as_str().context("Agent hold ID")?;
        assert_eq!(first["local_only"], true);
        assert_eq!(first["outcome"], "held");
        assert_eq!(first["tx_hash"], hash);
        let held = self.inspect(hash).await?;
        assert_eq!(held["agent_hold"], true);
        assert_eq!(held["hold"]["id"], id);
        assert_eq!(held["hold"]["expires_at_ms"], first["expires_at_ms"]);
        assert_eq!(
            first["expires_at_ms"],
            held["hold"]["created_at_ms"]
                .as_u64()
                .context("hold start")?
                + 300_000
        );
        assert!(first["expires_at_block"].is_null());
        assert_ne!(held["review_revision"], initial["review_revision"]);
        let page = self
            .read
            .call("neo_get_mempool", json!({"status":"held"}))
            .await?;
        assert_eq!(page["counts"]["held"], 1);
        assert_eq!(page["counts"]["total"], 0);
        assert_eq!(page["items"][0]["hash"], hash);
        assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([]));
        let blocked = net
            .rpc_response(1, "sendrawtransaction", &json!([raw]))
            .await?;
        assert_eq!(blocked["error"]["code"], -505);

        let request = release(&held, id);
        self.read.unavailable(RELEASE, request.clone()).await?;
        self.control
            .rejected(RELEASE, release(&initial, id), "refresh the transaction")
            .await?;
        let accepted = self.control.call(RELEASE, request).await?;
        assert_eq!(accepted["tx_hash"], hash);
        assert_eq!(accepted["local_only"], true);
        assert_eq!(accepted["outcome"], "admitted");
        assert_eq!(accepted["admission"], "Succeed");
        assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([hash]));
        let restored = self.inspect(hash).await?;
        assert_eq!(restored["agent_hold"], false);
        assert_eq!(restored["status"], "verified");
        assert_eq!(restored["review_revision"], initial["review_revision"]);

        // A new hold of the same wire transaction cannot be released by its
        // predecessor's ID, even with the latest inspection revision.
        let second = self.control.call(HOLD, hold(&restored, 300)).await?;
        let second_id = second["id"].as_str().context("second Agent hold ID")?;
        assert_ne!(second_id, id);
        let current = self.inspect(hash).await?;
        self.control
            .rejected(RELEASE, release(&current, id), "hold ownership")
            .await?;
        let web = get(net, &format!("mempool/transaction/{hash}")).await?;
        assert_eq!(web["hold"]["id"], second["id"]);
        assert_eq!(web["review_revision"], current["review_revision"]);
        // Leave the Agent's previous ownership record in place. The next
        // manual hold at this hash must still belong only to the operator.
        let released = review(
            net,
            hash,
            json!({"action":"release","id":second["id"]}),
            StatusCode::OK,
        )
        .await?;
        ensure!(
            released["outcome"] == "admitted",
            "Web release was not admitted"
        );
        Ok(second_id.to_owned())
    }
}
