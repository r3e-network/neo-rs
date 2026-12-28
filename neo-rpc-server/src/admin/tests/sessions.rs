use super::*;
use crate::admin::{AdminAccessOptions, access::Access, auth::AdminAuth};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr};

const ORIGIN: &str = "http://localhost:49340";

#[test]
fn approval_binds_the_exact_effects_without_freezing_block_progress() {
    use crate::admin::SigningStage;
    let mut snapshot = json!({
        "hash":"tx","network_magic":99,"block_height":99,"block_hash":"tip-99",
        "committee_hash":"committee","verified_signers":["member"],
        "calls":[{"method":"setPrice", "current":"9007199254740993","arguments":["10"]}],
        "simulation":{"vmstate":"HALT","gasconsumed":"2"},
        "min_network_fee":"101","max_fees":"200"
    });
    let approval = SigningStage::approved(&snapshot);
    snapshot["block_height"] = json!(100);
    snapshot["block_hash"] = json!("tip-100");
    assert!(approval.require_unchanged(&snapshot).is_ok());
    for (path, value) in [
        ("/hash", json!("other")),
        ("/network_magic", json!(100)),
        ("/verified_signers/0", json!("another")),
        ("/committee_hash", json!("new")),
        ("/calls/0/current", json!("9007199254740992")),
        ("/calls/0/current", Value::Null),
        ("/simulation/gasconsumed", json!("3")),
        ("/min_network_fee", json!("102")),
        ("/max_fees", json!("201")),
    ] {
        let mut after = snapshot.clone();
        *after.pointer_mut(path).unwrap() = value;
        assert!(approval.require_unchanged(&after).is_err(), "{path}");
    }
}

#[test]
fn handover_approval_tolerates_only_a_derived_height_change() {
    use crate::admin::SigningStage;
    let mut snapshot = json!({
        "kind":"council", "block_height":100,
        "calls":[{"method":"designateAsRole","arguments":["8",["a","b"]],
            "active_keys":["a"],"scheduled_keys":["b"],"handover":{
                "baseline":"scheduled","baseline_nodes":1,"baseline_required":1,
                "proposed_nodes":2,"proposed_required":2,"retained":1,"minimum_new_signers":1,
                "earliest_height":102
            }}]
    });
    let approval = SigningStage::approved(&snapshot);
    snapshot["block_height"] = json!(101);
    snapshot["calls"][0]["handover"]["earliest_height"] = json!(103);
    approval.require_unchanged(&snapshot).unwrap();
    for (path, value) in [
        ("/calls/0/active_keys/0", json!("b")),
        ("/calls/0/scheduled_keys/0", json!("c")),
        ("/calls/0/handover/earliest_height", json!(104)),
        ("/calls/0/handover/proposed_required", json!(1)),
        ("/calls/0/handover/minimum_new_signers", json!(0)),
    ] {
        let mut changed = snapshot.clone();
        *changed.pointer_mut(path).unwrap() = value;
        assert!(approval.require_unchanged(&changed).is_err(), "{path}");
    }
}

#[tokio::test]
async fn approval_signs_only_the_preview_once_with_an_independent_factor() {
    exercise_approval(false).await;
}

#[tokio::test]
async fn council_approval_issues_one_browser_ticket_and_never_auto_submits() {
    exercise_approval(true).await;
}

async fn exercise_approval(council: bool) {
    use crate::admin::{
        SigningStage,
        access::{Command, Operation, Proof},
        state::unix_now,
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut auth = AdminAuth::new(TEST_TOKEN);
    auth.access = Access::open(AdminAccessOptions {
        manual_signing: true,
        policy_file: Some(tmp.path().join("operator.json")),
        ..Default::default()
    })
    .unwrap();
    let now = unix_now();
    let source = IpAddr::V4(Ipv4Addr::LOCALHOST);
    // Provision the operator in earlier time steps, then exercise the actual
    // HTTP session and approval handlers at the current wall clock.
    let session = auth.access.login(source, "", now - 120).unwrap();
    let operator = auth
        .access
        .authorize_session(
            Proof {
                cookie: session.cookie.as_str(),
                csrf: session.report["csrf"].as_str().unwrap(),
                code: "",
                source,
                now: now - 120,
                interactive: true,
            },
            Operation::Read,
        )
        .unwrap();
    let enrollment = auth
        .access
        .change(&operator, Command::Enroll, "", now - 120)
        .unwrap();
    let factor = totp_rs::Builder::new()
        .with_secret(
            totp_rs::Secret::try_from_base32(enrollment["secret"].as_str().unwrap()).unwrap(),
        )
        .build()
        .unwrap();
    let code = |t| factor.generate(t).to_string();
    auth.access
        .change(
            &operator,
            Command::Activate {
                code: code(now - 120).into(),
            },
            "",
            now - 120,
        )
        .unwrap();
    let mut policy = auth.access.report(&operator, true, now - 60).unwrap()["policy"].clone();
    policy["allow_signing"] = json!(true);
    policy["allow_model_analysis"] = json!(council);
    policy["otp_for_all_changes"] = json!(false);
    let set = serde_json::from_value(json!({"action":"set","policy":policy})).unwrap();
    auth.access
        .change(&operator, set, &code(now - 60), now - 60)
        .unwrap();

    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let mut sources = test_sources(tmp.path()).await;
    let deliveries = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let queries = Arc::new(parking_lot::Mutex::new(Vec::new()));
    if council {
        sources.snapshot = sources.snapshot.with_role(Some("council".into()));
        let consultations = queries.clone();
        sources.actions.mempool = Some(crate::admin::AdminMempool::new(
            crate::test_support::test_system(),
            Some(Arc::new(move |evidence| {
                consultations.lock().push(evidence);
                Ok(json!({"checks":["issuance","fees"]}))
            })),
        ));
        let submissions = deliveries.clone();
        sources.actions.council = Some(Arc::new(move |request| {
            submissions.lock().push(request);
            Ok(json!({"status":"unknown","request_id":42}))
        }));
    }
    sources.actions.transaction_signing = Some(Arc::new(move |stage, context, password| {
        recorded
            .lock()
            .push((stage, context.clone(), password.is_some()));
        if council && stage == SigningStage::Preview {
            return Ok(json!({
                "kind":"council","hash":"local-hash","network_magic":42,
                "source":"neo3scan","script":"never sent","proposal_title":"never sent",
                "block_height":0,"block_hash":"local-block","valid_until_block":99,
                "threshold":3,"signature_count":1,"members":["pk1","pk2","pk3","pk4"],
                "total_fees":"100","max_fees":"110","system_fee":"30","network_fee":"70","min_network_fee":"60",
                "simulation":{"vmstate":"HALT","gasconsumed":"27"},
                "calls":[{"contract":"local-contract","method":"setGasPerBlock","current":"500000000","arguments":["100000000"]}]
            }));
        }
        let mut result = json!({"transaction":context,"relayed":false});
        if council && matches!(stage, SigningStage::Approve { .. }) {
            result["submission_ticket"] = json!("test-ticket");
        }
        Ok(result)
    }));
    let app = routes(Arc::new(crate::admin::api::AdminState {
        auth: Arc::new(auth),
        sources,
    }));
    // Valid bearer token without OTP must return 401 (indistinguishable from bad token).
    let no_otp = browser("/api/session/login", "POST")
        .header("authorization", auth_header())
        .reply(&app)
        .await;
    assert_eq!(no_otp.status(), 401);
    let login = browser("/api/session/login", "POST")
        .header("authorization", auth_header())
        .header("x-neo-otp", code(now))
        .reply(&app)
        .await;
    assert_eq!(login.status(), 200);
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let report: Value = serde_json::from_slice(login.body()).unwrap();
    let post = |path: &str| {
        browser(path, "POST")
            .header("cookie", cookie)
            .header("x-neo-csrf", report["csrf"].as_str().unwrap())
    };
    let transfer = json!({"hash":"reviewed"});
    let proposal = json!({"kind":"council","source":"neo3scan","proposal":{"id":42}});
    let (original, other) = if council {
        (proposal, transfer)
    } else {
        (transfer, proposal)
    };
    assert_eq!(
        post("/api/signing/preview")
            .json(&other)
            .reply(&app)
            .await
            .status(),
        403
    );
    let preview = post("/api/signing/preview")
        .json(&original)
        .reply(&app)
        .await;
    assert_eq!(preview.status(), 200);
    let result: Value = serde_json::from_slice(preview.body()).unwrap();
    let approval = json!({"challenge":result["challenge"],"wallet_password":"test-only"});
    let advise = || post("/api/council/advise");
    let consult = json!({"review_id":result["review_id"]});
    if council {
        assert_ne!(result["review_id"], result["challenge"]);
        assert_eq!(advise().json(&approval).reply(&app).await.status(), 400);
        assert_eq!(
            advise()
                .json(&json!({"review_id":result["challenge"]}))
                .reply(&app)
                .await
                .status(),
            400
        );
        assert_eq!(
            advise()
                .json(&json!({"challenge":"other"}))
                .reply(&app)
                .await
                .status(),
            400
        );
        assert!(queries.lock().is_empty());
        let advice = advise().json(&consult).reply(&app).await;
        assert_eq!(advice.status(), 200);
        let advice: Value = serde_json::from_slice(advice.body()).unwrap();
        assert_eq!(advice["hash"], "local-hash");
        assert_eq!(advice["block_hash"], "local-block");
        assert_eq!(advice["network_magic"], 42);
        assert_eq!(advice["advisory_only"], true);
        assert_eq!(advice["advice"]["checks"], json!(["issuance", "fees"]));
        assert_eq!(
            *queries.lock(),
            vec![json!({"council":{
                "remaining_blocks":99, "members":4,"threshold":3,"verified":1,
                "near_fee_limit":true,"tight_network_fee":false,"tight_system_fee":true,
                "changes":[{"topic":"issuance","delta_band":-2,"targets":0}]
            }})]
        );
        assert_eq!(seen.lock().len(), 1);
        assert!(deliveries.lock().is_empty());
    } else {
        assert_eq!(advise().json(&consult).reply(&app).await.status(), 404);
    }
    let approve = || post("/api/signing/approve");
    assert_eq!(approve().json(&approval).reply(&app).await.status(), 403);
    assert_eq!(
        approve()
            .header("x-neo-otp", code(now))
            .json(&approval)
            .reply(&app)
            .await
            .status(),
        401
    );
    let mut replaced = approval.clone();
    replaced["transaction"] = json!({"hash":"other"});
    let with_code = || approve().header("x-neo-otp", code(now + 30));
    assert_eq!(with_code().json(&replaced).reply(&app).await.status(), 400);
    assert_eq!(seen.lock().len(), 1);
    let signed = with_code().json(&approval).reply(&app).await;
    assert_eq!(signed.status(), 200);
    assert!(!String::from_utf8_lossy(signed.body()).contains("test-only"));
    if council {
        assert!(deliveries.lock().is_empty());
        assert_eq!(advise().json(&consult).reply(&app).await.status(), 400);
        assert_eq!(queries.lock().len(), 1);
        let signed: Value = serde_json::from_slice(signed.body()).unwrap();
        assert_eq!(signed["submission_ticket"], "test-ticket");
        let send =
            |ticket: &str| post("/api/council").json(&json!({"action":"submit","ticket":ticket}));
        assert_eq!(send("other").reply(&app).await.status(), 400);
        assert_eq!(send("test-ticket").reply(&app).await.status(), 200);
        assert_eq!(send("test-ticket").reply(&app).await.status(), 400);
        assert_eq!(
            *deliveries.lock(),
            vec![json!({"action":"submit","ticket":"test-ticket"})]
        );
    }
    assert_eq!(with_code().json(&approval).reply(&app).await.status(), 400);
    assert_eq!(
        *seen.lock(),
        vec![
            (SigningStage::Preview, original.clone(), false),
            (
                SigningStage::approved(&result["transaction"]),
                original,
                true
            ),
        ]
    );
}

#[tokio::test]
async fn council_lookup_is_role_bound_and_requires_a_browser_session_and_csrf() {
    use crate::admin::api::AdminState;
    let tmp = tempfile::tempdir().unwrap();
    for role in ["full", "council"] {
        let mut sources = test_sources(tmp.path()).await;
        sources.snapshot = sources.snapshot.with_role(Some(role.into()));
        let observed = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let calls = observed.clone();
        sources.actions.council = Some(Arc::new(move |request| {
            calls.lock().push(request.clone());
            Ok(request)
        }));
        let app = routes(Arc::new(AdminState::new_for_testing(TEST_TOKEN, sources)));
        let (cookie, info) = sign_in(&app).await;
        let overview = browser("/api/overview", "GET")
            .header("cookie", &cookie)
            .reply(&app)
            .await;
        let overview: Value = serde_json::from_slice(overview.body()).unwrap();
        assert_eq!(overview["capabilities"]["council"], role == "council");
        let endpoint = || browser("/api/council", "POST");
        let list = json!({"action":"list","offset":0});
        let detail = json!({"action":"detail","id":42});
        let post = |body: &Value| {
            endpoint()
                .header("cookie", &cookie)
                .header("x-neo-csrf", info["csrf"].as_str().unwrap())
                .json(body)
        };
        if role == "full" {
            assert_eq!(post(&list).reply(&app).await.status(), 404);
            assert!(observed.lock().is_empty());
            continue;
        }
        assert_eq!(
            endpoint()
                .header("authorization", auth_header())
                .json(&list)
                .reply(&app)
                .await
                .status(),
            401
        );
        assert_eq!(
            endpoint()
                .header("cookie", &cookie)
                .json(&detail)
                .reply(&app)
                .await
                .status(),
            403
        );
        for body in [
            json!({"action":"submit","signature":"packet"}),
            json!({"action":"list","offset":0,"ticket":"other"}),
            json!({"action":"detail","id":-1}),
        ] {
            assert_eq!(post(&body).reply(&app).await.status(), 400);
        }
        let denied = json!({"action":"submit","ticket":"missing"});
        assert_eq!(post(&denied).reply(&app).await.status(), 403);
        for body in [&list, &detail] {
            let response = post(body).reply(&app).await;
            assert_eq!(response.status(), 200);
            assert_eq!(
                serde_json::from_slice::<Value>(response.body()).unwrap(),
                *body
            );
        }
        assert_eq!(*observed.lock(), vec![list, detail]);
    }
}

pub(super) fn browser(path: &str, method: &'static str) -> TestRequestBuilder {
    test_req()
        .method(method)
        .path(path)
        .extension("127.0.0.1:50000".parse().unwrap())
        .header("origin", ORIGIN)
        .header("host", "localhost:49340")
}

pub(super) async fn sign_in(router: &Router) -> (String, Value) {
    let response = browser("/api/session/login", "POST")
        .header("authorization", auth_header())
        .reply(router)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"].to_str().unwrap();
    assert!(
        cookie.contains("HttpOnly")
            && cookie.contains("SameSite=Strict")
            && !cookie.contains(TEST_TOKEN)
    );
    assert!(!String::from_utf8_lossy(response.body()).contains(TEST_TOKEN));
    (
        cookie.split(';').next().unwrap().to_owned(),
        serde_json::from_slice(response.body()).unwrap(),
    )
}

#[tokio::test]
async fn browser_cookie_is_source_bound_csrf_checked_and_revocable() {
    let temp = tempfile::tempdir().unwrap();
    let router = routes(test_state(temp.path()).await);
    let (cookie, info) = sign_in(&router).await;
    let get = || browser("/api/overview", "GET").header("cookie", &cookie);
    assert_eq!(get().reply(&router).await.status(), 200);
    assert_eq!(
        get()
            .extension("127.0.0.2:50001".parse().unwrap())
            .reply(&router)
            .await
            .status(),
        401
    );
    let post = || browser("/api/session/logout", "POST").header("cookie", &cookie);
    assert_eq!(post().reply(&router).await.status(), 403);
    assert_eq!(
        post()
            .header("x-neo-csrf", "wrong")
            .reply(&router)
            .await
            .status(),
        403
    );
    let forged = test_req()
        .method("POST")
        .path("/api/session/logout")
        .extension("127.0.0.1:50000".parse().unwrap())
        .header("host", "localhost:49340")
        .header("origin", "http://localhost:49341")
        .header("cookie", &cookie)
        .header("x-neo-csrf", info["csrf"].as_str().unwrap());
    assert_eq!(forged.reply(&router).await.status(), 403);
    let logout = post()
        .header("x-neo-csrf", info["csrf"].as_str().unwrap())
        .reply(&router)
        .await;
    assert_eq!(logout.status(), 200);
    assert!(
        logout.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    assert_eq!(get().reply(&router).await.status(), 401);
}

#[tokio::test]
async fn proxy_requires_the_configured_origin_and_applies_rules_to_the_client() {
    let temp = tempfile::tempdir().unwrap();
    let mut auth = AdminAuth::new(TEST_TOKEN).with_trusted_proxy(Ipv4Addr::LOCALHOST.into());
    auth.access = Access::open(AdminAccessOptions {
        public_origin: Some("https://console.example.org/".into()),
        ..Default::default()
    })
    .unwrap();
    let app = routes(Arc::new(crate::admin::api::AdminState {
        auth: Arc::new(auth),
        sources: test_sources(temp.path()).await,
    }));
    let login = |origin: &str| {
        test_req()
            .method("POST")
            .path("/api/session/login")
            .header("authorization", auth_header())
            .header("host", "localhost:49340")
            .header("origin", origin)
            .header("x-forwarded-for", "127.0.0.1, 192.0.2.44")
            .extension("127.0.0.1:50000".parse().unwrap())
    };
    assert_eq!(login(ORIGIN).reply(&app).await.status(), 403);
    assert_eq!(
        login("https://console.example.org")
            .extension("127.0.0.2:50000".parse().unwrap())
            .reply(&app)
            .await
            .status(),
        403
    );
    let response = login("https://console.example.org").reply(&app).await;
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Secure")
    );
    let report: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(report["source"], "192.0.2.44");
}

#[tokio::test]
async fn policy_update_requires_reauthentication_and_cannot_lock_out_the_operator() {
    let temp = tempfile::tempdir().unwrap();
    let app = routes(test_state(temp.path()).await);
    let (other, _) = sign_in(&app).await;
    let (cookie, info) = sign_in(&app).await;
    let access = || browser("/api/security/access", "GET").header("cookie", &cookie);
    let report: Value = serde_json::from_slice(access().reply(&app).await.body()).unwrap();
    assert_eq!(report["sessions"].as_array().unwrap().len(), 2);
    let mut policy = report["policy"].clone();
    let apply = || {
        browser("/api/security/access", "PUT")
            .header("cookie", &cookie)
            .header("x-neo-csrf", info["csrf"].as_str().unwrap())
    };
    let json_body = |p: &Value| json!({"action":"set","policy":p});
    assert_eq!(
        apply().json(&json_body(&policy)).reply(&app).await.status(),
        403
    );
    let update = |p: &Value| {
        apply()
            .header("x-neo-confirm", TEST_TOKEN)
            .json(&json_body(p))
    };
    for denied in ["127.0.0.0/8", "::ffff:127.0.0.1", "invalid", "10.2.1.3/16"] {
        policy["denied_ips"] = json!([denied]);
        assert_eq!(update(&policy).reply(&app).await.status(), 400);
    }
    policy["denied_ips"] = json!(["192.0.2.4"]);
    policy["allowed_ips"] = json!(["127.0.0.0/8", "192.0.2.0/24"]);
    assert_eq!(update(&policy).reply(&app).await.status(), 200);
    assert_eq!(access().reply(&app).await.status(), 200);
    assert_eq!(
        browser("/api/overview", "GET")
            .header("cookie", other)
            .reply(&app)
            .await
            .status(),
        401
    );
    let raw = |addr: &str| {
        test_req()
            .path("/api/overview")
            .header("authorization", auth_header())
            .header("x-forwarded-for", "127.0.0.1")
            .extension((addr.parse::<IpAddr>().unwrap(), 50000).into())
    };
    assert_eq!(raw("192.0.2.4").reply(&app).await.status(), 403);
    assert_eq!(raw("192.0.2.5").reply(&app).await.status(), 200);
    assert_eq!(raw("198.51.100.11").reply(&app).await.status(), 403);
}
