//! OAuth for direct ChatGPT, Meta Muse and Google Gemini connections, served
//! on one door.
//!
//! ChatGPT's "Add custom MCP server" and Muse's and Gemini's custom connectors
//! sign in with OAuth only, and a door
//! takes only its own bearer token. So for one owner, lucid-dream is its own
//! authorization server: the login page asks for a one-time code from
//! `lucid-dream pair chatgpt|muse|gemini --oauth`, which only someone at the machine
//! that holds the memory can make. ChatGPT registers by its Client ID Metadata
//! Document on chatgpt.com, any client by dynamic registration limited to
//! its own known callbacks; it proves the code with PKCE S256 and gets an
//! opaque access token and a refresh token that changes on every use. The
//! callback a sign-in returns to names the agent: a chatgpt.com callback signs
//! in `chatgpt`, Meta's agent.meta.ai callback signs in `muse`, and the one
//! Google callback the owner saved with `lucid-dream oauth allow` signs in
//! `gemini`. Every request
//! to `/oauth/mcp` then runs as that agent, sealed like a door.
//!
//! Only hashes of codes and tokens are kept, in `.lucid/oauth.json`, and
//! nothing about clients: a registered client's id carries its own
//! callbacks, so registering cannot crowd anyone out.
//! `lucid-dream oauth revoke` ends every grant at once.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::util::{sha256_hex, unix_now};

pub const RESOURCE_PATH: &str = "/oauth/mcp";
pub const RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource";
pub const SERVER_METADATA_PATH: &str = "/.well-known/oauth-authorization-server";
/// The origins ChatGPT's and Muse's connector services may call from.
pub const CLIENT_ORIGINS: [&str; 2] = ["https://chatgpt.com", "https://agent.meta.ai"];
pub const AUTHORIZE_PATH: &str = "/oauth/authorize";
pub const TOKEN_PATH: &str = "/oauth/token";
pub const REGISTER_PATH: &str = "/oauth/register";
pub const SCOPE: &str = "lucid-dream.chatgpt";
/// The agents that may sign in with OAuth.
pub const AGENTS: [&str; 3] = ["chatgpt", "muse", "gemini"];
/// A grant or code saved before Muse could sign in was ChatGPT's.
const FIRST_AGENT: &str = "chatgpt";
/// The one callback Muse's connector is sent back to.
pub const MUSE_CALLBACK: &str = "https://agent.meta.ai/api/hatch/oauth/callback";
/// Gemini comes back through Google's sign-in relay, at an address that ends
/// in an id for the owner's own connection. Google documents only the pattern
/// (<https://developers.google.com/connected-apps/mcp/oauth>), so the owner
/// saves the exact address, which the Gemini app shows as its redirect URI.
const GEMINI_RELAY: &str = "https://oauth-redirect.googleusercontent.com/r/";
/// Gemini registers its id at all of these at once, whichever it uses.
const GEMINI_RELAYS: [&str; 6] = [
    GEMINI_RELAY,
    "https://oauth-redirect.googleusercontent.com/a/",
    "https://oauth-redirect-sandbox.googleusercontent.com/r/",
    "https://oauth-redirect-sandbox.googleusercontent.com/a/",
    "https://oauth-redirect-test.googleusercontent.com/r/",
    "https://oauth-redirect-test.googleusercontent.com/a/",
];
/// Where the state file keeps the owner's exact Gemini callback.
const GEMINI_KEY: &str = "gemini_callback";

const CODE_SECS: i64 = 5 * 60;
const ACCESS_SECS: i64 = 60 * 60;
/// How long a replaced Gemini access token still works.
const OVERLAP_SECS: i64 = 60;
const REFRESH_SECS: i64 = 60 * 24 * 60 * 60;
const MAX_GRANTS: usize = 8;
/// The only host ChatGPT's client documents and callbacks live on.
const CHATGPT: &str = "chatgpt.com";

/// One read-modify-write of the state file at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The public address this door is reached at, which names both the
/// resource and the issuer.
pub struct Config {
    resource: url::Url,
    issuer: String,
}

/// A plain HTTPS URL: no credentials, query or fragment.
fn https(value: &str) -> Option<url::Url> {
    let parsed = url::Url::parse(value).ok()?;
    (parsed.scheme() == "https"
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none())
    .then_some(parsed)
}

impl Config {
    /// `resource` is the public HTTPS address of `/oauth/mcp` on this door,
    /// e.g. `https://my-pc.my-tailnet.ts.net:10000/oauth/mcp`.
    pub fn new(resource: &str) -> Result<Config, String> {
        let parsed = https(resource)
            .ok_or("the OAuth address must be a plain https:// URL ending in /oauth/mcp")?;
        if parsed.path() != RESOURCE_PATH {
            return Err("the OAuth address must end in /oauth/mcp".into());
        }
        Ok(Config {
            issuer: parsed.origin().ascii_serialization(),
            resource: parsed,
        })
    }

    pub fn resource(&self) -> &str {
        self.resource.as_str()
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    pub fn resource_metadata(&self) -> Value {
        json!({
            "resource": self.resource(),
            "authorization_servers": [self.issuer],
            "scopes_supported": [SCOPE],
            "bearer_methods_supported": ["header"],
        })
    }

    pub fn server_metadata(&self) -> Value {
        let at = |path: &str| format!("{}{path}", self.issuer);
        json!({
            "issuer": self.issuer,
            "authorization_endpoint": at(AUTHORIZE_PATH),
            "token_endpoint": at(TOKEN_PATH),
            "registration_endpoint": at(REGISTER_PATH),
            "scopes_supported": [SCOPE],
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "client_id_metadata_document_supported": true,
            "authorization_response_iss_parameter_supported": true,
        })
    }

    /// 401 pointing ChatGPT at the metadata, so it starts the sign-in.
    pub fn denied(&self, invalid: bool) -> Response {
        let mut challenge = format!(
            "Bearer resource_metadata=\"{}{RESOURCE_METADATA_PATH}\", scope=\"{SCOPE}\"",
            self.issuer
        );
        if invalid {
            challenge.push_str(", error=\"invalid_token\"");
        }
        (
            StatusCode::UNAUTHORIZED,
            [
                (header::WWW_AUTHENTICATE, challenge),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            "OAuth access token required",
        )
            .into_response()
    }

    /// A browser may call `/oauth/mcp` only from this door's own origin or
    /// from a client's connector service (ChatGPT sends `Origin:
    /// https://chatgpt.com`).
    /// The access token is still required either way.
    pub fn origin_allowed(&self, headers: &HeaderMap) -> bool {
        let mut origins = headers.get_all(header::ORIGIN).iter();
        match origins.next() {
            None => true,
            Some(origin) => {
                origins.next().is_none()
                    && matches!(origin.to_str(), Ok(o) if o == self.issuer || CLIENT_ORIGINS.contains(&o))
            }
        }
    }
}

/// The token from `Authorization: Bearer <token>`, if it is well formed.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("Bearer")
        && !token.is_empty()
        && token.len() <= 512
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)))
    .then_some(token)
}

/// Every tool needs the one scope.
pub fn annotate_tools(reply: &mut Value) {
    if let Some(tools) = reply["result"]["tools"].as_array_mut() {
        for tool in tools {
            tool["_meta"]["securitySchemes"] = json!([{"type": "oauth2", "scopes": [SCOPE]}]);
        }
    }
}

// ---------------------------------------------------------------- state --

fn state_path(root: &Path) -> PathBuf {
    root.join(".lucid").join("oauth.json")
}

fn load(root: &Path) -> Value {
    let mut state = fs::read_to_string(state_path(root))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    for key in ["codes", "grants"] {
        if !state[key].is_array() {
            state[key] = json!([]);
        }
    }
    state
}

fn save(root: &Path, state: &Value) -> Result<(), String> {
    let path = state_path(root);
    // Each writer its own temp file: the server and a command may overlap.
    let tmp = path.with_extension(format!("json.{}.tmp", random("")));
    let io = |e: std::io::Error| format!("{}: {e}", path.display());
    fs::create_dir_all(path.parent().expect("in .lucid")).map_err(io)?;
    let _ = fs::remove_file(&tmp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(&tmp).map_err(io)?;
    std::io::Write::write_all(&mut out, state.to_string().as_bytes()).map_err(io)?;
    drop(out);
    fs::rename(&tmp, &path).map_err(io)
}

/// Read, change and write the state, one caller at a time. Expired codes
/// and grants are dropped on the way.
fn with_state<T>(root: &Path, change: impl FnOnce(&mut Value) -> T) -> Result<T, String> {
    let _gate = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    // And one process at a time: `oauth revoke` runs beside the server, and a
    // refresh writing back what it read must never undo it.
    let lock_path = root.join(".lucid").join("oauth.lock");
    fs::create_dir_all(lock_path.parent().expect("in .lucid")).map_err(|e| e.to_string())?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    lock.lock()
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    let mut state = load(root);
    let now = unix_now();
    retain(&mut state["codes"], |v| {
        v["expires"].as_i64().is_some_and(|t| t > now)
    });
    retain(&mut state["grants"], |v| {
        v["refresh_expires"].as_i64().is_some_and(|t| t > now)
    });
    let out = change(&mut state);
    save(root, &state)?;
    Ok(out)
}

fn retain(list: &mut Value, keep: impl FnMut(&Value) -> bool) {
    if let Some(items) = list.as_array_mut() {
        items.retain(keep);
    }
}

/// Keep the newest `max` of a list, by the given time field.
fn cap(list: &mut Value, max: usize, by: &str) {
    if let Some(items) = list.as_array_mut() {
        items.sort_by_key(|v| std::cmp::Reverse(v[by].as_i64().unwrap_or(0)));
        items.truncate(max);
    }
}

pub fn random(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("a random source");
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}{hex}")
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

// -------------------------------------------------------------- clients --

/// The agent a callback signs in: `chatgpt` for one of the two callback paths
/// OpenAI documents on chatgpt.com, `muse` for Meta's one callback, `gemini`
/// for a custom connector's on Google's relay, and none for anywhere else.
/// This names the agent only; `allowed_redirect` says if it may be used.
pub fn agent_for_redirect(uri: &str) -> Option<&'static str> {
    if uri == MUSE_CALLBACK {
        return Some("muse");
    }
    if gemini_id(uri).is_some() {
        return Some("gemini");
    }
    chatgpt_redirect(uri).then_some("chatgpt")
}

/// A callback a client may be sent back to. Anyone's Gemini has a callback on
/// Google's relay, so only `saved`, the owner's `gemini_callback`, is allowed.
fn allowed_redirect(saved: Option<&str>, uri: &str) -> bool {
    match agent_for_redirect(uri) {
        Some("gemini") => saved == Some(uri),
        agent => agent.is_some(),
    }
}

/// The connection id in a Gemini custom connector's callback.
fn gemini_id(uri: &str) -> Option<&str> {
    let id = uri.strip_prefix(GEMINI_RELAY)?;
    let own = id.strip_prefix("user_bound_custom-mcp-")?;
    (!own.is_empty()
        && own
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(id)
}

/// The Gemini callback the owner saved, if any.
pub fn gemini_callback(root: &Path) -> Option<String> {
    load(root)[GEMINI_KEY].as_str().map(str::to_string)
}

/// `lucid-dream oauth allow <url>`: let Gemini sign in at exactly this
/// callback, in place of any saved before. True if a Gemini sign-in made at
/// the one it replaces lives on: a grant is not tied to its callback.
pub fn allow_gemini(root: &Path, uri: &str) -> Result<bool, String> {
    if gemini_id(uri).is_none() {
        return Err(format!(
            "not a Gemini redirect URI: it starts with {GEMINI_RELAY}user_bound_custom-mcp-"
        ));
    }
    let replaced = gemini_callback(root).is_some_and(|saved| saved != uri);
    with_state(root, |state| state[GEMINI_KEY] = json!(uri))?;
    Ok(replaced && signed_in(root).iter().any(|agent| agent == "gemini"))
}

/// Whether `redirects` is what Gemini registers for the saved callback: that
/// one, beside nothing but the same id at Google's other relay addresses.
fn gemini_batch(saved: Option<&str>, redirects: &[String]) -> Option<String> {
    let saved = saved?;
    let id = gemini_id(saved)?;
    (redirects.iter().any(|u| u == saved)
        && redirects.iter().all(|u| {
            GEMINI_RELAYS
                .iter()
                .any(|relay| u.strip_prefix(relay) == Some(id))
        }))
    .then(|| saved.to_string())
}

fn chatgpt_redirect(uri: &str) -> bool {
    let Some(parsed) = https(uri) else {
        return false;
    };
    let path = parsed.path();
    parsed.host_str() == Some(CHATGPT)
        && parsed.port().is_none()
        && parsed.as_str() == uri
        && (path == "/connector_platform_oauth_redirect"
            || path
                .strip_prefix("/connector/oauth/")
                .is_some_and(|id| !id.is_empty() && !id.contains('/')))
}

/// A Client ID Metadata Document address: `https://chatgpt.com/oauth/
/// [<id>/]client.json`.
fn metadata_document_id(client_id: &str) -> bool {
    let Some(parsed) = https(client_id) else {
        return false;
    };
    let path = parsed.path();
    parsed.host_str() == Some(CHATGPT)
        && parsed.port().is_none()
        && parsed.as_str() == client_id
        && path.strip_prefix("/oauth/").is_some_and(|rest| {
            rest == "client.json"
                || rest
                    .strip_suffix("/client.json")
                    .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        })
}

/// The redirects a fetched Client ID Metadata Document allows.
fn document_redirects(client_id: &str, doc: &Value) -> Result<Vec<String>, String> {
    if doc["client_id"].as_str() != Some(client_id) {
        return Err("the client metadata document names another client".into());
    }
    if let Some(methods) = doc["token_endpoint_auth_methods_supported"].as_array() {
        if !methods.iter().any(|m| m == "none") {
            return Err("the client cannot sign in without a secret".into());
        }
    }
    let redirects: Vec<String> = doc["redirect_uris"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|u| chatgpt_redirect(u))
        .map(str::to_string)
        .collect();
    if redirects.is_empty() {
        return Err("the client metadata document lists no chatgpt.com redirect".into());
    }
    Ok(redirects)
}

/// Fetched client documents, kept a few minutes: (client id, fetched at,
/// redirects).
type Fetched = (String, i64, Vec<String>);
static DOCUMENTS: Mutex<Vec<Fetched>> = Mutex::new(Vec::new());
/// When chatgpt.com was last asked: at most once every two seconds, so the
/// sign-in page cannot be used to flood it from this machine.
static LAST_FETCH: Mutex<i64> = Mutex::new(0);
const DOCUMENT_SECS: i64 = 5 * 60;

fn document_for(client_id: &str) -> Result<Vec<String>, String> {
    let now = unix_now();
    {
        let mut cache = DOCUMENTS.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(_, at, _)| now - at < DOCUMENT_SECS);
        if let Some((_, _, redirects)) = cache.iter().find(|(id, _, _)| id == client_id) {
            return Ok(redirects.clone());
        }
    }
    {
        let mut last = LAST_FETCH.lock().unwrap_or_else(|e| e.into_inner());
        if now - *last < 2 {
            return Err("too many sign-in attempts; wait a few seconds and try again".into());
        }
        *last = now;
    }
    let redirects = document_redirects(client_id, &fetch_document(client_id)?)?;
    let mut cache = DOCUMENTS.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|(id, _, _)| id != client_id);
    cache.truncate(7);
    cache.push((client_id.to_string(), now, redirects.clone()));
    Ok(redirects)
}

fn fetch_document(client_id: &str) -> Result<Value, String> {
    fn refused<E>(_: E) -> String {
        "cannot fetch the client metadata document".to_string()
    }
    let response = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .redirects(0)
        .build()
        .get(client_id)
        .set("Accept", "application/json")
        .call()
        .map_err(refused)?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(65_537)
        .read_to_end(&mut bytes)
        .map_err(refused)?;
    if bytes.len() > 65_536 {
        return Err("the client metadata document is too large".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "the client metadata document is not JSON".into())
}

/// A registered client's id: its callbacks, encoded. Nothing is stored, so
/// registrations cannot push ChatGPT's own client out; a made-up id gains
/// nothing, since only the clients' own callbacks are ever accepted.
fn registered_id(redirects: &[String]) -> String {
    format!("ldc_{}", URL_SAFE_NO_PAD.encode(redirects.join(" ")))
}

fn registered_redirects(root: &Path, client_id: &str) -> Option<Vec<String>> {
    let encoded = client_id.strip_prefix("ldc_")?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let redirects: Vec<String> = String::from_utf8(bytes)
        .ok()?
        .split(' ')
        .map(str::to_string)
        .collect();
    let saved = gemini_callback(root);
    redirects
        .iter()
        .all(|u| allowed_redirect(saved.as_deref(), u))
        .then_some(redirects)
}

/// Where `client_id` may be sent back to.
fn redirects_for(root: &Path, client_id: &str) -> Result<Vec<String>, String> {
    if metadata_document_id(client_id) {
        return document_for(client_id);
    }
    registered_redirects(root, client_id).ok_or_else(|| "unknown client".to_string())
}

/// RFC 6749 error body.
fn oauth_error(code: &str, description: &str) -> Value {
    json!({ "error": code, "error_description": description })
}

fn asked_redirects(asked: &Value) -> Vec<String> {
    asked["redirect_uris"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|u| u.as_str().unwrap_or("").to_string())
        .collect()
}

/// For the log: the host and path of a callback in `body` that may not
/// register here, never its query. A Gemini one comes first, since that is
/// the address `oauth allow` takes.
pub fn refused_redirect(root: &Path, body: &[u8]) -> Option<String> {
    let asked: Value = serde_json::from_slice(body).ok()?;
    let mut refused = asked_redirects(&asked);
    let saved = gemini_callback(root);
    refused.retain(|u| !allowed_redirect(saved.as_deref(), u));
    let first = refused.iter().find(|u| gemini_id(u).is_some());
    let parsed = url::Url::parse(first.or(refused.first())?).ok()?;
    Some(format!("{}{}", parsed.host_str()?, parsed.path()))
}

/// Dynamic client registration (RFC 7591), for the clients' own callbacks only.
pub fn register(root: &Path, body: &[u8]) -> Result<Value, Value> {
    let asked: Value = serde_json::from_slice(body)
        .map_err(|_| oauth_error("invalid_client_metadata", "the body is not JSON"))?;
    let asked_for = asked_redirects(&asked);
    // Gemini asks for six callbacks and a secret. It gets a client with the
    // one saved callback and no secret, as RFC 7591 lets a server answer;
    // PKCE is the proof, as for every client here.
    let saved = gemini_callback(root);
    let gemini = gemini_batch(saved.as_deref(), &asked_for);
    let is_gemini = gemini.is_some();
    let redirects = gemini.map_or(asked_for, |saved| vec![saved]);
    if redirects.is_empty()
        || !redirects
            .iter()
            .all(|u| allowed_redirect(saved.as_deref(), u))
    {
        return Err(oauth_error(
            "invalid_redirect_uri",
            "only ChatGPT's and Muse's own callbacks, and the saved Gemini one, may register here",
        ));
    }
    match asked["token_endpoint_auth_method"].as_str() {
        None | Some("none") => {}
        Some("client_secret_post") if is_gemini => {}
        Some(_) => {
            return Err(oauth_error(
                "invalid_client_metadata",
                "token_endpoint_auth_method must be none",
            ))
        }
    }
    Ok(json!({
        "client_id": registered_id(&redirects),
        "client_id_issued_at": unix_now(),
        "redirect_uris": redirects,
        "token_endpoint_auth_method": "none",
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "scope": SCOPE,
    }))
}

// ------------------------------------------------------------ authorize --

/// A checked authorization request.
#[derive(Debug, Clone)]
pub struct Request {
    pub client_id: String,
    pub redirect_uri: String,
    /// The agent this sign-in is for, named by its callback.
    pub agent: &'static str,
    pub challenge: String,
    pub state: Option<String>,
}

/// Why an authorization request was refused.
#[derive(Debug)]
pub enum Refusal {
    /// The client or its redirect cannot be trusted: say so on the page and
    /// send the browser nowhere.
    Here(String),
    /// Tell the client, at its own redirect.
    There(String, Box<Request>),
}

fn param<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let mut found = params.iter().filter(|(k, _)| k == name);
    let first = found.next().map(|(_, v)| v.as_str());
    // A repeated parameter is refused, as RFC 6749 asks.
    if found.next().is_some() {
        return Some("\u{0}");
    }
    first
}

/// Check an authorization request. `redirects` says where a client may be
/// sent back to; it is only asked once the request names a client.
pub fn check(
    config: &Config,
    params: &[(String, String)],
    redirects: impl FnOnce(&str) -> Result<Vec<String>, String>,
) -> Result<Request, Refusal> {
    let here = |m: &str| Err(Refusal::Here(m.to_string()));
    let Some(client_id) = param(params, "client_id").filter(|c| !c.is_empty()) else {
        return here("the request names no client");
    };
    let Some(redirect_uri) = param(params, "redirect_uri") else {
        return here("the request names no redirect");
    };
    match redirects(client_id) {
        Ok(allowed) if allowed.iter().any(|a| a == redirect_uri) => {}
        Ok(_) => return here("this redirect is not registered for the client"),
        Err(why) => return here(&why),
    }
    let request = Request {
        client_id: client_id.to_string(),
        redirect_uri: redirect_uri.to_string(),
        agent: agent_for_redirect(redirect_uri).expect("a checked redirect"),
        challenge: param(params, "code_challenge").unwrap_or("").to_string(),
        state: param(params, "state").map(str::to_string),
    };
    let there = |m: &str| Err(Refusal::There(m.to_string(), Box::new(request.clone())));
    if param(params, "response_type") != Some("code") {
        return there("unsupported_response_type");
    }
    let challenge_ok = (43..=128).contains(&request.challenge.len())
        && request
            .challenge
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if param(params, "code_challenge_method") != Some("S256") || !challenge_ok {
        return there("invalid_request");
    }
    if let Some(resource) = param(params, "resource") {
        if resource != config.resource() {
            return there("invalid_target");
        }
    }
    if let Some(scope) = param(params, "scope") {
        // Gemini may add these two standard scopes to the one it was offered.
        let extra = |s| request.agent == "gemini" && ["openid", "offline_access"].contains(&s);
        if !scope
            .split_ascii_whitespace()
            .all(|s| s == SCOPE || extra(s))
        {
            return there("invalid_scope");
        }
    }
    Ok(request)
}

/// Check a request for real, fetching a client's metadata document if needed.
pub fn check_request(
    config: &Config,
    root: &Path,
    params: &[(String, String)],
) -> Result<Request, Refusal> {
    check(config, params, |client| redirects_for(root, client))
}

/// Where to send the browser back to, with `iss` always set (RFC 9207).
pub fn back(config: &Config, request: &Request, fields: &[(&str, &str)]) -> String {
    let mut url = url::Url::parse(&request.redirect_uri).expect("checked redirect");
    {
        let mut query = url.query_pairs_mut();
        for (k, v) in fields {
            query.append_pair(k, v);
        }
        if let Some(state) = &request.state {
            query.append_pair("state", state);
        }
        query.append_pair("iss", config.issuer());
    }
    url.into()
}

/// The owner gave the right login code: make an authorization code.
pub fn grant_code(root: &Path, request: &Request) -> Result<String, String> {
    let code = random("ldk_");
    let hash = sha256_hex(code.as_bytes());
    with_state(root, |state| {
        state["codes"].as_array_mut().expect("a list").push(json!({
            "hash": hash,
            "client": request.client_id,
            "agent": request.agent,
            "redirect_uri": request.redirect_uri,
            "challenge": request.challenge,
            "expires": unix_now() + CODE_SECS,
        }));
        cap(&mut state["codes"], MAX_GRANTS, "expires");
    })?;
    Ok(code)
}

pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The login page for `agent`: the request travels in hidden fields, the
/// owner adds the one-time code.
pub fn login_page(params: &[(String, String)], agent: &str, problem: Option<&str>) -> String {
    let name = match agent {
        "muse" => "Muse",
        "gemini" => "Gemini",
        _ => "ChatGPT",
    };
    let hidden: String = params
        .iter()
        .filter(|(k, _)| k != "login_code")
        .map(|(k, v)| {
            format!(
                "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
                escape(k),
                escape(v)
            )
        })
        .collect();
    let problem = problem
        .map(|p| format!("<p class=\"problem\">{}</p>", escape(p)))
        .unwrap_or_default();
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>Connect {name} to lucid-dream</title><style>\
body{{font:16px/1.5 system-ui,sans-serif;max-width:32rem;margin:3rem auto;padding:0 1rem;color:#222}}\
input[type=text]{{font:inherit;width:100%;padding:.5rem;box-sizing:border-box;letter-spacing:.05em}}\
button{{font:inherit;margin-top:1rem;padding:.5rem 1.25rem}}code{{background:#f2f2f2;padding:0 .25rem}}\
.problem{{color:#a00}}</style></head><body>\
<h1>Connect {name} to lucid-dream</h1>\
<p>{name} asks to read and write your shared memory as the <code>{agent}</code> agent.</p>\
<p><strong>Only continue if you just pressed Connect in your own {name}.</strong> \
If someone sent you this link, close it.</p>\
<p>On the computer that holds your memory, run <code>lucid-dream pair {agent} --oauth</code> \
and paste the code it prints. A code works once.</p>{problem}\
<form method=\"post\" action=\"{AUTHORIZE_PATH}\">{hidden}\
<label for=\"login_code\">Login code</label>\
<input type=\"text\" id=\"login_code\" name=\"login_code\" autocomplete=\"off\" \
autocapitalize=\"characters\" spellcheck=\"false\" required placeholder=\"LD-XXXXX-XXXXX-XXXXX\">\
<button type=\"submit\">Connect</button></form></body></html>"
    )
}

/// A page that only explains, for a request that cannot be trusted.
pub fn refusal_page(why: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<title>lucid-dream sign-in refused</title></head><body style=\"font:16px system-ui;\
max-width:32rem;margin:3rem auto\"><h1>Sign-in refused</h1><p>{}</p></body></html>",
        escape(why)
    )
}

// ---------------------------------------------------------------- token --

fn pkce_matches(verifier: &str, challenge: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        && same(
            &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
            challenge,
        )
}

fn new_grant(client: &str, agent: &str) -> (Value, Value) {
    let access = random("ldo_");
    let refresh = random("ldr_");
    let now = unix_now();
    let stored = json!({
        "client": client,
        "agent": agent,
        "access": sha256_hex(access.as_bytes()),
        "access_expires": now + ACCESS_SECS,
        "refresh": sha256_hex(refresh.as_bytes()),
        "refresh_expires": now + REFRESH_SECS,
        "created": now,
    });
    let reply = json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": ACCESS_SECS,
        "refresh_token": refresh,
        "scope": SCOPE,
    });
    (stored, reply)
}

/// The token endpoint: an authorization code or a refresh token for tokens.
pub fn token(config: &Config, root: &Path, form: &[(String, String)]) -> Result<Value, Value> {
    let get = |name| param(form, name).unwrap_or("");
    let grant = |m: &str| oauth_error("invalid_grant", m);
    if let Some(resource) = param(form, "resource") {
        if resource != config.resource() {
            return Err(oauth_error("invalid_target", "unknown resource"));
        }
    }
    let client = get("client_id");
    match get("grant_type") {
        "authorization_code" => {
            let hash = sha256_hex(get("code").as_bytes());
            let verifier = get("code_verifier");
            let redirect = get("redirect_uri");
            with_state(root, |state| {
                let codes = state["codes"].as_array_mut().expect("a list");
                // Used up whatever happens next: a code is good once.
                let at = codes
                    .iter()
                    .position(|c| same(c["hash"].as_str().unwrap_or(""), &hash))
                    .ok_or_else(|| grant("the code is wrong, used or expired"))?;
                let code = codes.remove(at);
                if code["client"].as_str() != Some(client)
                    || code["redirect_uri"].as_str() != Some(redirect)
                {
                    return Err(grant("the code was issued to another client or redirect"));
                }
                if !pkce_matches(verifier, code["challenge"].as_str().unwrap_or("")) {
                    return Err(grant("the code verifier does not match"));
                }
                let agent = code["agent"].as_str().unwrap_or(FIRST_AGENT);
                let (stored, reply) = new_grant(client, agent);
                state["grants"].as_array_mut().expect("a list").push(stored);
                cap(&mut state["grants"], MAX_GRANTS, "created");
                Ok(reply)
            })
            .map_err(|_| oauth_error("server_error", "cannot save the grant"))?
        }
        "refresh_token" => {
            let hash = sha256_hex(get("refresh_token").as_bytes());
            with_state(root, |state| {
                let grants = state["grants"].as_array_mut().expect("a list");
                let at = grants
                    .iter()
                    .position(|g| same(g["refresh"].as_str().unwrap_or(""), &hash))
                    .ok_or_else(|| grant("the refresh token is wrong, used or expired"))?;
                if !client.is_empty() && grants[at]["client"].as_str() != Some(client) {
                    return Err(grant("the refresh token belongs to another client"));
                }
                // The old pair stops working the moment the new one exists.
                let owner = grants[at]["client"].as_str().unwrap_or("").to_string();
                let agent = grant_agent(&grants[at]).to_string();
                let (mut stored, mut reply) = new_grant(&owner, &agent);
                // Google asks that Gemini's refresh token never change, only
                // last longer: it goes on sending the first one. Two refreshes
                // may then overlap, so the access token before this one works
                // a little longer, whichever answer Gemini keeps.
                if agent == "gemini" {
                    let old = &grants[at];
                    let ends = old["access_expires"].as_i64().unwrap_or(0);
                    stored["last_access"] = old["access"].clone();
                    stored["last_access_expires"] = json!(ends.min(unix_now() + OVERLAP_SECS));
                    stored["refresh"] = json!(hash);
                    reply["refresh_token"] = json!(get("refresh_token"));
                }
                grants[at] = stored;
                Ok(reply)
            })
            .map_err(|_| oauth_error("server_error", "cannot save the grant"))?
        }
        _ => Err(oauth_error(
            "unsupported_grant_type",
            "use authorization_code or refresh_token",
        )),
    }
}

fn grant_agent(grant: &Value) -> &str {
    grant["agent"].as_str().unwrap_or(FIRST_AGENT)
}

/// The agent a live access token speaks as, if `access` is one.
pub fn authenticate(root: &Path, access: &str) -> Option<String> {
    let hash = sha256_hex(access.as_bytes());
    let now = unix_now();
    load(root)["grants"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|g| {
            [
                ("access", "access_expires"),
                ("last_access", "last_access_expires"),
            ]
            .iter()
            .any(|(token, expires)| {
                same(g[*token].as_str().unwrap_or(""), &hash)
                    && g[*expires].as_i64().is_some_and(|t| t > now)
            })
        })
        .map(|g| grant_agent(g).to_string())
}

/// The agents signed in: each has some grant that can still be refreshed.
pub fn signed_in(root: &Path) -> Vec<String> {
    let now = unix_now();
    let mut agents: Vec<String> = Vec::new();
    for g in load(root)["grants"].as_array().into_iter().flatten() {
        let agent = grant_agent(g).to_string();
        if g["refresh_expires"].as_i64().is_some_and(|t| t > now) && !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    agents
}

/// `lucid-dream oauth status`.
pub fn status(root: &Path) -> String {
    let state = load(root);
    let now = unix_now();
    let count = |key: &str, field: &str| {
        state[key].as_array().map_or(0, |l| {
            l.iter()
                .filter(|v| v[field].as_i64().is_some_and(|t| t > now))
                .count()
        })
    };
    format!(
        "OAuth: {} signed-in grant(s) ({}), {} code(s) waiting, Gemini callback {}",
        count("grants", "refresh_expires"),
        signed_in(root).join(", "),
        count("codes", "expires"),
        state[GEMINI_KEY].as_str().unwrap_or("not saved")
    )
}

/// `lucid-dream oauth revoke`: every grant, client and code ends now. The
/// saved Gemini callback stays: it is a setting, and signs nobody in.
pub fn revoke(root: &Path) -> Result<(), String> {
    with_state(root, |state| {
        state["codes"] = json!([]);
        state["grants"] = json!([]);
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::store::tests::Temp;

    pub const RESOURCE: &str = "https://pc.tailnet.ts.net:10000/oauth/mcp";
    pub const REDIRECT: &str = "https://chatgpt.com/connector_platform_oauth_redirect";
    pub const VERIFIER: &str = "a-verifier-of-enough-length-0123456789-abcdefghij";

    pub fn challenge() -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes()))
    }

    pub fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    pub fn authorize_params(client: &str) -> Vec<(String, String)> {
        pairs(&[
            ("response_type", "code"),
            ("client_id", client),
            ("redirect_uri", REDIRECT),
            ("code_challenge", &challenge()),
            ("code_challenge_method", "S256"),
            ("state", "xyz"),
            ("scope", SCOPE),
            ("resource", RESOURCE),
        ])
    }

    /// Register by DCR and sign in: the tokens ChatGPT would hold.
    pub fn sign_in(root: &Path) -> (String, Value) {
        sign_in_at(root, REDIRECT)
    }

    /// The same for the client sent back to `redirect`.
    pub fn sign_in_at(root: &Path, redirect: &str) -> (String, Value) {
        let config = Config::new(RESOURCE).unwrap();
        let client = register(
            root,
            json!({"redirect_uris": [redirect]}).to_string().as_bytes(),
        )
        .unwrap()["client_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut params = authorize_params(&client);
        params[2].1 = redirect.into();
        let request = check_request(&config, root, &params).unwrap();
        let code = grant_code(root, &request).unwrap();
        let tokens = token(
            &config,
            root,
            &pairs(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", VERIFIER),
                ("redirect_uri", redirect),
                ("client_id", &client),
                ("resource", RESOURCE),
            ]),
        )
        .unwrap();
        (client, tokens)
    }

    #[test]
    fn metadata_names_one_issuer_for_resource_and_server() {
        let config = Config::new(RESOURCE).unwrap();
        assert_eq!(config.issuer(), "https://pc.tailnet.ts.net:10000");
        let resource = config.resource_metadata();
        assert_eq!(resource["resource"], RESOURCE);
        assert_eq!(resource["authorization_servers"], json!([config.issuer()]));
        let server = config.server_metadata();
        assert_eq!(server["issuer"], config.issuer());
        assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
        assert_eq!(
            server["token_endpoint_auth_methods_supported"],
            json!(["none"])
        );
        assert_eq!(
            server["authorization_response_iss_parameter_supported"],
            true
        );
        assert_eq!(
            server["token_endpoint"],
            "https://pc.tailnet.ts.net:10000/oauth/token"
        );
        for bad in [
            "http://pc/oauth/mcp",
            "https://pc/mcp",
            "https://u:p@pc/oauth/mcp",
            "https://pc/oauth/mcp?x=1",
        ] {
            assert!(Config::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_chatgpt_callbacks_and_documents_are_accepted() {
        let t = Temp::new();
        let root = &t.0;
        assert!(allowed_redirect(None, REDIRECT));
        assert!(allowed_redirect(
            None,
            "https://chatgpt.com/connector/oauth/abc123"
        ));
        for bad in [
            "https://chatgpt.com.evil.test/connector_platform_oauth_redirect",
            "https://evil.test/connector_platform_oauth_redirect",
            "http://chatgpt.com/connector_platform_oauth_redirect",
            "https://chatgpt.com:8443/connector_platform_oauth_redirect",
            "https://chatgpt.com/connector_platform_oauth_redirect?x=1",
            "https://chatgpt.com/connector/oauth/",
            "https://chatgpt.com/connector/oauth/a/b",
            "https://chatgpt.com/elsewhere",
        ] {
            assert!(!allowed_redirect(None, bad), "{bad}");
        }
        assert!(metadata_document_id(
            "https://chatgpt.com/oauth/client.json"
        ));
        assert!(metadata_document_id(
            "https://chatgpt.com/oauth/cb1/client.json"
        ));
        assert!(!metadata_document_id("https://evil.test/oauth/client.json"));
        assert!(!metadata_document_id(
            "https://chatgpt.com/oauth/a/b/client.json"
        ));

        let id = "https://chatgpt.com/oauth/client.json";
        let doc = json!({"client_id": id, "redirect_uris": [REDIRECT, "https://evil.test/cb"],
                         "token_endpoint_auth_methods_supported": ["none", "private_key_jwt"]});
        assert_eq!(document_redirects(id, &doc).unwrap(), [REDIRECT]);
        let mut other = doc.clone();
        other["client_id"] = json!("https://chatgpt.com/oauth/x/client.json");
        assert!(document_redirects(id, &other).is_err());
        let mut secret = doc.clone();
        secret["token_endpoint_auth_methods_supported"] = json!(["private_key_jwt"]);
        assert!(document_redirects(id, &secret).is_err());
        assert!(register(root, b"{\"redirect_uris\":[\"https://evil.test/cb\"]}").is_err());
    }

    #[test]
    fn a_bad_client_is_refused_on_the_page_and_a_bad_request_at_the_redirect() {
        let t = Temp::new();
        let root = &t.0;
        let config = Config::new(RESOURCE).unwrap();
        let mut params = authorize_params("unknown");
        assert!(matches!(
            check_request(&config, root, &params),
            Err(Refusal::Here(_))
        ));
        // A made-up registered id cannot name a callback outside chatgpt.com.
        let forged = registered_id(&["https://evil.test/cb".to_string()]);
        assert!(matches!(
            check_request(&config, root, &authorize_params(&forged)),
            Err(Refusal::Here(_))
        ));
        // Registering stores nothing, so it can be repeated without limit.
        let body = json!({"redirect_uris": [REDIRECT]}).to_string();
        assert_eq!(
            register(root, body.as_bytes()).unwrap()["client_id"],
            register(root, body.as_bytes()).unwrap()["client_id"]
        );
        let client = register(
            root,
            json!({"redirect_uris": [REDIRECT]}).to_string().as_bytes(),
        )
        .unwrap()["client_id"]
            .as_str()
            .unwrap()
            .to_string();
        params = authorize_params(&client);
        params[2].1 = "https://chatgpt.com/connector/oauth/other".into();
        assert!(matches!(
            check_request(&config, root, &params),
            Err(Refusal::Here(_))
        ));
        for (i, value, error) in [
            (0, "token", "unsupported_response_type"),
            (4, "plain", "invalid_request"),
            (3, "short", "invalid_request"),
            (7, "https://else.test/oauth/mcp", "invalid_target"),
            (6, "openid", "invalid_scope"),
        ] {
            let mut p = authorize_params(&client);
            p[i].1 = value.into();
            match check_request(&config, root, &p) {
                Err(Refusal::There(e, r)) => {
                    assert_eq!(e, error);
                    let url = back(&config, &r, &[("error", &e)]);
                    assert!(url.starts_with(REDIRECT));
                    assert!(url.contains("state=xyz"));
                    assert!(url.contains("iss=https%3A%2F%2Fpc.tailnet.ts.net%3A10000"));
                }
                other => panic!("{value}: {other:?}"),
            }
        }
        let mut twice = authorize_params(&client);
        twice.push(("client_id".into(), client.clone()));
        assert!(check_request(&config, root, &twice).is_err());
    }

    #[test]
    fn a_code_and_a_refresh_token_each_work_once() {
        let t = Temp::new();
        let config = Config::new(RESOURCE).unwrap();
        let (client, tokens) = sign_in(&t.0);
        let access = tokens["access_token"].as_str().unwrap();
        assert!(access.starts_with("ldo_"));
        assert_eq!(tokens["token_type"], "Bearer");
        assert_eq!(authenticate(&t.0, access).as_deref(), Some("chatgpt"));
        assert_eq!(authenticate(&t.0, "ldo_wrong"), None);
        // Nothing secret is stored as given.
        let saved = fs::read_to_string(state_path(&t.0)).unwrap();
        assert!(!saved.contains(access));

        let refresh = tokens["refresh_token"].as_str().unwrap();
        let form = pairs(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", &client),
        ]);
        let renewed = token(&config, &t.0, &form).unwrap();
        assert_ne!(renewed["access_token"], tokens["access_token"]);
        assert_eq!(authenticate(&t.0, access), None);
        assert_eq!(
            authenticate(&t.0, renewed["access_token"].as_str().unwrap()).as_deref(),
            Some("chatgpt")
        );
        assert_eq!(
            token(&config, &t.0, &form).unwrap_err()["error"],
            "invalid_grant"
        );

        revoke(&t.0).unwrap();
        assert_eq!(
            authenticate(&t.0, renewed["access_token"].as_str().unwrap()),
            None
        );
        assert!(status(&t.0).contains("0 signed-in grant(s)"));
    }

    #[test]
    fn a_code_needs_its_verifier_client_and_redirect_and_is_spent_on_any_try() {
        let t = Temp::new();
        let root = &t.0;
        let config = Config::new(RESOURCE).unwrap();
        let client = register(
            root,
            json!({"redirect_uris": [REDIRECT]}).to_string().as_bytes(),
        )
        .unwrap()["client_id"]
            .as_str()
            .unwrap()
            .to_string();
        let request = check_request(&config, root, &authorize_params(&client)).unwrap();
        for (field, value) in [
            (
                "code_verifier",
                "b-wrong-verifier-of-enough-length-0123456789-abcd",
            ),
            ("client_id", "ldc_other"),
            ("redirect_uri", "https://chatgpt.com/connector/oauth/x"),
        ] {
            let code = grant_code(&t.0, &request).unwrap();
            let mut form = pairs(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", VERIFIER),
                ("redirect_uri", REDIRECT),
                ("client_id", &client),
            ]);
            form.iter_mut().find(|(k, _)| k == field).unwrap().1 = value.into();
            assert_eq!(
                token(&config, &t.0, &form).unwrap_err()["error"],
                "invalid_grant"
            );
            // The right request now fails too: the code is gone.
            form.iter_mut().find(|(k, _)| k == field).unwrap().1 = match field {
                "code_verifier" => VERIFIER.into(),
                "client_id" => client.clone(),
                _ => REDIRECT.into(),
            };
            assert!(token(&config, &t.0, &form).is_err());
        }
    }

    #[test]
    fn the_login_page_escapes_what_it_echoes() {
        let params = pairs(&[("state", "\"><script>x</script>")]);
        let page = login_page(&params, "chatgpt", Some("<b>"));
        assert!(!page.contains("<script>x"));
        assert!(page.contains("&lt;b&gt;"));
        assert!(page.contains("lucid-dream pair chatgpt --oauth"));
        let page = login_page(&params, "muse", None);
        assert!(page.contains("Connect Muse to lucid-dream"));
        assert!(page.contains("lucid-dream pair muse --oauth"));
    }

    #[test]
    fn the_callback_names_the_agent_and_muse_signs_in_as_muse() {
        assert_eq!(agent_for_redirect(MUSE_CALLBACK), Some("muse"));
        assert_eq!(agent_for_redirect(REDIRECT), Some("chatgpt"));
        for bad in [
            "https://agent.meta.ai/api/hatch/oauth/callback/",
            "https://agent.meta.ai/api/hatch/oauth/callback?x=1",
            "https://agent.meta.ai/elsewhere",
            "https://muse.ai/api/hatch/oauth/callback",
            "http://agent.meta.ai/api/hatch/oauth/callback",
        ] {
            assert_eq!(agent_for_redirect(bad), None, "{bad}");
        }
        // A ChatGPT client document cannot list Muse's callback.
        let id = "https://chatgpt.com/oauth/client.json";
        let doc = json!({"client_id": id, "redirect_uris": [MUSE_CALLBACK]});
        assert!(document_redirects(id, &doc).is_err());

        let t = Temp::new();
        let root = &t.0;
        let config = Config::new(RESOURCE).unwrap();
        let client = register(
            root,
            json!({"redirect_uris": [MUSE_CALLBACK]})
                .to_string()
                .as_bytes(),
        )
        .unwrap()["client_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut params = authorize_params(&client);
        params[2].1 = MUSE_CALLBACK.into();
        let request = check_request(&config, root, &params).unwrap();
        assert_eq!(request.agent, "muse");
        let code = grant_code(&t.0, &request).unwrap();
        let tokens = token(
            &config,
            &t.0,
            &pairs(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", VERIFIER),
                ("redirect_uri", MUSE_CALLBACK),
                ("client_id", &client),
                // A client that insists on a secret sends one; PKCE is the proof.
                ("client_secret", "anything"),
            ]),
        )
        .unwrap();
        let access = tokens["access_token"].as_str().unwrap();
        assert_eq!(authenticate(&t.0, access).as_deref(), Some("muse"));
        assert_eq!(signed_in(&t.0), ["muse"]);
        // A refresh keeps the agent.
        let renewed = token(
            &config,
            &t.0,
            &pairs(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", tokens["refresh_token"].as_str().unwrap()),
            ]),
        )
        .unwrap();
        assert_eq!(
            authenticate(&t.0, renewed["access_token"].as_str().unwrap()).as_deref(),
            Some("muse")
        );
        sign_in(&t.0);
        let mut both = signed_in(&t.0);
        both.sort();
        assert_eq!(both, ["chatgpt", "muse"]);
        assert!(status(&t.0).contains("2 signed-in grant(s)"));
    }

    #[test]
    fn a_grant_saved_before_muse_is_chatgpts() {
        let t = Temp::new();
        let (_, tokens) = sign_in(&t.0);
        let mut state = load(&t.0);
        for g in state["grants"].as_array_mut().unwrap() {
            g.as_object_mut().unwrap().remove("agent");
        }
        save(&t.0, &state).unwrap();
        let access = tokens["access_token"].as_str().unwrap();
        assert_eq!(authenticate(&t.0, access).as_deref(), Some("chatgpt"));
        assert_eq!(signed_in(&t.0), ["chatgpt"]);
    }
    /// A made-up owner's Gemini callback, and what Gemini registers for it.
    pub const GEMINI: &str =
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-12ab-pc_test";

    pub fn gemini_registration() -> Value {
        let id = gemini_id(GEMINI).unwrap();
        json!({
            "client_name": "Google",
            "redirect_uris": GEMINI_RELAYS.map(|relay| format!("{relay}{id}")),
            "response_types": ["code"],
            "grant_types": ["authorization_code", "refresh_token"],
            "token_endpoint_auth_method": "client_secret_post",
        })
    }

    #[test]
    fn only_the_saved_gemini_callback_registers() {
        let t = Temp::new();
        let root = &t.0;
        let ask = |body: &Value| register(root, body.to_string().as_bytes());
        let batch = gemini_registration();
        // Nothing saved yet: refused, and the log names the address to save.
        assert_eq!(ask(&batch).unwrap_err()["error"], "invalid_redirect_uri");
        let shown = refused_redirect(root, batch.to_string().as_bytes()).unwrap();
        assert_eq!(format!("https://{shown}"), GEMINI);

        for bad in [
            "https://oauth-redirect.googleusercontent.com/r/*",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-",
            "https://oauth-redirect.googleusercontent.com/r/some-project",
            "https://oauth-redirect.googleusercontent.com/a/user_bound_custom-mcp-12ab",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-12ab/x",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-12ab?x=1",
            "https://oauth-redirect.googleusercontent.com.evil.test/r/user_bound_custom-mcp-1",
            "https://evil.googleusercontent.com/r/user_bound_custom-mcp-12ab",
            "http://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-12ab",
            REDIRECT,
        ] {
            assert!(allow_gemini(root, bad).is_err(), "{bad}");
        }
        allow_gemini(root, GEMINI).unwrap();
        let client = ask(&batch).unwrap();
        assert_eq!(client["redirect_uris"], json!([GEMINI]));
        assert_eq!(client["token_endpoint_auth_method"], "none");
        assert!(client.get("client_secret").is_none());
        assert_eq!(
            ask(&json!({"redirect_uris": [GEMINI]})).unwrap()["client_id"],
            client["client_id"]
        );

        // Another person's Gemini, a stranger in the batch, or the batch
        // without the saved callback.
        let other = format!("{GEMINI}2");
        let mut mixed = batch.clone();
        mixed["redirect_uris"][5] = json!("https://evil.test/cb");
        for refused in [
            json!({ "redirect_uris": [other] }),
            json!({ "redirect_uris": [GEMINI, other] }),
            json!({ "redirect_uris": [GEMINI, "https://evil.test/cb"] }),
            json!({ "redirect_uris": batch["redirect_uris"].as_array().unwrap()[1..] }),
            mixed,
        ] {
            assert_eq!(
                ask(&refused).unwrap_err()["error"],
                "invalid_redirect_uri",
                "{refused}"
            );
        }
        // Only Gemini may ask for a secret it will not get.
        let secret = json!({"redirect_uris": [REDIRECT], "token_endpoint_auth_method": "client_secret_post"});
        assert_eq!(
            ask(&secret).unwrap_err()["error"],
            "invalid_client_metadata"
        );

        // A client made for a callback no longer saved is refused, forged or not.
        let config = Config::new(RESOURCE).unwrap();
        let mut params = authorize_params(client["client_id"].as_str().unwrap());
        params[2].1 = GEMINI.into();
        assert_eq!(
            check_request(&config, root, &params).unwrap().agent,
            "gemini"
        );
        allow_gemini(root, &other).unwrap();
        assert!(matches!(
            check_request(&config, root, &params),
            Err(Refusal::Here(_))
        ));
        // Ending the sign-ins keeps the setting.
        revoke(root).unwrap();
        assert_eq!(gemini_callback(root), Some(other));
    }

    #[test]
    fn gemini_keeps_its_refresh_token_and_its_own_name() {
        let t = Temp::new();
        let root = &t.0;
        let config = Config::new(RESOURCE).unwrap();
        allow_gemini(root, GEMINI).unwrap();
        let (_, chatgpt) = sign_in(root);
        let (client, tokens) = sign_in_at(root, GEMINI);
        let speaks_as = |tokens: &Value| authenticate(root, tokens["access_token"].as_str()?);
        assert_eq!(speaks_as(&tokens).as_deref(), Some("gemini"));
        assert_eq!(speaks_as(&chatgpt).as_deref(), Some("chatgpt"));
        let refresh = |client: &str| {
            token(
                &config,
                root,
                &pairs(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", tokens["refresh_token"].as_str().unwrap()),
                    ("client_id", client),
                    ("client_secret", ""),
                ]),
            )
        };
        // Two overlapping refreshes: both answers work, for a short while.
        let first = refresh(&client).unwrap();
        let second = refresh(&client).unwrap();
        assert_eq!(speaks_as(&first).as_deref(), Some("gemini"));
        assert_eq!(speaks_as(&second).as_deref(), Some("gemini"));
        let mut state = load(root);
        for grant in state["grants"].as_array_mut().unwrap() {
            if grant["agent"] == "gemini" {
                let left = grant["last_access_expires"].as_i64().unwrap() - unix_now();
                assert!((1..=OVERLAP_SECS).contains(&left), "{left}");
                grant["last_access_expires"] = json!(unix_now());
            }
        }
        save(root, &state).unwrap();
        assert_eq!(speaks_as(&first), None);
        for _ in 0..3 {
            let renewed = refresh(&client).unwrap();
            assert_eq!(renewed["refresh_token"], tokens["refresh_token"]);
            assert_ne!(renewed["access_token"], tokens["access_token"]);
            assert_eq!(speaks_as(&renewed).as_deref(), Some("gemini"));
        }
        assert_eq!(speaks_as(&tokens), None);
        // Another agent's client cannot use it.
        let other = registered_id(&[REDIRECT.to_string()]);
        assert_eq!(refresh(&other).unwrap_err()["error"], "invalid_grant");

        // The two scopes Google adds are let through for Gemini alone.
        let mut params = authorize_params(&client);
        params[2].1 = GEMINI.into();
        params[6].1 = format!("{SCOPE} openid offline_access");
        assert!(check_request(&config, root, &params).is_ok());
        params[6].1 = format!("{SCOPE} admin");
        assert!(check_request(&config, root, &params).is_err());

        // Replacing the callback leaves the sign-in alive, and says so.
        assert!(!allow_gemini(root, GEMINI).unwrap());
        let next = format!("{GEMINI}2");
        assert!(allow_gemini(root, &next).unwrap());
        assert!(refresh(&client).is_ok());
        assert!(status(root).ends_with(&format!("Gemini callback {next}")));

        revoke(root).unwrap();
        assert!(refresh(&client).is_err());
    }
}
