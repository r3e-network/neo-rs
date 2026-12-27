//! A block can be committed between a child's health tick and the launcher's
//! next comparison. The two observations have independent one-second periods.

use super::{LocalReader, VerifiedTip};
use crate::ops::{explorer, health::serve_local_http};
use axum::{
    Json, Router,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::Notify};

fn hash(height: u32) -> String {
    format!("0x{height:064x}")
}

#[tokio::test]
async fn receipt_ahead_of_selected_tip_requires_new_checkpoint_in_same_generation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc = listener.local_addr().unwrap().port();
    let reader = LocalReader::new(42).unwrap();
    let requested = Arc::new(Notify::new());
    let received = requested.clone();
    let reads = Arc::new(AtomicUsize::new(0));
    let receipts = reads.clone();
    let app = Router::new()
        .route(
            "/",
            post(|Json(input): Json<Value>| async move {
                let result = match input["method"].as_str().unwrap() {
                    "getblock" => return Json(json!({"id":1,"error":{"code":-101}})),
                    "getversion" => json!({"protocol":{"network":42}}),
                    "getblockhash" => json!(hash(
                        serde_json::from_value(input["params"][0].clone()).unwrap()
                    )),
                    _ => panic!("unexpected method {input}"),
                };
                Json(json!({"id":1, "result":result}))
            }),
        )
        .route(
            "/api/v1/transactions/{id}/receipt",
            get(
                move |axum::extract::Path(id): axum::extract::Path<String>| {
                    let received = received.clone();
                    let first = receipts.fetch_add(1, Ordering::Relaxed) == 0;
                    async move {
                        if first {
                            received.notify_one();
                        }
                        // The second fixture contradicts its original inclusion.
                        let block = if !first && id == hash(101) {
                            hash(6)
                        } else {
                            hash(8)
                        };
                        Json(json!({"id":1,"result":{
                            "txid":id, "status":"confirmed", "blockindex":8,
                            "blockhash":block, "blocktime":null,
                            "current_height":10, "confirmations":3,
                            "vmstate":null, "execution_evidence":"unknown",
                            "transaction_available":false
                        }}))
                    }
                },
            ),
        );
    let server = tokio::spawn(serve_local_http(listener, app, std::future::pending()));
    let tip = |height, revision, hash| VerifiedTip {
        rpc,
        height,
        hash,
        revision,
        observed: Instant::now(),
    };
    let browser = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = browser.local_addr().unwrap();
    let routes = explorer::routes(explorer::Source::Devnet(reader.clone()));
    let explorer = tokio::spawn(serve_local_http(browser, routes, std::future::pending()));
    for (revision, checkpoint, tx, success) in [
        (2, hash(9), 100, false),  // process changed
        (1, hash(10), 100, false), // conflicting checkpoint
        (1, hash(9), 101, false),  // changed receipt
        (1, hash(9), 100, true),
    ] {
        for agent in [true, false] {
            reads.store(0, Ordering::Relaxed);
            reader.selected.send_replace(Some(tip(7, 1, hash(7))));
            let call = async {
                if agent {
                    return reader
                        .transaction_status(json!({"tx_hash":hash(tx)}))
                        .await
                        .inspect(|view| {
                            assert_eq!(view["status"], "confirmed");
                            assert_eq!(view["current_height"], 9);
                            assert_eq!(view["tip_hash"], hash(9));
                        })
                        .map_err(|error| assert_eq!(error["reason"], "unavailable"));
                }
                let response = reader
                    .client
                    .get(format!("http://{addr}/chain/lookup/{}", hash(tx)))
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                    .unwrap();
                let status = response.status();
                let body: Value = response.json().await.unwrap();
                if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
                    assert_eq!(body, json!({"error":"ledger unavailable"}));
                    return Err(());
                }
                assert_eq!(status, reqwest::StatusCode::OK);
                assert_eq!(body["kind"], "transaction");
                assert_eq!(body["height"], 9);
                Ok(body["data"].clone())
            };
            let advance = async {
                requested.notified().await;
                tokio::task::yield_now().await;
                reader
                    .selected
                    .send_replace(Some(tip(9, revision, checkpoint.clone())));
            };
            let (view, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(call, advance)
            })
            .await
            .expect("bounded member lookup");
            assert_eq!(
                view.is_ok(),
                success,
                "agent={agent}, tx={tx}, revision={revision}"
            );
            if let Ok(view) = view {
                assert_eq!(reads.load(Ordering::Relaxed), 2);
                assert_eq!(view["blockindex"], 8);
                assert_eq!(view["confirmations"], 2);
                assert!(view["vmstate"].is_null());
            }
        }
    }
    explorer.abort();
    server.abort();
}
