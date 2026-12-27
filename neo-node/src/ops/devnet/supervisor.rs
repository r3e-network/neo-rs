//! The process owner serializes lifecycle transitions. There is no arbitrary
//! command, profile, PID or host supplied by the control plane.

#[cfg(all(feature = "admin", feature = "mcp"))]
mod agent;

use super::{Layout, LocalReader, monitor::Monitor, prepare_spawn, reserve_ports, shutdown};
use crate::cli::NodeCli;
use crate::ops::explorer;
use anyhow::{Context, Result, bail, ensure};
use futures::future::join_all;
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::Value;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    process::{Child, Command as ChildCommand},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Start,
    Stop,
    Restart,
    StartAll,
    StopAll,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    revision: u64,
    action: Action,
    id: Option<usize>,
    #[serde(default)]
    confirm_halt: bool,
}

impl Request {
    fn check_quorum(
        &self,
        count: usize,
        members: &[super::monitor::Member],
        targets: &[usize],
    ) -> Result<()> {
        if matches!(
            self.action,
            Action::Stop | Action::StopAll | Action::Restart
        ) {
            let remaining = members
                .iter()
                .filter(|n| n.quorum_eligible && !targets.contains(&n.id))
                .count();
            ensure!(
                self.confirm_halt || remaining >= neo_consensus::required_signatures(count),
                Denied::Quorum
            );
        }
        Ok(())
    }
}

type Command = (Request, Responder);
type Snapshot = Arc<RwLock<Observation>>;

#[derive(Clone, Default)]
struct Observation {
    started: Option<Instant>,
    report: Value,
}

impl Observation {
    fn current(self) -> Value {
        self.into_report(Instant::now())
    }

    // Count the whole parallel health and checkpoint sweep conservatively,
    // then the time spent in the supervisor's cache. Never age the cached
    // report in place or use these diagnostics to decide quorum eligibility.
    fn into_report(mut self, now: Instant) -> Value {
        let started = self
            .started
            .filter(|&at| at <= now && self.report["busy"] == false);
        if let Some(nodes) = self.report.get_mut("nodes").and_then(Value::as_array_mut) {
            for member in nodes {
                for field in ["consensus", "initial_sync"] {
                    let Some(sample) = member.get_mut(field).filter(|v| v.is_object()) else {
                        continue;
                    };
                    let published = sample["sample_age_ms"]
                        .as_u64()
                        .and_then(|ms| started?.checked_sub(Duration::from_millis(ms)));
                    let (age, fresh) = crate::ops::health::height_sample_age(published, now);
                    if fresh && let Some(ms) = age {
                        sample["sample_age_ms"] = serde_json::json!(ms);
                    } else {
                        *sample = Value::Null;
                    }
                }
            }
        }
        self.report
    }
}

// The Web callback runs on a blocking worker. Agent calls are asynchronous
// and carry a live authorization check through the same one-slot queue.
enum Responder {
    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    Web(std::sync::mpsc::SyncSender<Result<Value>>),
    #[cfg(all(feature = "admin", feature = "mcp"))]
    Agent(agent::Pending),
}

impl Responder {
    fn check(&self, _network: u32) -> Result<()> {
        match self {
            Self::Web(_) => Ok(()),
            #[cfg(all(feature = "admin", feature = "mcp"))]
            Self::Agent(pending) => pending.check(_network),
        }
    }

    fn send(self, result: Result<Observation>) {
        let result = result.map(Observation::current);
        match self {
            Self::Web(reply) => {
                let _ = reply.send(result);
            }
            #[cfg(all(feature = "admin", feature = "mcp"))]
            Self::Agent(pending) => pending.finish(result),
        }
    }
}

// Web keeps detailed local feedback. Agent tools expose only fixed reasons.
#[derive(Debug, thiserror::Error)]
enum Denied {
    #[error("network state changed. Refresh before retrying")]
    Revision,
    #[error("validator state changed. Refresh before retrying")]
    Member,
    #[error("this operation may halt consensus. Confirm the quorum impact")]
    Quorum,
    #[cfg(all(feature = "admin", feature = "mcp"))]
    #[error("automation no longer authorized")]
    Unauthorized,
}

// Reply before the console's 90s POST timeout. The supervisor still owns the
// operation until every child has finished its longer shutdown sequence.
#[cfg(feature = "admin")]
const CONTROL_REPLY_TIMEOUT: Duration = Duration::from_secs(65);

struct Supervisor {
    layout: Layout,
    children: Vec<Option<Child>>,
    failed: Vec<bool>,
    monitor: Monitor,
    status: Snapshot,
    managed: bool,
}

impl Supervisor {
    fn begin_transition(&mut self) {
        // Keep the published revision stale until the new process inventory
        // has been sampled. A second command cannot target an in-flight state.
        self.monitor.revision += 1;
        let mut status = self.status.write();
        status.report["busy"] = Value::Bool(true);
        status.report["ready"] = Value::Bool(false);
    }

    async fn stop(&mut self, ids: &[usize]) -> Result<()> {
        for &id in ids {
            self.monitor
                .reader
                .invalidate(self.layout.network.ports(id)[1]);
        }
        let mut draining: Vec<_> = ids
            .iter()
            .filter_map(|&id| self.children[id - 1].take().map(|child| (id, child)))
            .collect();
        // Close all input pipes together so even seven validators drain in parallel.
        let results = join_all(draining.iter_mut().map(|(_, child)| shutdown(child))).await;
        let mut clean = true;
        for ((id, _), result) in draining.into_iter().zip(results) {
            if let Err(error) = result {
                eprintln!("node-{id} shutdown failed. {error}");
                self.failed[id - 1] = true;
                clean = false;
            }
        }
        ensure!(clean, "one or more validators did not shut down cleanly");
        Ok(())
    }

    async fn start(&mut self, ids: &[usize], mut restart: Option<ChildCommand>) -> Result<()> {
        debug_assert!(restart.is_none() || ids.len() == 1);
        for &id in ids {
            self.layout.check_validator(id).with_context(|| {
                format!("node-{id} failed validation. Check the managed profile and wallet")
            })?;
        }
        let listeners = reserve_ports(&self.layout.network, ids.iter().copied())?;
        drop(listeners);
        let mut started = vec![];
        for &id in ids {
            let prepared = match restart.take() {
                Some(command) => Ok(command),
                None => prepare_spawn(&self.layout, id),
            };
            match prepared.and_then(|mut cmd| {
                cmd.spawn()
                    .with_context(|| format!("cannot start node-{id}"))
            }) {
                Ok(child) => {
                    self.children[id - 1] = Some(child);
                    self.failed[id - 1] = false;
                    started.push(id);
                }
                Err(error) => {
                    self.failed[id - 1] = true;
                    self.stop(&started).await?;
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    async fn observe(&mut self) -> Result<Observation> {
        for (i, child) in self.children.iter_mut().enumerate() {
            if let Some(process) = child
                && let Some(status) = process.try_wait()?
            {
                let message = format!(
                    "validator {} exited ({status}). See {}",
                    i + 1,
                    self.layout.node(i + 1).join("node.log").display()
                );
                if !self.managed {
                    bail!(message)
                }
                eprintln!("{message}");
                self.failed[i] = true;
                *child = None;
                self.monitor
                    .reader
                    .invalidate(self.layout.network.ports(i + 1)[1]);
                self.monitor.revision += 1;
            }
        }
        let running: Vec<_> = self.children.iter().map(Option::is_some).collect();
        let started = Some(Instant::now());
        let report = self
            .monitor
            .sample(&self.layout.network, &running, &self.failed)
            .await;
        let mut last = self.status.write();
        if report["ready"] == true && last.report["ready"] != true {
            println!(
                "Devnet is producing blocks at height {} · estimated validators {} (quorum {})",
                report["height"], report["quorum_eligible"], report["quorum"]
            );
        }
        *last = Observation { started, report };
        Ok(last.clone())
    }

    fn plan(&self, request: &Request) -> Result<(Vec<usize>, Option<ChildCommand>)> {
        let count = self.children.len();
        ensure!(request.revision == self.monitor.revision, Denied::Revision);
        let targets = match request.action {
            Action::StartAll | Action::StopAll => {
                ensure!(
                    request.id.is_none(),
                    "do not specify a validator for this network action"
                );
                self.layout
                    .network
                    .ids()
                    .filter(|id| {
                        self.children[id - 1].is_none()
                            == matches!(request.action, Action::StartAll)
                    })
                    .collect::<Vec<_>>()
            }
            Action::Start | Action::Stop | Action::Restart => {
                let Some(id @ 1..) = request.id.filter(|&id| id <= count) else {
                    bail!("unknown validator")
                };
                ensure!(
                    self.children[id - 1].is_none() == matches!(request.action, Action::Start),
                    Denied::Member
                );
                vec![id]
            }
        };
        ensure!(!targets.is_empty(), "no matching validators");
        // A restart is the only operation that can discard a healthy
        // process before discovering that its profile can no longer boot.
        if matches!(request.action, Action::Restart) {
            self.layout.check_validator(targets[0])?;
        }
        request.check_quorum(count, &self.monitor.nodes, &targets)?;
        // Only after confirmation, open the replacement's log while the
        // healthy child still owns its old handle. Rotation can leave the
        // new path unwritable. Keep the handles until spawn instead of probing.
        let restart = matches!(request.action, Action::Restart)
            .then(|| prepare_spawn(&self.layout, targets[0]))
            .transpose()?;
        Ok((targets, restart))
    }

    async fn apply(&mut self, request: Request, reply: &Responder) -> Result<Result<Observation>> {
        self.observe().await?;
        let check = || reply.check(self.layout.network.magic);
        let plan = check().and_then(|()| self.plan(&request));
        let (ids, restart) = match plan {
            Ok(ids) => ids,
            Err(err) => return Ok(Err(err)),
        };
        // Local restart checks can take time. Don't begin a transition for
        // an expired request or a policy revoked while checking the member.
        if let Err(err) = check() {
            return Ok(Err(err));
        }
        self.begin_transition();
        println!(
            "Devnet operation {:?} on {:?} (revision {})",
            request.action, ids, self.monitor.revision
        );
        let result = async {
            if matches!(
                request.action,
                Action::Stop | Action::StopAll | Action::Restart
            ) {
                self.stop(&ids).await?;
            }
            if matches!(
                request.action,
                Action::Start | Action::StartAll | Action::Restart
            ) {
                self.start(&ids, restart).await?;
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let report = self.observe().await?;
        if let Err(error) = result {
            eprintln!("Devnet operation failed. {error:#}");
            // Only expose the operation summary. OS errors and local paths
            // remain in the supervisor output.
            return Ok(Err(error));
        }
        if matches!(
            request.action,
            Action::Start | Action::StartAll | Action::Restart
        ) && ids.iter().any(|&id| self.children[id - 1].is_none())
        {
            return Ok(Err(anyhow::anyhow!(
                "a validator exited during startup. Check its node.log"
            )));
        }
        Ok(Ok(report))
    }

    async fn supervise(
        &mut self,
        mut commands: mpsc::Receiver<Command>,
        watch_stdin: bool,
    ) -> Result<()> {
        let stop = crate::startup::stop_requested(watch_stdin);
        tokio::pin!(stop);
        self.start(&self.layout.network.ids().collect::<Vec<_>>(), None)
            .await?;
        println!("Starting validators. Press Ctrl+C to stop the network.");
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                signal = &mut stop => { signal?; return Ok(()) },
                Some((request,reply))=commands.recv()=>{
                    let result = self.apply(request, &reply).await?;
                    reply.send(result);
                }
                _ = tick.tick() => { self.observe().await?; }
            }
        }
    }
}

#[cfg(feature = "admin")]
async fn management(
    mut cli: NodeCli,
    supervisor: &mut Supervisor,
    sender: mpsc::Sender<Command>,
    stop: CancellationToken,
) -> Result<Vec<tokio::task::JoinHandle<()>>> {
    use neo_rpc_server::admin::api::AdminListener;

    // Never resolve a parent N3 profile, wallet or network from the launcher's
    // environment. Agent-only launches must honor the same saved Web policy.
    cli.config = None;
    cli.admin_backup_root = None;
    cli.admin_policy_file
        .get_or_insert_with(|| supervisor.layout.root.join("network.admin.json"));
    let config = crate::config::NodeConfig::default();
    let web = crate::admin::prepare_admin(&cli, &config, None)?;
    #[cfg(feature = "mcp")]
    let agent = if let Some(address) = cli.agent_listener() {
        let access = crate::admin::prepare_agent_access(&cli, &config, None, web.as_ref())?
            .context("missing devnet Agent access policy")?;
        let socket = tokio::net::TcpListener::bind(address)
            .await
            .with_context(|| format!("could not start --agent on {address}"))?;
        Some((access, socket, address))
    } else {
        None
    };
    let web = if let Some(mut setup) = web {
        let address = std::net::SocketAddr::new(setup.server.bind, setup.server.port);
        setup.access.manual_signing = false;
        let listener = AdminListener::bind(setup.server, setup.access)
            .await
            .with_context(|| format!("could not start --web on {address}"))?;
        println!("Network management listening on {address}");
        Some(listener)
    } else {
        None
    };

    // Serve only after every requested listener has bound successfully.
    let mut tasks = Vec::new();
    supervisor.managed = web.is_some();
    #[cfg(feature = "mcp")]
    if let Some((mut access, socket, address)) = agent {
        if let Some(listener) = &web {
            access.share_policy(listener);
        }
        // A read-only endpoint cannot recover a failed child. Neither can
        // a control credential disabled by this network's saved policy.
        supervisor.managed |= access.allows(neo_rpc_server::admin::api::AgentScope::Control);
        let tools = agent::NetworkTools {
            access,
            status: supervisor.status.clone(),
            reader: supervisor.monitor.reader.clone(),
            sender: sender.clone(),
        };
        println!("Devnet Agent listening on http://{address}/mcp");
        tasks.push(tokio::spawn(crate::ops::agent::serve(
            tools,
            socket,
            stop.clone(),
        )));
    }
    if let Some(listener) = web {
        let status = supervisor.status.clone();
        let work = listener.serve_devnet(
            Arc::new(move || status.read().clone().current()),
            Arc::new(move |value| {
                let command = serde_json::from_value::<Request>(value)
                    .map_err(|_| "invalid network operation")?;
                let (reply, result) = std::sync::mpsc::sync_channel(1);
                sender
                    .try_send((command, Responder::Web(reply)))
                    .map_err(|_| "supervisor busy")?;
                result
                    .recv_timeout(CONTROL_REPLY_TIMEOUT)
                    .map_err(|_| "outcome unknown. Refresh the network")?
                    .map_err(|err| err.to_string())
            }),
            stop.cancelled_owned(),
        );
        tasks.push(tokio::spawn(work));
    }
    Ok(tasks)
}

pub(super) async fn serve(cli: NodeCli, layout: Layout) -> Result<()> {
    let watch_stdin = cli.stop_on_eof;
    let count = layout.network.validators.len();
    let monitor = Monitor {
        reader: LocalReader::new(layout.network.magic)?,
        // Avoid stale controls matching the first revision of another launch.
        // Keep room for increments below JavaScript's exact integer limit.
        revision: rand::random::<u64>() >> 16,
        nodes: vec![],
        progress: Default::default(),
        explorer_port: cli.explorer_listener(),
    };
    let mut supervisor = Supervisor {
        layout,
        children: (0..count).map(|_| None).collect(),
        failed: vec![false; count],
        monitor,
        status: Snapshot::default(),
        managed: false,
    };
    supervisor.observe().await?;
    supervisor.begin_transition();
    let (tx, rx) = mpsc::channel(1);
    let stop = CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    let browse = if let Some(port) = supervisor.monitor.explorer_port {
        Some(
            explorer::bind(
                port,
                explorer::Source::Devnet(supervisor.monitor.reader.clone()),
                stop.clone(),
            )
            .await
            .with_context(|| format!("could not start --explorer on 127.0.0.1:{port}"))?,
        )
    } else {
        None
    };
    #[cfg(feature = "admin")]
    let tasks = management(cli, &mut supervisor, tx, stop.clone()).await?;
    #[cfg(not(feature = "admin"))]
    drop(tx);
    let browse = browse.map(tokio::spawn);
    let result = supervisor.supervise(rx, watch_stdin).await;
    stop.cancel();
    let drained = supervisor.stop(&(1..=count).collect::<Vec<_>>()).await;
    #[cfg(feature = "admin")]
    for handle in tasks {
        handle.await?;
    }
    if let Some(handle) = browse {
        handle.await?;
    }
    result?;
    drained
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample(started: Instant) -> Observation {
        Observation {
            started: Some(started),
            report: json!({"busy":false,"ready":false,"quorum_eligible":1,"nodes":[
                {"height":14,"validating":false,"healthy":false,"quorum_eligible":false,
                 "consensus":{"height":15,"sample_age_ms":4900,"commits":1}},
                {"height":14,"validating":true,"healthy":true,"quorum_eligible":true,
                 "consensus":{"height":15,"sample_age_ms":250,"commits":2}}
            ]}),
        }
    }

    #[test]
    fn initial_sync_ages_with_the_sweep_and_expires_during_a_transition() {
        let start = Instant::now();
        let mut cached = sample(start);
        let member = &mut cached.report["nodes"][0];
        member["consensus"] = Value::Null;
        member["initial_sync"] =
            json!({"sample_age_ms":4900,"initial_sync_peers":0,"min_sync_peers":2});
        let limit = start + Duration::from_millis(100);
        let live = cached.clone().into_report(limit);
        assert_eq!(live["nodes"][0]["initial_sync"]["sample_age_ms"], 5000);
        assert!(live["nodes"][1]["initial_sync"].is_null());
        assert_eq!(live["nodes"][1]["consensus"]["sample_age_ms"], 350);
        let expired = cached.clone().into_report(limit + Duration::from_millis(1));
        assert!(expired["nodes"][0]["initial_sync"].is_null());
        assert_eq!(expired["quorum_eligible"], 1);
        let mut unknown = cached.clone();
        unknown.started = None;
        assert!(unknown.into_report(start)["nodes"][0]["initial_sync"].is_null());
        cached.report["busy"] = json!(true);
        assert!(cached.into_report(start)["nodes"][0]["initial_sync"].is_null());
    }

    #[test]
    fn devnet_votes_age_from_sweep_start_independently_of_network_readiness() {
        let started = Instant::now();
        let cached = sample(started);
        let read = |ms| {
            cached
                .clone()
                .into_report(started + Duration::from_millis(ms))
        };
        assert_eq!(read(25)["nodes"][0]["consensus"]["sample_age_ms"], 4925);
        // A degraded member still has a useful observation at the exact limit.
        assert_eq!(read(100)["nodes"][0]["consensus"]["sample_age_ms"], 5000);
        let later = read(101);
        assert!(later["nodes"][0]["consensus"].is_null());
        assert_eq!(later["nodes"][1]["consensus"]["sample_age_ms"], 351);
        assert_eq!(
            cached.report["nodes"][0]["consensus"]["sample_age_ms"],
            4900
        );
        let expired = read(5001);
        assert!(expired["nodes"][1]["consensus"].is_null());
        assert_eq!(expired["quorum_eligible"], 1);
        assert_eq!(expired["nodes"][1]["quorum_eligible"], true);
        assert_eq!(expired["nodes"][1]["validating"], true);
        assert_eq!(expired["ready"], false);
    }

    #[test]
    fn devnet_votes_require_a_known_clock_and_a_stable_process_inventory() {
        let now = Instant::now();
        let expired = |snapshot: Observation| {
            assert!(snapshot.into_report(now)["nodes"][0]["consensus"].is_null());
        };
        for age in [
            Value::Null,
            json!(false),
            json!(-1),
            json!("1"),
            json!(1.5),
            json!(u64::MAX),
        ] {
            let mut snapshot = sample(now);
            snapshot.report["nodes"][0]["consensus"]["sample_age_ms"] = age;
            expired(snapshot);
        }
        let mut unknown = sample(now);
        unknown.started = None;
        expired(unknown);
        expired(sample(now + Duration::from_millis(1)));
        let mut busy = sample(now);
        busy.report["busy"] = json!(true);
        expired(busy);
        // The response to a Web control also ages its observation before delivery.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        Responder::Web(tx).send(Ok(sample(now - Duration::from_millis(101))));
        assert!(rx.recv().unwrap().unwrap()["nodes"][0]["consensus"].is_null());
    }
}
