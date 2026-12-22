//! One optional MCP server on this machine whose tools chosen agents may use
//! through lucid-dream, so a cloud agent needs no second address or sign-in.
//!
//! Off unless `<root>/.lucid/upstream.json` exists. It names the agents and
//! the tools; everything else is refused, at the call and not only in the
//! list. The file is re-read each time, so a change takes effect at once.
//! Nothing that passes through is stored or logged.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

/// Kept short: a stopped or slow upstream must not hold up the tool list.
const LIST_TIMEOUT: Duration = Duration::from_secs(2);
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// What a tool's definition may carry. The rest, such as `_meta`, is
/// lucid-dream's own to say.
const TOOL_FIELDS: [&str; 6] = [
    "name",
    "title",
    "description",
    "inputSchema",
    "outputSchema",
    "annotations",
];

struct Upstream {
    name: String,
    url: String,
    token_file: Option<PathBuf>,
    agents: Vec<String>,
    tools: Vec<String>,
}

fn path(root: &Path) -> PathBuf {
    root.join(".lucid").join("upstream.json")
}

/// The settings, `None` when there are none. An error never quotes the file.
fn load(root: &Path) -> Result<Option<Upstream>, &'static str> {
    let text = match fs::read_to_string(path(root)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("cannot be read"),
    };
    let entry: Value = serde_json::from_str(&text).map_err(|_| "is not JSON")?;
    let names = |key: &str| -> Option<Vec<String>> {
        entry[key]
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect()
    };
    let url = entry["url"].as_str().ok_or("has no url")?;
    if !on_this_machine(url) {
        return Err("needs a url like http://127.0.0.1:<port>/mcp");
    }
    let token_file = match &entry["token_file"] {
        Value::Null => None,
        Value::String(file) => Some(PathBuf::from(file)),
        _ => return Err("has a token_file that is not a path"),
    };
    Ok(Some(Upstream {
        name: entry["name"].as_str().ok_or("has no name")?.to_string(),
        url: url.to_string(),
        token_file,
        agents: names("agents").ok_or("needs a list of agents")?,
        tools: names("tools").ok_or("needs a list of tools")?,
    }))
}

/// Plain HTTP to a loopback address. A name, even `localhost`, could resolve
/// to somewhere else.
fn on_this_machine(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "http"
            && match u.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            }
    })
}

/// The upstream, if `who` may use it.
fn allowed(root: &Path, who: &str) -> Option<Upstream> {
    match load(root) {
        Ok(found) => found.filter(|u| u.agents.iter().any(|agent| agent == who)),
        Err(why) => {
            eprintln!("lucid-dream: .lucid/upstream.json {why}; no upstream tools are offered");
            None
        }
    }
}

/// The definitions of the upstream tools `who` may call. None when the
/// upstream does not answer, and never one with the name of a `built_in`.
pub fn tools(root: &Path, who: &str, built_in: &[Value]) -> Vec<Value> {
    let Some(upstream) = allowed(root, who) else {
        return Vec::new();
    };
    let reply = match upstream.ask("tools/list", json!({}), LIST_TIMEOUT) {
        Ok(reply) => reply,
        Err(why) => {
            eprintln!("lucid-dream: upstream tools left out of the list: {why}");
            return Vec::new();
        }
    };
    let theirs = reply["tools"].as_array().cloned().unwrap_or_default();
    let mut offered: Vec<Value> = Vec::new();
    for tool in theirs {
        let taken = |list: &[Value]| list.iter().any(|t| t["name"] == tool["name"]);
        if !upstream.tools.iter().any(|name| tool["name"] == **name)
            || taken(built_in)
            || taken(&offered)
        {
            continue;
        }
        offered.push(
            TOOL_FIELDS
                .iter()
                .filter_map(|key| Some((key.to_string(), tool.get(key)?.clone())))
                .collect(),
        );
    }
    offered
}

/// Pass one tool call on. `None` when `who` may not call it, so the caller
/// answers as for a tool that does not exist. Built-in tools are matched
/// before this is asked. Never tried twice: the first may have taken effect.
pub fn call(root: &Path, who: &str, tool: &str, arguments: &Value) -> Option<Value> {
    let upstream = allowed(root, who).filter(|u| u.tools.iter().any(|name| name == tool))?;
    let arguments = match arguments {
        Value::Null => json!({}),
        given => given.clone(),
    };
    let params = json!({ "name": tool, "arguments": arguments });
    Some(
        upstream
            .ask("tools/call", params, CALL_TIMEOUT)
            .unwrap_or_else(|why| {
                eprintln!("lucid-dream: upstream call to {tool} failed: {why}");
                json!({ "content": [{ "type": "text", "text": why }], "isError": true })
            }),
    )
}

impl Upstream {
    /// One request, and its JSON-RPC result. An error says nothing about the
    /// address, the token or where the token is kept.
    fn ask(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let name = &self.name;
        let token = match &self.token_file {
            Some(file) => Some(
                fs::read_to_string(file)
                    .map(|text| text.trim().to_string())
                    .ok()
                    .filter(|token| !token.is_empty())
                    .ok_or(format!("{name} is not set up: its token cannot be read"))?,
            ),
            None => None,
        };
        let unsure = "If this was a change, check whether it was made before trying again.";
        // No redirects: one could carry the token off this machine.
        let agent = ureq::AgentBuilder::new()
            .timeout(timeout)
            .redirects(0)
            .build();
        let mut request = agent
            .post(&self.url)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        if let Some(token) = &token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let text = match request.send_string(&body.to_string()) {
            Ok(response) if response.status() == 200 => response
                .into_string()
                .map_err(|_| format!("{name} did not finish its answer in time. {unsure}"))?,
            Ok(response) => {
                return Err(format!(
                    "{name} answered HTTP {}. {unsure}",
                    response.status()
                ))
            }
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!("{name} answered HTTP {code}. {unsure}"))
            }
            // Not the error's own text: it can include the address.
            Err(ureq::Error::Transport(t)) if t.kind() == ureq::ErrorKind::ConnectionFailed => {
                return Err(format!(
                    "{name} is not running or not reachable. Nothing was changed."
                ))
            }
            Err(ureq::Error::Transport(_)) => {
                return Err(format!("{name} did not answer in time. {unsure}"))
            }
        };
        let mut reply: Value = serde_json::from_str(&text)
            .map_err(|_| format!("{name} gave an answer that is not JSON. {unsure}"))?;
        // Both sides as serde_json writes them, so an escape cannot hide it.
        let holds = |token: String| {
            let written = json!(token).to_string();
            reply.to_string().contains(&written[1..written.len() - 1])
        };
        if token.is_some_and(holds) {
            return Err(format!(
                "{name}'s answer was withheld: it held a secret. {unsure}"
            ));
        }
        if let Some(message) = reply["error"]["message"].as_str() {
            return Err(format!("{name} refused: {message}"));
        }
        match reply.get_mut("result").map(Value::take) {
            Some(result @ Value::Object(_)) => Ok(result),
            _ => Err(format!("{name} gave an answer with no result. {unsure}")),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::mcp;
    use crate::store::tests::Temp;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    const TOKEN: &str = "upstream-secret-0123456789";

    type Reply = fn(&Value) -> (&'static str, String);

    /// An upstream that answers every request with `reply(message)`, as
    /// (status line, body), after `delay`. Returns its URL and what it was
    /// sent, whole.
    pub fn serve(
        delay: Duration,
        reply: impl Fn(&Value) -> (&'static str, String) + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).to_string();
                    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
                    if let Ok(message) = serde_json::from_str::<Value>(body) {
                        log.lock().unwrap().push(text);
                        break message;
                    }
                    if n == 0 {
                        break Value::Null;
                    }
                };
                std::thread::sleep(delay);
                let (status, text) = reply(&body);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        (url, seen)
    }

    /// Four tools, one of them named like a built-in, and calls that answer
    /// with the tool's name.
    pub fn todo_list(message: &Value) -> (&'static str, String) {
        let tool = |name: &str| json!({ "name": name, "description": "theirs", "_meta": "x", "inputSchema": { "type": "object" } });
        let result = match message["method"].as_str() {
            Some("tools/list") => {
                json!({ "tools": [tool("add_item"), tool("search"), tool("wipe"), tool("add_item"), tool("list_items")] })
            }
            _ => json!({ "content": [{ "type": "text",
                "text": format!("did {}", message["params"]["name"].as_str().unwrap()) }] }),
        };
        (
            "200 OK",
            json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }).to_string(),
        )
    }

    /// Offer add_item, list_items and (wrongly) search to chatgpt.
    pub fn configure(root: &Path, url: &str) {
        let token = root.join("upstream-token");
        fs::write(&token, format!("{TOKEN}\n")).unwrap();
        write(
            root,
            &json!({ "name": "todo", "url": url, "token_file": token,
            "agents": ["chatgpt"], "tools": ["add_item", "list_items", "search"] }),
        );
    }

    fn write(root: &Path, settings: &Value) {
        fs::create_dir_all(root.join(".lucid")).unwrap();
        fs::write(path(root), settings.to_string()).unwrap();
    }

    fn rpc(t: &Temp, who: &str, method: &str, params: Value) -> Value {
        let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        mcp::handle_from(&t.store(), who, true, false, &msg).unwrap()
    }

    fn names(t: &Temp, who: &str) -> Vec<String> {
        rpc(t, who, "tools/list", json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn run(t: &Temp, who: &str, tool: &str) -> Value {
        rpc(
            t,
            who,
            "tools/call",
            json!({ "name": tool, "arguments": { "title": "milk", "query": "said_by" } }),
        )
    }

    fn unknown(reply: &Value, tool: &str) -> bool {
        reply["error"]["message"] == format!("unknown tool: {tool}")
    }

    #[test]
    fn off_without_settings() {
        let t = Temp::new();
        assert_eq!(names(&t, "chatgpt").len(), 11);
        assert!(unknown(&run(&t, "chatgpt", "add_item"), "add_item"));
    }

    #[test]
    fn an_allowed_agent_lists_and_calls_only_the_allowed_tools() {
        let t = Temp::new();
        let (url, seen) = serve(Duration::ZERO, todo_list);
        configure(&t.0, &url);
        let names = names(&t, "chatgpt");
        assert_eq!(names.len(), 13, "{names:?}");
        assert_eq!(names[11..], ["add_item", "list_items"]);
        let done = run(&t, "chatgpt", "add_item");
        assert_eq!(done["result"]["content"][0]["text"], "did add_item");
        let sent = seen.lock().unwrap().last().unwrap().clone();
        assert!(sent.contains(&format!("Authorization: Bearer {TOKEN}\r\n")));
        assert!(sent.contains(r#""name":"add_item""#) && sent.contains(r#""title":"milk""#));
        // Offered by the upstream, but not on the list of allowed tools.
        let before = seen.lock().unwrap().len();
        assert!(unknown(&run(&t, "chatgpt", "wipe"), "wipe"));
        assert_eq!(seen.lock().unwrap().len(), before);
    }

    #[test]
    fn any_other_agent_neither_sees_nor_calls_them() {
        let t = Temp::new();
        let (url, seen) = serve(Duration::ZERO, todo_list);
        configure(&t.0, &url);
        for who in ["muse", "grok", "claude", "local", "ChatGPT"] {
            assert_eq!(names(&t, who).len(), 11, "{who}");
            assert!(unknown(&run(&t, who, "add_item"), "add_item"), "{who}");
        }
        // Over stdio an agent only says who it is, so the name opens nothing.
        let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": { "name": "add_item", "arguments": {} } });
        let claimed = mcp::handle(&t.store(), "chatgpt", &msg).unwrap();
        assert!(unknown(&claimed, "add_item"));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_built_in_tool_is_never_shadowed() {
        let t = Temp::new();
        let (url, seen) = serve(Duration::ZERO, todo_list);
        configure(&t.0, &url);
        let list = rpc(&t, "chatgpt", "tools/list", json!({}));
        let search: Vec<&Value> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool["name"] == "search")
            .collect();
        assert_eq!(search.len(), 1);
        assert_ne!(search[0]["description"], "theirs");
        let before = seen.lock().unwrap().len();
        let found = run(&t, "chatgpt", "search");
        assert!(found["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("notes/rust.md"));
        assert_eq!(seen.lock().unwrap().len(), before);
    }

    #[test]
    fn a_stopped_upstream_leaves_memory_working() {
        let t = Temp::new();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        configure(&t.0, &format!("http://127.0.0.1:{port}/mcp"));
        assert_eq!(names(&t, "chatgpt").len(), 11);
        assert_eq!(run(&t, "chatgpt", "index")["result"]["isError"], false);
        let failed = run(&t, "chatgpt", "add_item")["result"].clone();
        assert_eq!(failed["isError"], true);
        let said = failed["content"][0]["text"].as_str().unwrap();
        assert!(said.starts_with("todo "), "{said}");
        assert!(!said.contains("127.0.0.1"), "{said}");
    }

    #[test]
    fn a_slow_upstream_is_given_up_on_and_asked_once() {
        let t = Temp::new();
        let (url, seen) = serve(CALL_TIMEOUT + Duration::from_secs(2), todo_list);
        configure(&t.0, &url);
        let start = Instant::now();
        let failed = run(&t, "chatgpt", "add_item")["result"].clone();
        assert!(start.elapsed() < CALL_TIMEOUT + Duration::from_secs(2));
        assert_eq!(failed["isError"], true);
        let said = failed["content"][0]["text"].as_str().unwrap();
        assert!(said.contains("did not answer in time"), "{said}");
        assert!(said.contains("check whether it was made"), "{said}");
        assert_eq!(seen.lock().unwrap().len(), 1);
        let start = Instant::now();
        assert_eq!(names(&t, "chatgpt").len(), 11);
        assert!(start.elapsed() < LIST_TIMEOUT + Duration::from_secs(2));
    }

    #[test]
    fn no_error_shows_the_token() {
        let replies: [Reply; 7] = [
            |_| ("401 Unauthorized", format!("bad token {TOKEN}")),
            |_| ("200 OK", format!("not json {TOKEN}")),
            |_| {
                (
                    "200 OK",
                    json!({ "error": { "message": format!("bad {TOKEN}") } }).to_string(),
                )
            },
            |_| {
                (
                    "200 OK",
                    json!({ "result": { "content": [{ "text": TOKEN }] } }).to_string(),
                )
            },
            // JSON, but no JSON-RPC reply at all.
            |_| ("200 OK", "[]".to_string()),
            // The same token with one character escaped.
            |_| {
                let hidden = TOKEN.replacen('0', "\\u0030", 1);
                (
                    "200 OK",
                    format!(r#"{{"error":{{"message":"bad {hidden}"}}}}"#),
                )
            },
            |_| {
                (
                    "302 Found\r\nLocation: http://192.0.2.1/",
                    TOKEN.to_string(),
                )
            },
        ];
        for reply in replies {
            let t = Temp::new();
            let (url, _) = serve(Duration::ZERO, reply);
            configure(&t.0, &url);
            // The log line is this same text after the tool's name.
            let failed = run(&t, "chatgpt", "add_item");
            assert_eq!(failed["result"]["isError"], true, "{failed}");
            assert!(!failed.to_string().contains(TOKEN), "{failed}");
            assert_eq!(names(&t, "chatgpt").len(), 11);
        }
        // Nor where it is kept, when it cannot be read.
        let t = Temp::new();
        configure(&t.0, "http://127.0.0.1:9/mcp");
        fs::remove_file(t.0.join("upstream-token")).unwrap();
        let failed = run(&t, "chatgpt", "add_item").to_string();
        assert!(failed.contains("token cannot be read"), "{failed}");
        assert!(!failed.contains("upstream-token"), "{failed}");
    }

    #[test]
    fn only_a_loopback_address_is_taken() {
        for good in ["http://127.0.0.1:7885/mcp", "http://[::1]:7885/mcp"] {
            assert!(on_this_machine(good), "{good}");
        }
        for bad in [
            "https://example.com/mcp",
            "http://192.168.1.5:7885/mcp",
            "http://localhost:7885/mcp",
            "http://127.0.0.1@example.com/mcp",
            "http://127.0.0.1.example.com/mcp",
            "file:///etc/passwd",
            "",
        ] {
            assert!(!on_this_machine(bad), "{bad}");
        }
        // Broken settings offer nothing and break nothing.
        let t = Temp::new();
        write(
            &t.0,
            &json!({ "name": "todo", "url": "http://192.0.2.1/mcp",
            "agents": ["chatgpt"], "tools": ["add_item"] }),
        );
        assert_eq!(names(&t, "chatgpt").len(), 11);
        assert!(unknown(&run(&t, "chatgpt", "add_item"), "add_item"));
        fs::write(path(&t.0), "{").unwrap();
        assert_eq!(names(&t, "chatgpt").len(), 11);
    }
}
