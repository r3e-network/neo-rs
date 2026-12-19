#![allow(dead_code, unused_imports)]

use super::*;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Limits short enough to exercise in a test.
const TEST_LIMITS: crate::admin::api::Limits = crate::admin::api::Limits {
    header_timeout: Duration::from_secs(1),
    max_connections: 2,
    shutdown_grace: Duration::from_secs(1),
};

/// A console on an ephemeral loopback port; [`Console::stop`] shuts it down.
struct Console {
    address: SocketAddr,
    stop: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl Console {
    async fn start(
        state: Arc<crate::admin::api::AdminState>,
        limits: crate::admin::api::Limits,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind console");
        let address = listener.local_addr().expect("console address");
        let stop = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&stop);
        let routes = routes(state);
        let task = tokio::spawn(async move {
            crate::admin::api::serve_http1(
                listener,
                routes,
                async move {
                    signal.notified().await;
                },
                limits,
            )
            .await;
        });
        Self {
            address,
            stop,
            task,
        }
    }

    async fn stop(self) {
        self.stop.notify_one();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("console stops once asked")
            .expect("console task");
    }
}

/// Sends `request` over a fresh connection and reads the reply to its end.
async fn exchange(address: SocketAddr, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(address).await.expect("connect");
    stream.write_all(request).await.expect("send");
    read_closed(&mut stream).await
}

/// Reads until the peer closes the connection. A close taken with data
/// still unread arrives as a reset on some platforms; it counts the same.
async fn read_closed(stream: &mut TcpStream) -> Vec<u8> {
    let mut reply = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => reply.extend_from_slice(&chunk[..read]),
        }
    }
    reply
}

fn request(path: &str, headers: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: local\r\nConnection: close\r\n{headers}\r\n").into_bytes()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_routes_see_the_peer_of_the_connection_they_arrive_on() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Only the proxy may call the API, and the proxy names its client.
    let state = Arc::new(crate::admin::api::AdminState {
        auth: Arc::new(
            crate::admin::auth::AdminAuth::new(TEST_TOKEN)
                .with_trusted_proxy(std::net::Ipv4Addr::LOCALHOST.into()),
        ),
        sources: test_sources(dir.path()).await,
    });
    let console = Console::start(state, crate::admin::api::Limits::DEFAULT).await;

    // The connection comes from the proxy's address: accepted, and the
    // client named by the header is the one the token is checked against.
    let proxied = format!(
        "x-forwarded-for: 198.51.100.7\r\nauthorization: {}\r\n",
        auth_header()
    );
    let reply = exchange(console.address, &request("/api/overview", &proxied)).await;
    let reply = String::from_utf8_lossy(&reply);
    assert!(
        reply.starts_with("HTTP/1.1 200"),
        "a request through the proxy is served: {reply}"
    );

    // A caller the listener did not recognise as the proxy would be
    // refused with 403 before the token is read.
    let wrong = "x-forwarded-for: 198.51.100.8\r\nauthorization: Bearer wrong\r\n".to_string();
    let reply = exchange(console.address, &request("/api/overview", &wrong)).await;
    let reply = String::from_utf8_lossy(&reply);
    assert!(
        reply.starts_with("HTTP/1.1 401"),
        "the proxy's client with a wrong token: {reply}"
    );

    // The proxy that forgot to name its client is refused outright.
    let reply = exchange(
        console.address,
        &request(
            "/api/overview",
            &format!("authorization: {}\r\n", auth_header()),
        ),
    )
    .await;
    let reply = String::from_utf8_lossy(&reply);
    assert!(
        reply.starts_with("HTTP/1.1 403"),
        "a proxied request without its client: {reply}"
    );

    console.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_request_head_is_closed_at_the_deadline() {
    let dir = tempfile::tempdir().expect("tempdir");
    let console = Console::start(test_state(dir.path()).await, TEST_LIMITS).await;

    let started = Instant::now();
    let mut stream = TcpStream::connect(console.address).await.expect("connect");
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: ")
        .await
        .expect("send part of a request head");
    let reply = read_closed(&mut stream).await;
    assert!(
        reply.is_empty(),
        "closed before any route saw it: {:?}",
        String::from_utf8_lossy(&reply)
    );
    assert!(
        started.elapsed() >= TEST_LIMITS.header_timeout,
        "held until the deadline, not closed on arrival ({:?})",
        started.elapsed()
    );

    console.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_over_the_cap_are_closed_without_being_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let console = Console::start(
        test_state(dir.path()).await,
        crate::admin::api::Limits {
            // The stalled connections below must outlast the test.
            header_timeout: Duration::from_secs(60),
            ..TEST_LIMITS
        },
    )
    .await;

    // Two connections stall inside their request head: both slots are
    // taken for as long as they stay open.
    let mut stalled = Vec::new();
    for _ in 0..TEST_LIMITS.max_connections {
        let mut stream = TcpStream::connect(console.address).await.expect("connect");
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: ")
            .await
            .expect("stall");
        stalled.push(stream);
    }
    tokio::task::yield_now().await;

    // A third one is closed at once instead of waiting for a slot.
    let over = tokio::time::timeout(
        Duration::from_secs(5),
        exchange(console.address, &request("/healthz", "")),
    )
    .await
    .expect("a connection over the cap is not left waiting");
    assert!(over.is_empty(), "closed without a reply: {over:?}");

    // The cap is released when a connection goes away.
    drop(stalled.pop());
    let served = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let reply = exchange(console.address, &request("/healthz", "")).await;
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

    console.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http2_connection_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let console = Console::start(test_state(dir.path()).await, TEST_LIMITS).await;

    // The HTTP/2 connection preface, exactly as a client sends it.
    let reply = exchange(console.address, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await;
    let reply = String::from_utf8_lossy(&reply);
    // The preface is either answered with an HTTP/1 error or met with a
    // close. An HTTP/2-capable listener would answer with a SETTINGS
    // frame, which is neither.
    assert!(
        reply.is_empty() || reply.starts_with("HTTP/1.1 4"),
        "no upgrade, no HTTP/2 frames: {}",
        reply.escape_debug()
    );

    console.stop().await;
}
