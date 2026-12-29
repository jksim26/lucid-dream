//! The browsing page at `/view`: the owner reads the memory in a browser.
//!
//! Read-only: the only things it takes are a sign-in code and a sign-out. It
//! is rendered here, with no script and nothing loaded from elsewhere. The
//! owner signs in with a one-time code made by `lucid-dream view`, on the
//! machine that holds the memory; no agent token is ever typed into a
//! browser. Notes are written by agents, so their text is treated as
//! untrusted: HTML in it is shown as text, and links lead only to other
//! pages here or to plain web addresses.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd};
use serde_json::{json, Value};

use crate::handoff::{self, State};
use crate::oauth::{escape, random};
use crate::store::{is_deep, Seal, Store, StoreError, INDEX, LESSONS};
use crate::util::{sha256_hex, unix_now};

/// The name its sign-in codes are made under (see `pair`).
pub const WHO: &str = "viewer";
pub const COOKIE: &str = "lucid_view";
const SESSION_SECS: i64 = 30 * 24 * 3600;
/// Files shown in one folder's list.
const MAX_FILES: usize = 300;
const MAX_LINES: usize = 1000;
const SEARCH_LINES: usize = 100;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The folders with a list, and what each is called on the page.
const FOLDERS: [(&str, &str); 9] = [
    ("wiki", "Wiki"),
    ("notes", "Notes"),
    ("personal", "Personal"),
    ("inbox", "Inbox"),
    ("handoffs", "Hand-offs"),
    ("digest", "Digests"),
    ("messages", "Messages"),
    ("logs", "Logs"),
    ("archive", "Archive"),
];

// ------------------------------------------------------------- sessions --

fn sessions_file(root: &Path) -> PathBuf {
    root.join(".lucid").join("view.json")
}

/// Signed-in browsers, as (hash of the cookie's value, when it expires).
fn sessions(root: &Path) -> Vec<(String, i64)> {
    let saved = fs::read_to_string(sessions_file(root)).unwrap_or_default();
    let saved: Value = serde_json::from_str(&saved).unwrap_or(Value::Null);
    let now = unix_now();
    saved
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| Some((s["hash"].as_str()?.to_string(), s["expires"].as_i64()?)))
        .filter(|(_, expires)| *expires > now)
        .collect()
}

fn save(root: &Path, sessions: &[(String, i64)]) -> std::io::Result<()> {
    let list: Vec<Value> = sessions
        .iter()
        .map(|(hash, expires)| json!({ "hash": hash, "expires": expires }))
        .collect();
    let path = sessions_file(root);
    let part = path.with_extension("json.part");
    fs::write(&part, Value::Array(list).to_string())?;
    fs::rename(part, path)
}

/// Exchange a one-time code for a cookie value, if the code is right.
pub fn sign_in(root: &Path, code: &str) -> Option<String> {
    let _gate = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !crate::pair::consume_login(root, WHO, code) {
        return None;
    }
    let value = random("");
    let mut all = sessions(root);
    all.push((sha256_hex(value.as_bytes()), unix_now() + SESSION_SECS));
    save(root, &all).ok()?;
    Some(value)
}

/// End one browser's session, or with `None` every one.
pub fn sign_out(root: &Path, value: Option<&str>) -> std::io::Result<()> {
    let _gate = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = sessions(root);
    match value.map(|v| sha256_hex(v.as_bytes())) {
        Some(hash) => all.retain(|(h, _)| *h != hash),
        None => all.clear(),
    }
    save(root, &all)
}

pub fn signed_in(root: &Path, value: &str) -> bool {
    let hash = sha256_hex(value.as_bytes());
    sessions(root).iter().any(|(h, _)| *h == hash)
}

/// The `Set-Cookie` value. `secure` when the browser came over HTTPS.
pub fn cookie(value: &str, secure: bool) -> String {
    let age = if value.is_empty() { 0 } else { SESSION_SECS };
    let secure = if secure { "; Secure" } else { "" };
    format!("{COOKIE}={value}; Path=/view; Max-Age={age}; HttpOnly; SameSite=Lax{secure}")
}

// ---------------------------------------------------------------- pages --

/// What the page keeps back. The owner is reading, so nothing personal is;
/// `sealed` is for records on a page the internet reaches.
fn seal(sealed: bool) -> Seal {
    Seal {
        records: sealed,
        personal: false,
    }
}

const STYLE: &str = "\
:root{color-scheme:light dark;--ink:#1f2328;--soft:#626a73;--line:#d9dde1;--paper:#fff;--tint:#f4f5f6;--link:#0a58a8}\
@media(prefers-color-scheme:dark){:root{--ink:#e4e6e8;--soft:#9aa3ab;--line:#33393f;--paper:#15181b;--tint:#1e2327;--link:#7db7f0}}\
*{box-sizing:border-box}body{margin:0;font:16px/1.6 system-ui,sans-serif;color:var(--ink);background:var(--paper)}\
a{color:var(--link)}header{border-bottom:1px solid var(--line);padding:.75rem 1rem}\
header nav,header form.find{max-width:52rem;margin:0 auto}main{max-width:54rem;margin:0 auto}\
nav{display:flex;flex-wrap:wrap;gap:.25rem 1rem;align-items:center}nav a{text-decoration:none;padding:.25rem 0}\
nav a[aria-current]{color:var(--ink);font-weight:600;border-bottom:2px solid currentColor}\
nav form{margin-left:auto}header form.find{display:flex;gap:.5rem;margin-top:.5rem}\
input[type=search],input[type=text]{font:inherit;color:inherit;background:var(--paper);border:1px solid var(--line);border-radius:4px;padding:.5rem;width:100%;min-width:0}\
button{font:inherit;color:inherit;background:var(--tint);border:1px solid var(--line);border-radius:4px;padding:.4rem .8rem;cursor:pointer}\
main{padding:1.5rem 1rem 4rem;overflow-wrap:anywhere}h1{font-size:1.5rem;line-height:1.25}h2{font-size:1.2rem;margin-top:2rem}\
.soft{color:var(--soft);font-size:.875rem}.problem{color:#b42318}\
ul.files{list-style:none;padding:0}ul.files li{padding:.6rem 0;border-bottom:1px solid var(--line)}\
code,pre{font:.875em/1.5 ui-monospace,monospace;background:var(--tint);border-radius:3px}code{padding:0 .25em}\
pre{padding:.75rem;overflow:auto;white-space:pre-wrap}pre code{padding:0}\
table{border-collapse:collapse;display:block;overflow-x:auto}th,td{border:1px solid var(--line);padding:.35rem .6rem;text-align:left;vertical-align:top}\
blockquote{margin:0;padding-left:1rem;border-left:3px solid var(--line);color:var(--soft)}";

fn document(title: &str, head: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"robots\" content=\"noindex\"><title>{} · lucid-dream</title>\
         <style>{STYLE}</style></head><body>{head}<main>{body}</main></body></html>",
        escape(title)
    )
}

/// A page with the menu. `here` is the menu entry it belongs to.
fn page(title: &str, here: &str, query: &str, body: &str) -> String {
    let link = |to: &str, name: &str, key: &str| {
        let current = if key == here {
            " aria-current=\"page\""
        } else {
            ""
        };
        format!("<a href=\"{to}\"{current}>{name}</a>")
    };
    let mut menu = link("/view", "Memory", INDEX);
    menu.push_str(&link(&href(LESSONS), "Lessons", LESSONS));
    for (folder, name) in FOLDERS {
        menu.push_str(&link(&format!("/view/dir/{folder}"), name, folder));
    }
    let head = format!(
        "<header><nav aria-label=\"Memory\">{menu}\
         <form method=\"post\" action=\"/view/out\"><button>Sign out</button></form></nav>\
         <form class=\"find\" action=\"/view/search\" role=\"search\">\
         <input type=\"search\" name=\"q\" aria-label=\"Search the memory\" \
         placeholder=\"Search\" value=\"{}\"><button>Search</button></form></header>",
        escape(query)
    );
    document(title, &head, body)
}

pub fn login_page(problem: bool) -> String {
    let problem = if problem {
        "<p class=\"problem\" role=\"alert\">That code is wrong, used or expired. Make a new one.</p>"
    } else {
        ""
    };
    let body = format!(
        "<h1>Read your shared memory</h1>\
         <p>On the machine that holds the memory, run <code>lucid-dream view --root &lt;dir&gt;</code> \
         and type the code it prints. A code works once; this browser then stays signed in for \
         30 days.</p>{problem}<form method=\"post\" action=\"/view\">\
         <p><label>Code<br><input type=\"text\" name=\"code\" autocomplete=\"one-time-code\" \
         autocapitalize=\"characters\" spellcheck=\"false\" required autofocus></label></p>\
         <button>Sign in</button></form>"
    );
    document("Sign in", "", &body)
}

pub fn not_found(what: &str) -> String {
    let body = format!(
        "<h1>Not here</h1><p>{}</p><p><a href=\"/view\">Back to the memory</a></p>",
        escape(what)
    );
    page("Not here", "", "", &body)
}

/// The address of a file's page.
fn href(path: &str) -> String {
    let mut out = String::from("/view/page/");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The menu entry a file belongs to.
fn section(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

pub fn home(store: &Store) -> String {
    let index = store.read(INDEX).unwrap_or_default();
    let body = format!(
        "<p class=\"soft\">{}</p>{}",
        escape(&crate::dream::describe(store.root())),
        markdown(&index, INDEX)
    );
    page("Memory", INDEX, "", &body)
}

/// One file, from line `from` for one too long to show whole.
pub fn file(store: &Store, path: &str, sealed: bool, from: usize) -> Result<String, StoreError> {
    let here = section(path).to_string();
    let title = |text: &str| heading(text).unwrap_or_else(|| path.to_string());
    let whole = if from > 1 {
        Err(StoreError::TooLarge(String::new()))
    } else {
        store.read_as(path, seal(sealed))
    };
    let text = match whole {
        Ok(text) => text,
        Err(StoreError::TooLarge(_)) => {
            let text = store.read_lines(path, seal(sealed), from, MAX_LINES)?;
            let next = format!("{}?from={}", href(path), from.max(1) + MAX_LINES);
            let body = format!(
                "<h1>{0}</h1><p class=\"soft\">This file is long, so it is shown \
                 {MAX_LINES} lines at a time.</p><pre>{1}</pre><p><a href=\"{next}\">Next lines</a></p>",
                escape(path),
                escape(&text)
            );
            return Ok(page(path, &here, "", &body));
        }
        Err(e) => return Err(e),
    };
    let mut body = format!("<p class=\"soft\">{}</p>", escape(path));
    if path.ends_with(".md") {
        let (fields, rest) = split(&text);
        if !fields.is_empty() {
            let shown: Vec<String> = (fields.iter())
                .map(|(k, v)| format!("{}: {}", escape(&k.replace('_', " ")), escape(v)))
                .collect();
            body.push_str(&format!("<p class=\"soft\">{}</p>", shown.join(" · ")));
            // A hand-off's or note's title lives in its fields.
            if let Some((_, name)) = fields.iter().find(|(k, _)| k == "title") {
                body.push_str(&format!("<h1>{}</h1>", escape(name)));
            }
        }
        body.push_str(&markdown(rest, path));
    } else {
        body.push_str(&format!("<pre>{}</pre>", escape(&text)));
    }
    Ok(page(&title(&text), &here, "", &body))
}

/// The frontmatter's fields, and the text below it.
fn split(text: &str) -> (Vec<(String, String)>, &str) {
    let Some((head, rest)) = text
        .strip_prefix("---\n")
        .and_then(|t| t.split_once("\n---\n"))
    else {
        return (Vec::new(), text);
    };
    let fields = head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    (fields, rest)
}

/// What to call a file: its title or topic, else its first heading, else the
/// start of its first line of text.
fn heading(text: &str) -> Option<String> {
    let (fields, rest) = split(text);
    if let Some((_, name)) = fields.iter().find(|(k, _)| k == "title" || k == "topic") {
        return Some(name.clone());
    }
    let first = rest.lines().find(|line| !line.trim().is_empty())?;
    let first = first.trim_start_matches(['#', '-', '*', ' ']).trim();
    let short: String = first.chars().take(100).collect();
    (!short.is_empty()).then_some(short)
}

pub fn folder(store: &Store, dir: &str, sealed: bool) -> Option<String> {
    let (_, name) = FOLDERS.iter().find(|(folder, _)| *folder == dir)?;
    if dir == "handoffs" {
        return Some(page(name, dir, "", &hand_offs(store)));
    }
    let prefix = format!("{dir}/");
    let mut files: Vec<(String, PathBuf)> = store
        .searchable_files()
        .unwrap_or_default()
        .into_iter()
        .filter(|(path, real)| {
            path.starts_with(&prefix) && !(sealed && crate::store::is_record(real))
        })
        .collect();
    // Pages by name; what is dated, newest first.
    files.sort();
    if !matches!(dir, "wiki" | "notes" | "personal") {
        files.reverse();
    }
    let total = files.len();
    let mut body = format!("<h1>{name}</h1>");
    if total == 0 {
        body.push_str("<p>Nothing here yet.</p>");
    }
    if total > MAX_FILES {
        body.push_str(&format!(
            "<p class=\"soft\">The first {MAX_FILES} of {total} files. Search finds the rest.</p>"
        ));
    }
    body.push_str("<ul class=\"files\">");
    for (path, real) in files.into_iter().take(MAX_FILES) {
        let start = beginning(&real);
        let (fields, _) = split(&start);
        let get = |key: &str| {
            let found = fields.iter().find(|(k, _)| k == key);
            found.map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
        };
        let mut about = vec![path.clone()];
        if let Some(source) = get("source").or(get("from")) {
            about.push(match (get("said_by"), get("to")) {
                (Some(voice), _) if voice != source => {
                    format!("recorded by {source}, said by {voice}")
                }
                (_, Some(to)) => format!("from {source} to {to}"),
                _ => format!("by {source}"),
            });
        }
        if let Some(at) = get("at").or(get("updated")) {
            about.push(at.to_string());
        }
        body.push_str(&format!(
            "<li><a href=\"{}\">{}</a><br><span class=\"soft\">{}</span></li>",
            href(&path),
            escape(&heading(&start).unwrap_or_else(|| path.clone())),
            escape(&about.join(" · "))
        ));
    }
    body.push_str("</ul>");
    Some(page(name, dir, "", &body))
}

/// The first few thousand bytes of a file: enough for its fields and title.
fn beginning(path: &Path) -> String {
    use std::io::Read;
    let mut start = Vec::new();
    if let Ok(file) = fs::File::open(path) {
        let _ = file.take(4096).read_to_end(&mut start);
    }
    String::from_utf8_lossy(&start).into_owned()
}

fn hand_offs(store: &Store) -> String {
    let now = unix_now();
    let (done, open): (Vec<_>, Vec<_>) = handoff::all(store)
        .into_iter()
        .partition(|h| matches!(h.state, State::Done { .. }));
    let list = |found: &[handoff::Handoff], none: &str| {
        if found.is_empty() {
            return format!("<p>{none}</p>");
        }
        let rows: String = (found.iter().take(MAX_FILES))
            .map(|h| {
                let result = match h.state {
                    State::Done { .. } => format!(
                        " · <a href=\"{}\">result</a>",
                        href(&format!("handoffs/{}/done.md", h.id))
                    ),
                    _ => String::new(),
                };
                format!(
                    "<li><a href=\"{}\">{}</a><br><span class=\"soft\">{}{result}</span></li>",
                    href(&format!("handoffs/{}/task.md", h.id)),
                    escape(&h.title),
                    escape(&h.standing(now))
                )
            })
            .collect();
        format!("<ul class=\"files\">{rows}</ul>")
    };
    format!(
        "<h1>Hand-offs</h1>{}<h2>Done</h2>{}",
        list(&open, "Nothing is waiting or being worked on."),
        list(&done, "None finished yet.")
    )
}

/// `deep` also looks in the archive, logs, messages and hand-offs. The owner
/// is asking, so the gate that holds agents back does not apply.
pub fn search(store: &Store, query: &str, deep: bool, sealed: bool) -> String {
    let query = query.trim();
    let mut body = String::from("<h1>Search</h1>");
    let found = store.search_counted(query, "", SEARCH_LINES, deep, seal(sealed));
    match found {
        _ if query.is_empty() => body.push_str("<p>Type some words to look for.</p>"),
        Err(e) => body.push_str(&format!(
            "<p class=\"problem\">{}</p>",
            escape(&e.to_string())
        )),
        Ok(found) if found.hits.is_empty() => body.push_str("<p>No matches.</p>"),
        Ok(found) => {
            let mut last = String::new();
            for hit in &found.hits {
                if hit.path != last {
                    body.push_str(&format!(
                        "<h2><a href=\"{}\">{}</a></h2>",
                        href(&hit.path),
                        escape(&hit.path)
                    ));
                    last.clone_from(&hit.path);
                }
                let mark = if is_deep(&hit.path) { "" } else { "line " };
                body.push_str(&format!(
                    "<p>{}<br><span class=\"soft\">{mark}{}</span></p>",
                    escape(&hit.text),
                    hit.line
                ));
            }
            if found.left_out > 0 {
                body.push_str(&format!(
                    "<p class=\"soft\">{} more matching lines are not shown.</p>",
                    found.left_out
                ));
            }
        }
    }
    if !query.is_empty() && !deep {
        let q: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
        body.push_str(&format!(
            "<p><a href=\"/view/search?q={q}&amp;deep=1\">Also search the archive, logs, \
             messages and hand-offs</a></p>"
        ));
    }
    page("Search", "", query, &body)
}

// ------------------------------------------------------------- markdown --

/// Where a link in the file `at` leads: another page here, a web address, or
/// nowhere. Nothing else a note could name (`javascript:`, `data:`) passes.
fn link(at: &str, to: &str) -> Option<String> {
    let lower = to.to_ascii_lowercase();
    if ["https://", "http://", "mailto:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
    {
        return Some(to.to_string());
    }
    let path = to.split(['#', '?']).next().unwrap_or("");
    if path.is_empty() || path.contains(':') || path.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = at.split('/').collect();
    parts.pop();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    // The address is encoded again below, so undo what the note encoded.
    Some(href(&parts.join("/").replace("%20", " ")))
}

/// Markdown to HTML, for text an agent wrote: HTML in it is shown, not used.
fn markdown(text: &str, at: &str) -> String {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let mut links = Vec::new();
    let events = Parser::new_ext(text, options).filter_map(|event| match event {
        // The one comment `init` writes, and dream's, say nothing to a reader.
        Event::Html(html) | Event::InlineHtml(html) if html.trim_start().starts_with("<!--") => {
            None
        }
        Event::Html(html) | Event::InlineHtml(html) => Some(Event::Text(html)),
        // No picture is loaded; its description stays, as text.
        Event::Start(Tag::Image { .. }) | Event::End(TagEnd::Image) => None,
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => {
            let to = link(at, &dest_url);
            links.push(to.is_some());
            Some(Event::Start(Tag::Link {
                link_type,
                dest_url: CowStr::from(to?),
                title,
                id,
            }))
        }
        Event::End(TagEnd::Link) => links.pop().unwrap_or(true).then_some(event),
        other => Some(other),
    });
    let mut out = String::new();
    pulldown_cmark::html::push_html(&mut out, events);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::Temp;

    #[test]
    fn a_code_signs_one_browser_in_until_it_signs_out() {
        let t = Temp::new();
        let new = || crate::pair::create(&t.0, WHO, crate::pair::LOGIN_LABEL, 10).unwrap();
        let code = new();
        assert!(sign_in(&t.0, "LD-WRONG").is_none());
        let one = sign_in(&t.0, &code).unwrap();
        assert!(sign_in(&t.0, &code).is_none(), "a code works once");
        let two = sign_in(&t.0, &new()).unwrap();
        assert!(signed_in(&t.0, &one) && signed_in(&t.0, &two));
        assert!(!signed_in(&t.0, "") && !signed_in(&t.0, "guess"));
        // Only a hash is kept.
        assert!(!fs::read_to_string(sessions_file(&t.0))
            .unwrap()
            .contains(&one));
        sign_out(&t.0, Some(&one)).unwrap();
        assert!(!signed_in(&t.0, &one) && signed_in(&t.0, &two));
        sign_out(&t.0, None).unwrap();
        assert!(!signed_in(&t.0, &two));
        save(&t.0, &[(sha256_hex(b"old"), unix_now() - 1)]).unwrap();
        assert!(!signed_in(&t.0, "old"));
    }

    #[test]
    fn what_a_note_says_cannot_become_part_of_the_page() {
        let html = markdown(
            "<script>alert(1)</script>\n\nHi <img src=x onerror=alert(1)> there\n\n\
             [a](javascript:alert(1)) [b](JaVaScRiPt:alert(1)) [c](data:text/html,x) \
             [d](//evil.example) ![pic](https://evil.example/x.png)\n\n\
             [q](https://ok.example/\"onmouseover=\"alert(1))\n",
            "wiki/a.md",
        );
        assert!(
            !html.contains("<script") && !html.contains("<img"),
            "{html}"
        );
        for bad in ["javascript:", "data:", "evil.example", "\"onmouseover"] {
            assert!(
                !html.to_lowercase().contains(&format!("href=\"{bad}")),
                "{bad}: {html}"
            );
        }
        assert!(!html.contains("evil.example") && html.contains("pic"));
        assert!(!html.contains("\"onmouseover=\""), "{html}");
    }

    #[test]
    fn links_between_notes_lead_to_their_pages() {
        let to = |dest: &str| link("wiki/a.md", dest);
        assert_eq!(to("b.md").unwrap(), "/view/page/wiki/b.md");
        assert_eq!(
            to("../notes/c d.md#x").unwrap(),
            "/view/page/notes/c%20d.md"
        );
        assert_eq!(to("https://x.example/").unwrap(), "https://x.example/");
        assert_eq!(to("../../secret"), None);
        assert_eq!(to("#here"), None);
        assert_eq!(
            link("MEMORY.md", "wiki/a.md").unwrap(),
            "/view/page/wiki/a.md"
        );
    }

    #[test]
    fn pages_show_the_store_and_escape_it() {
        let t = Temp::new();
        let s = t.store();
        for dir in ["inbox", "wiki", "logs/2026-01-01", "handoffs"] {
            fs::create_dir_all(t.0.join(dir)).unwrap();
        }
        let note = "---\nsource: codex\nsaid_by: user\nat: 2026-01-02\ntopic: <b>Ship</b>\n---\n\nFriday.\n";
        fs::write(t.0.join("inbox/n.md"), note).unwrap();
        fs::write(
            t.0.join("logs/2026-01-01/a.record.md"),
            "Everything said.\n",
        )
        .unwrap();
        fs::write(t.0.join("wiki/long.md"), "word\n".repeat(80_000)).unwrap();
        assert!(home(&s).contains("href=\"/view/page/notes/rust.md\""));
        let inbox = folder(&s, "inbox", false).unwrap();
        assert!(inbox.contains("recorded by codex, said by user"));
        assert!(inbox.contains("&lt;b&gt;Ship") && !inbox.contains("<b>Ship"));
        assert!(file(&s, "inbox/n.md", false, 1)
            .unwrap()
            .contains("Friday."));
        // Records stay sealed where agents' doors seal them.
        assert!(folder(&s, "logs", false).unwrap().contains("a.record.md"));
        assert!(!folder(&s, "logs", true).unwrap().contains("a.record.md"));
        assert!(file(&s, "logs/2026-01-01/a.record.md", true, 1).is_err());
        assert!(!search(&s, "everything", true, true).contains("a.record.md"));
        assert!(file(&s, "wiki/long.md", false, 1)
            .unwrap()
            .contains("?from=1001"));
        assert!(file(&s, "../x", false, 1).is_err() && file(&s, ".git/config", false, 1).is_err());
        assert!(folder(&s, ".lucid", false).is_none());
        assert!(search(&s, "\"><script>", false, false).contains("&quot;&gt;&lt;script&gt;"));
    }
}
