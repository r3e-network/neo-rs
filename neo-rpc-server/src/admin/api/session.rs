//! HTTP session and access-policy endpoints. Browser sessions and automation
//! share the same trusted-proxy, IP, rate and credential checks.

use super::*;
use crate::admin::access::{AccessError, AccessResult, Command, Grant, Operation, Proof};
use axum::http::header::{COOKIE, HOST, ORIGIN, SET_COOKIE};
use std::net::IpAddr;
use std::time::Instant;

const COOKIE_NAME: &str = "neo_admin_session";
const ACCESS: &str = "/api/security/access";
const SESSION: &str = "/api/session";
const LOGIN: &str = "/api/session/login";
const LOGOUT: &str = "/api/session/logout";

pub(super) fn failure(error: AccessError) -> Response {
    let status = match error {
        AccessError::Unauthorized | AccessError::SessionRequired => StatusCode::UNAUTHORIZED,
        AccessError::Forbidden | AccessError::Confirm | AccessError::Otp => StatusCode::FORBIDDEN,
        AccessError::Throttled(_) => StatusCode::TOO_MANY_REQUESTS,
        AccessError::Invalid(_) => StatusCode::BAD_REQUEST,
        AccessError::Storage => StatusCode::SERVICE_UNAVAILABLE,
    };
    let mut response = json_error(status, error.to_string());
    if let AccessError::Throttled(seconds) = error
        && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
    {
        response.headers_mut().insert("retry-after", value);
    }
    response
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    let mut cookies = headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .filter(|(name, _)| *name == COOKIE_NAME);
    let (_, value) = cookies.next()?;
    (cookies.next().is_none() && value.len() == 64).then_some(value)
}

fn cookie_response(auth: &AdminAuth, value: &str, ttl: u64, body: serde_json::Value) -> Response {
    let secure = if auth.access.options.public_origin.is_some() {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{COOKIE_NAME}={value}; Path=/api; Max-Age={ttl}; HttpOnly; SameSite=Strict{secure}"
    );
    let mut response = json_ok(body);
    let Ok(mut header) = HeaderValue::from_str(&cookie) else {
        return failure(AccessError::Storage);
    };
    header.set_sensitive(true);
    response.headers_mut().insert(SET_COOKIE, header);
    response
}

fn check_origin(
    auth: &AdminAuth,
    headers: &HeaderMap,
    source: Option<IpAddr>,
    required: bool,
) -> AccessResult<()> {
    if headers.get_all(ORIGIN).iter().count() > 1
        || header(headers, "sec-fetch-site") == "cross-site"
    {
        return Err(AccessError::Forbidden);
    }
    let origin = header(headers, "origin");
    if !required && !headers.contains_key(ORIGIN) {
        return Ok(());
    }
    if let Some(expected) = &auth.access.options.public_origin {
        return (origin == expected)
            .then_some(())
            .ok_or(AccessError::Forbidden);
    }
    if auth.behind_proxy() || headers.get_all(HOST).iter().count() != 1 {
        return Err(AccessError::Forbidden);
    }
    let host = header(headers, HOST.as_str());
    let literal_loopback = host
        .parse::<axum::http::uri::Authority>()
        .is_ok_and(|authority| {
            matches!(authority.host(), "localhost" | "127.0.0.1" | "[::1]") && !host.contains('@')
        });
    if !source.is_some_and(|ip| ip.is_loopback())
        || !literal_loopback
        || !(origin == format!("http://{host}") || origin == format!("https://{host}"))
    {
        return Err(AccessError::Forbidden);
    }
    Ok(())
}

fn verify(
    auth: &AdminAuth,
    token: &str,
    source: Option<IpAddr>,
    additional: impl FnOnce() -> bool,
) -> AccessResult<()> {
    let decision = auth.authorize_if(token, source, additional);
    auth.access.credential_result(
        source,
        matches!(decision, AuthDecision::Authorized),
        unix_now(),
    );
    match decision {
        AuthDecision::Authorized => Ok(()),
        AuthDecision::Rejected => Err(AccessError::Unauthorized),
        AuthDecision::Throttled(ms) => Err(AccessError::Throttled(ms.div_ceil(1000))),
    }
}

fn authenticate(
    auth: &AdminAuth,
    headers: &HeaderMap,
    source: Option<IpAddr>,
    method: &Method,
    path: &str,
) -> AccessResult<Grant> {
    let writing = matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    let browser_only = matches!(
        path,
        ACCESS | SESSION | LOGOUT | "/api/network/control" | "/api/council"
    ) || path.starts_with("/api/signing/")
        || path.starts_with("/api/council/");
    if headers.contains_key(AUTHORIZATION) {
        check_origin(auth, headers, source, false)?;
        if browser_only || !auth.access.allow_token() {
            return Err(AccessError::SessionRequired);
        }
        let token = header(headers, "authorization")
            .strip_prefix("Bearer ")
            .unwrap_or_default();
        verify(auth, token, source, || true)?;
        return Ok(Grant::bearer(source));
    }
    let cookie = session_cookie(headers).ok_or(AccessError::SessionRequired)?;
    check_origin(auth, headers, source, writing)?;
    let ip = source.ok_or(AccessError::Forbidden)?;
    let operation = if !writing {
        Operation::Read
    } else if path == ACCESS {
        let token = header(headers, "x-neo-confirm");
        Operation::ManageAccess(if token.is_empty() {
            Err(AccessError::Confirm)
        } else if auth.check(token) {
            Ok(())
        } else {
            Err(AccessError::Unauthorized)
        })
    } else if path == LOGOUT {
        Operation::Logout
    } else if matches!(
        path,
        "/api/config/preview"
            | "/api/mempool/simulate"
            | "/api/council"
            | "/api/council/inspect"
            | "/api/council/inspect-pending"
    ) {
        // Read-only previews and proposal lookups require CSRF. Council
        // submission checks the write policy after decoding the action.
        Operation::Preview
    } else if path.starts_with("/api/signing/") {
        Operation::Signing
    } else if path.starts_with("/api/wallet/")
        || path.starts_with("/api/signers/")
        || path.starts_with("/api/security/")
        || matches!(
            path,
            "/api/config"
                | "/api/network/control"
                | "/api/roles/configure"
                | "/api/telemetry/configure"
                | "/api/mempool/review"
        )
    {
        Operation::Sensitive
    } else {
        Operation::Change
    };
    let proof = Proof {
        source: ip,
        cookie,
        csrf: header(headers, "x-neo-csrf"),
        code: header(headers, "x-neo-otp"),
        now: unix_now(),
        interactive: header(headers, "x-neo-interactive") == "1",
    };
    let result = auth.access.authorize_session(proof, operation);
    if matches!(result, Err(AccessError::Unauthorized)) {
        auth.access.credential_result(source, false, unix_now());
    }
    result
}

pub(super) async fn require_auth(auth: Arc<AdminAuth>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let remote = req.extensions().get::<SocketAddr>().copied();
    let source = match super::client_source(&auth, req.headers(), remote) {
        Ok(s) => s.map(|ip| ip.to_canonical()),
        Err(response) => return *response,
    };
    if let Err(err) = auth.access.admit(source, unix_now(), Instant::now()) {
        return failure(err);
    }
    let mutating = matches!(
        *req.method(),
        Method::PUT | Method::POST | Method::PATCH | Method::DELETE
    );
    if path == LOGIN {
        req.extensions_mut().insert(LoginSource(source));
        let response = next.run(req).await;
        auth.access
            .record(source, LOGIN, response.status().as_u16());
        return response;
    }
    let approval = if mutating {
        let a = auth.clone();
        let method = req.method().clone();
        let name = path.clone();
        let headers = req.headers().clone();
        tokio::task::spawn_blocking(move || authenticate(&a, &headers, source, &method, &name))
            .await
            .unwrap_or(Err(AccessError::Storage))
    } else {
        authenticate(&auth, req.headers(), source, req.method(), &path)
    };
    let response = match approval {
        Ok(grant) => {
            req.extensions_mut().insert(grant);
            next.run(req).await
        }
        // The login page can restore an HttpOnly session without holding any
        // session identifier itself. A guest receives no node or access data.
        Err(AccessError::SessionRequired)
            if path == SESSION
                && req.method() == Method::GET
                && !req.headers().contains_key(AUTHORIZATION) =>
        {
            json_ok(serde_json::json!({"authenticated":false}))
        }
        Err(err) => failure(err),
    };
    if mutating {
        auth.access
            .record(source, &path, response.status().as_u16());
    }
    response
}

#[derive(Clone, Copy)]
struct LoginSource(Option<IpAddr>);

fn login(auth: &AdminAuth, headers: &HeaderMap, source: Option<IpAddr>) -> Response {
    if check_origin(auth, headers, source, true).is_err() {
        return failure(AccessError::Forbidden);
    }
    let Some(ip) = source else {
        return failure(AccessError::Forbidden);
    };
    let token = header(headers, "authorization")
        .strip_prefix("Bearer ")
        .unwrap_or_default();
    let mut result = Err(AccessError::Unauthorized);
    let auth_result = verify(auth, token, source, || {
        result = auth
            .access
            .login(ip, header(headers, "x-neo-otp"), unix_now());
        result.is_ok()
    });
    match (auth_result, result) {
        (Ok(()), Ok(login)) => {
            cookie_response(auth, login.cookie.as_str(), login.ttl_secs, login.report)
        }
        (Err(AccessError::Unauthorized), Err(AccessError::Otp)) => {
            failure(AccessError::Unauthorized)
        }
        (Err(AccessError::Unauthorized), Err(err)) => failure(err),
        (Err(err), _) => failure(err),
        _ => failure(AccessError::Unauthorized),
    }
}

pub(super) fn login_routes(auth: Arc<AdminAuth>) -> Router {
    use axum::Extension;
    let login_auth = auth.clone();
    let session = auth.clone();
    let logout = auth;
    Router::new()
        .route(
            LOGIN,
            routing::post(
                move |Extension(LoginSource(source)): Extension<LoginSource>,
                      headers: HeaderMap| async move {
                    tokio::task::spawn_blocking(move || login(&login_auth, &headers, source))
                        .await
                        .unwrap_or_else(|_| failure(AccessError::Storage))
                },
            ),
        )
        .route(
            SESSION,
            routing::get(move |Extension(grant): Extension<Grant>| async move {
                session
                    .access
                    .report(&grant, false, unix_now())
                    .map_or_else(failure, json_ok)
            }),
        )
        .route(
            LOGOUT,
            routing::post(move |Extension(grant): Extension<Grant>| async move {
                match logout.access.logout(&grant) {
                    Ok(()) => cookie_response(&logout, "", 0, json!({"ok":true})),
                    Err(err) => failure(err),
                }
            }),
        )
}

pub(super) fn routes(auth: Arc<AdminAuth>) -> Router {
    use axum::Extension;
    let access = auth.clone();
    login_routes(auth.clone()).route(
        ACCESS,
        routing::get(move |Extension(grant): Extension<Grant>| async move {
            access
                .access
                .report(&grant, true, unix_now())
                .map_or_else(failure, json_ok)
        })
        .put(
            move |Extension(grant): Extension<Grant>, req: Request| async move {
                let code = zeroize::Zeroizing::new(header(req.headers(), "x-neo-otp").to_owned());
                let body = match read_limited_body(req).await {
                    Ok(bytes) => bytes,
                    Err(response) => return *response,
                };
                let Ok(command) = serde_json::from_slice::<Command>(&body) else {
                    return failure(AccessError::Invalid("invalid access policy command"));
                };
                let result = tokio::task::spawn_blocking(move || {
                    let unban = match &command {
                        Command::Unban { source } => Some(*source),
                        _ => None,
                    };
                    let result = auth.access.change(&grant, command, &code, unix_now());
                    if result.is_ok()
                        && let Some(source) = unban
                    {
                        auth.clear_backoff(source);
                    }
                    if matches!(result, Err(AccessError::Unauthorized)) {
                        auth.access
                            .credential_result(grant.source, false, unix_now());
                    }
                    result
                })
                .await
                .unwrap_or(Err(AccessError::Storage));
                result.map_or_else(failure, json_ok)
            },
        ),
    )
}
