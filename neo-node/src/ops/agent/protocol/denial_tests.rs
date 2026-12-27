use super::*;
use axum::body::{Body, Bytes};
use neo_rpc_server::admin::api::AgentAccess;
use std::sync::atomic::{AtomicBool, Ordering};

struct NoTools(AgentAccess);

impl Tools for NoTools {
    fn access(&self) -> &AgentAccess {
        &self.0
    }

    fn catalog(&self, _: AgentScope) -> Result<Vec<Value>, &'static str> {
        panic!("rejected request tried to read the tool list")
    }

    async fn call(&self, _: AgentScope, _: &str, _: Value) -> Result<Value, Value> {
        panic!("rejected request tried to invoke a tool")
    }
}

async fn rejected(status: StatusCode, size: usize, expect: bool, delay_ms: u64) -> bool {
    let token = "r".repeat(32);
    let endpoint = Endpoint {
        server: Arc::new(NoTools(
            AgentAccess::new(Default::default(), &token, None, None).unwrap(),
        )),
        slots: Arc::new(tokio::sync::Semaphore::new(0)),
        host: "127.0.0.1:49342".to_owned(),
    };
    let mut req = axum::http::Request::post("/mcp")
        .header(header::HOST, endpoint.host.as_str())
        .header(header::CONTENT_LENGTH, size)
        .header(header::CONTENT_TYPE, "application/json");
    if status != StatusCode::UNAUTHORIZED {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if status == StatusCode::FORBIDDEN {
        req = req.header(header::ORIGIN, "http://localhost");
    }
    if expect {
        req = req.header(header::EXPECT, "100-continue");
    }

    // A client can send its headers and JSON in separate writes. Reading the
    // trailing frame before replying lets the transport close cleanly.
    let read = Arc::new(AtomicBool::new(false));
    let flag = read.clone();
    let body = Body::from_stream(futures::stream::once(async move {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        flag.store(true, Ordering::SeqCst);
        Ok::<_, std::io::Error>(Bytes::from(vec![b' '; size]))
    }));
    let start = tokio::time::Instant::now();
    let reply = endpoint.dispatch(req.body(body).unwrap()).await;
    assert_eq!(reply.status(), status);
    assert!(start.elapsed() < Duration::from_secs(1));
    if status == StatusCode::UNAUTHORIZED {
        assert_eq!(reply.headers()[header::WWW_AUTHENTICATE], "Bearer");
    } else if status == StatusCode::TOO_MANY_REQUESTS {
        assert_eq!(reply.headers()[header::RETRY_AFTER], "1");
    }
    read.load(Ordering::SeqCst)
}

#[tokio::test(start_paused = true)]
async fn denied_agent_posts_finish_short_split_bodies_before_replying() {
    for status in [
        StatusCode::FORBIDDEN,
        StatusCode::UNAUTHORIZED,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        assert!(rejected(status, 90, false, 15).await);
    }
    assert!(rejected(StatusCode::FORBIDDEN, MAX_REQUEST, false, 1).await);
}

#[tokio::test(start_paused = true)]
async fn denied_agent_posts_skip_continue_large_and_stalled_bodies() {
    let status = StatusCode::FORBIDDEN;
    assert!(!rejected(status, 0, false, 1).await);
    assert!(!rejected(status, 1, true, 1).await);
    assert!(!rejected(status, MAX_REQUEST + 1, false, 1).await);
    assert!(!rejected(status, 1, false, 5000).await);
}
