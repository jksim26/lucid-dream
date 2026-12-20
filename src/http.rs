//! Streamable HTTP transport: each POST to /mcp carries one message and gets a
//! plain JSON reply. The bearer token decides which agent is speaking.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;

use crate::store::Store;
use crate::tokens::Tokens;
use crate::{mcp, oauth};

/// The voice of a caller on this machine when no tokens have been issued.
pub const LOCAL: &str = "local";

pub struct App {
    pub store: Store,
    pub tokens: PathBuf,
    pub loopback: bool,
    /// A door: when set, this listener accepts that one token (agent, label)
    /// and nothing else. Put a tunnel in front of a door, never in front of
    /// the main listener.
    pub only: Option<(String, String)>,
    pub oauth: Option<oauth::Config>,
}

/// Serve several listeners from one process: the main one and a door per
/// cloud client, each with its own rules about which tokens it accepts.
pub fn serve_all(listeners: Vec<(SocketAddr, App)>) -> Result<(), String> {
    let mut routers = Vec::new();
    for (addr, app) in listeners {
        let tokens = Tokens::load(&app.tokens).map_err(|e| format!("cannot read tokens: {e}"))?;
        match &app.only {
            // A door may open before its agent has a token: it refuses
            // everyone until the agent pairs.
            Some((agent, label)) if !tokens.has(agent, label) => {
                eprintln!(
                    "lucid-dream: the door for {agent}/{label} has no token yet; connect that \
                     agent with `lucid-dream brief {agent}` or `lucid-dream pair {agent}`"
                );
            }
            None if !app.loopback && tokens.is_empty() => {
                return Err(format!(
                    "refusing to listen on {addr} with no tokens; run `lucid-dream token add <agent>` \
                     first, or bind to 127.0.0.1"
                ));
            }
            _ => {}
        }
        let scope = match &app.only {
            Some((agent, label)) => format!(" (door for {agent}/{label} only)"),
            None => String::new(),
        };
        eprintln!(
            "lucid-dream: serving {} at http://{addr}/mcp{scope}",
            app.store.root().display()
        );
        routers.push((addr, router(app)));
    }
    tokio::runtime::Runtime::new()
        .map_err(|e| e.to_string())?
        .block_on(async {
            let mut running = tokio::task::JoinSet::new();
            for (addr, router) in routers {
                // A server started by its own upgrade may arrive before the
                // old one has let go of the port: give it a little while.
                let mut tries = if std::env::var_os(crate::upgrade::RESTARTED_ENV).is_some() {
                    60
                } else {
                    1
                };
                let listener = loop {
                    tries -= 1;
                    match tokio::net::TcpListener::bind(addr).await {
                        Ok(listener) => break listener,
                        Err(_) if tries > 0 => {
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await
                        }
                        Err(e) => return Err(format!("cannot listen on {addr}: {e}")),
                    }
                };
                running.spawn(async move { axum::serve(listener, router).await });
            }
            // They run until the process is stopped; if one ends, stop them all.
            match running.join_next().await {
                Some(Ok(Err(e))) => Err(format!("http: {e}")),
                Some(Err(e)) => Err(format!("http: {e}")),
                _ => Ok(()),
            }
        })
}

fn router(app: App) -> Router {
    let mut router = Router::new()
        .route("/mcp", post(post_mcp).get(get_mcp))
        .route(
            "/mcp/{token}",
            post(post_mcp_with_path_token).get(get_mcp_with_path_token),
        )
        .route("/pair", post(post_pair))
        .route("/pair/{code}", get(get_pair))
        .route("/health", get(|| async { "ok" }));
    if app.oauth.is_some() {
        router = router
            .route(
                oauth::RESOURCE_PATH,
                post(post_oauth).get(get_oauth).delete(get_oauth),
            )
            .route(oauth::METADATA_PATH, get(oauth_metadata))
            .route("/.well-known/oauth-protected-resource", get(oauth_metadata));
    }
    router.with_state(Arc::new(app))
}

async fn oauth_metadata(State(app): State<Arc<App>>) -> Response {
    oauth::metadata_response(app.oauth.as_ref().expect("OAuth route"))
}

fn oauth_gate(app: &App, config: &oauth::Config) -> bool {
    let Some((agent, label)) = &app.only else {
        return false;
    };
    app.loopback
        && agent == "chatgpt"
        && Tokens::load(&app.tokens)
            .ok()
            .is_some_and(|tokens| config.gate_matches(tokens.fingerprint(agent, label)))
}

fn oauth_request(
    app: &App,
    headers: &HeaderMap,
    body: Option<&[u8]>,
    introspect: impl FnOnce(&oauth::Config, &str) -> Result<Value, oauth::Denial>,
) -> Response {
    let config = app.oauth.as_ref().expect("OAuth route");
    if !config.origin_allowed(headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !oauth_gate(app, config) {
        return config.denied(oauth::Denial::Invalid);
    }
    let Some(token) = oauth::bearer(headers) else {
        return config.denied(if headers.contains_key(header::AUTHORIZATION) {
            oauth::Denial::Invalid
        } else {
            oauth::Denial::Missing
        });
    };
    // Existing local bearer credentials are not OAuth access tokens.
    if token.starts_with("ld_") {
        return config.denied(oauth::Denial::Invalid);
    }
    let claims = match introspect(config, token) {
        Ok(claims) => claims,
        Err(reason) => return config.denied(reason),
    };
    if let Err(reason) = config.validate(&claims, crate::util::unix_now()) {
        return config.denied(reason);
    }
    // Recheck after network I/O; removal or replacement closes this door.
    if !oauth_gate(app, config) {
        return config.denied(oauth::Denial::Invalid);
    }
    let Some(body) = body else {
        // Stateless Streamable HTTP; webhook Events are independent of SSE.
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    };
    let Ok(msg) = serde_json::from_slice::<Value>(body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(mcp::error(Value::Null, -32700, "parse error")),
        )
            .into_response();
    };
    match mcp::handle_from(&app.store, "chatgpt", true, false, &msg) {
        Some(mut reply) => {
            if msg["method"] == "tools/list" {
                oauth::annotate_tools(&mut reply);
            }
            ([(header::CACHE_CONTROL, "no-store")], Json(reply)).into_response()
        }
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn post_oauth(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    tokio::task::block_in_place(|| {
        oauth_request(&app, &headers, Some(&body), oauth::Config::introspect)
    })
}

async fn get_oauth(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    tokio::task::block_in_place(|| oauth_request(&app, &headers, None, oauth::Config::introspect))
}

/// Pairing: a one-time code is exchanged for the token of the agent it was
/// made for. It is the one thing a caller without a token may do, so the
/// answer says nothing about why a code was refused.
fn pair(app: &App, headers: &HeaderMap, code: &str) -> Response {
    let no_store = [(header::CACHE_CONTROL, "no-store")];
    match crate::pair::redeem(app.store.root(), &app.tokens, app.only.as_ref(), code) {
        Ok(paired) => {
            let mut reply = serde_json::json!({
                "agent": paired.agent,
                "token": paired.token,
                "use": "Keep this token secret and store it where your secrets go. Send it on \
                        every request to the MCP endpoint as the header `Authorization: Bearer \
                        <token>`. This code cannot be used again.",
            });
            // Behind a tunnel the Host header is the public name, which gives
            // the caller its endpoint without anyone typing it.
            if let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) {
                let scheme = if app.only.is_some() { "https" } else { "http" };
                reply["mcp"] = Value::String(format!("{scheme}://{host}/mcp"));
                if app.only.is_some() {
                    // For a client that can only be given an address.
                    reply["mcp_with_token"] =
                        Value::String(format!("{scheme}://{host}/mcp/{}", paired.token));
                }
            }
            eprintln!("lucid-dream: paired {}/{}", paired.agent, paired.label);
            (no_store, Json(reply)).into_response()
        }
        Err(message) => (StatusCode::FORBIDDEN, no_store, message).into_response(),
    }
}

async fn post_pair(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let code = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v["code"].as_str().map(str::to_string))
        .unwrap_or_default();
    pair(&app, &headers, &code)
}

/// The same by GET, for an agent that can fetch a page but not post.
async fn get_pair(
    State(app): State<Arc<App>>,
    Path(code): Path<String>,
    headers: HeaderMap,
) -> Response {
    pair(&app, &headers, &code)
}

async fn post_mcp(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    // `events/subscribe` calls the subscriber's endpoint and may wait on it.
    tokio::task::block_in_place(|| respond(&app, &headers, None, &body))
}

/// For a client that cannot send a header: the token is the last part of the
/// URL. Doors only, so the main listener never takes a secret from a URL.
async fn post_mcp_with_path_token(
    State(app): State<Arc<App>>,
    Path(token): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if app.only.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    tokio::task::block_in_place(|| respond(&app, &headers, Some(&token), &body))
}

/// GET opens a stream that says "a message was sent" each time one is, so a
/// listener can fetch it at once instead of waiting for its next check. It
/// never says what was sent or to whom; the listener asks with `messages`.
/// Some clients only probe with GET and give up on a 405; they get the same
/// stream, and anyone without a token gets a 401.
async fn get_mcp(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    listen(&app, &headers, None)
}

async fn get_mcp_with_path_token(
    State(app): State<Arc<App>>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    if app.only.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    listen(&app, &headers, Some(&token))
}

fn listen(app: &App, headers: &HeaderMap, path_token: Option<&str>) -> Response {
    match identify(app, headers, path_token) {
        Caller::Nobody => unauthorized(),
        Caller::Local if !origin_allowed(headers) => {
            (StatusCode::FORBIDDEN, "origin not allowed").into_response()
        }
        _ => Sse::new(sent_events(app.store.sent_marker()))
            .keep_alive(KeepAlive::default())
            .into_response(),
    }
}

/// How often a stream looks at the marker file. A file rather than a signal
/// inside the process, because the sender may be on another door, which is
/// another process.
const WATCH_EVERY: Duration = Duration::from_millis(300);

fn sent_events(marker: PathBuf) -> impl futures_util::Stream<Item = Result<Event, Infallible>> {
    let read = |marker: &PathBuf| std::fs::read_to_string(marker).unwrap_or_default();
    let last = read(&marker);
    futures_util::stream::unfold((marker, last), move |(marker, last)| async move {
        loop {
            tokio::time::sleep(WATCH_EVERY).await;
            let now = read(&marker);
            if now != last {
                let event = Event::default().event("message").data("sent");
                return Some((Ok(event), (marker, now)));
            }
        }
    })
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        "missing or wrong bearer token",
    )
        .into_response()
}

fn respond(app: &App, headers: &HeaderMap, path_token: Option<&str>, body: &[u8]) -> Response {
    let who = match identify(app, headers, path_token) {
        Caller::Agent(who) => who,
        // Admitted without a token, so a web page in a local browser could be
        // the one calling. Only a local page may; this blocks DNS rebinding.
        Caller::Local if origin_allowed(headers) => LOCAL.to_string(),
        Caller::Local => return (StatusCode::FORBIDDEN, "origin not allowed").into_response(),
        Caller::Nobody => return unauthorized(),
    };
    let Ok(msg) = serde_json::from_slice::<Value>(body) else {
        let reply = mcp::error(Value::Null, -32700, "parse error");
        return (StatusCode::BAD_REQUEST, Json(reply)).into_response();
    };
    match mcp::handle_from(&app.store, &who, app.only.is_some(), app.loopback, &msg) {
        Some(reply) => Json(reply).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

#[derive(Debug, PartialEq)]
enum Caller {
    Agent(String),
    Local,
    Nobody,
}

/// Who is calling. The token file is re-read each time, so a token added or
/// revoked takes effect without a restart.
fn identify(app: &App, headers: &HeaderMap, path_token: Option<&str>) -> Caller {
    let Ok(tokens) = Tokens::load(&app.tokens) else {
        return Caller::Nobody;
    };
    // Some clients send "Bearer <token>", some send the bare token.
    let header_token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.strip_prefix("Bearer ").unwrap_or(v).trim());
    let given = header_token
        .or(path_token)
        .and_then(|token| tokens.identify(token));
    match (&app.only, given) {
        // A door never falls back to the tokenless local caller: a tunnel
        // makes the whole internet look like loopback.
        (Some((agent, label)), Some(found)) if found == (agent.as_str(), label.as_str()) => {
            Caller::Agent(agent.clone())
        }
        (Some(_), _) => Caller::Nobody,
        (None, Some((agent, _))) => Caller::Agent(agent.to_string()),
        (None, None) if tokens.is_empty() && app.loopback => Caller::Local,
        (None, None) => Caller::Nobody,
    }
}

fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .unwrap_or("");
    let host = match rest.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => rest.split([':', '/']).next().unwrap_or(""),
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::Temp;
    use crate::tokens::{self, DEFAULT_LABEL};

    fn with(name: header::HeaderName, value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(name, value.parse().unwrap());
        h
    }

    fn identify3(app: &App, headers: &HeaderMap) -> Caller {
        identify(app, headers, None)
    }

    fn bearer(token: &str) -> HeaderMap {
        with(header::AUTHORIZATION, &format!("Bearer {token}"))
    }

    fn app(t: &Temp, loopback: bool, only: Option<(&str, &str)>) -> App {
        App {
            store: t.store(),
            tokens: tokens::path(&t.0),
            loopback,
            only: only.map(|(a, l)| (a.to_string(), l.to_string())),
            oauth: None,
        }
    }

    #[test]
    fn without_tokens_only_loopback_is_let_in() {
        let t = Temp::new();
        assert_eq!(
            identify3(&app(&t, true, None), &HeaderMap::new()),
            Caller::Local
        );
        assert_eq!(
            identify3(&app(&t, false, None), &HeaderMap::new()),
            Caller::Nobody
        );
    }

    #[test]
    fn a_token_names_the_caller() {
        let t = Temp::new();
        let token = Tokens::add(&tokens::path(&t.0), "codex", DEFAULT_LABEL).unwrap();
        let a = app(&t, true, None);
        assert_eq!(
            identify3(&a, &bearer(&token)),
            Caller::Agent("codex".into())
        );
        assert_eq!(identify3(&a, &HeaderMap::new()), Caller::Nobody);
        assert_eq!(identify3(&a, &bearer("ld_nope")), Caller::Nobody);
        // The bare token, without "Bearer ", is accepted too.
        assert_eq!(
            identify3(&a, &with(header::AUTHORIZATION, &token)),
            Caller::Agent("codex".into())
        );
    }

    #[test]
    fn a_door_admits_one_token_and_nothing_else() {
        let t = Temp::new();
        let file = tokens::path(&t.0);
        let devices = Tokens::add(&file, "claude", DEFAULT_LABEL).unwrap();
        let phone = Tokens::add(&file, "claude", "phone").unwrap();
        let grok = Tokens::add(&file, "grok", DEFAULT_LABEL).unwrap();

        let door = app(&t, true, Some(("claude", "phone")));
        assert_eq!(
            identify3(&door, &bearer(&phone)),
            Caller::Agent("claude".into())
        );
        // A leaked device token is useless from the internet, and so is another door's.
        assert_eq!(identify3(&door, &bearer(&devices)), Caller::Nobody);
        assert_eq!(identify3(&door, &bearer(&grok)), Caller::Nobody);
        assert_eq!(identify3(&door, &HeaderMap::new()), Caller::Nobody);

        // Revoking the phone closes its door at once; the others keep working.
        Tokens::remove(&file, "claude", "phone").unwrap();
        assert_eq!(identify3(&door, &bearer(&phone)), Caller::Nobody);
        assert_eq!(
            identify3(&app(&t, true, None), &bearer(&devices)),
            Caller::Agent("claude".into())
        );
    }

    #[test]
    fn a_door_takes_its_token_from_the_url_when_there_is_no_header() {
        let t = Temp::new();
        let file = tokens::path(&t.0);
        let devices = Tokens::add(&file, "claude", DEFAULT_LABEL).unwrap();
        let phone = Tokens::add(&file, "claude", "phone").unwrap();
        let door = app(&t, true, Some(("claude", "phone")));
        let none = HeaderMap::new();
        assert_eq!(
            identify(&door, &none, Some(&phone)),
            Caller::Agent("claude".into())
        );
        assert_eq!(identify(&door, &none, Some(&devices)), Caller::Nobody);
        assert_eq!(identify(&door, &none, Some("ld_guess")), Caller::Nobody);
    }

    #[test]
    fn a_door_never_admits_a_tokenless_caller() {
        let t = Temp::new();
        let door = app(&t, true, Some(("claude", "phone")));
        assert_eq!(identify3(&door, &HeaderMap::new()), Caller::Nobody);
    }

    use serde_json::json;

    /// The real server on a free port, for as long as the test runs.
    fn serve(app: App) -> String {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                axum::serve(listener, router(app)).await.unwrap();
            });
        });
        format!("http://{}/mcp", rx.recv().unwrap())
    }

    /// POST one JSON-RPC message; (HTTP status, JSON body or Null).
    fn rpc(url: &str, token: Option<&str>, method: &str, params: Value) -> (u16, Value) {
        let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut req = ureq::post(url).set("Content-Type", "application/json");
        if let Some(token) = token {
            req = req.set("Authorization", &format!("Bearer {token}"));
        }
        match req.send_string(&msg.to_string()) {
            Ok(r) => (
                r.status(),
                serde_json::from_str(&r.into_string().unwrap_or_default()).unwrap_or(Value::Null),
            ),
            Err(ureq::Error::Status(code, r)) => (
                code,
                serde_json::from_str(&r.into_string().unwrap_or_default()).unwrap_or(Value::Null),
            ),
            Err(e) => panic!("{e}"),
        }
    }

    fn oauth_app(t: &Temp) -> App {
        oauth_app_with_token(t).0
    }

    fn oauth_app_with_token(t: &Temp) -> (App, String) {
        let mut a = app(t, true, Some(("chatgpt", "oauth")));
        let token = Tokens::add(&a.tokens, "chatgpt", "oauth").unwrap();
        let tokens = Tokens::load(&a.tokens).unwrap();
        a.oauth = Some(
            oauth::Config::load(
                tokens.fingerprint("chatgpt", "oauth").unwrap().into(),
                |name| {
                    Some(
                        match name {
                            "LUCID_OAUTH_RESOURCE" => "https://mcp.example.test/oauth/mcp",
                            "LUCID_OAUTH_ISSUER" => "https://issuer.example.test",
                            "LUCID_OAUTH_INTROSPECTION_URL" => {
                                "https://issuer.example.test/introspect"
                            }
                            "LUCID_OAUTH_SUBJECT" => "test-owner",
                            "LUCID_OAUTH_CLIENT_ID" => "test-client",
                            _ => "fixture-only",
                        }
                        .into(),
                    )
                },
            )
            .unwrap(),
        );
        (a, token)
    }

    fn claims() -> Value {
        json!({
            "active": true, "iss": "https://issuer.example.test",
            "sub": "test-owner", "client_id": "test-client",
            "aud": "https://mcp.example.test/oauth/mcp",
            "exp": crate::util::unix_now() + 600,
            "token_type": "Bearer", "scope": oauth::SCOPE,
        })
    }

    fn oauth_rpc(a: &App, method: &str, params: Value, claims: Value) -> (StatusCode, Value) {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let response = oauth_request(
            a,
            &bearer("test-access"),
            Some(msg.to_string().as_bytes()),
            |_, _| Ok(claims),
        );
        let status = response.status();
        let bytes = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(axum::body::to_bytes(response.into_body(), 1_000_000))
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[test]
    fn oauth_rejects_missing_invalid_wrong_scope_and_revocation() {
        let t = Temp::new();
        let a = oauth_app(&t);
        for method in [
            "initialize",
            "tools/list",
            "tools/call",
            "events/list",
            "events/subscribe",
            "events/unsubscribe",
        ] {
            let msg = json!({"jsonrpc": "2.0", "id": 1, "method": method});
            let bytes = msg.to_string();
            let response = oauth_request(&a, &HeaderMap::new(), Some(bytes.as_bytes()), |_, _| {
                panic!("no introspection without bearer")
            });
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(response.headers()[header::WWW_AUTHENTICATE]
                .to_str()
                .unwrap()
                .contains(oauth::METADATA_PATH));
            for (key, invalid) in [
                ("active", json!(false)),
                ("iss", json!("https://else.example.test")),
                ("sub", json!("another-user")),
                ("client_id", json!("another-client")),
                ("aud", json!("https://else.example.test/mcp")),
                (
                    "aud",
                    json!(["https://mcp.example.test/oauth/mcp", "other"]),
                ),
                ("exp", json!(crate::util::unix_now())),
                ("exp", Value::Null),
                ("nbf", json!(crate::util::unix_now() + 60)),
                ("token_type", json!("refresh_token")),
            ] {
                let mut c = claims();
                c[key] = invalid;
                assert_eq!(
                    oauth_rpc(&a, method, Value::Null, c).0,
                    StatusCode::UNAUTHORIZED,
                    "{method}: {key}"
                );
            }
            let mut c = claims();
            c["scope"] = json!("wrong");
            assert_eq!(
                oauth_rpc(&a, method, Value::Null, c).0,
                StatusCode::FORBIDDEN
            );
        }
        let unavailable = oauth_request(&a, &bearer("test-access"), None, |_, _| {
            Err(oauth::Denial::Unavailable)
        });
        assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
        let mut headers = bearer("test-access");
        headers.insert(header::ORIGIN, "https://evil.example.test".parse().unwrap());
        assert_eq!(
            oauth_request(&a, &headers, None, |_, _| panic!("bad origin")).status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            oauth_request(&a, &bearer("test-access"), None, |_, _| Ok(claims())).status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        Tokens::remove(&a.tokens, "chatgpt", "oauth").unwrap();
        assert_eq!(
            oauth_rpc(&a, "events/list", Value::Null, claims()).0,
            StatusCode::UNAUTHORIZED
        );
        Tokens::add(&a.tokens, "chatgpt", "oauth").unwrap();
        assert_eq!(
            oauth_rpc(&a, "events/list", Value::Null, claims()).0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn oauth_is_a_sealed_chatgpt_door_and_discovers_events() {
        use crate::events::tests::sub_params;
        let t = Temp::new();
        let a = oauth_app(&t);
        let (status, init) = oauth_rpc(
            &a,
            "initialize",
            json!({"protocolVersion":"2026-07-28"}),
            claims(),
        );
        assert_eq!(status, StatusCode::OK);
        assert_eq!(init["result"]["capabilities"]["events"], json!({}));
        assert_eq!(
            init["result"]["capabilities"]["extensions"][crate::events::EXTENSION],
            json!({})
        );
        let (_, tools) = oauth_rpc(&a, "tools/list", json!({}), claims());
        for tool in tools["result"]["tools"].as_array().unwrap() {
            assert_eq!(
                tool["_meta"]["securitySchemes"][0]["scopes"],
                json!([oauth::SCOPE])
            );
        }
        let (_, list) = oauth_rpc(&a, "events/list", json!({}), claims());
        assert_eq!(list["result"]["events"][0]["name"], "message.new");
        for method in ["events/subscribe", "events/unsubscribe"] {
            let mut params = sub_params("https://example.test/hook");
            params["arguments"] = json!({"agent": "claude"});
            let (_, reply) = oauth_rpc(&a, method, params, claims());
            assert_eq!(reply["error"]["code"], -32024);
            let (_, private) =
                oauth_rpc(&a, method, sub_params("http://127.0.0.1:9/hook"), claims());
            assert_eq!(private["error"]["code"], -32602);
        }
        let recorded = mcp::handle(
            &a.store,
            "claude",
            &json!({
                "jsonrpc":"2.0", "id":1, "method":"tools/call",
                "params":{"name":"log","arguments":{"record":"private fixture","session":"s1"}}
            }),
        )
        .unwrap();
        let path = recorded["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .strip_prefix("recorded: ")
            .unwrap();
        let (_, refused) = oauth_rpc(
            &a,
            "tools/call",
            json!({"name":"read","arguments":{"path":path}}),
            claims(),
        );
        assert_eq!(refused["result"]["isError"], true);
        assert!(refused["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("session records are not available"));
        assert!(crate::events::load(&t.0).unwrap().is_empty());

        let other = Temp::new();
        let mut wrong = oauth_app(&other); // wrong door must never be accepted
        wrong.only = Some(("claude".into(), "oauth".into()));
        assert_eq!(
            oauth_rpc(&wrong, "events/list", Value::Null, claims()).0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn oauth_metadata_and_legacy_bearer_are_separate_routes() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let t = Temp::new();
        let (a, direct) = oauth_app_with_token(&t);
        let relay = Tokens::add(&a.tokens, "chatgpt", "default").unwrap();
        let plain = router(app(&t, true, Some(("chatgpt", "default"))));
        let enabled = router(a);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let request = |router: &Router, path: &str, token: Option<&str>| {
            let mut req = Request::builder()
                .uri(path)
                .method("POST")
                .header("content-type", "application/json");
            if let Some(token) = token {
                req = req.header("authorization", format!("Bearer {token}"));
            }
            let body =
                Body::from(json!({"jsonrpc":"2.0","id":1,"method":"events/list"}).to_string());
            rt.block_on(router.clone().oneshot(req.body(body).unwrap()))
                .unwrap()
        };
        let metadata = rt
            .block_on(
                enabled.clone().oneshot(
                    Request::builder()
                        .uri(oauth::METADATA_PATH)
                        .body(Body::empty())
                        .unwrap(),
                ),
            )
            .unwrap();
        assert_eq!(metadata.status(), StatusCode::OK);
        let md: Value = serde_json::from_slice(
            &rt.block_on(axum::body::to_bytes(metadata.into_body(), 4096))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(md["resource"], "https://mcp.example.test/oauth/mcp");
        assert_eq!(
            md["authorization_servers"],
            json!(["https://issuer.example.test"])
        );
        assert_eq!(request(&plain, "/mcp", Some(&relay)).status(), 200);
        assert_eq!(request(&plain, "/mcp", Some("test-access")).status(), 401);
        assert_eq!(request(&enabled, "/mcp", Some(&direct)).status(), 200);
        assert_eq!(request(&enabled, "/mcp", Some(&relay)).status(), 401);
        assert_eq!(
            request(&enabled, oauth::RESOURCE_PATH, Some(&direct)).status(),
            401
        );
        let denied = request(&enabled, oauth::RESOURCE_PATH, None);
        assert_eq!(denied.status(), 401);
        assert!(denied.headers()[header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap()
            .contains(oauth::METADATA_PATH));
        assert_eq!(
            request(&plain, oauth::RESOURCE_PATH, Some(&relay)).status(),
            404
        );
    }

    #[test]
    fn oauth_message_calls_use_chatgpt_identity() {
        let t = Temp::new();
        let a = oauth_app(&t);
        Tokens::add(&a.tokens, "claude", "default").unwrap();
        let (_, sent) = oauth_rpc(
            &a,
            "tools/call",
            json!({"name":"send","arguments":{"to":"claude","text":"fixture message body"}}),
            claims(),
        );
        assert_eq!(sent["result"]["isError"], false);
        let body = sent["result"]["content"][0]["text"].as_str().unwrap();
        let path = body.strip_prefix("sent to claude: ").unwrap();
        let stored = a.store.read(path).unwrap();
        assert!(stored.contains("from: chatgpt"));
        let event =
            crate::events::payload("fixture-event", "claude", path, "chatgpt", "fixture-time");
        assert_eq!(event["name"], "message.new");
        assert_eq!(event["data"]["from"], "chatgpt");
        assert_eq!(event["data"]["agent"], "claude");
        assert!(!event.to_string().contains("fixture message body"));
        let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"send","arguments":{"to":"chatgpt","text":"reply for ChatGPT"}}});
        let reply = mcp::handle(&a.store, "claude", &msg).unwrap();
        assert_eq!(reply["result"]["isError"], false);
        let (_, inbox) = oauth_rpc(
            &a,
            "tools/call",
            json!({"name":"messages","arguments":{"peek":true}}),
            claims(),
        );
        assert!(inbox["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("reply for ChatGPT"));
        assert!(!inbox["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("fixture message body"));
    }

    const METHODS: [&str; 4] = [
        "initialize",
        "events/list",
        "events/subscribe",
        "events/unsubscribe",
    ];

    #[test]
    fn events_over_http_on_the_main_listener() {
        use crate::events::tests::{receiver, sub_params, wait};
        let t = Temp::new();
        let file = tokens::path(&t.0);
        let claude = Tokens::add(&file, "claude", DEFAULT_LABEL).unwrap();
        let grok = Tokens::add(&file, "grok", DEFAULT_LABEL).unwrap();
        let url = serve(app(&t, true, None));

        let asked = json!({ "protocolVersion": "2025-11-25" });
        let (status, init) = rpc(&url, Some(&claude), "initialize", asked);
        assert_eq!(status, 200);
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(init["result"]["capabilities"]["events"], json!({}));
        assert_eq!(init["result"]["capabilities"]["tools"], json!({}));
        let (_, tools) = rpc(&url, Some(&claude), "tools/list", Value::Null);
        assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 11);

        let (status, list) = rpc(&url, Some(&claude), "events/list", json!({}));
        assert_eq!(status, 200);
        assert_eq!(list["result"]["events"][0]["name"], "message.new");

        let (hook, rx) = receiver(200);
        let (status, sub) = rpc(&url, Some(&claude), "events/subscribe", sub_params(&hook));
        assert_eq!(status, 200, "{sub}");
        let id = sub["result"]["id"].as_str().unwrap().to_string();
        wait(&rx); // the handshake

        // grok sends claude a message: claude's endpoint hears of it, without the text.
        let send =
            json!({ "name": "send", "arguments": { "to": "claude", "text": "the zebra plan" } });
        let (_, sent) = rpc(&url, Some(&grok), "tools/call", send);
        assert_eq!(sent["result"]["isError"], false);
        let got = wait(&rx);
        assert_eq!(got.header("x-mcp-subscription-id"), id);
        assert!(!got.body.contains("zebra"));
        let body: Value = serde_json::from_str(&got.body).unwrap();
        assert_eq!(body["data"]["from"], "grok");

        // grok can neither subscribe to claude's messages nor remove claude's subscription.
        let mut theirs = sub_params(&hook);
        theirs["arguments"] = json!({ "agent": "claude" });
        let (_, refused) = rpc(&url, Some(&grok), "events/subscribe", theirs);
        assert_eq!(refused["error"]["code"], -32024);
        rpc(&url, Some(&grok), "events/unsubscribe", sub_params(&hook));
        assert_eq!(crate::events::load(&t.0).unwrap().len(), 1);
        let (status, gone) = rpc(&url, Some(&claude), "events/unsubscribe", sub_params(&hook));
        assert_eq!((status, gone["result"].clone()), (200, json!({})));
        assert!(crate::events::load(&t.0).unwrap().is_empty());

        // No token, or a wrong one: 401 for every method.
        for method in METHODS {
            assert_eq!(
                rpc(&url, None, method, sub_params(&hook)).0,
                401,
                "{method}"
            );
            let wrong = rpc(&url, Some("ld_wrong"), method, sub_params(&hook));
            assert_eq!(wrong.0, 401, "{method}");
        }
    }

    #[test]
    fn events_over_http_on_a_door() {
        use crate::events::tests::sub_params;
        let t = Temp::new();
        let file = tokens::path(&t.0);
        let chatgpt = Tokens::add(&file, "chatgpt", DEFAULT_LABEL).unwrap();
        let claude = Tokens::add(&file, "claude", DEFAULT_LABEL).unwrap();
        let url = serve(app(&t, true, Some(("chatgpt", DEFAULT_LABEL))));

        let asked = json!({ "protocolVersion": "2026-07-28" });
        let (status, init) = rpc(&url, Some(&chatgpt), "initialize", asked);
        assert_eq!(status, 200);
        assert_eq!(init["result"]["protocolVersion"], "2026-07-28");
        assert_eq!(init["result"]["capabilities"]["events"], json!({}));
        let (_, list) = rpc(&url, Some(&chatgpt), "events/list", json!({}));
        assert_eq!(list["result"]["events"][0]["name"], "message.new");
        // The token in the path works too, as for the other methods.
        let (status, _) = rpc(
            &format!("{url}/{chatgpt}"),
            None,
            "events/list",
            Value::Null,
        );
        assert_eq!(status, 200);

        // A door never lets a callback point inside or carry credentials.
        for inside in [
            "http://127.0.0.1:9/x",
            "https://127.0.0.1/x",
            "https://10.1.2.3/x",
            "https://169.254.169.254/x",
            "https://u:p@hooks.example.com/x",
        ] {
            let (status, reply) = rpc(&url, Some(&chatgpt), "events/subscribe", sub_params(inside));
            assert_eq!(status, 200);
            assert_eq!(reply["error"]["code"], -32602, "{inside}");
            let said = reply.to_string();
            assert!(!said.contains("127.0.0.1") && !said.contains("10.1.2.3"));
            assert!(!said.contains("u:p") && !said.contains("whsec_"));
        }
        assert!(crate::events::load(&t.0).unwrap().is_empty());

        // Another agent's token, or none, is refused at this door.
        for token in [None, Some(claude.as_str()), Some("ld_wrong")] {
            for method in METHODS {
                assert_eq!(rpc(&url, token, method, Value::Null).0, 401, "{method}");
            }
        }
    }

    #[test]
    fn only_local_origins_pass() {
        assert!(origin_allowed(&HeaderMap::new()));
        assert!(origin_allowed(&with(
            header::ORIGIN,
            "http://localhost:3000"
        )));
        assert!(origin_allowed(&with(header::ORIGIN, "http://[::1]:3000")));
        assert!(!origin_allowed(&with(
            header::ORIGIN,
            "https://evil.example"
        )));
        assert!(!origin_allowed(&with(
            header::ORIGIN,
            "http://localhost.evil.example"
        )));
    }
}
