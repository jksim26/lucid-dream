//! MCP Events (the `io.modelcontextprotocol/events` extension, SEP-3415, as
//! ChatGPT uses it): an agent subscribes a webhook to the one event this
//! server has, "a new message for you", and the server calls that webhook
//! each time a message is stored for it.
//!
//! Like `webhook.rs`, a delivery is only a pointer: who has mail, its id, who
//! from and when, never the text. The agent fetches the text with `messages`
//! over its own authenticated connection.
//!
//! Deliveries are signed per Standard Webhooks with the secret the subscriber
//! gave (`whsec_` + base64). Subscriptions, secrets included, live in
//! `<root>/.lucid/events/subscriptions.json`; `.lucid` is hidden from the read
//! tools and from git. Every change to that file is made holding an OS lock
//! on `subscriptions.lock`, so a door in another process cannot undo one. A
//! delivery claims `.lucid/events/delivered/<webhook-id>` before it is sent, so
//! one is never sent twice, even across processes; claims older than
//! `KEEP_CLAIMS` are pruned.

use std::fs;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::store::EVERYONE;
use crate::util::{sha256_hex, unix_now, Utc};

pub const EVENT: &str = "message.new";
pub const EXTENSION: &str = "io.modelcontextprotocol/events";

/// JSON-RPC error codes. `CALLBACK` is the one ChatGPT documents.
pub const INVALID_PARAMS: i64 = -32602;
pub const CALLBACK: i64 = -32015;
pub const EXHAUSTED: i64 = -32025;

const DEFAULT_TTL_MS: u64 = 24 * 3600 * 1000;
const MIN_TTL_MS: u64 = 60 * 1000;
const MAX_TTL_MS: u64 = 30 * 24 * 3600 * 1000;
/// Most live subscriptions one agent may hold.
const MAX_PER_AGENT: usize = 20;
const TIMEOUT: Duration = Duration::from_secs(10);
/// Waits before the second, third and fourth try of a delivery.
const BACKOFF: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(25),
];

/// How long a delivered claim is kept. A message is emitted once, when it
/// is stored, and its retries end within a minute, so a week is ample.
const KEEP_CLAIMS: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Clone, Debug, PartialEq)]
pub struct Subscription {
    pub id: String,
    pub agent: String,
    pub url: String,
    pub secret: String,
    /// Unix seconds; `None` never expires.
    pub expires: Option<i64>,
    /// Whether the callback may be on this machine or the local network:
    /// true only for a subscription made on a main listener bound to
    /// loopback, never a door.
    pub local_ok: bool,
    /// Changes with every subscribe, so a late 410 from an earlier delivery
    /// cannot remove a subscription made again since.
    pub rev: String,
}

pub fn dir(root: &Path) -> PathBuf {
    root.join(".lucid").join("events")
}

fn file(root: &Path) -> PathBuf {
    dir(root).join("subscriptions.json")
}

/// The stored subscriptions. Only a missing file is empty: an unreadable or
/// damaged one is an error, so nothing is written over it. Errors never
/// quote the file, which holds secrets.
pub fn load(root: &Path) -> Result<Vec<Subscription>, String> {
    let text = match fs::read_to_string(file(root)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "the subscriptions file is unreadable ({:?})",
                e.kind()
            ))
        }
    };
    let damaged = || "the subscriptions file is damaged".to_string();
    let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(&text) else {
        return Err(damaged());
    };
    entries
        .iter()
        .map(|e| {
            let text = |k: &str| e[k].as_str().map(str::to_string);
            Some(Subscription {
                id: text("id")?,
                agent: text("agent")?,
                url: text("url")?,
                secret: text("secret")?,
                expires: match &e["expires"] {
                    Value::Null => None,
                    v => Some(v.as_i64()?),
                },
                local_ok: e["local_ok"].as_bool()?,
                rev: text("rev")?,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(damaged)
}

/// Write through a temporary file and a rename, so a reader never sees half.
fn save(root: &Path, subs: &[Subscription]) -> Result<(), String> {
    let list: Vec<Value> = subs
        .iter()
        .map(|s| {
            json!({ "id": s.id, "agent": s.agent, "event": EVENT, "url": s.url,
                    "secret": s.secret, "expires": s.expires, "local_ok": s.local_ok,
                    "rev": s.rev })
        })
        .collect();
    let dir = dir(root);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(
        "subscriptions.{}.{}.tmp",
        std::process::id(),
        random_hex(8)
    ));
    let text = serde_json::to_string_pretty(&Value::Array(list)).map_err(|e| e.to_string())?;
    let written = fs::write(&tmp, text + "\n").and_then(|()| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, file(root))
    });
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.map_err(|e| e.to_string())
}

/// Read, change and write the subscriptions holding an OS lock on
/// `subscriptions.lock`, which other processes (a door started with
/// `--only`) respect too. The file is written only if `change` changed the
/// list, and never when it could not be read.
fn update<T>(
    root: &Path,
    change: impl FnOnce(&mut Vec<Subscription>) -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    let dir = dir(root);
    fs::create_dir_all(&dir).map_err(|_| unchanged("cannot create the events folder"))?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join("subscriptions.lock"))
        .map_err(|_| unchanged("cannot open the subscriptions lock"))?;
    lock.lock()
        .map_err(|_| unchanged("cannot take the subscriptions lock"))?;
    let before = load(root).map_err(|e| unchanged(&e))?;
    let mut subs = before.clone();
    let out = change(&mut subs)?;
    if subs != before {
        save(root, &subs).map_err(|_| unchanged("cannot write the subscriptions file"))?;
    }
    Ok(out)
}

/// A storage failure: logged without paths or secrets, answered generically.
fn unchanged(what: &str) -> RpcError {
    eprintln!("lucid-dream: events: {what}; nothing was changed");
    (-32603, "could not store the change".into(), None)
}

fn live(sub: &Subscription, now: i64) -> bool {
    sub.expires.is_none_or(|t| t > now)
}

/// The agents with a live subscription. A file that cannot be read has none.
pub fn subscribed(root: &Path, now: i64) -> Vec<String> {
    load(root)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| live(s, now))
        .map(|s| s.agent)
        .collect()
}

// ---- signing (Standard Webhooks) ----------------------------------------

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|b| b ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(msg)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

/// The key bytes of a `whsec_` secret of 24 to 64 random bytes.
pub fn secret_key(secret: &str) -> Option<Vec<u8>> {
    let key = B64.decode(secret.strip_prefix("whsec_")?).ok()?;
    (24..=64).contains(&key.len()).then_some(key)
}

/// `v1,<base64 HMAC-SHA256 of "<id>.<timestamp>.<body>">`.
pub fn sign(key: &[u8], id: &str, timestamp: i64, body: &[u8]) -> String {
    let mut signed = format!("{id}.{timestamp}.").into_bytes();
    signed.extend_from_slice(body);
    format!("v1,{}", B64.encode(hmac_sha256(key, &signed)))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// What a receiver does with a delivery: check the signature and the age,
/// and refuse a `webhook-id` it has already taken. The server receives no
/// webhooks itself; this is the reference the tests hold deliveries to.
#[cfg(test)]
pub fn verify(
    secret: &str,
    id: &str,
    timestamp: &str,
    signatures: &str,
    body: &[u8],
    now: i64,
    seen: &mut std::collections::HashSet<String>,
) -> Result<(), &'static str> {
    let key = secret_key(secret).ok_or("bad secret")?;
    let ts: i64 = timestamp.parse().map_err(|_| "bad timestamp")?;
    if (now - ts).abs() > 300 {
        return Err("timestamp too far from now");
    }
    let expected = sign(&key, id, ts, body);
    if !signatures
        .split(' ')
        .any(|s| constant_time_eq(s.as_bytes(), expected.as_bytes()))
    {
        return Err("bad signature");
    }
    if !seen.insert(id.to_string()) {
        return Err("duplicate webhook-id");
    }
    Ok(())
}

// ---- callback addresses ---------------------------------------------------

/// An address on the public internet, as opposed to this machine, the local
/// network, or a range that is reserved.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                || (s[0] == 0x64 && s[1] == 0xff9b))
        }
    }
}

/// Check a callback address. Errors never repeat the address.
pub fn check_url(raw: &str, local_ok: bool) -> Result<url::Url, String> {
    let url = url::Url::parse(raw).map_err(|_| "the callback is not a valid URL".to_string())?;
    let host = url
        .host()
        .ok_or_else(|| "the callback has no host".to_string())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("the callback must not carry credentials".into());
    }
    if url.fragment().is_some() {
        return Err("the callback must not have a fragment".into());
    }
    let ip = match &host {
        url::Host::Ipv4(v4) => Some(IpAddr::V4(*v4)),
        url::Host::Ipv6(v6) => Some(IpAddr::V6(*v6)),
        url::Host::Domain(_) => None,
    };
    let name = url.host_str().unwrap_or("").to_ascii_lowercase();
    let loopback = ip.is_some_and(|ip| ip.is_loopback()) || name == "localhost";
    match url.scheme() {
        "https" => {}
        "http" if local_ok && loopback => {}
        "http" => return Err("the callback must be an https:// address".into()),
        _ => return Err("the callback must be an http(s) address".into()),
    }
    if !local_ok {
        if name == "localhost" || name.ends_with(".localhost") {
            return Err("the callback must be on the public internet".into());
        }
        if ip.is_some_and(|ip| !is_public(ip)) {
            return Err("the callback must be on the public internet".into());
        }
    }
    Ok(url)
}

/// An HTTP client that never follows a redirect and, unless `local_ok`,
/// connects only to public addresses: the name is resolved and checked at
/// connect time, so DNS cannot point it back inside.
fn client(local_ok: bool) -> ureq::Agent {
    let builder = ureq::AgentBuilder::new().timeout(TIMEOUT).redirects(0);
    if local_ok {
        return builder.build();
    }
    builder
        .resolver(|netloc: &str| -> io::Result<Vec<SocketAddr>> {
            let found: Vec<SocketAddr> = netloc
                .to_socket_addrs()?
                .filter(|a| is_public(a.ip()))
                .collect();
            if found.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "callback resolves to no public address",
                ));
            }
            Ok(found)
        })
        .build()
}

/// One signed POST. `Ok` is a 2xx answer's body; `Err` says why, never where.
fn post(sub: &Subscription, id: &str, body: &[u8]) -> Result<String, Failure> {
    let key = secret_key(&sub.secret).ok_or(Failure::Fatal("bad secret".into()))?;
    let ts = unix_now();
    let answer = client(sub.local_ok)
        .post(&sub.url)
        .set("Content-Type", "application/json")
        .set("webhook-id", id)
        .set("webhook-timestamp", &ts.to_string())
        .set("webhook-signature", &sign(&key, id, ts, body))
        .set("X-MCP-Subscription-Id", &sub.id)
        .send_bytes(body);
    match answer {
        Ok(r) if (200..300).contains(&r.status()) => Ok(r.into_string().unwrap_or_default()),
        Ok(r) => Err(Failure::Fatal(format!("answered {}", r.status()))),
        Err(ureq::Error::Status(410, _)) => Err(Failure::Gone),
        Err(ureq::Error::Status(code, _)) if code == 429 || code >= 500 => {
            Err(Failure::Retry(format!("answered {code}")))
        }
        Err(ureq::Error::Status(code, _)) => Err(Failure::Fatal(format!("answered {code}"))),
        // The transport error's own text can include the address.
        Err(ureq::Error::Transport(t)) => Err(Failure::Retry(format!("{:?}", t.kind()))),
    }
}

#[derive(Debug)]
enum Failure {
    Retry(String),
    Fatal(String),
    Gone,
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let _ = getrandom::fill(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// The handshake ChatGPT asks for before deliveries start: a signed
/// challenge the endpoint must echo.
fn verify_endpoint(sub: &Subscription) -> Result<(), &'static str> {
    let challenge = random_hex(16);
    let body = json!({ "type": "verification", "challenge": challenge }).to_string();
    let id = format!("msg_verification_{}", random_hex(8));
    let answer = post(sub, &id, body.as_bytes()).map_err(|e| match e {
        Failure::Retry(kind) if kind.contains("Connect") || kind.contains("Dns") => {
            "connection_refused"
        }
        Failure::Retry(kind) if kind.contains("Io") => "timeout",
        Failure::Retry(_) => "http_5xx",
        Failure::Fatal(_) | Failure::Gone => "http_4xx",
    })?;
    let echoed = serde_json::from_str::<Value>(&answer)
        .ok()
        .and_then(|v| v["challenge"].as_str().map(str::to_string))
        .unwrap_or_default();
    if constant_time_eq(echoed.as_bytes(), challenge.as_bytes()) {
        Ok(())
    } else {
        Err("challenge_failed")
    }
}

// ---- the MCP methods ------------------------------------------------------

pub type RpcError = (i64, String, Option<Value>);

fn invalid(message: &str) -> RpcError {
    (INVALID_PARAMS, message.to_string(), None)
}

pub fn list() -> Value {
    json!({
        "resultType": "complete",
        "events": [{
            "name": EVENT,
            "description": "A new message was left for you (the agent this connection speaks for) \
                            on the lucid-dream memory server. The delivery says only which message, \
                            from whom and when; read it with the `messages` tool.",
            "delivery": ["webhook"],
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "description": "Your own agent name. Optional; another agent's name is refused." }
                },
                "additionalProperties": false
            },
            "payloadSchema": {
                "type": "object",
                "properties": {
                    "agent": { "type": "string" },
                    "message_id": { "type": "string" },
                    "from": { "type": "string" },
                    "at": { "type": "string" }
                },
                "required": ["agent", "message_id", "from", "at"],
                "additionalProperties": false
            }
        }]
    })
}

/// The parts of a subscribe or unsubscribe request that name a subscription.
struct Key {
    url: String,
    id: String,
}

/// `mode_required`: subscribe must say `"webhook"`; unsubscribe may leave
/// the mode out, but may not name another.
fn key(who: &str, params: &Value, local_ok: bool, mode_required: bool) -> Result<Key, RpcError> {
    if params["name"].as_str() != Some(EVENT) {
        return Err(invalid(&format!(
            "unknown event; this server has only {EVENT}"
        )));
    }
    match &params["arguments"] {
        Value::Null => {}
        Value::Object(args) => {
            if args.keys().any(|k| k != "agent") {
                return Err(invalid("the only argument is agent"));
            }
            if args.get("agent").is_some_and(|a| a.as_str() != Some(who)) {
                return Err((
                    -32024,
                    "you can subscribe only to your own messages".into(),
                    None,
                ));
            }
        }
        _ => return Err(invalid("arguments must be an object")),
    }
    let delivery = &params["delivery"];
    match delivery.get("mode") {
        Some(Value::String(m)) if m == "webhook" => {}
        None if !mode_required => {}
        _ => return Err(invalid("delivery.mode must be \"webhook\"")),
    }
    let raw = delivery["url"]
        .as_str()
        .ok_or_else(|| invalid("delivery.url is required"))?;
    let url = check_url(raw, local_ok)
        .map_err(|e| invalid(&e))?
        .to_string();
    // Canonical arguments are always {"agent": who}, so the id is fixed by
    // who subscribes and where to.
    let id = format!(
        "sub_{}",
        &sha256_hex(format!("{who}\n{url}\n{EVENT}\n{{\"agent\":\"{who}\"}}").as_bytes())[..16]
    );
    Ok(Key { url, id })
}

fn iso(secs: i64) -> String {
    Utc::from_unix(secs).iso()
}

/// `events/subscribe`: create or refresh the caller's subscription. A new
/// one, or one whose secret changed, must pass the verification handshake.
/// `public_only` (a door, or a main listener not bound to loopback): the
/// callback must be on the public internet.
pub fn subscribe(
    root: &Path,
    who: &str,
    public_only: bool,
    params: &Value,
) -> Result<Value, RpcError> {
    let local_ok = !public_only;
    let key = key(who, params, local_ok, true)?;
    let secret = params["delivery"]["secret"]
        .as_str()
        .filter(|s| secret_key(s).is_some())
        .ok_or_else(|| {
            invalid("delivery.secret must be whsec_ followed by base64 of 24 to 64 random bytes")
        })?
        .to_string();
    let now = unix_now();
    let expires = match params.get("ttlMs") {
        Some(Value::Null) => None,
        Some(v) => {
            let ms = v
                .as_u64()
                .ok_or_else(|| invalid("ttlMs must be a number of milliseconds or null"))?;
            Some(now + (ms.clamp(MIN_TTL_MS, MAX_TTL_MS) / 1000) as i64)
        }
        None => Some(now + (DEFAULT_TTL_MS / 1000) as i64),
    };
    let sub = Subscription {
        id: key.id,
        agent: who.to_string(),
        url: key.url,
        secret,
        expires,
        local_ok,
        rev: random_hex(8),
    };
    // Verified already: the same subscription, live, with the same secret.
    let known = |subs: &[Subscription]| {
        subs.iter()
            .any(|s| s.id == sub.id && live(s, now) && s.secret == sub.secret)
    };
    // A new subscription takes a slot; a refresh or a new secret does not.
    let over_quota = |subs: &[Subscription]| {
        let existing = subs.iter().any(|s| s.id == sub.id && live(s, now));
        let held = subs
            .iter()
            .filter(|s| s.agent == who && s.id != sub.id && live(s, now))
            .count();
        !existing && held >= MAX_PER_AGENT
    };
    let exhausted = || (EXHAUSTED, "too many subscriptions".to_string(), None);
    let mut verified = false;
    loop {
        // A first look without the lock, so the handshake (a network call)
        // never holds it. Everything is checked again under the lock.
        if !verified {
            let subs = load(root).map_err(|e| unchanged(&e))?;
            if !known(&subs) {
                if over_quota(&subs) {
                    return Err(exhausted());
                }
                if let Err(reason) = verify_endpoint(&sub) {
                    return Err((
                        CALLBACK,
                        "the callback endpoint did not pass verification".into(),
                        Some(json!({ "reason": reason })),
                    ));
                }
                verified = true;
            }
        }
        let stored = update(root, |subs| {
            if !verified && !known(subs) {
                // Removed or changed since the first look: verify after all.
                return Ok(false);
            }
            if over_quota(subs) {
                return Err(exhausted());
            }
            subs.retain(|s| live(s, now) && s.id != sub.id);
            subs.push(sub.clone());
            Ok(true)
        })?;
        if stored {
            break;
        }
    }
    Ok(json!({
        "resultType": "complete",
        "id": sub.id,
        "refreshBefore": sub.expires.map(iso),
        "cursor": null,
        "truncated": false,
    }))
}

/// `events/unsubscribe`: idempotent; only ever touches the caller's own.
pub fn unsubscribe(
    root: &Path,
    who: &str,
    public_only: bool,
    params: &Value,
) -> Result<Value, RpcError> {
    let key = key(who, params, !public_only, false)?;
    update(root, |subs| {
        subs.retain(|s| !(s.id == key.id && s.agent == who));
        Ok(json!({}))
    })
}

// ---- emission -------------------------------------------------------------

/// What a delivery carries: a pointer to the message, never its text.
pub fn payload(event_id: &str, agent: &str, message_id: &str, from: &str, at: &str) -> Value {
    json!({
        "eventId": event_id,
        "name": EVENT,
        "timestamp": at,
        "data": { "agent": agent, "message_id": message_id, "from": from, "at": at },
        "cursor": null,
    })
}

/// The id of one message's delivery to one subscription: the same every
/// time, so a second emission is recognised as the same delivery.
pub fn event_id(sub_id: &str, message_id: &str) -> String {
    format!(
        "evt_{}",
        &sha256_hex(format!("{sub_id}\n{message_id}").as_bytes())[..24]
    )
}

/// Take the right to send `id` once. False when it was taken already.
fn claim(root: &Path, id: &str) -> bool {
    let dir = dir(root).join("delivered");
    if fs::create_dir_all(&dir).is_err() {
        return false;
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(id))
        .is_ok()
}

/// Delete delivered claims last touched more than `KEEP_CLAIMS` before
/// `now`. Their messages were emitted long ago and are not emitted again.
fn prune_claims(root: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(dir(root).join("delivered")) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > KEEP_CLAIMS);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The subscriptions a message from `from` to `to` is delivered to. A file
/// that cannot be read delivers nothing and is left as it is.
fn recipients(root: &Path, to: &str, from: &str, now: i64) -> Vec<Subscription> {
    let subs = load(root).unwrap_or_else(|e| {
        eprintln!("lucid-dream: events: {e}; nothing delivered");
        Vec::new()
    });
    subs.into_iter()
        .filter(|s| live(s, now) && (s.agent == to || (to == EVERYONE && s.agent != from)))
        .collect()
}

/// Called after a message is stored. Delivers in the background and never
/// fails: storing the message has already succeeded. Returns the threads,
/// for tests to wait on.
pub fn message_stored(
    root: &Path,
    to: &str,
    from: &str,
    message_id: &str,
    at: &Utc,
) -> Vec<std::thread::JoinHandle<()>> {
    let now = unix_now();
    prune_claims(root, SystemTime::now());
    let mut started = Vec::new();
    for sub in recipients(root, to, from, now) {
        let id = event_id(&sub.id, message_id);
        if !claim(root, &id) {
            continue;
        }
        let body = payload(&id, &sub.agent, message_id, from, &at.iso()).to_string();
        let root = root.to_path_buf();
        started.push(std::thread::spawn(move || {
            deliver(&root, &sub, &id, body.as_bytes())
        }));
    }
    started
}

fn deliver(root: &Path, sub: &Subscription, id: &str, body: &[u8]) {
    for attempt in 0..=BACKOFF.len() {
        if attempt > 0 {
            std::thread::sleep(BACKOFF[attempt - 1]);
        }
        match post(sub, id, body) {
            Ok(_) => return,
            Err(Failure::Retry(why)) if attempt < BACKOFF.len() => {
                eprintln!("lucid-dream: event {id} for {}: {why}, retrying", sub.id);
            }
            Err(Failure::Gone) => {
                eprintln!(
                    "lucid-dream: subscription {} is gone (410); removing it",
                    sub.id
                );
                // Only the revision this delivery was for: one made again
                // since (a refresh or a new secret) stays.
                let _ = update(root, |subs| {
                    subs.retain(|s| {
                        !(s.id == sub.id && s.rev == sub.rev && s.secret == sub.secret)
                    });
                    Ok(())
                });
                return;
            }
            Err(Failure::Retry(why) | Failure::Fatal(why)) => {
                eprintln!(
                    "lucid-dream: event {id} for {} not delivered: {why}",
                    sub.id
                );
                return;
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::store::tests::Temp;
    use std::collections::HashSet;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    pub const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

    /// One request a test receiver took: lower-cased header names, raw body.
    pub struct Got {
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl Got {
        pub fn header(&self, name: &str) -> &str {
            self.headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
                .unwrap_or("")
        }
    }

    /// A webhook endpoint on 127.0.0.1: echoes verification challenges,
    /// answers `status` to everything else, and passes each request on.
    pub fn receiver(status: u16) -> (String, mpsc::Receiver<Got>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}/hook",
            listener.local_addr().unwrap().port()
        );
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut seen = Vec::new();
                let mut buf = [0u8; 4096];
                let (head, body) = loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    seen.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&seen).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length: ")
                                    .map(str::to_string)
                            })
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if body.len() >= length || n == 0 {
                            break (head.to_string(), body.to_string());
                        }
                    }
                    if n == 0 {
                        break (text, String::new());
                    }
                };
                let headers = head
                    .lines()
                    .skip(1)
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                    .collect();
                let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let (code, answer) = if parsed["type"] == "verification" {
                    (200, json!({ "challenge": parsed["challenge"] }).to_string())
                } else {
                    (status, "ok".to_string())
                };
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {code} X\r\nLocation: http://127.0.0.1:9/elsewhere\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    )
                    .as_bytes(),
                );
                if tx.send(Got { headers, body }).is_err() {
                    return;
                }
            }
        });
        (url, rx)
    }

    pub fn wait(rx: &mpsc::Receiver<Got>) -> Got {
        rx.recv_timeout(Duration::from_secs(10)).expect("a request")
    }

    pub fn sub_params(url: &str) -> Value {
        json!({ "name": EVENT, "arguments": {},
                "delivery": { "mode": "webhook", "url": url, "secret": SECRET } })
    }

    #[test]
    fn hmac_matches_rfc_4231_case_2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // A key longer than a block is hashed first (RFC 4231 case 6).
        let mac = hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            mac.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn signature_matches_the_standard_webhooks_vector() {
        // The vector published with the Standard Webhooks reference libraries.
        let key = secret_key(SECRET).unwrap();
        let sig = sign(
            &key,
            "msg_p5jXN8AQM9LWM0D4loKWxJek",
            1614265330,
            br#"{"test": 2432232314}"#,
        );
        assert_eq!(sig, "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=");
    }

    #[test]
    fn secrets_must_be_whsec_base64_of_24_to_64_bytes() {
        assert!(secret_key(SECRET).is_some());
        assert!(secret_key("MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw").is_none());
        assert!(secret_key("whsec_not base64!").is_none());
        assert!(secret_key(&format!("whsec_{}", B64.encode([1u8; 16]))).is_none());
        assert!(secret_key(&format!("whsec_{}", B64.encode([1u8; 65]))).is_none());
        assert!(secret_key(&format!("whsec_{}", B64.encode([1u8; 64]))).is_some());
    }

    #[test]
    fn verification_rejects_forgery_age_and_a_repeated_id() {
        let key = secret_key(SECRET).unwrap();
        let now = 1_700_000_000;
        let body = b"{}";
        let sig = sign(&key, "evt_1", now, body);
        let mut seen = HashSet::new();
        let ts = now.to_string();
        assert!(verify(SECRET, "evt_1", &ts, &sig, body, now, &mut seen).is_ok());
        assert_eq!(
            verify(SECRET, "evt_1", &ts, &sig, body, now, &mut seen),
            Err("duplicate webhook-id")
        );
        assert_eq!(
            verify(SECRET, "evt_2", &ts, &sig, body, now, &mut seen),
            Err("bad signature")
        );
        assert_eq!(
            verify(SECRET, "evt_1", &ts, &sig, b"{\"x\":1}", now, &mut seen),
            Err("bad signature")
        );
        let old = sign(&key, "evt_3", now - 301, body);
        assert_eq!(
            verify(
                SECRET,
                "evt_3",
                &(now - 301).to_string(),
                &old,
                body,
                now,
                &mut seen
            ),
            Err("timestamp too far from now")
        );
        // Several signatures, as during a secret rotation: one good is enough.
        let fresh = sign(&key, "evt_4", now, body);
        let both = format!("v1,AAAA {fresh}");
        assert!(verify(SECRET, "evt_4", &ts, &both, body, now, &mut seen).is_ok());
    }

    #[test]
    fn callback_addresses_are_checked() {
        let public = |u: &str| check_url(u, false);
        let local = |u: &str| check_url(u, true);
        assert!(public("https://hooks.example.com/a?b=c").is_ok());
        assert!(public("https://93.184.216.34/x").is_ok());
        for bad in [
            "http://hooks.example.com/a",
            "ftp://hooks.example.com/a",
            "https://user:pw@hooks.example.com/a",
            "https://user@hooks.example.com/a",
            "https://hooks.example.com/a#frag",
            "https://127.0.0.1/a",
            "https://localhost/a",
            "https://api.localhost/a",
            "https://10.0.0.5/a",
            "https://192.168.1.1/a",
            "https://172.16.0.1/a",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/a",
            "https://0.0.0.0/a",
            "https://[::1]/a",
            "https://[fd00::1]/a",
            "https://[fe80::1]/a",
            "https://[::ffff:127.0.0.1]/a",
            "https://2130706433/a",
            "not a url",
            "file:///etc/passwd",
        ] {
            assert!(public(bad).is_err(), "{bad}");
        }
        // On the main listener a callback may be on this machine, over http
        // only there; credentials are still refused.
        assert!(local("http://127.0.0.1:8080/hook").is_ok());
        assert!(local("http://localhost:8080/hook").is_ok());
        assert!(local("https://192.168.1.1/hook").is_ok());
        assert!(local("http://192.168.1.1/hook").is_err());
        assert!(local("http://u:p@127.0.0.1/hook").is_err());
    }

    #[test]
    fn errors_never_repeat_the_address() {
        let secretish = "https://user:hunter2@hooks.example.com/token-abc#x";
        let e = check_url(secretish, false).unwrap_err();
        assert!(!e.contains("hunter2") && !e.contains("token-abc") && !e.contains("example"));
        let t = Temp::new();
        let mut params = sub_params(secretish);
        params["delivery"]["secret"] = json!("whsec_short");
        for result in [
            subscribe(&t.0, "claude", true, &params),
            subscribe(&t.0, "claude", true, &sub_params(secretish)),
        ] {
            let (_, message, data) = result.unwrap_err();
            assert!(!message.contains("hunter2") && !message.contains("token-abc"));
            assert!(!message.contains("whsec_"));
            assert!(data.is_none());
        }
    }

    #[test]
    fn a_subscription_is_verified_persisted_and_scoped_to_its_agent() {
        let t = Temp::new();
        let (url, rx) = receiver(200);
        let got = subscribe(&t.0, "claude", false, &sub_params(&url)).unwrap();
        let id = got["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("sub_"));
        assert!(got["refreshBefore"].as_str().unwrap().ends_with('Z'));
        assert_eq!(got["resultType"], "complete");
        // The handshake was signed and echoed.
        let hello = wait(&rx);
        assert!(hello.body.contains("\"verification\""));
        assert_eq!(hello.header("x-mcp-subscription-id"), id);
        assert!(hello.header("webhook-id").starts_with("msg_verification_"));
        let mut seen = HashSet::new();
        verify(
            SECRET,
            hello.header("webhook-id"),
            hello.header("webhook-timestamp"),
            hello.header("webhook-signature"),
            hello.body.as_bytes(),
            unix_now(),
            &mut seen,
        )
        .unwrap();

        // On disk, and it survives a reload; the secret is never in a reply.
        let subs = load(&t.0).unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!((subs[0].agent.as_str(), subs[0].local_ok), ("claude", true));
        assert!(!got.to_string().contains("whsec_"));
        assert!(!got.to_string().contains(&url));

        // The same key again refreshes it without a second handshake.
        let again = subscribe(&t.0, "claude", false, &sub_params(&url)).unwrap();
        assert_eq!(again["id"], id.as_str());
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        assert_eq!(load(&t.0).unwrap().len(), 1);

        // Another agent's messages are refused.
        let mut theirs = sub_params(&url);
        theirs["arguments"] = json!({ "agent": "grok" });
        assert_eq!(
            subscribe(&t.0, "claude", false, &theirs).unwrap_err().0,
            -32024
        );
        let mut own = sub_params(&url);
        own["arguments"] = json!({ "agent": "claude" });
        assert_eq!(
            subscribe(&t.0, "claude", false, &own).unwrap()["id"],
            id.as_str()
        );

        // Unsubscribing someone else's does nothing; one's own removes it.
        assert_eq!(
            unsubscribe(&t.0, "grok", false, &sub_params(&url)).unwrap(),
            json!({})
        );
        assert_eq!(load(&t.0).unwrap().len(), 1);
        unsubscribe(&t.0, "claude", false, &sub_params(&url)).unwrap();
        assert!(load(&t.0).unwrap().is_empty());
        unsubscribe(&t.0, "claude", false, &sub_params(&url)).unwrap();
    }

    #[test]
    fn ttl_is_clamped_and_null_means_no_expiry() {
        let t = Temp::new();
        let (url, _rx) = receiver(200);
        let mut p = sub_params(&url);
        p["ttlMs"] = json!(1);
        let short = subscribe(&t.0, "claude", false, &p).unwrap();
        assert!(load(&t.0).unwrap()[0].expires.unwrap() >= unix_now() + 59);
        assert!(short["refreshBefore"].is_string());
        p["ttlMs"] = Value::Null;
        assert!(subscribe(&t.0, "claude", false, &p).unwrap()["refreshBefore"].is_null());
        assert_eq!(load(&t.0).unwrap()[0].expires, None);
        p["ttlMs"] = json!("soon");
        assert_eq!(
            subscribe(&t.0, "claude", false, &p).unwrap_err().0,
            INVALID_PARAMS
        );
    }

    #[test]
    fn a_failed_handshake_stores_nothing() {
        let t = Temp::new();
        // Nothing listens on port 9.
        let (code, _, data) =
            subscribe(&t.0, "claude", false, &sub_params("http://127.0.0.1:9/x")).unwrap_err();
        assert_eq!(code, CALLBACK);
        assert!(data.unwrap()["reason"].is_string());
        assert!(load(&t.0).unwrap().is_empty());
    }

    #[test]
    fn bad_requests_are_invalid_params() {
        let t = Temp::new();
        let mut p = sub_params("https://hooks.example.com/x");
        p["name"] = json!("message.deleted");
        assert_eq!(
            subscribe(&t.0, "claude", true, &p).unwrap_err().0,
            INVALID_PARAMS
        );
        let mut p = sub_params("https://hooks.example.com/x");
        p["delivery"]["mode"] = json!("poll");
        assert_eq!(
            subscribe(&t.0, "claude", true, &p).unwrap_err().0,
            INVALID_PARAMS
        );
        let mut p = sub_params("https://hooks.example.com/x");
        p["arguments"] = json!({ "channel": "x" });
        assert_eq!(
            subscribe(&t.0, "claude", true, &p).unwrap_err().0,
            INVALID_PARAMS
        );
        // Through a door a local callback is refused before any call is made.
        let p = sub_params("http://127.0.0.1:9/x");
        assert_eq!(
            subscribe(&t.0, "claude", true, &p).unwrap_err().0,
            INVALID_PARAMS
        );
    }

    #[test]
    fn the_payload_is_a_pointer_without_the_text() {
        let p = payload(
            "evt_1",
            "claude",
            "messages/2026-12-18/x.md",
            "grok",
            "2026-12-18T00:00:00Z",
        );
        let data = p["data"].as_object().unwrap();
        let mut keys: Vec<&str> = data.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["agent", "at", "from", "message_id"]);
        assert_eq!(p["name"], EVENT);
        assert_eq!(p["eventId"], "evt_1");
    }

    fn subscribed(t: &Temp, agent: &str, status: u16) -> (Subscription, mpsc::Receiver<Got>) {
        let (url, rx) = receiver(status);
        subscribe(&t.0, agent, false, &sub_params(&url)).unwrap();
        wait(&rx); // the handshake
        let sub = load(&t.0)
            .unwrap()
            .into_iter()
            .find(|s| s.url == url)
            .unwrap();
        (sub, rx)
    }

    #[test]
    fn a_stored_message_is_delivered_signed_once_and_without_its_text() {
        let t = Temp::new();
        let s = t.store();
        let (sub, rx) = subscribed(&t, "claude", 200);
        let now = Utc::now();
        let sent = s
            .send_for(
                "grok",
                None,
                "claude",
                crate::store::Audience::Every,
                "the secret plan is zebra",
                None,
                &now,
            )
            .unwrap();
        let got = wait(&rx);
        assert!(!got.body.contains("zebra"));
        let body: Value = serde_json::from_str(&got.body).unwrap();
        assert_eq!(body["data"]["message_id"], sent.path.as_str());
        assert_eq!(body["data"]["agent"], "claude");
        assert_eq!(body["data"]["from"], "grok");
        assert_eq!(got.header("webhook-id"), body["eventId"].as_str().unwrap());
        assert_eq!(got.header("x-mcp-subscription-id"), sub.id);
        let mut seen = HashSet::new();
        verify(
            SECRET,
            got.header("webhook-id"),
            got.header("webhook-timestamp"),
            got.header("webhook-signature"),
            got.body.as_bytes(),
            unix_now(),
            &mut seen,
        )
        .unwrap();

        // Emitting the same message again sends nothing.
        let again = message_stored(&t.0, "claude", "grok", &sent.path, &now);
        assert!(again.is_empty());
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn only_the_recipients_subscriptions_fire() {
        let t = Temp::new();
        let s = t.store();
        let (_, claude) = subscribed(&t, "claude", 200);
        let (_, codex) = subscribed(&t, "codex", 200);
        let now = Utc::now();
        s.send_for(
            "grok",
            None,
            "claude",
            crate::store::Audience::Every,
            "hi",
            None,
            &now,
        )
        .unwrap();
        wait(&claude);
        assert!(codex.recv_timeout(Duration::from_millis(300)).is_err());
        // A message to everyone reaches every subscriber but the sender.
        let all = s
            .send_for(
                "claude",
                None,
                EVERYONE,
                crate::store::Audience::Every,
                "all",
                None,
                &now,
            )
            .unwrap();
        assert!(wait(&codex).body.contains(&all.path));
        assert!(claude.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn expired_subscriptions_do_not_fire() {
        let t = Temp::new();
        let (mut sub, rx) = subscribed(&t, "claude", 200);
        sub.expires = Some(unix_now() - 1);
        save(&t.0, &[sub]).unwrap();
        assert!(message_stored(&t.0, "claude", "grok", "messages/x.md", &Utc::now()).is_empty());
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn a_failing_endpoint_never_fails_the_message() {
        let t = Temp::new();
        let (mut sub, _rx) = subscribed(&t, "claude", 200);
        // The endpoint then disappears: storing still works.
        sub.url = "http://127.0.0.1:9/gone".into();
        save(&t.0, &[sub]).unwrap();
        let s = t.store();
        let sent = s.send_for(
            "grok",
            None,
            "claude",
            crate::store::Audience::Every,
            "x",
            None,
            &Utc::now(),
        );
        assert!(sent.is_ok());
    }

    #[test]
    fn a_410_removes_the_subscription() {
        let t = Temp::new();
        let (_, rx) = subscribed(&t, "claude", 410);
        for h in message_stored(&t.0, "claude", "grok", "messages/a.md", &Utc::now()) {
            h.join().unwrap();
        }
        wait(&rx);
        assert!(load(&t.0).unwrap().is_empty());
    }

    #[test]
    fn a_door_subscription_never_connects_inside_whatever_the_name_resolves_to() {
        // The address check runs again at connect time, after DNS, so a name
        // that later resolves to this machine is not reached.
        let (url, rx) = receiver(200);
        let sub = Subscription {
            id: "sub_x".into(),
            agent: "claude".into(),
            url,
            secret: SECRET.into(),
            expires: None,
            local_ok: false,
            rev: "r1".into(),
        };
        assert!(matches!(post(&sub, "evt_x", b"{}"), Err(Failure::Retry(_))));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn a_redirect_is_not_followed() {
        let (url, rx) = receiver(302);
        let sub = Subscription {
            id: "sub_y".into(),
            agent: "claude".into(),
            url,
            secret: SECRET.into(),
            expires: None,
            local_ok: true,
            rev: "r1".into(),
        };
        assert!(matches!(post(&sub, "evt_y", b"{}"), Err(Failure::Fatal(_))));
        wait(&rx);
        // Nothing went to where the redirect pointed: that would have failed
        // as a transport error (Retry), not ended at the 302.
    }

    #[test]
    fn too_many_subscriptions_are_refused() {
        let t = Temp::new();
        let subs: Vec<Subscription> = (0..MAX_PER_AGENT)
            .map(|i| Subscription {
                id: format!("sub_{i}"),
                agent: "claude".into(),
                url: format!("https://h{i}.example.com/"),
                secret: SECRET.into(),
                expires: None,
                local_ok: false,
                rev: "r1".into(),
            })
            .collect();
        save(&t.0, &subs).unwrap();
        let (url, _rx) = receiver(200);
        assert_eq!(
            subscribe(&t.0, "claude", false, &sub_params(&url))
                .unwrap_err()
                .0,
            EXHAUSTED
        );
        // Another agent is not held to claude's count.
        assert!(subscribe(&t.0, "codex", false, &sub_params(&url)).is_ok());
    }

    fn sub(i: usize) -> Subscription {
        Subscription {
            id: format!("sub_{i}"),
            agent: "claude".into(),
            url: format!("https://h{i}.example.com/"),
            secret: SECRET.into(),
            expires: None,
            local_ok: false,
            rev: "r1".into(),
        }
    }

    #[test]
    fn oauth_event_delivery_selection_and_signature_without_network() {
        let t = Temp::new();
        let now = unix_now();
        let mut target = sub(1);
        target.agent = "chatgpt".into();
        let mut expired = sub(2);
        expired.agent = "chatgpt".into();
        expired.expires = Some(now);
        let other = sub(3);
        save(&t.0, &[target.clone(), expired, other]).unwrap();
        let selected = recipients(&t.0, "chatgpt", "claude", now);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, target.id);
        assert!(!selected[0].local_ok);
        let message_id = "messages/fixture.md";
        let id = event_id(&target.id, message_id);
        assert!(claim(&t.0, &id));
        assert!(!claim(&t.0, &id));
        let body = payload(&id, "chatgpt", message_id, "claude", &iso(now)).to_string();
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["name"], EVENT);
        let signature = sign(&secret_key(SECRET).unwrap(), &id, now, body.as_bytes());
        let mut seen = std::collections::HashSet::new();
        verify(
            SECRET,
            &id,
            &now.to_string(),
            &signature,
            body.as_bytes(),
            now,
            &mut seen,
        )
        .unwrap();
        assert!(verify(
            SECRET,
            &id,
            &now.to_string(),
            &signature,
            body.as_bytes(),
            now,
            &mut seen
        )
        .is_err());
    }

    #[test]
    fn concurrent_changes_are_all_kept() {
        let t = Temp::new();
        let threads: Vec<_> = (0..16)
            .map(|i| {
                let root = t.0.clone();
                std::thread::spawn(move || {
                    update(&root, |subs| {
                        subs.push(sub(i));
                        Ok(())
                    })
                    .unwrap()
                })
            })
            .collect();
        for h in threads {
            h.join().unwrap();
        }
        let mut ids: Vec<String> = load(&t.0).unwrap().into_iter().map(|s| s.id).collect();
        ids.sort();
        let mut want: Vec<String> = (0..16).map(|i| format!("sub_{i}")).collect();
        want.sort();
        assert_eq!(ids, want);
        // No temporary file is left behind.
        let left: Vec<_> = fs::read_dir(dir(&t.0))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty());
    }

    #[test]
    fn a_damaged_subscriptions_file_is_never_written_over() {
        let t = Temp::new();
        // Missing: empty, and a change may create it.
        assert!(load(&t.0).unwrap().is_empty());
        let (url, _rx) = receiver(200);
        fs::create_dir_all(dir(&t.0)).unwrap();
        let mut good = json!([{ "id": "sub_0", "agent": "claude", "event": EVENT,
            "url": "https://h.example.com/", "secret": SECRET, "expires": null,
            "local_ok": false, "rev": "r1" }]);
        fs::write(file(&t.0), good.to_string()).unwrap();
        assert_eq!(load(&t.0).unwrap().len(), 1);

        let mut no_secret = good.clone();
        no_secret[0].as_object_mut().unwrap().remove("secret");
        let mut bad_expiry = good.clone();
        bad_expiry[0]["expires"] = json!("tomorrow");
        let mut half = good.clone();
        half.as_array_mut().unwrap().push(json!({ "id": "sub_1" }));
        good[0]["local_ok"] = json!("yes");
        for damaged in [
            "{ not json".to_string(),
            "{}".to_string(),
            no_secret.to_string(),
            bad_expiry.to_string(),
            half.to_string(),
            good.to_string(),
        ] {
            fs::write(file(&t.0), &damaged).unwrap();
            let e = load(&t.0).unwrap_err();
            assert!(!e.contains("whsec_") && !e.contains("example"));
            for refused in [
                subscribe(&t.0, "claude", false, &sub_params(&url)),
                unsubscribe(&t.0, "claude", false, &sub_params(&url)),
            ] {
                let (code, message, _) = refused.unwrap_err();
                assert_eq!(code, -32603);
                assert!(!message.contains("whsec_"));
            }
            // A 410 cleanup does not write over it either.
            let (gone, _gone_rx) = receiver(410);
            let mut s = sub(0);
            s.url = gone;
            s.local_ok = true;
            deliver(&t.0, &s, "evt_z", b"{}");
            assert_eq!(fs::read_to_string(file(&t.0)).unwrap(), damaged);
            // And nothing is delivered from it.
            assert!(
                message_stored(&t.0, "claude", "grok", "messages/d.md", &Utc::now()).is_empty()
            );
        }
    }

    #[test]
    fn a_late_410_does_not_remove_a_newer_subscription() {
        let t = Temp::new();
        let (old, rx) = subscribed(&t, "claude", 410);
        // Subscribed again since (a refresh), then a delivery made for the
        // older revision comes back 410.
        subscribe(&t.0, "claude", false, &sub_params(&old.url)).unwrap();
        let newer = load(&t.0).unwrap();
        assert_eq!(newer.len(), 1);
        assert_ne!(newer[0].rev, old.rev);
        deliver(&t.0, &old, "evt_old", b"{}");
        wait(&rx);
        assert_eq!(load(&t.0).unwrap(), newer);
        // The 410 for the current revision removes it.
        deliver(&t.0, &newer[0], "evt_new", b"{}");
        wait(&rx);
        assert!(load(&t.0).unwrap().is_empty());
    }

    #[test]
    fn delivery_mode_must_be_webhook() {
        let t = Temp::new();
        let (url, _rx) = receiver(200);
        for mode in [None, Some(Value::Null), Some(json!(1)), Some(json!("poll"))] {
            let mut p = sub_params(&url);
            match mode {
                None => {
                    p["delivery"].as_object_mut().unwrap().remove("mode");
                }
                Some(m) => p["delivery"]["mode"] = m,
            }
            assert_eq!(
                subscribe(&t.0, "claude", false, &p).unwrap_err().0,
                INVALID_PARAMS,
                "{p}"
            );
        }
        assert!(load(&t.0).unwrap().is_empty());
        // Unsubscribe may leave the mode out, but not name another.
        let mut p = sub_params(&url);
        p["delivery"].as_object_mut().unwrap().remove("mode");
        assert!(unsubscribe(&t.0, "claude", false, &p).is_ok());
        p["delivery"]["mode"] = json!("poll");
        assert_eq!(
            unsubscribe(&t.0, "claude", false, &p).unwrap_err().0,
            INVALID_PARAMS
        );
    }

    #[test]
    fn old_delivered_claims_are_pruned_and_recent_ones_kept() {
        let t = Temp::new();
        assert!(claim(&t.0, "evt_old"));
        assert!(claim(&t.0, "evt_new"));
        let claims = dir(&t.0).join("delivered");
        let eight_days = Duration::from_secs(8 * 24 * 3600);
        fs::OpenOptions::new()
            .write(true)
            .open(claims.join("evt_old"))
            .unwrap()
            .set_modified(SystemTime::now() - eight_days)
            .unwrap();
        prune_claims(&t.0, SystemTime::now());
        assert!(!claims.join("evt_old").exists());
        // A recent claim still stops a second send.
        assert!(!claim(&t.0, "evt_new"));
        // Emitting prunes too.
        fs::OpenOptions::new()
            .write(true)
            .open(claims.join("evt_new"))
            .unwrap()
            .set_modified(SystemTime::now() - eight_days)
            .unwrap();
        message_stored(&t.0, "claude", "grok", "messages/p.md", &Utc::now());
        assert!(!claims.join("evt_new").exists());
    }
}
