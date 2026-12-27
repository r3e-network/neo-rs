//! Opt-in acceptance test for the packaged node (MDBX + admin).
//! cargo test -p neo-node --test devnet_smoke -- --ignored --test-threads=1
//! Each test owns a fresh private genesis, wallets, ports, and child processes.
#![cfg(all(feature = "admin", feature = "mdbx"))]
use anyhow::{Context, Result, bail, ensure};
use neo_cryptography::Hex;
use rand::{Rng, RngCore, rngs::OsRng};
use reqwest::{
    Client, StatusCode,
    header::{self, HeaderMap, HeaderValue},
};
use serde_json::{Value, json};
use std::{
    fs,
    net::{Ipv4Addr, TcpListener},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::time::sleep;
use zeroize::Zeroizing;

#[cfg(all(feature = "admin", feature = "mcp"))]
#[path = "devnet/agent.rs"]
mod agent;
#[path = "devnet/election.rs"]
mod election;
#[path = "devnet/exchange.rs"]
mod exchange;
#[path = "devnet/interval.rs"]
mod interval;
#[path = "devnet/member.rs"]
mod member;
#[path = "devnet/operator.rs"]
mod operator;
#[path = "devnet/oracle.rs"]
mod oracle;
#[path = "devnet/signing.rs"]
mod signing;
#[path = "devnet/transfer.rs"]
mod transfer;

fn choose_base(size: usize) -> Result<u16> {
    // Each concurrently running topology needs a disjoint block, even
    // between checking the ports and the last sidecar binding its RPC port.
    static USED: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    let mut used = USED.lock().unwrap();
    for _ in 0..64 {
        let base = OsRng.gen_range(18000..40000u16);
        if used.iter().any(|&other| base.abs_diff(other) < 44) {
            continue;
        }
        let range = (1..=size as u16)
            .flat_map(|i| [i, 10 + i, 20 + i])
            .chain(30..=43);
        let ports: std::io::Result<Vec<_>> = range
            .map(|i| TcpListener::bind((Ipv4Addr::LOCALHOST, base + i)))
            .collect();
        if ports.is_ok() {
            used.push(base);
            return Ok(base);
        }
    }
    bail!("no free loopback ports")
}

fn command(root: &Path, base: u16, size: usize) -> Command {
    let mut cmd = isolated_command();
    cmd.current_dir(root).args([
        "devnet",
        "--nodes",
        &size.to_string(),
        "--directory",
        ".",
        "--base-port",
        &base.to_string(),
        "--stop-on-eof",
        "--web",
        "--explorer",
        "--admin-port",
        &(base + 30).to_string(),
        "--explorer-port",
        &(base + 31).to_string(),
        "--admin-token-file",
        "operator.token",
    ]);
    cmd
}

fn isolated_command() -> Command {
    // A staged test suite can run outside its build tree. The wrapper passes
    // the absolute path of the same node it uses for the Python checks.
    let binary = std::env::var_os("NEO_TEST_NODE_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_neo-node").into());
    let mut cmd = Command::new(binary);
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("NEO")
        {
            cmd.env_remove(key);
        }
    }
    cmd
}

struct Network {
    owner: ChildNode,
    root: TempDir,
    base: u16,
    size: usize,
    magic: u32,
    client: Client,
    headers: HeaderMap,
}

#[derive(Default)]
struct ChildNode(Option<Child>);

impl Drop for ChildNode {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("devnet cleanup: {error}");
        }
    }
}

impl ChildNode {
    fn shutdown(&mut self) -> Result<()> {
        if let Some(mut child) = self.0.take() {
            drop(child.stdin.take());
            let start = Instant::now();
            loop {
                if let Some(status) = child.try_wait()? {
                    ensure!(status.success(), "supervisor exited {status}");
                    return Ok(());
                }
                // Include the supervisor's 120s grace period for parallel validator shutdown.
                if start.elapsed() > Duration::from_secs(140) {
                    child.kill()?;
                    child.wait()?;
                    bail!("supervisor failed to close on EOF");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        Ok(())
    }
}

const EXPLORER_RETRIES: u8 = 3;

fn retry_explorer_read(status: StatusCode, body: &Value, retries: u8) -> bool {
    status == StatusCode::SERVICE_UNAVAILABLE
        && body == &json!({"error": "ledger unavailable"})
        && retries < EXPLORER_RETRIES
}

#[test]
fn explorer_retries_only_the_temporary_ledger_error() {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let error = json!({"error": "ledger unavailable"});
    assert!(retry_explorer_read(
        unavailable,
        &error,
        EXPLORER_RETRIES - 1
    ));
    assert!(!retry_explorer_read(unavailable, &error, EXPLORER_RETRIES));
    for status in [StatusCode::NOT_FOUND, StatusCode::TOO_MANY_REQUESTS] {
        assert!(!retry_explorer_read(status, &error, 0));
    }
    let missing = json!({"kind": "missing"});
    assert!(!retry_explorer_read(StatusCode::OK, &missing, 0));
    assert!(!retry_explorer_read(unavailable, &missing, 0));
    let other = json!({"error": "ledger unavailable", "reason": "unexpected"});
    assert!(!retry_explorer_read(unavailable, &other, 0));
}

impl Network {
    fn init(size: usize) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let base = choose_base(size)?;
        let secret = root.path().join("operator.token");
        let mut bytes = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(bytes.as_mut());
        fs::write(
            &secret,
            Zeroizing::new(Hex::encode(bytes.as_slice())).as_bytes(),
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&secret, fs::Permissions::from_mode(0o600))?;
        }
        let prepare = || command(root.path(), base, size).arg("--init-only").status();
        ensure!(prepare()?.success(), "devnet init failed");
        let chain = root.path().join("chain");
        assert!(chain.join(".gitignore").is_file());
        let manifest: Value = serde_json::from_slice(&fs::read(chain.join("network.json"))?)?;
        let magic = u32::try_from(manifest["magic"].as_u64().context("magic")?)?;
        assert_eq!(manifest["validators"].as_array().unwrap().len(), size);
        if size == 4 {
            let wallet = chain.join("node-1/wallet.json");
            let original = fs::read(&wallet)?;
            fs::copy(chain.join("node-2/wallet.json"), &wallet)?;
            assert!(!prepare()?.success(), "accepted the wrong encrypted wallet");
            assert_eq!(
                fs::read(&wallet)?,
                fs::read(chain.join("node-2/wallet.json"))?
            );
            fs::write(wallet, original)?;
        }
        let client = Client::builder()
            .no_proxy()
            // Block production and process restarts can leave the client
            // idle past the RPC server's 15 s header deadline. Expire the
            // socket before reuse, especially on a busy single-thread test.
            .pool_idle_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(80))
            .connect_timeout(Duration::from_secs(2))
            .build()?;
        Ok(Self {
            root,
            base,
            size,
            magic,
            client,
            owner: ChildNode::default(),
            headers: HeaderMap::new(),
        })
    }

    fn web(&self) -> String {
        format!("http://127.0.0.1:{}", self.base + 30)
    }
    fn explorer(&self) -> String {
        format!("http://127.0.0.1:{}", self.base + 31)
    }

    async fn start(&mut self) -> Result<()> {
        self.start_with(|_| {}).await
    }

    async fn start_with(&mut self, configure: impl FnOnce(&mut Command)) -> Result<()> {
        ensure!(self.owner.0.is_none());
        let mut cmd = command(self.root.path(), self.base, self.size);
        configure(&mut cmd);
        self.owner.0 = Some(cmd.stdin(Stdio::piped()).spawn()?);
        self.connect().await?;
        assert_eq!(
            self.client
                .get(format!("{}/api/network", self.web()))
                .send()
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        Ok(())
    }

    async fn connect(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(75);
        let web = self.web();
        loop {
            if let Some(status) = self.owner.0.as_mut().unwrap().try_wait()? {
                bail!("early exit {status}")
            }
            if let Ok(result) = self.client.get(&web).send().await {
                result.error_for_status()?;
                break;
            }
            ensure!(Instant::now() < deadline, "console failed to start");
            sleep(Duration::from_millis(250)).await;
        }
        let token = Zeroizing::new(fs::read_to_string(self.root.path().join("operator.token"))?);
        let login = self
            .client
            .post(format!("{web}/api/session/login"))
            .header(header::ORIGIN, &web)
            .bearer_auth(token.as_str())
            .send()
            .await?
            .error_for_status()?;
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .unwrap();
        self.headers.insert(header::COOKIE, cookie.parse()?);
        let body: Value = login.json().await?;
        self.headers.insert(
            "x-neo-csrf",
            HeaderValue::from_str(body["csrf"].as_str().context("csrf")?)?,
        );
        self.headers.insert(header::ORIGIN, web.parse()?);
        assert_eq!(
            self.client
                .get(format!("{}/api/network", self.explorer()))
                .send()
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            self.client
                .get(format!("{web}/api/security/access"))
                .send()
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        Ok(())
    }

    async fn rpc_response(&self, id: usize, method: &str, params: &Value) -> Result<Value> {
        let port = self.base + 10 + id as u16;
        let raw: Value = self
            .client
            .post(format!("http://127.0.0.1:{port}/"))
            .json(&json!({"jsonrpc":"2.0","method":method,"params":params,"id":1}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(raw)
    }

    async fn rpc(&self, id: usize, method: &str, params: Value) -> Result<Value> {
        let raw = self.rpc_response(id, method, &params).await?;
        ensure!(
            raw.get("result").is_some(),
            "{method} failed: {}",
            raw["error"]
        );
        Ok(raw["result"].clone())
    }

    /// The ledger can already expose a confirmed transaction while its
    /// ApplicationLogs commit is still in progress. Only retry that absence.
    async fn confirmed_log(&self, id: usize, hash: &str) -> Result<Value> {
        let params = json!([hash]);
        let start = Instant::now();
        loop {
            let mut reply = self.rpc_response(id, "getapplicationlog", &params).await?;
            if let Some(log) = reply.get_mut("result") {
                ensure!(
                    log["txid"] == hash,
                    "node {id} returned a log for another transaction"
                );
                return Ok(log.take());
            }
            ensure!(
                reply["error"]["code"] == -105 && start.elapsed() < Duration::from_secs(10),
                "node {id} getapplicationlog({hash}) failed: {}",
                reply["error"]
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn lookup(&self, id: &str) -> Result<Value> {
        self.explorer_read(&format!("lookup/{id}")).await
    }

    // The explorer may temporarily lose its sampled ledger source. Limit the
    // whole read, including the server's own nine-second query timeout.
    async fn explorer_read(&self, path: &str) -> Result<Value> {
        const DELAY: Duration = Duration::from_millis(500);
        let deadline = Instant::now() + Duration::from_secs(15);
        let url = format!("{}/chain/{path}", self.explorer());
        let mut retries = 0;
        loop {
            let response = self
                .client
                .get(url.as_str())
                .timeout(deadline.saturating_duration_since(Instant::now()))
                .send()
                .await?;
            let status = response.status();
            let body: Value = response
                .json()
                .await
                .with_context(|| format!("GET /chain/{path} returned {status}"))?;
            if status == StatusCode::OK {
                assert_eq!(body["network"], self.magic);
                return Ok(body);
            }
            ensure!(
                retry_explorer_read(status, &body, retries) && Instant::now() + DELAY < deadline,
                "GET /chain/{path} failed after {} attempt(s): {status} {body}",
                retries + 1
            );
            if retries == 0 {
                // Keep the first 503 visible even if libtest captures a passing test.
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "GET /chain/{path} returned {status} {body}, retrying"
                );
            }
            retries += 1;
            sleep(DELAY).await;
        }
    }

    async fn ready(&self, running: usize, above: u64) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(110);
        loop {
            let data: Value = self
                .client
                .get(format!("{}/api/network", self.web()))
                .headers(self.headers.clone())
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if data["ready"] == true
                && data["validating"] == running
                && data["quorum_eligible"] == running
                && data["running"] == running
                && data["common_height"]
                    .as_u64()
                    .is_some_and(|height| height > above)
            {
                assert_eq!(data["magic"], self.magic);
                assert_eq!(
                    data["quorum"],
                    neo_consensus::required_signatures(self.size)
                );
                if running > 1 {
                    assert_eq!(data["consistent"], true);
                }
                for member in data["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|n| n["running"] == true)
                {
                    assert_eq!(member["quorum_eligible"], true);
                    let id = member["id"].as_u64().unwrap() as usize;
                    let hash = self
                        .rpc(id, "getblockhash", json!([data["common_height"]]))
                        .await?;
                    assert_eq!(hash, data["common_hash"]);
                }
                return Ok(data);
            }
            ensure!(Instant::now() < deadline, "quorum did not advance: {data}");
            sleep(Duration::from_millis(700)).await;
        }
    }

    async fn control_response(
        &self,
        revision: &Value,
        action: &str,
        id: Option<usize>,
        confirm: bool,
    ) -> Result<(StatusCode, Value)> {
        let response = self
            .client
            .post(format!("{}/api/network/control", self.web()))
            .headers(self.headers.clone())
            .json(&json!({"revision":revision,"action":action,"id":id,"confirm_halt":confirm}))
            .send()
            .await?;
        Ok((response.status(), response.json().await?))
    }

    async fn control(
        &self,
        revision: &Value,
        action: &str,
        id: Option<usize>,
        confirm: bool,
        ok: bool,
    ) -> Result<Value> {
        let (status, mut body) = self.control_response(revision, action, id, confirm).await?;
        assert_eq!(
            status,
            if ok {
                StatusCode::OK
            } else {
                StatusCode::BAD_REQUEST
            },
            "{action} refused or unexpectedly accepted: {body}"
        );
        Ok(body["data"].take())
    }

    async fn stop_with_quorum(&self, revision: &Value) -> Result<Value> {
        // The supervisor re-samples members before any stop. A fresh probe
        // can miss a peer between our ready check and that decision.
        let mut above = 0;
        for _ in 0..3 {
            let ready = self.ready(self.size, above).await?;
            assert_eq!(&ready["revision"], revision);
            above = ready["common_height"].as_u64().context("common height")?;
            let (status, mut body) = self
                .control_response(revision, "stop", Some(1), false)
                .await?;
            if status == StatusCode::OK {
                return Ok(body["data"].take());
            }
            ensure!(
                status == StatusCode::BAD_REQUEST && body["error"] == QUORUM_WARNING,
                "unexpected stop failure ({status}): {body}"
            );
            eprintln!("Supervisor refused stop at {above}. Waiting for all members to advance");
        }
        bail!("supervisor could not confirm a safe stop after three quorum observations")
    }
}

const QUORUM_WARNING: &str = "this operation may halt consensus. Confirm the quorum impact";

async fn exercise(size: usize) -> Result<()> {
    let mut net = Network::init(size)?;
    let (hash, raw) = transfer::signed(&net)?;
    #[cfg(feature = "mcp")]
    let supervisor = agent::NetworkClient::start(&mut net).await?;
    #[cfg(not(feature = "mcp"))]
    net.start().await?;
    let start = net.ready(size, 0).await?;
    #[cfg(feature = "mcp")]
    supervisor.before_transfer(&net, &start, &hash).await?;
    for member in start["nodes"].as_array().unwrap() {
        assert_eq!(member["sample_status"], "fresh");
        assert_eq!(member["dbft_running"], true);
        assert_eq!(
            member["header_lag"],
            member["headers"]
                .as_u64()
                .unwrap()
                .saturating_sub(member["height"].as_u64().unwrap())
        );
    }
    assert_eq!(net.lookup("0").await?["data"]["index"], 0);
    assert_eq!(net.lookup(&hash).await?["kind"], "missing");
    net.rpc(1, "sendrawtransaction", json!([raw])).await?;
    transfer::verify(&net, &hash).await?;
    #[cfg(feature = "mcp")]
    supervisor.check_transfer(&net, &hash).await?;
    let revision = &start["revision"];
    net.control(revision, "stop_all", None, false, false)
        .await?;
    net.control(revision, "restart", Some(size + 1), true, false)
        .await?;
    if size == 1 {
        // Refuse a changed managed profile before taking the sole validator
        // offline, even if the operator confirmed the quorum impact.
        let path = net.root.path().join("chain/node-1/node.toml");
        let original = fs::read_to_string(&path)?;
        fs::write(&path, format!("{original}\n# unmanaged change\n"))?;
        let rejected = net.control(revision, "restart", Some(1), true, false).await;
        fs::write(&path, original)?;
        rejected?;
        let unchanged: Value = net
            .client
            .get(format!("{}/api/network", net.web()))
            .headers(net.headers.clone())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(unchanged["running"], 1);
        assert_eq!(&unchanged["revision"], revision);
    } else {
        let stopped = net.stop_with_quorum(revision).await?;
        assert_eq!(stopped["running"], size - 1);
        net.control(revision, "start", Some(1), false, false)
            .await?;
        let live = net
            .ready(size - 1, stopped["height"].as_u64().unwrap() + 1)
            .await?;
        if size == 4 {
            let (status, body) = net
                .control_response(&live["revision"], "stop", Some(2), false)
                .await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"], QUORUM_WARNING);
            member::rejoin_from_anchor(&net, live["common_height"].as_u64().unwrap()).await?;
        }
        assert_eq!(net.lookup(&hash).await?["kind"], "transaction");
        #[cfg(feature = "mcp")]
        supervisor.rejoin(&net, revision, &live, &hash).await?;
        #[cfg(not(feature = "mcp"))]
        net.control(&live["revision"], "start", Some(1), false, true)
            .await?;
    }
    let rejoined = net.ready(size, start["height"].as_u64().unwrap()).await?;
    let stopped = net
        .control(&rejoined["revision"], "stop_all", None, true, true)
        .await?;
    assert_eq!(stopped["running"], 0);
    #[cfg(feature = "mcp")]
    supervisor.unavailable_ledger(&hash).await?;
    for member in stopped["nodes"].as_array().unwrap() {
        assert!(member["mempool"].is_null());
        assert!(member["header_lag"].is_null());
    }
    assert_eq!(
        net.client
            .get(format!("{}/readyz", net.web()))
            .send()
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    net.control(&stopped["revision"], "start_all", None, false, true)
        .await?;
    let resumed = net
        .ready(size, rejoined["height"].as_u64().unwrap())
        .await?;
    // Individual samples may miss a busy pool. Check that the real health
    // service supplied all three counts during at least one ready period.
    assert!([&start, &rejoined, &resumed].iter().any(|report| {
        report["nodes"].as_array().unwrap().iter().any(|member| {
            let pool = &member["mempool"];
            pool["verified"].is_u64()
                && pool["unverified"].is_u64()
                && pool["capacity"].as_u64().is_some_and(|c| c > 0)
        })
    }));
    transfer::verify(&net, &hash).await?;
    #[cfg(feature = "mcp")]
    supervisor.check_transfer(&net, &hash).await?;
    if size == 4 {
        interval::exercise(&net, &resumed).await?;
    }
    net.owner.shutdown()?;
    if size == 1 {
        // A fresh login after restarting the whole supervisor must also
        // refresh the control version, even with the same persistent chain.
        net.start().await?;
        let fresh = net.ready(1, resumed["height"].as_u64().unwrap()).await?;
        assert_ne!(&fresh["revision"], revision);
        net.control(revision, "stop_all", None, true, false).await?;
        assert_eq!(net.lookup(&hash).await?["kind"], "transaction");
        net.owner.shutdown()?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "starts a private dBFT network"]
async fn one_validator() -> Result<()> {
    exercise(1).await
}
#[tokio::test]
#[ignore = "starts a private dBFT network"]
async fn four_validators() -> Result<()> {
    exercise(4).await
}
#[tokio::test]
#[ignore = "starts a private dBFT network"]
async fn seven_validators() -> Result<()> {
    exercise(7).await
}
