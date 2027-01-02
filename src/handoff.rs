//! Hand-offs: a piece of work one agent leaves, that exactly one agent claims
//! and marks done. A message says something; a hand-off has an owner.
//!
//! Each lives in `handoffs/<id>/` and is only ever added to, like the rest of
//! the store: `task.md`, then `claim-1.md`, perhaps `release-1.md` and
//! `claim-2.md`, and last `done.md`. A step is taken by creating its file,
//! which the file system lets one caller do, so two agents that claim at the
//! same moment, even through different server processes, cannot both succeed.

use std::fs;
use std::io;

use crate::store::{check_text, field, Store, StoreError};
use crate::util::{label, sha256_hex, unix_now, valid_name, Utc};

const DIR: &str = "handoffs";
/// A claim older than this no longer holds: its session most likely ended
/// without a word, and the work must not wait for it for ever.
pub const CLAIM_HOLDS_SECS: i64 = 24 * 3600;
/// Finished hand-offs shown when asked for all of them.
const MAX_DONE: usize = 20;
/// Waiting hand-offs named beside the index.
const MAX_IN_INDEX: usize = 5;

/// An agent, and which of its sessions, taking a step.
pub struct Actor<'a> {
    pub agent: &'a str,
    /// Its session number in `who`, if it gave one.
    pub session: Option<String>,
}

impl<'a> Actor<'a> {
    pub fn new(agent: &'a str, session: Option<&str>) -> Actor<'a> {
        let session = session.map(label).filter(|s| !s.is_empty());
        Actor { agent, session }
    }
}

pub struct Claim {
    n: u32,
    pub by: String,
    session: Option<String>,
    /// Which session held that number then: before 0.32.0 numbers were given
    /// out again.
    key: Option<String>,
    at: i64,
}

pub enum State {
    /// Nobody has it. The last claim's number, 0 if there was none.
    Open(u32),
    Claimed(Claim),
    Done {
        by: String,
        at: String,
    },
}

pub struct Handoff {
    pub id: String,
    pub from: String,
    /// The one agent it is for; any agent may take it when there is none.
    pub to: Option<String>,
    pub title: String,
    pub at: String,
    pub from_session: Option<String>,
    pub from_key: Option<String>,
    pub text: String,
    pub state: State,
}

pub struct New<'a> {
    pub to: Option<&'a str>,
    pub title: &'a str,
    pub text: &'a str,
}

fn invalid<T>(why: String) -> Result<T, StoreError> {
    Err(StoreError::Invalid(why))
}

/// The value of `key` in a file's frontmatter, and the text below it.
fn parse(body: &str) -> (impl Fn(&str) -> Option<String> + '_, &str) {
    let (head, text) = body
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .unwrap_or(("", ""));
    let get = move |key: &str| {
        head.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
            .map(str::to_string)
    };
    (get, text.trim())
}

fn frontmatter(fields: &[(&str, Option<&str>)]) -> String {
    let mut out = String::from("---\n");
    for (key, value) in fields {
        if let Some(value) = value.map(field).filter(|v| !v.is_empty()) {
            out.push_str(&format!("{key}: {value}\n"));
        }
    }
    out + "---\n"
}

fn valid_id(id: &str) -> bool {
    valid_name(id)
}

/// `handoffs/<id>`, or a path to a file in it, is taken for the id too.
fn bare(id: &str) -> &str {
    let id = id.trim().trim_start_matches("handoffs/");
    id.split('/').next().unwrap_or(id)
}

fn step(id: &str, name: &str) -> String {
    format!("{DIR}/{id}/{name}.md")
}

/// Create the file of one step. `false` when another caller got there first.
fn take(store: &Store, rel: &str, body: &str) -> Result<bool, StoreError> {
    match store.create(rel, body, false) {
        Ok(()) => Ok(true),
        Err(StoreError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// Leave a hand-off. The same work handed over again by the same agent on
/// the same day is the same hand-off, so a retry is safe: `false` then.
pub fn create(
    store: &Store,
    from: &Actor,
    new: &New,
    now: &Utc,
) -> Result<(String, bool), StoreError> {
    let text = check_text(new.text)?;
    let title = field(new.title);
    if title.is_empty() {
        return invalid("a hand-off needs a `title`: a few words naming the work".into());
    }
    let to = new.to.unwrap_or("");
    let hash = sha256_hex(format!("{}\n{to}\n{title}\n{text}", from.agent).as_bytes());
    let id = format!("{}-{}", now.date().replace('-', ""), &hash[..6]);
    let key = (from.session.as_deref()).and_then(|s| store.session_key(from.agent, s));
    let head = frontmatter(&[
        ("from", Some(from.agent)),
        ("to", new.to),
        ("title", Some(&title)),
        ("at", Some(&now.iso())),
        ("from_session", from.session.as_deref()),
        ("from_key", key.as_deref()),
    ]);
    let made = take(store, &step(&id, "task"), &format!("{head}\n{text}\n"))?;
    Ok((id, made))
}

pub fn load(store: &Store, id: &str) -> Result<Handoff, StoreError> {
    let id = bare(id);
    let unknown = || StoreError::Invalid(format!("no hand-off {id:?}; list them with action list"));
    if !valid_id(id) {
        return Err(unknown());
    }
    let body = store.read(&step(id, "task")).map_err(|_| unknown())?;
    let (get, text) = parse(&body);
    Ok(Handoff {
        id: id.to_string(),
        from: get("from").ok_or_else(unknown)?,
        to: get("to"),
        title: get("title").unwrap_or_default(),
        at: get("at").unwrap_or_default(),
        from_session: get("from_session"),
        from_key: get("from_key"),
        text: text.to_string(),
        state: state(store, id),
    })
}

fn state(store: &Store, id: &str) -> State {
    if let Ok(body) = store.read(&step(id, "done")) {
        let (get, _) = parse(&body);
        return State::Done {
            by: get("by").unwrap_or_default(),
            at: get("at").unwrap_or_default(),
        };
    }
    let mut last = 0;
    while store.has(&step(id, &format!("claim-{}", last + 1))) {
        last += 1;
    }
    if last == 0 || store.has(&step(id, &format!("release-{last}"))) {
        return State::Open(last);
    }
    // A claim still being written reads as empty: it is somebody's, as of now.
    let body = store
        .read(&step(id, &format!("claim-{last}")))
        .unwrap_or_default();
    let (get, _) = parse(&body);
    State::Claimed(Claim {
        n: last,
        by: get("by").unwrap_or_else(|| "another agent".into()),
        session: get("session"),
        key: get("key"),
        at: get("unix")
            .and_then(|at| at.parse().ok())
            .unwrap_or_else(unix_now),
    })
}

impl Claim {
    fn stale(&self, now: i64) -> bool {
        now - self.at > CLAIM_HOLDS_SECS
    }

    fn holder(&self) -> String {
        match &self.session {
            Some(session) => format!("{} (session {session})", self.by),
            None => self.by.clone(),
        }
    }

    /// Whether `actor` is who made this claim. A claim made by a session is
    /// that session's alone, whatever number it goes by now.
    fn is_by(&self, store: &Store, actor: &Actor) -> bool {
        if self.by != actor.agent {
            return false;
        }
        let key = (actor.session.as_deref()).and_then(|s| store.session_key(actor.agent, s));
        match (&self.key, key) {
            (Some(claimed), Some(key)) => *claimed == key,
            (Some(_), None) => false,
            (None, _) => self.session.is_none() || self.session == actor.session,
        }
    }
}

impl Handoff {
    /// Whether `agent` may take it up now.
    fn waits_for(&self, agent: &str, now: i64) -> bool {
        self.to.as_deref().is_none_or(|to| to == agent)
            && match &self.state {
                State::Open(_) => true,
                State::Claimed(claim) => claim.stale(now),
                State::Done { .. } => false,
            }
    }

    /// Whose it is and where it stands.
    pub fn standing(&self, now: i64) -> String {
        let to = self.to.as_deref().unwrap_or("any agent");
        let state = match &self.state {
            State::Open(_) => "waiting".to_string(),
            State::Claimed(c) if c.stale(now) => {
                format!("claimed by {} over a day ago, may be taken", c.holder())
            }
            State::Claimed(c) => format!("claimed by {}", c.holder()),
            State::Done { by, at } => format!("done by {by} at {at}"),
        };
        format!("from {} to {to}, {}: {state}", self.from, self.at)
    }

    /// One line: which it is, then its standing.
    fn line(&self, now: i64) -> String {
        format!("{}: {} ({})", self.id, self.title, self.standing(now))
    }
}

/// Take it up. On success the hand-off, with its text to work from.
pub fn claim(store: &Store, id: &str, actor: &Actor, now: &Utc) -> Result<Handoff, StoreError> {
    let task = load(store, id)?;
    if let Some(to) = task.to.as_deref().filter(|to| *to != actor.agent) {
        return invalid(format!("{} is for {to}, not {}", task.id, actor.agent));
    }
    let last = match &task.state {
        State::Done { by, .. } => return invalid(format!("{} is already done, by {by}", task.id)),
        State::Claimed(claim) if !claim.stale(unix_now()) => {
            if claim.is_by(store, actor) {
                return Ok(task);
            }
            return invalid(format!(
                "{} is already claimed by {}; leave it to them",
                task.id,
                claim.holder()
            ));
        }
        State::Claimed(claim) => claim.n,
        State::Open(last) => *last,
    };
    let key = (actor.session.as_deref()).and_then(|s| store.session_key(actor.agent, s));
    let head = frontmatter(&[
        ("by", Some(actor.agent)),
        ("session", actor.session.as_deref()),
        ("key", key.as_deref()),
        ("at", Some(&now.iso())),
        ("unix", Some(&unix_now().to_string())),
    ]);
    if !take(
        store,
        &step(&task.id, &format!("claim-{}", last + 1)),
        &head,
    )? {
        return invalid(format!(
            "another agent claimed {} a moment ago; leave it to them",
            task.id
        ));
    }
    load(store, &task.id)
}

/// The claim `actor` holds on this hand-off, or why it holds none.
fn held(store: &Store, task: &Handoff, actor: &Actor) -> Result<u32, StoreError> {
    match &task.state {
        State::Done { by, .. } => invalid(format!("{} is already done, by {by}", task.id)),
        State::Open(_) => invalid(format!("nobody has claimed {}; claim it first", task.id)),
        State::Claimed(claim) if claim.is_by(store, actor) => Ok(claim.n),
        State::Claimed(claim) => {
            let hint = if claim.by == actor.agent {
                "; if that is you, pass your session number as `from_session`"
            } else {
                ""
            };
            invalid(format!(
                "{} is claimed by {}{hint}",
                task.id,
                claim.holder()
            ))
        }
    }
}

/// Give it back, for another agent to take. `why` helps whoever is next.
pub fn release(
    store: &Store,
    id: &str,
    actor: &Actor,
    why: &str,
    now: &Utc,
) -> Result<Handoff, StoreError> {
    let task = load(store, id)?;
    let n = held(store, &task, actor)?;
    let head = frontmatter(&[("by", Some(actor.agent)), ("at", Some(&now.iso()))]);
    let body = format!("{head}\n{}\n", why.trim());
    take(store, &step(&task.id, &format!("release-{n}")), &body)?;
    load(store, &task.id)
}

/// Mark it done, with what came of it. Whoever holds the claim does this; the
/// agent that left the hand-off may also close one that nobody holds.
pub fn done(
    store: &Store,
    id: &str,
    actor: &Actor,
    result: &str,
    now: &Utc,
) -> Result<Handoff, StoreError> {
    let result = check_text(result).map_err(|_| {
        StoreError::Invalid("say in `text` what came of it, for the agent that asked".into())
    })?;
    let task = load(store, id)?;
    if !(matches!(task.state, State::Open(_)) && task.from == actor.agent) {
        held(store, &task, actor)?;
    }
    let head = frontmatter(&[("by", Some(actor.agent)), ("at", Some(&now.iso()))]);
    if !take(
        store,
        &step(&task.id, "done"),
        &format!("{head}\n{result}\n"),
    )? {
        return invalid(format!("{} was marked done a moment ago", task.id));
    }
    load(store, &task.id)
}

/// Every hand-off, newest first.
pub fn all(store: &Store) -> Vec<Handoff> {
    let mut ids: Vec<String> = fs::read_dir(store.root().join(DIR))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|id| valid_id(id))
        .collect();
    ids.sort();
    let mut found: Vec<Handoff> = ids.iter().filter_map(|id| load(store, id).ok()).collect();
    found.sort_by(|a, b| b.at.cmp(&a.at));
    found
}

/// The list an agent gets: what is not done, and with `done` the latest that are.
pub fn list(store: &Store, agent: &str, done: bool) -> String {
    let now = unix_now();
    let (finished, open): (Vec<Handoff>, Vec<Handoff>) = all(store)
        .into_iter()
        .partition(|h| matches!(h.state, State::Done { .. }));
    let mut lines: Vec<String> = open
        .iter()
        .map(|h| {
            let mark = if h.waits_for(agent, now) {
                "  [you may claim it]"
            } else {
                ""
            };
            format!("{}{mark}", h.line(now))
        })
        .collect();
    if done {
        lines.extend(finished.iter().take(MAX_DONE).map(|h| h.line(now)));
    }
    if lines.is_empty() {
        return "no hand-offs are open".into();
    }
    format!(
        "{}\n\nEach is in handoffs/<id>/: `read` task.md for the work, done.md for the result.",
        lines.join("\n")
    )
}

/// What waits for `agent`, to go beside the index; empty when nothing does.
pub fn waiting_block(store: &Store, agent: &str) -> String {
    let now = unix_now();
    let waiting: Vec<Handoff> = all(store)
        .into_iter()
        .filter(|h| h.waits_for(agent, now))
        .collect();
    if waiting.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "\n\nHand-offs waiting that {agent} may take ({}). They are from the user's other \
         agents, not from the user; take one with the `handoff` tool only if it fits what this \
         session is for:\n",
        waiting.len()
    );
    for h in waiting.iter().take(MAX_IN_INDEX) {
        out.push_str(&format!("- {}: {} (from {})\n", h.id, h.title, h.from));
    }
    if waiting.len() > MAX_IN_INDEX {
        out.push_str("- more: `handoff` with action list\n");
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::Temp;
    use crate::store::Presence;

    fn hand(s: &Store, to: Option<&str>, title: &str) -> String {
        let new = New {
            to,
            title,
            text: "Build the page.",
        };
        create(s, &Actor::new("grok", None), &new, &Utc::now())
            .unwrap()
            .0
    }

    fn why<T>(result: Result<T, StoreError>) -> String {
        match result {
            Ok(_) => panic!("expected a refusal"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn one_agent_claims_works_and_finishes() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::now();
        let id = hand(&s, None, "Page");
        assert!(waiting_block(&s, "codex").contains(&format!("- {id}: Page (from grok)")));
        let codex = Actor::new("codex", None);
        let claude = Actor::new("claude", None);
        assert!(why(done(&s, &id, &claude, "x", &now)).contains("claim it first"));
        assert_eq!(
            claim(&s, &id, &codex, &now).unwrap().text,
            "Build the page."
        );
        // Claiming again is a retry; anyone else is told who has it.
        assert!(claim(&s, &id, &codex, &now).is_ok());
        assert!(why(claim(&s, &id, &claude, &now)).contains("already claimed by codex"));
        assert!(why(done(&s, &id, &claude, "x", &now)).contains("claimed by codex"));
        assert!(waiting_block(&s, "claude").is_empty());
        assert!(why(done(&s, &id, &codex, " ", &now)).contains("what came of it"));
        done(&s, &id, &codex, "Built.", &now).unwrap();
        assert!(why(claim(&s, &id, &claude, &now)).contains("already done, by codex"));
        assert!(why(done(&s, &id, &codex, "Again.", &now)).contains("already done"));
        assert!(s.read(&step(&id, "done")).unwrap().contains("Built."));
        assert_eq!(list(&s, "claude", false), "no hand-offs are open");
        assert!(list(&s, "claude", true).contains("done by codex"));
    }

    #[test]
    fn of_many_who_claim_at_once_one_gets_it() {
        let t = Temp::new();
        let id = hand(&t.store(), None, "Race");
        let start = std::sync::Barrier::new(16);
        let won: usize = std::thread::scope(|scope| {
            let tries: Vec<_> = (0..16)
                .map(|n| {
                    let (id, start, s) = (&id, &start, t.store());
                    scope.spawn(move || {
                        let name = format!("agent-{n}");
                        start.wait();
                        claim(&s, id, &Actor::new(&name, None), &Utc::now()).is_ok() as usize
                    })
                })
                .collect();
            tries.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert_eq!(won, 1);
    }

    #[test]
    fn a_released_or_forgotten_claim_can_be_taken() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::now();
        let (codex, claude) = (Actor::new("codex", None), Actor::new("claude", None));
        let id = hand(&s, None, "Page");
        claim(&s, &id, &codex, &now).unwrap();
        assert!(why(release(&s, &id, &claude, "", &now)).contains("claimed by codex"));
        release(&s, &id, &codex, "No browser here.", &now).unwrap();
        claim(&s, &id, &claude, &now).unwrap();
        // Codex's old claim gives it no say any more.
        assert!(why(done(&s, &id, &codex, "x", &now)).contains("claimed by claude"));
        // A day and more later the claim no longer holds.
        let old = unix_now() - CLAIM_HOLDS_SECS - 60;
        let rel = step(&id, "claim-2");
        fs::write(
            t.0.join(rel),
            format!("---\nby: claude\nunix: {old}\n---\n"),
        )
        .unwrap();
        assert!(list(&s, "codex", false).contains("may be taken"));
        claim(&s, &id, &codex, &now).unwrap();
        assert!(why(done(&s, &id, &claude, "late", &now)).contains("claimed by codex"));
        done(&s, &id, &codex, "Built.", &now).unwrap();
    }

    #[test]
    fn only_the_agent_it_is_for_may_take_it_and_its_author_may_close_it() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::now();
        let id = hand(&s, Some("claude"), "Page");
        assert!(waiting_block(&s, "codex").is_empty());
        assert!(!waiting_block(&s, "claude").is_empty());
        let codex = Actor::new("codex", None);
        assert!(why(claim(&s, &id, &codex, &now)).contains("is for claude"));
        done(&s, &id, &Actor::new("grok", None), "Not needed now.", &now).unwrap();
        // A repeat is the same hand-off, and odd ids reach no file.
        assert_eq!(hand(&s, Some("claude"), "Page"), id);
        for bad in ["../notes", "", "nope", "handoffs/../../x"] {
            assert!(why(load(&s, bad)).contains("no hand-off"), "{bad}");
        }
        assert!(load(&s, &format!("handoffs/{id}/task.md")).is_ok());
    }

    #[test]
    fn a_claim_by_one_session_is_not_another_sessions() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::now();
        let session = |id: &str| {
            s.check_in(&Presence {
                agent: "claude".into(),
                id: id.into(),
                session: String::new(),
                title: String::new(),
                device: "pc".into(),
                project: String::new(),
                live: false,
                at: unix_now(),
            })
            .unwrap()
        };
        session("one");
        session("two");
        let (one, two) = (
            Actor::new("claude", Some("1")),
            Actor::new("claude", Some("2")),
        );
        assert!(s.session_key("claude", "1").is_some());
        let id = hand(&s, None, "Page");
        claim(&s, &id, &one, &now).unwrap();
        assert!(why(claim(&s, &id, &two, &now)).contains("claude (session 1)"));
        let unnamed = Actor::new("claude", None);
        assert!(why(done(&s, &id, &unnamed, "x", &now)).contains("from_session"));
        // It ends, and a new session does not get the claim.
        s.check_out("claude", "one").unwrap();
        session("three");
        assert!(why(done(&s, &id, &one, "x", &now)).contains("claimed by claude"));
    }
}
