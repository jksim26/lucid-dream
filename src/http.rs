//! Streamable HTTP transport: each POST to /mcp carries one message and gets a
//! plain JSON reply. The bearer token decides which agent is speaking.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;

use crate::store::Store;
use crate::tokens::Tokens;
use crate::{mcp, oauth, view};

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
    /// A server on the internet with no private side (`--public`): one
    /// address for every agent, behind HTTPS. Any issued token is accepted,
    /// and its holder gets what it would get through a door.
    pub public: bool,
    /// Sign-in for direct ChatGPT, Muse and Gemini connections: `/oauth/mcp` and the
    /// OAuth endpoints, on one door only. `/mcp` keeps its bearer token.
    pub oauth: Option<oauth::Config>,
}

impl App {
    /// Whether callers here come from the internet, as through a door.
    fn outside(&self) -> bool {
        self.public || self.only.is_some()
    }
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
            // The same for a public server: it starts, so that the first token
            // can be made beside it, and admits nobody until then.
            None if app.public && tokens.is_empty() => {
                eprintln!(
                    "lucid-dream: no tokens yet, so nobody is admitted; make one with \
                     `lucid-dream token add <agent>`"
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
            None if app.public => " (public: put HTTPS in front of it)".to_string(),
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
    // The owner's browsing page, but not on a door: that is one agent's.
    if app.only.is_none() {
        router = router
            .route("/view", get(get_view).post(post_view))
            .route("/view/out", post(post_view_out))
            .route("/view/search", get(get_view_search))
            .route("/view/dir/{dir}", get(get_view_dir))
            .route("/view/page/{*path}", get(get_view_page));
    }
    if app.oauth.is_some() {
        router = router
            .route(
                oauth::RESOURCE_PATH,
                post(post_oauth_mcp).get(no_stream).delete(no_stream),
            )
            .route(oauth::RESOURCE_METADATA_PATH, get(resource_metadata))
            .route(
                &format!("{}{}", oauth::RESOURCE_METADATA_PATH, oauth::RESOURCE_PATH),
                get(resource_metadata),
            )
            .route(oauth::SERVER_METADATA_PATH, get(server_metadata))
            .route(oauth::REGISTER_PATH, post(post_register))
            .route(
                oauth::AUTHORIZE_PATH,
                get(get_authorize).post(post_authorize),
            )
            .route(oauth::TOKEN_PATH, post(post_token))
            .layer(axum::middleware::from_fn(log_request));
    }
    router.with_state(Arc::new(app))
}

/// What a handler adds to its request's log line: the agent and the step,
/// never a token, an argument or an answer.
#[derive(Clone)]
struct LogNote(String);

fn noted(mut response: Response, note: String) -> Response {
    response.extensions_mut().insert(LogNote(note));
    response
}

/// The client's own text made fit for the log: at most `max` characters, and
/// none that could pass for another field or line.
fn plain(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric() || "_-/.:".contains(*c))
        .take(max)
        .collect()
}

/// A method, tool or error name for the log.
fn log_word(word: &Value) -> String {
    plain(word.as_str().unwrap_or("?"), 40)
}

/// One line per request on the OAuth door, so a failed connect shows what the
/// client asked for, what it got and how long it took. Only the path is
/// logged, with any token in it hidden: the query holds sign-in codes and
/// state, and no header value but Origin is written.
async fn log_request(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let started = std::time::Instant::now();
    let method = request.method().clone();
    let path = loggable_path(request.uri().path());
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|o| o.to_str().ok())
        .map(|o| format!(" origin={}", plain(o, 80)))
        .unwrap_or_default();
    let response = next.run(request).await;
    let note = response
        .extensions()
        .get::<LogNote>()
        .map(|LogNote(note)| format!(" {note}"))
        .unwrap_or_default();
    eprintln!(
        "lucid-dream: {} {method} {path} -> {} {}ms{origin}{note}",
        crate::util::Utc::now().iso(),
        response.status().as_u16(),
        started.elapsed().as_millis()
    );
    response
}

/// A request path fit for the log: `/mcp/<token>` and `/pair/<code>` carry a
/// secret in the path, so they are written without it.
fn loggable_path(path: &str) -> String {
    for (prefix, shown) in [("/mcp/", "/mcp/[token]"), ("/pair/", "/pair/[code]")] {
        if path
            .strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty())
        {
            return shown.to_string();
        }
    }
    path.to_string()
}

fn oauth_config(app: &App) -> &oauth::Config {
    app.oauth.as_ref().expect("an OAuth route")
}

fn no_store_json(status: StatusCode, body: Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

async fn resource_metadata(State(app): State<Arc<App>>) -> Response {
    Json(oauth_config(&app).resource_metadata()).into_response()
}

async fn server_metadata(State(app): State<Arc<App>>) -> Response {
    Json(oauth_config(&app).server_metadata()).into_response()
}

async fn post_register(State(app): State<Arc<App>>, body: Bytes) -> Response {
    let root = app.store.root();
    match oauth::register(root, &body) {
        Ok(client) => no_store_json(StatusCode::CREATED, client),
        Err(error) => {
            let mut note = format!("step=register error={}", log_word(&error["error"]));
            if let Some(refused) = oauth::refused_redirect(root, &body) {
                note.push_str(&format!(" redirect={}", plain(&refused, 200)));
            }
            noted(no_store_json(StatusCode::BAD_REQUEST, error), note)
        }
    }
}

fn form(bytes: &[u8]) -> Vec<(String, String)> {
    url::form_urlencoded::parse(bytes).into_owned().collect()
}

/// A page of the browsing view. It has no script and loads nothing.
fn view_page(status: StatusCode, page: String) -> Response {
    let mut response = html(status, page);
    let policy = "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
                  base-uri 'none'; frame-ancestors 'none'";
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(policy),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response
}

/// Back to the browsing page, with a cookie set or cleared.
fn view_home(cookie: String) -> Response {
    let headers = [
        (header::LOCATION, "/view".to_string()),
        (header::SET_COOKIE, cookie),
        (header::CACHE_CONTROL, "no-store".to_string()),
    ];
    (StatusCode::SEE_OTHER, headers).into_response()
}

fn view_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(view::COOKIE)?.strip_prefix('='))
}

/// Answer with `make`'s page if the browser is signed in, else ask it to.
fn viewed(app: &App, headers: &HeaderMap, make: impl FnOnce() -> (StatusCode, String)) -> Response {
    let root = app.store.root();
    if !view_cookie(headers).is_some_and(|value| view::signed_in(root, value)) {
        return view_page(StatusCode::UNAUTHORIZED, view::login_page(false));
    }
    let (status, page) = tokio::task::block_in_place(make);
    view_page(status, page)
}

async fn get_view(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    viewed(&app, &headers, || (StatusCode::OK, view::home(&app.store)))
}

async fn post_view(State(app): State<Arc<App>>, body: Bytes) -> Response {
    let form = form(&body);
    let code = form.iter().find(|(k, _)| k == "code");
    match code.and_then(|(_, code)| view::sign_in(app.store.root(), code)) {
        Some(value) => {
            eprintln!("lucid-dream: a browser signed in to /view");
            view_home(view::cookie(&value, app.public))
        }
        None => view_page(StatusCode::FORBIDDEN, view::login_page(true)),
    }
}

async fn post_view_out(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if let Some(value) = view_cookie(&headers) {
        if let Err(e) = view::sign_out(app.store.root(), Some(value)) {
            eprintln!("lucid-dream: could not end a /view session: {e}");
        }
    }
    view_home(view::cookie("", app.public))
}

async fn get_view_search(
    State(app): State<Arc<App>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let query = form(query.unwrap_or_default().as_bytes());
    let get = |key: &str| query.iter().find(|(k, _)| k == key).map_or("", |(_, v)| v);
    viewed(&app, &headers, || {
        let deep = get("deep") == "1";
        let page = view::search(&app.store, get("q"), deep, app.outside());
        (StatusCode::OK, page)
    })
}

async fn get_view_dir(
    State(app): State<Arc<App>>,
    Path(dir): Path<String>,
    headers: HeaderMap,
) -> Response {
    viewed(&app, &headers, || {
        match view::folder(&app.store, &dir, app.outside()) {
            Some(page) => (StatusCode::OK, page),
            None => (
                StatusCode::NOT_FOUND,
                view::not_found("There is no such folder."),
            ),
        }
    })
}

async fn get_view_page(
    State(app): State<Arc<App>>,
    Path(path): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let query = form(query.unwrap_or_default().as_bytes());
    let from = query.iter().find(|(k, _)| k == "from");
    let from = from.and_then(|(_, v)| v.parse().ok()).unwrap_or(1);
    viewed(&app, &headers, || {
        match view::file(&app.store, &path, app.outside(), from) {
            Ok(page) => (StatusCode::OK, page),
            Err(e) => (StatusCode::NOT_FOUND, view::not_found(&e.to_string())),
        }
    })
}

fn html(status: StatusCode, page: String) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; \
                 form-action 'self' https://chatgpt.com https://agent.meta.ai; \
                 frame-ancestors 'none'",
            ),
        ],
        page,
    )
        .into_response()
}

/// The sign-in page for `agent`. A browser holds every redirect after the form
/// to `form-action`, and Google's relay sends it on to further addresses that
/// Google does not list, so Gemini's page allows any over HTTPS.
fn sign_in_page(params: &[(String, String)], agent: &str, problem: Option<&str>) -> Response {
    let mut page = html(StatusCode::OK, oauth::login_page(params, agent, problem));
    if agent == "gemini" {
        page.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            header::HeaderValue::from_static(
                "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' https:; \
                 frame-ancestors 'none'",
            ),
        );
    }
    page
}

fn redirect(to: String) -> Response {
    (
        StatusCode::FOUND,
        [
            (header::LOCATION, to),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
    )
        .into_response()
}

/// The sign-in page, or why there is none.
fn authorize(app: &App, params: &[(String, String)]) -> Result<oauth::Request, Box<Response>> {
    let config = oauth_config(app);
    oauth::check_request(config, app.store.root(), params).map_err(|refused| {
        Box::new(match refused {
            oauth::Refusal::There(error, request) => {
                redirect(oauth::back(config, &request, &[("error", &error)]))
            }
            oauth::Refusal::Here(why) => html(StatusCode::BAD_REQUEST, oauth::refusal_page(&why)),
        })
    })
}

async fn get_authorize(State(app): State<Arc<App>>, RawQuery(query): RawQuery) -> Response {
    let params = form(query.unwrap_or_default().as_bytes());
    // Checking a client may fetch its metadata document from chatgpt.com.
    tokio::task::block_in_place(|| match authorize(&app, &params) {
        Ok(request) => sign_in_page(&params, request.agent, None),
        Err(response) => *response,
    })
}

async fn post_authorize(State(app): State<Arc<App>>, body: Bytes) -> Response {
    let params = form(&body);
    tokio::task::block_in_place(|| {
        let request = match authorize(&app, &params) {
            Ok(request) => request,
            Err(response) => return *response,
        };
        let code = params
            .iter()
            .find(|(k, _)| k == "login_code")
            .map_or("", |(_, v)| v.as_str());
        let agent = request.agent;
        if !crate::pair::consume_login(app.store.root(), agent, code) {
            let problem = format!(
                "That code is wrong, used or expired. Make a new one with \
                 `lucid-dream pair {agent} --oauth`."
            );
            return sign_in_page(&params, agent, Some(&problem));
        }
        match oauth::grant_code(app.store.root(), &request) {
            Ok(code) => {
                eprintln!("lucid-dream: {agent} signed in with OAuth");
                redirect(oauth::back(
                    oauth_config(&app),
                    &request,
                    &[("code", &code)],
                ))
            }
            Err(_) => html(
                StatusCode::INTERNAL_SERVER_ERROR,
                oauth::refusal_page("lucid-dream could not save the sign-in; try again"),
            ),
        }
    })
}

fn oauth_token(app: &App, body: &[u8]) -> Response {
    let form = form(body);
    let step = match form.iter().find(|(k, _)| k == "grant_type") {
        Some((_, v)) if v == "refresh_token" => "refresh",
        Some((_, v)) if v == "authorization_code" => "sign-in",
        _ => "other",
    };
    match oauth::token(oauth_config(app), app.store.root(), &form) {
        Ok(tokens) => {
            let access = tokens["access_token"].as_str().unwrap_or("");
            let agent = oauth::authenticate(app.store.root(), access).unwrap_or("?".into());
            noted(
                no_store_json(StatusCode::OK, tokens),
                format!("agent={agent} step={step}"),
            )
        }
        Err(error) => {
            let why = log_word(&error["error"]);
            noted(
                no_store_json(StatusCode::BAD_REQUEST, error),
                format!("step={step} error={why}"),
            )
        }
    }
}

async fn post_token(State(app): State<Arc<App>>, body: Bytes) -> Response {
    oauth_token(&app, &body)
}

/// `/oauth/mcp` answers POSTs only; events go out as webhooks, not a stream.
async fn no_stream(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    match oauth_caller(&app, &headers) {
        Ok(_) => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        Err(refused) => *refused,
    }
}

/// The agent whose live OAuth access token the caller holds, else the refusal.
fn oauth_caller(app: &App, headers: &HeaderMap) -> Result<String, Box<Response>> {
    let config = oauth_config(app);
    if !config.origin_allowed(headers) {
        return Err(Box::new(
            (StatusCode::FORBIDDEN, "origin not allowed").into_response(),
        ));
    }
    match oauth::bearer(headers) {
        Some(token) => oauth::authenticate(app.store.root(), token).ok_or_else(|| {
            let note = "error=unknown-or-expired-token";
            Box::new(noted(config.denied(true), note.into()))
        }),
        None => Err(Box::new(noted(
            config.denied(headers.contains_key(header::AUTHORIZATION)),
            "error=no-token".into(),
        ))),
    }
}

fn oauth_mcp(app: &App, headers: &HeaderMap, body: &[u8]) -> Response {
    let agent = match oauth_caller(app, headers) {
        Ok(agent) => agent,
        Err(refused) => return *refused,
    };
    let Ok(msg) = serde_json::from_slice::<Value>(body) else {
        let reply = mcp::error(Value::Null, -32700, "parse error");
        return (StatusCode::BAD_REQUEST, Json(reply)).into_response();
    };
    let mut note = format!("agent={agent} rpc={}", log_word(&msg["method"]));
    if msg["method"] == "tools/call" {
        note.push_str(&format!(" tool={}", log_word(&msg["params"]["name"])));
    }
    // Sealed like a door: a door caller, never a local one.
    let response = match mcp::handle_from(&app.store, &agent, true, false, &msg) {
        Some(mut reply) => {
            if msg["method"] == "tools/list" {
                oauth::annotate_tools(&mut reply);
            }
            if reply["error"].is_object() || reply["result"]["isError"] == true {
                note.push_str(" failed");
            }
            no_store_json(StatusCode::OK, reply)
        }
        None => StatusCode::ACCEPTED.into_response(),
    };
    noted(response, note)
}

async fn post_oauth_mcp(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    // `events/subscribe` calls the subscriber's endpoint and may wait on it.
    tokio::task::block_in_place(|| oauth_mcp(&app, &headers, &body))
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
                let scheme = if app.outside() { "https" } else { "http" };
                reply["mcp"] = Value::String(format!("{scheme}://{host}/mcp"));
                if app.outside() {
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
/// URL. Doors and a public server only, so the main listener never takes a secret from a URL.
async fn post_mcp_with_path_token(
    State(app): State<Arc<App>>,
    Path(token): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !app.outside() {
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
    if !app.outside() {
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
    match mcp::handle_from(&app.store, &who, app.outside(), app.loopback, &msg) {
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
        (None, None) if tokens.is_empty() && app.loopback && !app.public => Caller::Local,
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
    use crate::trust;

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
            public: false,
        }
    }

    /// What a test client gets back from the router.
    struct Got {
        status: StatusCode,
        headers: HeaderMap,
        body: String,
    }

    fn call(
        router: &Router,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Got {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let response = rt
            .block_on(
                router
                    .clone()
                    .oneshot(req.body(axum::body::Body::from(body)).unwrap()),
            )
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = rt
            .block_on(axum::body::to_bytes(response.into_body(), 1_000_000))
            .unwrap();
        Got {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    fn rpc_body(method: &str, params: Value) -> String {
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
            .to_string()
    }

    #[test]
    fn a_public_server_takes_any_token_and_seals_like_a_door() {
        use serde_json::json;
        let t = Temp::new();
        let mut a = app(&t, false, None);
        a.public = true;
        // With no tokens nobody is let in, even from this machine.
        assert_eq!(identify3(&a, &HeaderMap::new()), Caller::Nobody);
        a.loopback = true;
        assert_eq!(identify3(&a, &HeaderMap::new()), Caller::Nobody);
        a.loopback = false;
        let claude = Tokens::add(&tokens::path(&t.0), "claude", DEFAULT_LABEL).unwrap();
        let grok = Tokens::add(&tokens::path(&t.0), "grok", DEFAULT_LABEL).unwrap();
        std::fs::create_dir_all(t.0.join("logs/2026-01-01")).unwrap();
        std::fs::write(t.0.join("logs/2026-01-01/a.record.md"), "All of it.\n").unwrap();
        let r = router(a);
        let read = |uri: &str, auth: &str| {
            let args =
                json!({"name": "read", "arguments": {"path": "logs/2026-01-01/a.record.md"}});
            let headers = [("authorization", auth)];
            let headers = if auth.is_empty() {
                &headers[..0]
            } else {
                &headers
            };
            call(&r, "POST", uri, headers, rpc_body("tools/call", args))
        };
        let sealed = read("/mcp", &format!("Bearer {claude}"));
        assert!(sealed.body.contains("session records are not available"));
        trust::add(&trust::path(&t.0), "claude").unwrap();
        assert!(read("/mcp", &format!("Bearer {claude}"))
            .body
            .contains("All of it."));
        // An app that can only be given an address has its token there.
        let by_path = read(&format!("/mcp/{grok}"), "");
        assert!(by_path.body.contains("session records are not available"));
        assert_eq!(read("/mcp/wrong", "").status, StatusCode::UNAUTHORIZED);
        assert_eq!(read("/mcp", "").status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn the_browsing_page_needs_a_code_and_is_not_on_a_door() {
        let t = Temp::new();
        let door = router(app(&t, true, Some(("grok", DEFAULT_LABEL))));
        assert_eq!(call(&door, "GET", "/view", &[], "".into()).status, 404);
        let mut a = app(&t, false, None);
        a.public = true;
        let r = router(a);
        for uri in [
            "/view",
            "/view/dir/wiki",
            "/view/page/notes/rust.md",
            "/view/search?q=rust",
        ] {
            let got = call(&r, "GET", uri, &[("cookie", "lucid_view=guess")], "".into());
            assert_eq!(got.status, StatusCode::UNAUTHORIZED, "{uri}");
            assert!(got.body.contains("lucid-dream view") && !got.body.contains("Default to"));
        }
        let wrong = call(&r, "POST", "/view", &[], "code=LD-NO".into());
        assert_eq!(wrong.status, StatusCode::FORBIDDEN);
        let new = |who: &str| crate::pair::create(&t.0, who, crate::pair::LOGIN_LABEL, 10).unwrap();
        // Another sign-in's code does not open it, nor does its code buy a token.
        let other = call(&r, "POST", "/view", &[], format!("code={}", new("chatgpt")));
        assert_eq!(other.status, StatusCode::FORBIDDEN);
        let code = new(view::WHO);
        let bought = call(&r, "GET", &format!("/pair/{code}"), &[], "".into());
        assert_eq!(bought.status, StatusCode::FORBIDDEN);
        let got = call(&r, "POST", "/view", &[], format!("code={code}"));
        assert_eq!(got.status, StatusCode::SEE_OTHER);
        let set = got.headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_string();
        assert!(set.contains("HttpOnly") && set.contains("Secure") && set.contains("SameSite=Lax"));
        let cookie = set.split(';').next().unwrap();
        let get = |uri: &str| call(&r, "GET", uri, &[("cookie", cookie)], "".into());
        let page = get("/view/page/notes/rust.md");
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains("Default to Rust."));
        let policy = page.headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(policy.starts_with("default-src 'none'") && !policy.contains("script"));
        assert!(get("/view/search?q=rust").body.contains("notes/rust.md"));
        assert_eq!(get("/view/page/.git/config").status, StatusCode::NOT_FOUND);
        assert_eq!(get("/view/page/%2e%2e/x").status, StatusCode::NOT_FOUND);
        assert_eq!(get("/view/dir/.lucid").status, StatusCode::NOT_FOUND);
        // The cookie is no token.
        let mcp = call(
            &r,
            "POST",
            "/mcp",
            &[("cookie", cookie)],
            rpc_body("ping", Value::Null),
        );
        assert_eq!(mcp.status, StatusCode::UNAUTHORIZED);
        call(&r, "POST", "/view/out", &[("cookie", cookie)], "".into());
        assert_eq!(get("/view").status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn the_request_log_never_shows_a_path_token() {
        assert_eq!(loggable_path("/mcp/ld_secret123"), "/mcp/[token]");
        assert_eq!(loggable_path("/pair/LD-AAAAA-BBBBB"), "/pair/[code]");
        assert_eq!(loggable_path("/pair"), "/pair");
        assert_eq!(loggable_path("/mcp"), "/mcp");
        assert_eq!(loggable_path("/mcp/"), "/mcp/");
        assert_eq!(loggable_path("/oauth/mcp"), "/oauth/mcp");
    }

    #[test]
    fn client_text_in_the_log_is_plain_and_short() {
        assert_eq!(plain("https://chatgpt.com", 80), "https://chatgpt.com");
        assert_eq!(plain("x agent=muse\n\"y\"", 80), "xagentmusey");
        assert_eq!(plain(&"a".repeat(500), 80).len(), 80);
    }

    #[test]
    fn the_oauth_log_names_the_agent_and_step_but_no_secret_or_content() {
        use crate::oauth::tests::{sign_in, sign_in_at, RESOURCE};
        use serde_json::json;
        let t = Temp::new();
        let mut a = app(&t, true, Some(("claude", "phone")));
        a.oauth = Some(oauth::Config::new(RESOURCE).unwrap());
        let note = |r: &Response| r.extensions().get::<LogNote>().unwrap().0.clone();
        for (agent, (client, tokens)) in [
            ("chatgpt", sign_in(&t.0)),
            ("muse", sign_in_at(&t.0, oauth::MUSE_CALLBACK)),
        ] {
            let refresh = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs([
                    ("grant_type", "refresh_token"),
                    ("refresh_token", tokens["refresh_token"].as_str().unwrap()),
                    ("client_id", client.as_str()),
                ])
                .finish();
            let first = oauth_token(&a, refresh.as_bytes());
            assert_eq!(note(&first), format!("agent={agent} step=refresh"));
            // The same refresh token again: spent.
            let again = oauth_token(&a, refresh.as_bytes());
            assert_eq!(note(&again), "step=refresh error=invalid_grant");
            // The access token it replaced is refused, and the log says why.
            let old = bearer(tokens["access_token"].as_str().unwrap());
            let refused = oauth_mcp(&a, &old, b"{}");
            assert_eq!(note(&refused), "error=unknown-or-expired-token");
        }
        assert_eq!(
            note(&oauth_mcp(&a, &HeaderMap::new(), b"{}")),
            "error=no-token"
        );
        let (_, tokens) = sign_in(&t.0);
        let auth = bearer(tokens["access_token"].as_str().unwrap());
        let ask = |method: &str, params: Value| {
            note(&oauth_mcp(&a, &auth, rpc_body(method, params).as_bytes()))
        };
        assert_eq!(ask("initialize", json!({})), "agent=chatgpt rpc=initialize");
        assert_eq!(
            ask(
                "tools/call",
                json!({"name": "remember", "arguments": {"text": "private"}})
            ),
            "agent=chatgpt rpc=tools/call tool=remember"
        );
        // A name cannot start a line of its own.
        assert_eq!(
            ask("tools/call", json!({"name": "no\nsuch tool"})),
            "agent=chatgpt rpc=tools/call tool=nosuchtool failed"
        );
    }

    #[test]
    fn muse_signs_in_through_the_same_door_and_speaks_as_muse() {
        use crate::oauth::tests::{authorize_params, RESOURCE, VERIFIER};
        use crate::oauth::MUSE_CALLBACK;
        use serde_json::json;
        let t = Temp::new();
        Tokens::add(&tokens::path(&t.0), "chatgpt", DEFAULT_LABEL).unwrap();
        Tokens::add(&tokens::path(&t.0), "claude", DEFAULT_LABEL).unwrap();
        let mut a = app(&t, true, Some(("chatgpt", DEFAULT_LABEL)));
        a.oauth = Some(oauth::Config::new(RESOURCE).unwrap());
        let r = router(a);
        let json_of = |g: &Got| serde_json::from_str::<Value>(&g.body).unwrap();
        let reg = call(
            &r,
            "POST",
            "/oauth/register",
            &[("content-type", "application/json")],
            json!({"redirect_uris": [MUSE_CALLBACK]}).to_string(),
        );
        assert_eq!(reg.status, StatusCode::CREATED);
        let client = json_of(&reg)["client_id"].as_str().unwrap().to_string();
        let mut params = authorize_params(&client);
        params[2].1 = MUSE_CALLBACK.into();
        let query: String = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(&params)
            .finish();
        let page = call(
            &r,
            "GET",
            &format!("/oauth/authorize?{query}"),
            &[],
            "".into(),
        );
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains("lucid-dream pair muse --oauth"));
        assert!(page.headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("https://agent.meta.ai"));
        let form_type = [("content-type", "application/x-www-form-urlencoded")];
        let post = |code: &str| {
            let mut fields = params.clone();
            fields.push(("login_code".into(), code.into()));
            let body: String = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&fields)
                .finish();
            call(&r, "POST", "/oauth/authorize", &form_type, body)
        };
        // ChatGPT's login code does not sign Muse in.
        let chatgpt = crate::pair::create(&t.0, "chatgpt", crate::pair::LOGIN_LABEL, 10).unwrap();
        assert_eq!(post(&chatgpt).status, StatusCode::OK);
        let code = crate::pair::create(&t.0, "muse", crate::pair::LOGIN_LABEL, 10).unwrap();
        let back = post(&code);
        assert_eq!(back.status, StatusCode::FOUND);
        let location = url::Url::parse(back.headers[header::LOCATION].to_str().unwrap()).unwrap();
        assert!(location.as_str().starts_with(MUSE_CALLBACK));
        let got: std::collections::HashMap<_, _> = location.query_pairs().into_owned().collect();
        let token_body: String = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("grant_type", "authorization_code"),
                ("code", got["code"].as_str()),
                ("code_verifier", VERIFIER),
                ("redirect_uri", MUSE_CALLBACK),
                ("client_id", client.as_str()),
            ])
            .finish();
        let issued = call(&r, "POST", "/oauth/token", &form_type, token_body);
        assert_eq!(issued.status, StatusCode::OK);
        let auth = format!(
            "Bearer {}",
            json_of(&issued)["access_token"].as_str().unwrap()
        );
        let headers = [
            ("authorization", auth.as_str()),
            ("content-type", "application/json"),
            ("origin", "https://agent.meta.ai"),
        ];
        let tool = |name: &str, args: Value| {
            json_of(&call(
                &r,
                "POST",
                "/oauth/mcp",
                &headers,
                rpc_body("tools/call", json!({"name": name, "arguments": args})),
            ))
        };
        let sent = tool("send", json!({"to": "claude", "text": "hello from muse"}));
        assert_eq!(sent["result"]["isError"], false, "{sent}");
        let who = tool("who", json!({}));
        assert!(who["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("muse"));
        let inbox = mcp::handle(
            &app(&t, true, None).store,
            "claude",
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"messages","arguments":{"peek":true}}}),
        )
        .unwrap();
        assert!(inbox.to_string().contains("from: muse"), "{inbox}");
        assert_eq!(tool("messages", json!({}))["result"]["isError"], false);
    }

    #[test]
    fn gemini_signs_in_with_its_own_code_and_speaks_as_gemini() {
        use crate::oauth::tests::{
            authorize_params, gemini_registration, GEMINI, REDIRECT, RESOURCE, VERIFIER,
        };
        use serde_json::json;
        let t = Temp::new();
        Tokens::add(&tokens::path(&t.0), "claude", DEFAULT_LABEL).unwrap();
        let mut a = app(&t, true, Some(("claude", DEFAULT_LABEL)));
        a.oauth = Some(oauth::Config::new(RESOURCE).unwrap());
        let r = router(a);
        let json_of = |g: &Got| serde_json::from_str::<Value>(&g.body).unwrap();
        let form_type = [("content-type", "application/x-www-form-urlencoded")];
        let encode = |fields: &[(String, String)]| {
            url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(fields)
                .finish()
        };
        let register = |body: Value| {
            let kind = [("content-type", "application/json")];
            call(&r, "POST", "/oauth/register", &kind, body.to_string())
        };
        assert_eq!(
            register(gemini_registration()).status,
            StatusCode::BAD_REQUEST
        );
        oauth::allow_gemini(&t.0, GEMINI).unwrap();
        let reg = register(gemini_registration());
        assert_eq!(reg.status, StatusCode::CREATED);
        let client = json_of(&reg)["client_id"].as_str().unwrap().to_string();

        let mut params = authorize_params(&client);
        params[2].1 = GEMINI.into();
        // Gemini's state is long, and comes back whole.
        params[5].1 = "s".repeat(4096);
        let path = format!("/oauth/authorize?{}", encode(&params));
        let page = call(&r, "GET", &path, &[], "".into());
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains("lucid-dream pair gemini --oauth"));
        let policy = |g: &Got| {
            let value = &g.headers[header::CONTENT_SECURITY_POLICY];
            value.to_str().unwrap().to_string()
        };
        assert!(policy(&page).contains("form-action 'self' https:;"));

        let post = |params: &[(String, String)], code: &str| {
            let mut fields = params.to_vec();
            fields.push(("login_code".into(), code.into()));
            call(&r, "POST", "/oauth/authorize", &form_type, encode(&fields))
        };
        let code_for =
            |agent: &str| crate::pair::create(&t.0, agent, crate::pair::LOGIN_LABEL, 10).unwrap();
        // No other agent's code signs Gemini in, nor Gemini's another agent.
        for other in ["chatgpt", "muse"] {
            assert_eq!(post(&params, &code_for(other)).status, StatusCode::OK);
        }
        let code = code_for("gemini");
        let chatgpt = json_of(&register(json!({"redirect_uris": [REDIRECT]})));
        let as_chatgpt = authorize_params(chatgpt["client_id"].as_str().unwrap());
        let wrong = post(&as_chatgpt, &code);
        assert_eq!(wrong.status, StatusCode::OK);
        assert!(!policy(&wrong).contains("https:;"));

        let back = post(&params, &code);
        assert_eq!(back.status, StatusCode::FOUND);
        let location = url::Url::parse(back.headers[header::LOCATION].to_str().unwrap()).unwrap();
        assert!(location.as_str().starts_with(&format!("{GEMINI}?")));
        let got: std::collections::HashMap<_, _> = location.query_pairs().into_owned().collect();
        assert_eq!(got["state"], params[5].1);
        let issued = call(
            &r,
            "POST",
            "/oauth/token",
            &form_type,
            encode(&crate::oauth::tests::pairs(&[
                ("grant_type", "authorization_code"),
                ("code", &got["code"]),
                ("code_verifier", VERIFIER),
                ("redirect_uri", GEMINI),
                ("client_id", &client),
            ])),
        );
        assert_eq!(issued.status, StatusCode::OK);
        let access = json_of(&issued)["access_token"]
            .as_str()
            .unwrap()
            .to_string();
        let auth = format!("Bearer {access}");
        let headers = [("authorization", auth.as_str())];
        let send = rpc_body(
            "tools/call",
            json!({"name": "send", "arguments": {"to": "claude", "text": "hello"}}),
        );
        let sent = call(&r, "POST", "/oauth/mcp", &headers, send.clone());
        assert_eq!(json_of(&sent)["result"]["isError"], false, "{}", sent.body);
        // The sign-in opens /oauth/mcp only, never the door's own /mcp.
        let door = call(&r, "POST", "/mcp", &headers, send);
        assert_eq!(door.status, StatusCode::UNAUTHORIZED);
        let inbox = mcp::handle(
            &app(&t, true, None).store,
            "claude",
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"messages","arguments":{"peek":true}}}),
        )
        .unwrap();
        assert!(inbox.to_string().contains("from: gemini"), "{inbox}");
    }

    #[test]
    fn a_refused_registration_is_logged_without_its_query() {
        use serde_json::json;
        let t = Temp::new();
        let a = Arc::new(app(&t, true, Some(("claude", "phone"))));
        let note = |body: Value| {
            let refused = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(post_register(State(a.clone()), body.to_string().into()));
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
            refused.extensions().get::<LogNote>().unwrap().0.clone()
        };
        assert_eq!(
            note(json!({"redirect_uris": ["https://u:pw@else.test/cb?code=secret#frag"]})),
            "step=register error=invalid_redirect_uri redirect=else.test/cb"
        );
        assert_eq!(
            note(json!({"client_name": "x"})),
            "step=register error=invalid_redirect_uri"
        );
    }

    #[test]
    fn upstream_tools_reach_chatgpt_but_not_muse_or_gemini_on_the_same_oauth_door() {
        use crate::oauth::tests::{sign_in, sign_in_at, RESOURCE};
        use crate::upstream::tests::{configure, serve, todo_list};
        use serde_json::json;
        let t = Temp::new();
        let (url, seen) = serve(Duration::ZERO, todo_list);
        configure(&t.0, &url);
        let mut a = app(&t, true, Some(("claude", "phone")));
        a.oauth = Some(oauth::Config::new(RESOURCE).unwrap());
        let r = router(a);
        let ask = |tokens: &Value, method: &str, params: Value| -> Value {
            let auth = format!("Bearer {}", tokens["access_token"].as_str().unwrap());
            let headers = [("authorization", auth.as_str())];
            let got = call(&r, "POST", "/oauth/mcp", &headers, rpc_body(method, params));
            serde_json::from_str(&got.body).unwrap()
        };
        let add = json!({"name": "add_item", "arguments": {"title": "milk"}});

        oauth::allow_gemini(&t.0, oauth::tests::GEMINI).unwrap();
        for callback in [oauth::MUSE_CALLBACK, oauth::tests::GEMINI] {
            let (_, other) = sign_in_at(&t.0, callback);
            let list = ask(&other, "tools/list", json!({}));
            assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 12);
            let refused = ask(&other, "tools/call", add.clone());
            assert_eq!(refused["error"]["message"], "unknown tool: add_item");
        }
        assert!(seen.lock().unwrap().is_empty());

        let (_, chatgpt) = sign_in(&t.0);
        let list = ask(&chatgpt, "tools/list", json!({}));
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 14);
        assert!(tools
            .iter()
            .all(|t| t["_meta"]["securitySchemes"][0]["type"] == "oauth2"));
        let done = ask(&chatgpt, "tools/call", add);
        assert_eq!(done["result"]["content"][0]["text"], "did add_item");
    }

    #[test]
    fn chatgpt_signs_in_with_oauth_beside_the_bearer_door() {
        use crate::oauth::tests::{authorize_params, challenge, REDIRECT, RESOURCE, VERIFIER};
        use serde_json::json;
        let t = Temp::new();
        let relay = Tokens::add(&tokens::path(&t.0), "chatgpt", DEFAULT_LABEL).unwrap();
        let mut a = app(&t, true, Some(("chatgpt", DEFAULT_LABEL)));
        a.oauth = Some(oauth::Config::new(RESOURCE).unwrap());
        let r = router(a);
        let json_of = |g: &Got| serde_json::from_str::<Value>(&g.body).unwrap();

        // Without a token, /oauth/mcp points at the metadata.
        let denied = call(
            &r,
            "POST",
            "/oauth/mcp",
            &[],
            rpc_body("initialize", json!({})),
        );
        assert_eq!(denied.status, StatusCode::UNAUTHORIZED);
        let challenge_header = denied.headers[header::WWW_AUTHENTICATE].to_str().unwrap();
        assert!(challenge_header.contains(
            "resource_metadata=\"https://pc.tailnet.ts.net:10000/.well-known/oauth-protected-resource\""
        ));
        let prm = json_of(&call(
            &r,
            "GET",
            "/.well-known/oauth-protected-resource",
            &[],
            "".into(),
        ));
        assert_eq!(prm["resource"], RESOURCE);
        let asm = json_of(&call(
            &r,
            "GET",
            "/.well-known/oauth-authorization-server",
            &[],
            "".into(),
        ));
        assert_eq!(asm["issuer"], prm["authorization_servers"][0]);

        // Register, open the sign-in page, give a wrong then a right code.
        let reg = call(
            &r,
            "POST",
            "/oauth/register",
            &[("content-type", "application/json")],
            json!({"redirect_uris": [REDIRECT], "token_endpoint_auth_method": "none"}).to_string(),
        );
        assert_eq!(reg.status, StatusCode::CREATED);
        let client = json_of(&reg)["client_id"].as_str().unwrap().to_string();
        let params = authorize_params(&client);
        let query: String = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(&params)
            .finish();
        let page = call(
            &r,
            "GET",
            &format!("/oauth/authorize?{query}"),
            &[],
            "".into(),
        );
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains("lucid-dream pair chatgpt --oauth"));
        assert!(page.headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'"));
        let form_type = [("content-type", "application/x-www-form-urlencoded")];
        let post = |code: &str| {
            let mut fields = params.clone();
            fields.push(("login_code".into(), code.into()));
            let body: String = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&fields)
                .finish();
            call(&r, "POST", "/oauth/authorize", &form_type, body)
        };
        let wrong = post("LD-AAAAA-AAAAA-AAAAA");
        assert_eq!(wrong.status, StatusCode::OK);
        assert!(wrong.body.contains("wrong, used or expired"));
        let code = crate::pair::create(&t.0, "chatgpt", crate::pair::LOGIN_LABEL, 10).unwrap();
        let back = post(&code);
        assert_eq!(back.status, StatusCode::FOUND);
        let location = url::Url::parse(back.headers[header::LOCATION].to_str().unwrap()).unwrap();
        assert!(location.as_str().starts_with(REDIRECT));
        let got: std::collections::HashMap<_, _> = location.query_pairs().into_owned().collect();
        assert_eq!(got["state"], "xyz");
        assert_eq!(got["iss"], "https://pc.tailnet.ts.net:10000");
        // The login code is spent.
        assert_eq!(post(&code).status, StatusCode::OK);

        // Exchange the code, then speak MCP as the sealed chatgpt agent.
        let token_body: String = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("grant_type", "authorization_code"),
                ("code", got["code"].as_str()),
                ("code_verifier", VERIFIER),
                ("redirect_uri", REDIRECT),
                ("client_id", client.as_str()),
                ("resource", RESOURCE),
            ])
            .finish();
        let issued = call(&r, "POST", "/oauth/token", &form_type, token_body);
        assert_eq!(issued.status, StatusCode::OK);
        assert_eq!(issued.headers[header::CACHE_CONTROL], "no-store");
        let access = json_of(&issued)["access_token"]
            .as_str()
            .unwrap()
            .to_string();
        let auth = format!("Bearer {access}");
        let with_auth = [
            ("authorization", auth.as_str()),
            ("content-type", "application/json"),
        ];
        let init = json_of(&call(
            &r,
            "POST",
            "/oauth/mcp",
            &with_auth,
            rpc_body("initialize", json!({"protocolVersion": "2025-03-26"})),
        ));
        assert_eq!(init["result"]["capabilities"]["events"], json!({}));
        let tools = json_of(&call(
            &r,
            "POST",
            "/oauth/mcp",
            &with_auth,
            rpc_body("tools/list", json!({})),
        ));
        for tool in tools["result"]["tools"].as_array().unwrap() {
            assert_eq!(tool["_meta"]["securitySchemes"][0]["type"], "oauth2");
        }
        let events = json_of(&call(
            &r,
            "POST",
            "/oauth/mcp",
            &with_auth,
            rpc_body("events/list", json!({})),
        ));
        assert_eq!(events["result"]["events"][0]["name"], "message.new");
        // It may not subscribe a private address, or for another agent.
        let mut sub = crate::events::tests::sub_params("http://127.0.0.1:9/hook");
        let private = json_of(&call(
            &r,
            "POST",
            "/oauth/mcp",
            &with_auth,
            rpc_body("events/subscribe", sub.clone()),
        ));
        assert_eq!(private["error"]["code"], -32602);
        sub = crate::events::tests::sub_params("https://example.test/hook");
        sub["arguments"] = json!({"agent": "claude"});
        let theirs = json_of(&call(
            &r,
            "POST",
            "/oauth/mcp",
            &with_auth,
            rpc_body("events/subscribe", sub),
        ));
        assert!(theirs["error"].is_object());
        // Sealed: session records stay out of reach, as on the door.
        let logged = mcp::handle(
            &app(&t, true, None).store,
            "claude",
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"log","arguments":{"record":"private","session":"s1"}}}),
        )
        .unwrap();
        let record = logged["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .strip_prefix("recorded: ")
            .unwrap()
            .to_string();
        let read = json_of(&call(
            &r,
            "POST",
            "/oauth/mcp",
            &with_auth,
            rpc_body(
                "tools/call",
                json!({"name": "read", "arguments": {"path": record}}),
            ),
        ));
        assert_eq!(read["result"]["isError"], true);
        // GET is not a stream here.
        assert_eq!(
            call(&r, "GET", "/oauth/mcp", &with_auth, "".into()).status,
            StatusCode::METHOD_NOT_ALLOWED
        );
        // A browser on another origin is refused.
        let evil = [
            ("authorization", auth.as_str()),
            ("origin", "https://evil.test"),
        ];
        assert_eq!(
            call(
                &r,
                "POST",
                "/oauth/mcp",
                &evil,
                rpc_body("tools/list", json!({}))
            )
            .status,
            StatusCode::FORBIDDEN
        );
        // ChatGPT's connector service calls from https://chatgpt.com: its
        // first, unsigned probe must get the sign-in challenge, not a 403,
        // or ChatGPT never finds the OAuth settings.
        let probe = call(
            &r,
            "POST",
            "/oauth/mcp",
            &[("origin", "https://chatgpt.com")],
            rpc_body("initialize", json!({})),
        );
        assert_eq!(probe.status, StatusCode::UNAUTHORIZED);
        assert!(probe.headers[header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap()
            .contains("resource_metadata="));
        let from_chatgpt = [
            ("authorization", auth.as_str()),
            ("origin", "https://chatgpt.com"),
        ];
        assert_eq!(
            call(
                &r,
                "POST",
                "/oauth/mcp",
                &from_chatgpt,
                rpc_body("tools/list", json!({}))
            )
            .status,
            StatusCode::OK
        );

        // The two credentials stay apart: the relay's token is not an OAuth
        // token, the OAuth token does not open /mcp, and /mcp still works.
        let relay_auth = format!("Bearer {relay}");
        let relay_h = [
            ("authorization", relay_auth.as_str()),
            ("content-type", "application/json"),
        ];
        assert_eq!(
            call(
                &r,
                "POST",
                "/oauth/mcp",
                &relay_h,
                rpc_body("tools/list", json!({}))
            )
            .status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(
                &r,
                "POST",
                "/mcp",
                &with_auth,
                rpc_body("tools/list", json!({}))
            )
            .status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(
                &r,
                "POST",
                "/mcp",
                &relay_h,
                rpc_body("tools/list", json!({}))
            )
            .status,
            StatusCode::OK
        );

        // Revoked: the OAuth token stops, the relay goes on.
        oauth::revoke(&t.0).unwrap();
        assert_eq!(
            call(
                &r,
                "POST",
                "/oauth/mcp",
                &with_auth,
                rpc_body("tools/list", json!({}))
            )
            .status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(
                &r,
                "POST",
                "/mcp",
                &relay_h,
                rpc_body("tools/list", json!({}))
            )
            .status,
            StatusCode::OK
        );
        let _ = challenge();
    }

    #[test]
    fn oauth_routes_exist_only_where_turned_on() {
        let t = Temp::new();
        let r = router(app(&t, true, Some(("chatgpt", DEFAULT_LABEL))));
        for path in ["/oauth/mcp", "/oauth/token", "/oauth/register"] {
            assert_eq!(
                call(&r, "POST", path, &[], "{}".into()).status,
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            call(
                &r,
                "GET",
                "/.well-known/oauth-authorization-server",
                &[],
                "".into()
            )
            .status,
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn another_door_can_share_its_address_with_chatgpt_sign_in() {
        use crate::oauth::tests::RESOURCE;
        let t = Temp::new();
        let phone = Tokens::add(&tokens::path(&t.0), "claude", "phone").unwrap();
        let mut a = app(&t, true, Some(("claude", "phone")));
        a.oauth = Some(oauth::Config::new(RESOURCE).unwrap());
        let r = router(a);
        // ChatGPT's probe finds the sign-in.
        let probe = call(
            &r,
            "POST",
            "/oauth/mcp",
            &[("origin", "https://chatgpt.com")],
            rpc_body("initialize", serde_json::json!({})),
        );
        assert_eq!(probe.status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            call(
                &r,
                "GET",
                "/.well-known/oauth-authorization-server",
                &[],
                "".into()
            )
            .status,
            StatusCode::OK
        );
        // The door's own token still opens /mcp, and is no OAuth token.
        let auth = format!("Bearer {phone}");
        let h = [
            ("authorization", auth.as_str()),
            ("content-type", "application/json"),
        ];
        assert_eq!(
            call(
                &r,
                "POST",
                "/mcp",
                &h,
                rpc_body("tools/list", serde_json::json!({}))
            )
            .status,
            StatusCode::OK
        );
        assert_eq!(
            call(
                &r,
                "POST",
                "/oauth/mcp",
                &h,
                rpc_body("tools/list", serde_json::json!({}))
            )
            .status,
            StatusCode::UNAUTHORIZED
        );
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
        assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 12);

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
