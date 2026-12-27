//! Submit real Oracle requests on a disposable chain. Each Oracle gets its
//! own single-use loopback server implementing the NeoFS REST object GET.
use super::{
    Network,
    election::{confirm, designate, designate_keys, signing_role},
    member::{launch, launch_at, state, state_at},
    transfer,
};
use anyhow::{Context, Result, bail, ensure};
use neo_cryptography::{Base58, Base64};
use neo_execution::{ContractManagement, Helper, NativeContract, NefFile, OracleContract, Role};
use neo_primitives::{CallFlags, OracleResponseCode, UInt160, WitnessScope};
use neo_protocol::{
    contract_scripts::{Contract, get_bft_address},
    payloads::{Signer, Transaction},
};
use neo_vm::{OpCode, ScriptBuilder};
use neo_wallets::KeyPair;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::{sleep, timeout},
};

const TAG: &[u8] = b"oracle-probe";

struct Probe<'a> {
    url: &'a str,
    filter: Option<&'a str>,
    code: OracleResponseCode,
    result: &'a [u8],
}

fn deploy_request(net: &Network, probe: &Probe<'_>) -> Result<(Transaction, UInt160)> {
    let payer = get_bft_address(&[transfer::committee(net)?.remove(0).0]);
    let oracle = OracleContract::new().hash();
    let mut code = ScriptBuilder::new();
    // _deploy(data, update) requests one response with a 1 GAS budget.
    code.emit_instruction(OpCode::INITSLOT, &[0, 2]);
    code.emit_push_int(100_000_000);
    code.emit_push(TAG);
    code.emit_push_string("onOracle");
    if let Some(filter) = probe.filter {
        code.emit_push_string(filter);
    } else {
        code.emit_opcode(OpCode::PUSHNULL);
    }
    code.emit_push_string(probe.url);
    code.emit_push_int(5);
    code.emit_pack();
    code.emit_push_int(i64::from(CallFlags::ALL.bits()));
    code.emit_push_string("request");
    code.emit_push(&oracle.to_bytes());
    code.emit_syscall("System.Contract.Call")?;
    code.emit_opcode(OpCode::DROP);
    code.emit_opcode(OpCode::RET);

    // Only the native Oracle can deliver a callback. Publish the actual
    // arguments to distinguish delivery from just an OracleResponse event.
    let offset = code.len();
    code.emit_instruction(OpCode::INITSLOT, &[0, 4]);
    code.emit_syscall("System.Runtime.GetCallingScriptHash")?;
    code.emit_push(&oracle.to_bytes());
    code.emit_opcode(OpCode::EQUAL);
    code.emit_opcode(OpCode::ASSERT);
    for arg in [
        OpCode::LDARG3,
        OpCode::LDARG2,
        OpCode::LDARG1,
        OpCode::LDARG0,
    ] {
        code.emit_opcode(arg);
    }
    code.emit_push_int(4);
    code.emit_pack();
    code.emit_push_string("Delivered");
    code.emit_syscall("System.Runtime.Notify")?;
    code.emit_opcode(OpCode::RET);
    let params = json!([
        {"name":"url","type":"String"}, {"name":"tag","type":"ByteArray"},
        {"name":"code","type":"Integer"}, {"name":"result","type":"ByteArray"}
    ]);
    let name = "OracleProbe";
    let manifest = json!({
        "name":name,"groups":[],"features":{},"supportedstandards":[],
        "abi":{"methods":[
            {"name":"_deploy","offset":0,"returntype":"Void","safe":false,
             "parameters":[{"name":"data","type":"Any"},{"name":"update","type":"Boolean"}]},
            {"name":"onOracle","offset":offset,"returntype":"Void","safe":false,"parameters":params}
        ],"events":[{"name":"Delivered","parameters":params}]},
        "permissions":[{"contract":oracle.to_string(),"methods":["request"]}],
        "trusts":[],"extra":null
    });
    let nef = NefFile::new(name.to_owned(), code.to_array());
    let contract = Helper::get_contract_hash(&payer, nef.checksum, name);
    let mut deploy = ScriptBuilder::new();
    deploy.emit_push(&serde_json::to_vec(&manifest)?);
    deploy.emit_push(&nef.to_bytes());
    deploy.emit_push_int(2);
    deploy.emit_pack();
    deploy.emit_push_int(i64::from(CallFlags::ALL.bits()));
    deploy.emit_push_string("deploy");
    deploy.emit_push(&ContractManagement::new().hash().to_bytes());
    deploy.emit_syscall("System.Contract.Call")?;
    let mut tx = Transaction::new();
    tx.set_script(deploy.to_array());
    tx.set_signers(vec![Signer::new(payer, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_valid_until_block(256);
    tx.set_nonce(nef.checksum);
    tx.set_system_fee(1_500_000_000);
    tx.set_network_fee(30_000_000);
    transfer::sign_payer(net, &mut tx)?;
    Ok((tx, contract))
}

fn event<'a>(log: &'a Value, contract: UInt160, name: &str) -> Result<&'a Value> {
    let execution = &log["executions"][0];
    ensure!(execution["vmstate"] == "HALT", "{name} failed: {execution}");
    let item = execution["notifications"]
        .as_array()
        .context("notifications")?
        .iter()
        .find(|n| n["contract"] == contract.to_string() && n["eventname"] == name)
        .with_context(|| format!("missing {name} in {execution}"))?;
    Ok(&item["state"]["value"])
}

async fn response(
    net: &Network,
    mut height: u64,
    id: u64,
    probe: &Probe<'_>,
) -> Result<Transaction> {
    for poll in 0..=90 {
        let count = net
            .rpc(1, "getblockcount", json!([]))
            .await?
            .as_u64()
            .context("height")?;
        while height < count {
            let block = net.rpc(1, "getblock", json!([height, true])).await?;
            for tx in block["tx"].as_array().context("transactions")? {
                for attr in tx["attributes"].as_array().context("attributes")? {
                    if attr["type"] == "OracleResponse" && attr["id"] == id {
                        assert_eq!(attr["code"], probe.code.to_string());
                        assert_eq!(attr["result"], Base64::encode(probe.result));
                        let raw = net.rpc(1, "getrawtransaction", json!([tx["hash"]])).await?;
                        let bytes = Base64::decode(raw.as_str().context("response bytes")?)?;
                        let response = Transaction::from_bytes(&bytes)?;
                        assert_eq!(response.try_hash()?.to_string(), tx["hash"]);
                        eprintln!(
                            "oracle response {id} ({}) confirmed at height {height}: {}",
                            probe.code, tx["hash"]
                        );
                        return Ok(response);
                    }
                }
            }
            height += 1;
        }
        if matches!(poll, 20 | 90) {
            // Distinguish a local signing or coordination delay from a
            // response already queued but not yet seen by the validator.
            if let Ok(pool) = net.rpc(1, "getrawmempool", json!([])).await {
                eprintln!("request {id} at {height}, validator pool={pool}");
            }
            let slots = if net.root.path().join("oracle-1").is_dir() {
                3
            } else {
                1
            };
            for slot in 0..slots {
                let health = net.base + 33 + 3 * slot;
                if let Ok(response) = net
                    .client
                    .get(format!("http://127.0.0.1:{health}/healthz"))
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await
                    && let Ok(body) = response.json::<Value>().await
                {
                    eprintln!(
                        "request {id} at {height}, oracle {slot} peers={} status={}",
                        body["peer_count"], body["role_status"]
                    );
                }
            }
        }
        if poll < 90 {
            sleep(Duration::from_millis(500)).await;
        }
    }
    bail!(
        "missing Oracle response for request {id} through block {}",
        height - 1
    )
}

async fn verify_callback(net: &Network, identities: &[KeyPair], probe: &Probe<'_>) -> Result<u64> {
    let (request, contract) = deploy_request(net, probe)?;
    let height = confirm(net, &request).await?;
    let hash = request.try_hash()?;
    let log = net.confirmed_log(1, &hash.to_string()).await?;
    let oracle = OracleContract::new().hash();
    let args = event(&log, oracle, "OracleRequest")?;
    let id = args[0]["value"]
        .as_str()
        .context("request ID")?
        .parse::<u64>()?;
    assert_eq!(args[1]["value"], Base64::encode(contract.to_bytes()));
    assert_eq!(args[2]["value"], Base64::encode(probe.url.as_bytes()));

    let tx = response(net, height + 1, id, probe).await?;
    // Both 1-of-1 and 2-of-2 require every designated key. Independently
    // check each signature in the order used by the on-chain contract.
    let mut keys = identities
        .iter()
        .map(KeyPair::get_public_key_point)
        .collect::<Result<Vec<_>, _>>()?;
    keys.sort();
    assert_eq!(tx.witnesses().len(), 2);
    let witness = &tx.witnesses()[1];
    let script = Contract::create_multi_sig_redeem_script(keys.len(), &keys);
    assert_eq!(witness.verification_script(), script);
    let invocation = witness.invocation_script();
    let (pushes, remainder) = invocation.as_chunks::<66>();
    assert!(remainder.is_empty());
    assert_eq!(pushes.len(), keys.len());
    let payload = neo_protocol::get_sign_data(&tx, net.magic)?;
    for (key, push) in keys.iter().zip(pushes) {
        assert_eq!(&push[..2], &[OpCode::PUSHDATA1.byte(), 64]);
        ensure!(
            key.verify_signature(&payload, &push[2..])?,
            "invalid Oracle signature for request {id}"
        );
    }
    let response_hash = tx.try_hash()?.to_string();
    let log = net.confirmed_log(1, &response_hash).await?;
    let reply = event(&log, oracle, "OracleResponse")?;
    assert_eq!(reply[0], args[0]);
    assert_eq!(reply[1]["value"], Base64::encode(hash.to_bytes()));
    let delivered = event(&log, contract, "Delivered")?;
    assert_eq!(delivered[0]["value"], Base64::encode(probe.url.as_bytes()));
    assert_eq!(delivered[1]["value"], Base64::encode(TAG));
    assert_eq!(delivered[2]["value"], probe.code.to_byte().to_string());
    assert_eq!(delivered[3]["value"], Base64::encode(probe.result));
    eprintln!(
        "verified callback {id} with {} Oracle signatures",
        keys.len()
    );
    Ok(id)
}

async fn serve_object(listener: TcpListener, path: &str) -> Result<()> {
    let (mut socket, peer) = listener.accept().await?;
    ensure!(peer.ip().is_loopback());
    let mut buf = [0u8; 2048];
    let mut used = 0;
    while !buf[..used].windows(4).any(|window| window == b"\r\n\r\n") {
        let read = socket.read(&mut buf[used..]).await?;
        ensure!(read > 0, "incomplete NeoFS GET");
        used += read;
    }
    ensure!(buf[..used].starts_with(format!("GET {path} HTTP/1.1\r\n").as_bytes()));
    let body = r#"{"value":42,"unused":7}"#;
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(reply.as_bytes()).await?;
    socket.shutdown().await?;
    Ok(())
}

async fn verify_object<const N: usize>(
    net: &Network,
    identities: &[KeyPair; N],
    listeners: [TcpListener; N],
    object_id: u8,
) -> Result<u64> {
    let container = Base58::encode(&[1; 32]);
    let object = Base58::encode(&[object_id; 32]);
    let path = format!("/v1/objects/{container}/by_id/{object}");
    let url = format!("neofs:{container}/{object}");
    let success = Probe {
        url: &url,
        filter: Some("$.value"),
        code: OracleResponseCode::Success,
        result: b"[42]",
    };
    let gets = futures::future::try_join_all(
        listeners
            .into_iter()
            .map(|listener| serve_object(listener, &path)),
    );
    let (_, delivered) = tokio::try_join!(
        async { timeout(Duration::from_secs(90), gets).await? },
        verify_callback(net, identities, &success)
    )?;
    Ok(delivered)
}

#[tokio::test]
#[ignore = "private chain, real contracts, independent Oracle processes and signed callbacks"]
async fn designated_oracle_signs_and_delivers_a_response() -> Result<()> {
    let mut net = Network::init(1)?;
    let solo = [KeyPair::generate()?];
    net.start().await?;
    net.ready(1, 0).await?;
    // Keep the default policy for all contract-supplied URLs.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let cfg = format!(
        "{}\n[oracle_service.neofs]\nendpoint=\"http://{}\"\n",
        signing_role(&net, &solo[0], "oracle_response", 0),
        listener.local_addr()?
    );
    let mut service = launch(&net, "oracle", Some(&solo[0]), &cfg)?;
    state(&net, "waiting_for_designation", 1).await?;
    let designated = designate(&net, Role::Oracle, &solo[0], 51).await?;
    let active = state(&net, "running", designated + 1).await?;
    assert_eq!(active["required_signatures"], 1);
    assert_eq!(active["oracle"]["endpoints"], 0);
    let unsupported = Probe {
        url: "unsupported://127.0.0.1/devnet",
        filter: None,
        code: OracleResponseCode::ProtocolNotSupported,
        result: b"",
    };
    let failed = verify_callback(&net, &solo, &unsupported).await?;
    let delivered = verify_object(&net, &solo, [listener], 2).await?;
    assert_eq!(delivered, failed + 1);

    // Replace the sole Oracle with two distinct wallets. Each process
    // submits its signature to the other's loopback RPC endpoint.
    let pair = [KeyPair::generate()?, KeyPair::generate()?];
    let left = TcpListener::bind("127.0.0.1:0").await?;
    let right = TcpListener::bind("127.0.0.1:0").await?;
    let join = |slot: u16, peer: u16, listener: &TcpListener| -> Result<_> {
        let key = &pair[usize::from(slot - 1)];
        let cfg = format!(
            r#"{}
[oracle_service]
enabled=true
auto_start=true
nodes=["http://127.0.0.1:{}"]
[oracle_service.neofs]
endpoint="http://{}"
"#,
            signing_role(&net, key, "oracle_response", slot),
            net.base + 34 + 3 * peer,
            listener.local_addr()?
        );
        launch_at(&net, "oracle", Some(key), &cfg, slot)
    };
    let mut a = join(1, 2, &left)?;
    let mut b = join(2, 1, &right)?;
    for slot in 1..=2 {
        state_at(&net, "waiting_for_designation", designated + 1, slot).await?;
    }
    let replaced = designate_keys(&net, Role::Oracle, &pair, 52).await?;
    let paused = state(&net, "waiting_for_designation", replaced + 1).await?;
    assert_eq!(paused["service_active"], false);
    assert_eq!(paused["worker_running"], false);
    assert_eq!(paused["required_signatures"], 2);
    assert!(paused["oracle"]["relay_queued"].as_u64().unwrap() >= 2);
    assert!(
        paused["oracle"]["admitted"].as_u64().unwrap() >= 2,
        "{paused}"
    );
    for slot in 1..=2 {
        let member = state_at(&net, "running", replaced + 1, slot).await?;
        assert_eq!(member["designated_count"], 2);
        assert_eq!(member["required_signatures"], 2);
        assert_eq!(member["worker_running"], true);
        assert_eq!(member["service_active"], true);
        assert_eq!(member["oracle"]["endpoints"], 1);
        assert_eq!(member["ready"], true);
    }
    let joint = verify_object(&net, &pair, [left, right], 3).await?;
    assert_eq!(joint, delivered + 1);

    let restored = designate(&net, Role::Oracle, &solo[0], 53).await?;
    let mut received = 0;
    let mut acknowledged = 0;
    let mut queued = 0;
    let mut admitted = 0;
    for slot in 1..=2 {
        let stopped = state_at(&net, "waiting_for_designation", restored + 1, slot).await?;
        assert_eq!(stopped["service_active"], false);
        assert_eq!(stopped["worker_running"], false);
        assert_eq!(stopped["required_signatures"], 1);
        assert_eq!(stopped["ready"], false);
        received += stopped["oracle"]["submissions_received"].as_u64().unwrap();
        acknowledged += stopped["oracle"]["peer_acks"].as_u64().unwrap();
        queued += stopped["oracle"]["relay_queued"].as_u64().unwrap();
        admitted += stopped["oracle"]["admitted"].as_u64().unwrap();
    }
    // One side can finish before receiving the other's RPC. Require
    // successful cooperation without assuming which sender wins the race.
    assert!(received >= 1 && acknowledged >= 1 && queued >= 1);
    assert!(
        admitted >= 1,
        "no successful admission among {queued} submissions"
    );
    state(&net, "running", restored + 1).await?;
    let resumed = Probe {
        url: "unsupported://127.0.0.1/resumed",
        ..unsupported
    };
    assert_eq!(verify_callback(&net, &solo, &resumed).await?, joint + 1);
    b.shutdown()?;
    a.shutdown()?;
    service.shutdown()?;
    net.owner.shutdown()
}
