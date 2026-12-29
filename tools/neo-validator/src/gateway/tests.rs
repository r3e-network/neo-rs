use super::*;
use crate::state::{ValidationPhase, VerifiedPoint};
use crate::upstream::NodeKind;
use http_body::Frame;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn wrong_or_missing_bearer_is_rejected() {
    let expected = TokenDigest::from_token("secret");
    let mut headers = hyper::HeaderMap::new();
    assert!(!bearer_matches(&headers, &expected));
    headers.insert(
        hyper::header::AUTHORIZATION,
        "Bearer wrong".parse().unwrap(),
    );
    assert!(!bearer_matches(&headers, &expected));
    headers.insert(
        hyper::header::AUTHORIZATION,
        "Bearer secret".parse().unwrap(),
    );
    assert!(bearer_matches(&headers, &expected));
}

#[tokio::test]
async fn declared_body_over_the_limit_is_refused_before_it_is_read() {
    let body = Full::new(Bytes::from(vec![b'x'; 65]));
    assert!(read_bounded(body, 64).await.is_err());
}

#[tokio::test]
async fn chunked_body_cannot_bypass_limit() {
    // No size hint on a chunked body: the streaming cap must stop it.
    let chunk = || Ok::<_, Infallible>(Frame::data(Bytes::from(vec![b'x'; 40])));
    let body = http_body_util::StreamBody::new(futures::stream::iter([chunk(), chunk(), chunk()]));
    assert!(read_bounded(body, 64).await.is_err());
}

#[tokio::test]
async fn healthy_proxy_forwards_only_at_verified_height() {
    let gates = healthy_gates();
    let (url, server) = spawn_upstream(gates.clone(), false, false).await;
    let gateway = gateway(gates, &url);
    let response = gateway.handle(request()).await;
    assert_eq!(response.status(), StatusCode::OK);
    server.abort();
}

#[tokio::test]
async fn incident_during_forward_discards_upstream_response() {
    let gates = healthy_gates();
    let (url, server) = spawn_upstream(gates.clone(), true, false).await;
    let gateway = gateway(gates.clone(), &url);
    let response = gateway.handle(request()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(gates.status().phase, ValidationPhase::Mismatch);
    server.abort();
}

#[tokio::test]
async fn block_advanced_during_forward_discards_upstream_response() {
    let gates = healthy_gates();
    let (url, server) = spawn_upstream(gates.clone(), false, true).await;
    let gateway = gateway(gates, &url);
    let response = gateway.handle(request()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    server.abort();
}

fn healthy_gates() -> GateRegistry {
    let gates = GateRegistry::default();
    gates
        .mark_verified(VerifiedPoint {
            height: 7,
            block_hash: UInt256::zero(),
            state_root: UInt256::zero(),
        })
        .unwrap();
    gates
}

fn gateway(gates: GateRegistry, url: &str) -> ProxyGateway {
    let config = crate::config::UpstreamConfig {
        rpc_url: url.to_owned(),
        ..Default::default()
    };
    let node = HttpNode::new(
        NodeKind::NeoCli,
        &config,
        std::time::Duration::from_secs(2),
        1024 * 1024,
        1024 * 1024,
    )
    .unwrap();
    ProxyGateway::new(
        node,
        gates,
        Arc::new(BTreeSet::from(["getblockcount".to_owned()])),
        None,
        4096,
    )
}

fn request() -> Request<Full<Bytes>> {
    Request::builder()
        .method(hyper::Method::POST)
        .uri("/")
        .body(Full::new(Bytes::from_static(
            br#"{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}"#,
        )))
        .unwrap()
}

async fn spawn_upstream(
    gates: GateRegistry,
    incident: bool,
    advance: bool,
) -> (String, tokio::task::JoinHandle<()>) {
    let height = Arc::new(AtomicU32::new(8));
    let calls = Arc::new(AtomicU32::new(0));
    let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = serve_http1(
            listener,
            ListenerLimits::default(),
            move |request: Request<Incoming>| {
                let gates = gates.clone();
                let height = height.clone();
                let calls = calls.clone();
                async move {
                    let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let bytes = request.into_body().collect().await.unwrap().to_bytes();
                    let request: Value = serde_json::from_slice(&bytes).unwrap();
                    let id = request["id"].clone();
                    if call == 2 && incident {
                        gates
                            .quarantine(
                                ValidationPhase::Mismatch,
                                8,
                                "in_flight_test",
                                "incident while forwarding",
                            )
                            .unwrap();
                    }
                    if call == 2 && advance {
                        height.fetch_add(1, Ordering::SeqCst);
                    }
                    let body = json!({
                        "jsonrpc":"2.0",
                        "id":id,
                        "result":height.load(Ordering::SeqCst),
                    });
                    Response::new(Full::new(Bytes::from(body.to_string())))
                }
            },
        )
        .await;
    });
    (format!("http://{address}"), handle)
}

/// Admission limits a socket test can actually wait for.
fn short_limits(max_connections: usize, header_read_timeout: Duration) -> ListenerLimits {
    ListenerLimits {
        max_connections,
        header_read_timeout,
    }
}

/// Serves the accept loop over a stub handler that answers every complete
/// request with `200`; the tests below exercise the loop, not the handler.
async fn serve_stub(limits: ListenerLimits) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = serve_http1(listener, limits, |_: Request<Incoming>| async {
            Response::new(Full::new(Bytes::from_static(
                br#"{"jsonrpc":"2.0","id":1,"result":8}"#,
            )))
        })
        .await;
    });
    (address, handle)
}

/// A complete POST request with `Connection: close`, so the reply is followed
/// by an EOF instead of a keep-alive pause.
fn raw_post(body: &str) -> Vec<u8> {
    format!(
        "POST / HTTP/1.1\r\nHost: validator\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Reads until the server closes the connection.
async fn read_closed(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut received = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => received.extend_from_slice(&buffer[..read]),
        }
    }
    received
}

async fn exchange(address: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream.write_all(payload).await.expect("write");
    read_closed(&mut stream).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_request_head_is_closed_at_the_deadline() {
    let (address, server) = serve_stub(short_limits(8, Duration::from_millis(200))).await;

    let started = Instant::now();
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: ")
        .await
        .expect("send part of a request head");
    let reply = read_closed(&mut stream).await;
    assert!(
        reply.is_empty(),
        "closed before any route saw it: {:?}",
        String::from_utf8_lossy(&reply)
    );
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "held until the deadline, not closed on arrival ({:?})",
        started.elapsed()
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_over_the_cap_are_closed_without_being_read() {
    // The stalled connections below must outlast the test.
    let (address, server) = serve_stub(short_limits(2, Duration::from_secs(60))).await;

    // Two connections stall inside their request head: both slots are taken
    // for as long as they stay open.
    let mut stalled = Vec::new();
    for _ in 0..2 {
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream
            .write_all(b"POST / HTTP/1.1\r\nHost: ")
            .await
            .expect("stall");
        stalled.push(stream);
    }
    tokio::task::yield_now().await;

    // A third one is closed at once instead of waiting for a slot.
    let over = tokio::time::timeout(Duration::from_secs(5), exchange(address, &raw_post("{}")))
        .await
        .expect("a connection over the cap is not left waiting");
    assert!(over.is_empty(), "closed without a reply: {over:?}");

    // The cap is released when a connection goes away.
    drop(stalled.pop());
    let served = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let reply = exchange(address, &raw_post("{}")).await;
            if !reply.is_empty() {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a free slot is used");
    let served = String::from_utf8_lossy(&served);
    assert!(served.starts_with("HTTP/1.1 200"), "{served}");

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http2_connection_is_refused() {
    let (address, server) = serve_stub(ListenerLimits::default()).await;

    // The HTTP/2 connection preface, exactly as a client sends it.
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        exchange(address, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"),
    )
    .await
    .expect("the preface is answered or closed, not parked");
    let reply = String::from_utf8_lossy(&reply);
    // The preface is either answered with an HTTP/1 error or met with a
    // close. An HTTP/2-capable listener would answer with a SETTINGS frame,
    // which is neither.
    assert!(
        reply.is_empty() || reply.starts_with("HTTP/1.1 4"),
        "no upgrade, no HTTP/2 frames: {}",
        reply.escape_debug()
    );

    server.abort();
}

#[tokio::test]
async fn body_read_errors_map_to_distinct_http_statuses() {
    let oversize = Full::new(Bytes::from(vec![b'x'; 65]));
    let err = read_bounded(oversize, 64).await.unwrap_err();
    assert_eq!(err.status_code(), StatusCode::PAYLOAD_TOO_LARGE);

    let pending = http_body_util::StreamBody::new(futures::stream::pending::<
        std::result::Result<Frame<Bytes>, Infallible>,
    >());
    let err = read_bounded_with_timeout(pending, 64, Duration::from_millis(20))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), StatusCode::REQUEST_TIMEOUT);

    let err_stream = futures::stream::iter([Err::<Frame<Bytes>, std::io::Error>(
        std::io::Error::other("broken stream"),
    )]);
    let err = read_bounded(http_body_util::StreamBody::new(err_stream), 64)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn strict_json_rejects_duplicate_unknown_and_case_variant_keys() {
    let gates = healthy_gates();
    let (url, server) = spawn_upstream(gates.clone(), false, false).await;
    let gateway = gateway(gates, &url);

    for bad_body in [
        // Duplicate `method` key (second would bypass allow-list if forwarded raw).
        br#"{"jsonrpc":"2.0","id":1,"method":"getblockcount","method":"submitblock","params":[]}"#
            .as_slice(),
        // Case-variant key.
        br#"{"jsonrpc":"2.0","id":1,"Method":"getblockcount","params":[]}"#.as_slice(),
        // Unknown extra key.
        br#"{"jsonrpc":"2.0","id":1,"method":"getblockcount","extra":true,"params":[]}"#.as_slice(),
    ] {
        let req = Request::builder()
            .method(hyper::Method::POST)
            .uri("/")
            .body(Full::new(Bytes::from_static(bad_body)))
            .unwrap();
        let resp = gateway.handle(req).await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "body must be rejected: {}",
            String::from_utf8_lossy(bad_body)
        );
    }

    // Valid non-canonical whitespace/key ordering succeeds via canonical re-serialization.
    let valid_noncanonical = Request::builder()
        .method(hyper::Method::POST)
        .uri("/")
        .body(Full::new(Bytes::from_static(
            b"{\n  \"method\" : \"getblockcount\",\n  \"params\" : [ ],\n  \"id\" : 1,\n  \"jsonrpc\" : \"2.0\"\n}",
        )))
        .unwrap();
    let ok_resp = gateway.handle(valid_noncanonical).await;
    assert_eq!(ok_resp.status(), StatusCode::OK);

    server.abort();
}

#[tokio::test]
async fn caught_up_transient_error_waits_and_resumed_quarantine_checks_identity() {
    use crate::audit::AuditLog;
    use crate::executor::{BlockExecutor, ExecutionOutcome};
    use crate::synchronizer::{LoopOutcome, Synchronizer};
    use crate::upstream::{BlockEvidence, NodeRpc};
    use async_trait::async_trait;
    use neo_protocol::ProtocolSettings;
    use neo_protocol::payloads::Block;
    use std::sync::atomic::AtomicBool;

    struct StubNode {
        kind: NodeKind,
        fail_evidence: AtomicBool,
        bad_magic: AtomicBool,
        evidence: BlockEvidence,
        magic: u32,
    }
    #[async_trait]
    impl NodeRpc for StubNode {
        fn kind(&self) -> NodeKind {
            self.kind
        }
        async fn protocol_identity(&self) -> anyhow::Result<serde_json::Value> {
            let network = if self.bad_magic.load(Ordering::Acquire) {
                self.magic.wrapping_add(1)
            } else {
                self.magic
            };
            Ok(serde_json::json!({
                "protocol": {
                    "network": network,
                    "addressversion": 53,
                    "maxtraceableblocks": 2102400,
                    "standbycommittee": [],
                    "committee": [],
                    "validatorscount": 0,
                    "seedlist": [],
                    "msperblock": 15000,
                    "maxvaliduntilblockincrement": 5760,
                    "maxtransactionsperblock": 512,
                    "memorypoolmaxtransactions": 50000,
                    "initialgasdistribution": 5200000000000000u64,
                    "hardforks": [
                        {"name": "HF_Aspidochelone", "blockheight": 0},
                        {"name": "HF_Basilisk", "blockheight": 0},
                        {"name": "HF_Cockatrice", "blockheight": 0},
                        {"name": "HF_Domovoi", "blockheight": 0},
                        {"name": "HF_Echidna", "blockheight": 0},
                        {"name": "HF_Faun", "blockheight": 0},
                        {"name": "HF_Gorgon", "blockheight": 0},
                        {"name": "HF_Huyao", "blockheight": 0}
                    ]
                }
            }))
        }
        async fn block_count(&self) -> anyhow::Result<u32> {
            Ok(1)
        }
        async fn block_evidence(&self, _height: u32) -> anyhow::Result<BlockEvidence> {
            if self.fail_evidence.load(Ordering::Acquire) {
                anyhow::bail!("HTTP request failed: connection reset");
            }
            Ok(self.evidence.clone())
        }
    }

    struct StubExec(VerifiedPoint);
    impl BlockExecutor for StubExec {
        fn height(&self) -> anyhow::Result<Option<u32>> {
            Ok(Some(self.0.height))
        }
        fn checkpoint(&self) -> anyhow::Result<Option<VerifiedPoint>> {
            Ok(Some(self.0.clone()))
        }
        fn execute(&self, _block: Block) -> anyhow::Result<ExecutionOutcome> {
            anyhow::bail!("unexpected execute")
        }
    }

    let settings = ProtocolSettings::default();
    let mut blk = Block::new();
    blk.header.set_index(0);
    let mut writer = neo_primitives::codec::BinaryWriter::new();
    neo_primitives::codec::Serializable::serialize(&blk, &mut writer).unwrap();
    let raw_block = writer.into_bytes();
    let block_hash = blk.hash();
    let point = VerifiedPoint {
        height: 0,
        block_hash,
        state_root: UInt256::zero(),
    };
    let evidence = BlockEvidence {
        raw_block,
        block_hash,
        state_root: UInt256::zero(),
        executions: Vec::new(),
    };
    let dir = tempfile::tempdir().unwrap();
    let audit = AuditLog::open(&dir.path().join("audit.jsonl")).unwrap();
    let gates = GateRegistry::default();
    let cli = Arc::new(StubNode {
        kind: NodeKind::NeoCli,
        fail_evidence: AtomicBool::new(true),
        bad_magic: AtomicBool::new(false),
        evidence: evidence.clone(),
        magic: settings.network,
    });
    let go = Arc::new(StubNode {
        kind: NodeKind::NeoGo,
        fail_evidence: AtomicBool::new(false),
        bad_magic: AtomicBool::new(false),
        evidence,
        magic: settings.network,
    });
    let sync = Synchronizer::new(
        cli.clone(),
        go,
        Arc::new(StubExec(point.clone())),
        gates.clone(),
        audit,
        settings,
        Duration::from_millis(50),
        10,
    );

    // 1. Transient error while caught up must return Waiting instead of crashing.
    gates.mark_verified(point).unwrap();
    let out = sync
        .run_once()
        .await
        .expect("must not crash on transient error");
    assert_eq!(out, LoopOutcome::Waiting);
    assert!(!gates.status().neo_cli.available);

    // 2. Quarantine + resume with incompatible upstream must re-check protocol identity and fail closed.
    let incident = gates
        .quarantine(ValidationPhase::Mismatch, 0, "seed", "seed")
        .unwrap();
    cli.bad_magic.store(true, Ordering::Release);
    sync.initialize().await.unwrap();
    gates.resume(&incident.id, 0, &block_hash, Some(0)).unwrap();
    let err = sync
        .run_once()
        .await
        .expect_err("incompatible identity must quarantine");
    assert!(err.downcast_ref::<crate::RecordedIncidentError>().is_some());
    assert_eq!(gates.status().phase, ValidationPhase::CapabilityError);
}

#[tokio::test]
async fn block_count_does_not_mark_upstream_available_before_checkpoint() {
    use crate::audit::AuditLog;
    use crate::executor::{BlockExecutor, ExecutionOutcome};
    use crate::synchronizer::{LoopOutcome, Synchronizer};
    use crate::upstream::{BlockEvidence, NodeRpc};
    use async_trait::async_trait;
    use neo_protocol::ProtocolSettings;
    use neo_protocol::payloads::Block;

    struct HalfDownNode {
        kind: NodeKind,
        fail_count: bool,
        magic: u32,
    }
    #[async_trait]
    impl NodeRpc for HalfDownNode {
        fn kind(&self) -> NodeKind {
            self.kind
        }
        async fn protocol_identity(&self) -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::json!({
                "protocol": {
                    "network": self.magic,
                    "addressversion": 53,
                    "maxtraceableblocks": 2102400,
                    "standbycommittee": [],
                    "committee": [],
                    "validatorscount": 0,
                    "seedlist": [],
                    "msperblock": 15000,
                    "maxvaliduntilblockincrement": 5760,
                    "maxtransactionsperblock": 512,
                    "memorypoolmaxtransactions": 50000,
                    "initialgasdistribution": 5200000000000000u64,
                    "hardforks": [
                        {"name": "HF_Aspidochelone", "blockheight": 0},
                        {"name": "HF_Basilisk", "blockheight": 0},
                        {"name": "HF_Cockatrice", "blockheight": 0},
                        {"name": "HF_Domovoi", "blockheight": 0},
                        {"name": "HF_Echidna", "blockheight": 0},
                        {"name": "HF_Faun", "blockheight": 0},
                        {"name": "HF_Gorgon", "blockheight": 0},
                        {"name": "HF_Huyao", "blockheight": 0}
                    ]
                }
            }))
        }
        async fn block_count(&self) -> anyhow::Result<u32> {
            if self.fail_count {
                anyhow::bail!("upstream HTTP request failed: timeout");
            }
            Ok(1)
        }
        async fn block_evidence(&self, _height: u32) -> anyhow::Result<BlockEvidence> {
            Ok(BlockEvidence {
                raw_block: Vec::new(),
                block_hash: UInt256::zero(),
                state_root: UInt256::zero(),
                executions: Vec::new(),
            })
        }
    }
    struct Exec(VerifiedPoint);
    impl BlockExecutor for Exec {
        fn height(&self) -> anyhow::Result<Option<u32>> {
            Ok(Some(self.0.height))
        }
        fn checkpoint(&self) -> anyhow::Result<Option<VerifiedPoint>> {
            Ok(Some(self.0.clone()))
        }
        fn execute(&self, _block: Block) -> anyhow::Result<ExecutionOutcome> {
            anyhow::bail!("unexpected execute")
        }
    }

    let settings = ProtocolSettings::default();
    let dir = tempfile::tempdir().unwrap();
    let gate_path = dir.path().join("gate.json");
    let point = VerifiedPoint {
        height: 0,
        block_hash: UInt256::zero(),
        state_root: UInt256::zero(),
    };
    {
        let initial = GateRegistry::open(&gate_path).unwrap();
        initial.mark_verified(point.clone()).unwrap();
    }
    // Reopening from persisted Healthy leaves both upstreams unavailable until checkpointed.
    let gates = GateRegistry::open(&gate_path).unwrap();
    assert_eq!(gates.status().phase, ValidationPhase::Healthy);
    assert!(!gates.status().neo_cli.available);
    assert!(!gates.status().neo_go.available);

    let audit = AuditLog::open(&dir.path().join("audit.jsonl")).unwrap();
    let sync = Synchronizer::new(
        Arc::new(HalfDownNode {
            kind: NodeKind::NeoCli,
            fail_count: false,
            magic: settings.network,
        }),
        Arc::new(HalfDownNode {
            kind: NodeKind::NeoGo,
            fail_count: true,
            magic: settings.network,
        }),
        Arc::new(Exec(point)),
        gates.clone(),
        audit,
        settings,
        Duration::from_millis(50),
        10,
    );
    let out = sync.run_once().await.unwrap();
    assert_eq!(out, LoopOutcome::Waiting);
    assert!(
        !gates.status().neo_cli.available,
        "block_count success must not mark neo_cli available before checkpoint"
    );
    assert!(gates.proxy_permit(NodeKind::NeoCli).is_err());
}
