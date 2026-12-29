//! The roster `who` shows: every agent and session, grouped as AI agents,
//! cloud sessions and local sessions, each marked working or idle from what
//! it actually did, not from what it once said.
//!
//! Activity comes from three real signals: a session's check-ins, any tool
//! call an agent makes (recorded here, per agent and per session when the
//! call names its session), and the messages an agent sent. Anything with no
//! activity for three days is left out; quiet agents get one line.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::store::{Presence, Store};
use crate::util::{label, unix_now, valid_name};

/// Active this recently: working.
pub const WORKING_SECS: i64 = 15 * 60;
/// Active this recently: idle. Older: not shown.
pub const SHOWN_SECS: i64 = 3 * 24 * 3600;
/// A tool call is written down at most this often per agent and session.
const NOTE_EVERY_SECS: i64 = 60;

fn activity_file(root: &Path, agent: &str) -> PathBuf {
    root.join(".lucid")
        .join("activity")
        .join(format!("{agent}.json"))
}

/// What one agent was last seen doing: as a whole, and per session number.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Activity {
    pub at: i64,
    pub sessions: BTreeMap<String, i64>,
}

pub fn load(root: &Path, agent: &str) -> Activity {
    let Some(v) = fs::read_to_string(activity_file(root, agent))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return Activity::default();
    };
    let sessions = v["sessions"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, t)| Some((k.clone(), t.as_i64()?)))
                .collect()
        })
        .unwrap_or_default();
    Activity {
        at: v["at"].as_i64().unwrap_or(0),
        sessions,
    }
}

/// Records that `agent` (and its session, if named) just made a tool call.
/// Best effort: a roster that is a minute stale is no reason to fail a call.
pub fn note(root: &Path, agent: &str, session: Option<&str>, now: i64) {
    if !valid_name(agent) {
        return;
    }
    let session = session.map(label).filter(|s| s.parse::<u64>().is_ok());
    let mut act = load(root, agent);
    let fresh = |t: i64| now - t < NOTE_EVERY_SECS;
    let session_fresh = session
        .as_ref()
        .is_none_or(|s| act.sessions.get(s).is_some_and(|t| fresh(*t)));
    if fresh(act.at) && session_fresh {
        return;
    }
    act.at = act.at.max(now);
    if let Some(s) = session {
        act.sessions.insert(s, now);
    }
    // Sessions not heard from in the shown window are forgotten.
    act.sessions.retain(|_, t| now - *t <= SHOWN_SECS);
    let file = activity_file(root, agent);
    let Some(dir) = file.parent() else { return };
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let body = json!({ "at": act.at, "sessions": act.sessions }).to_string();
    // Written whole and renamed into place, so a reader never sees half.
    let tmp = dir.join(format!(".{agent}.{}.tmp", std::process::id()));
    if fs::write(&tmp, body).is_ok() {
        let _ = fs::rename(&tmp, &file);
    }
}

/// When each agent last sent a message, from the message files of the shown
/// window (`messages/<date>/<stamp>-<from>-<id>.md`).
fn last_sent(root: &Path, now: i64) -> BTreeMap<String, i64> {
    let mut last = BTreeMap::new();
    let dir = root.join("messages");
    for day in fs::read_dir(dir).into_iter().flatten().flatten() {
        for file in fs::read_dir(day.path()).into_iter().flatten().flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            let Some((at, from)) = sender(&name) else {
                continue;
            };
            if now - at <= SHOWN_SECS {
                let t = last.entry(from).or_insert(at);
                *t = (*t).max(at);
            }
        }
    }
    last
}

/// `20261221T020539Z-claude-ef13aede.md` → (its time, "claude").
fn sender(name: &str) -> Option<(i64, String)> {
    let stem = name.strip_suffix(".md")?;
    let (stamp, rest) = stem.split_once('-')?;
    let (from, _id) = rest.rsplit_once('-')?;
    let at = crate::util::Utc::parse_compact(stamp)?;
    valid_name(from).then(|| (at, from.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Listening,
    Working,
    Idle,
}

fn state(at: i64, live: bool, now: i64) -> Option<State> {
    if live {
        Some(State::Listening)
    } else if now - at <= WORKING_SECS {
        Some(State::Working)
    } else if now - at <= SHOWN_SECS {
        Some(State::Idle)
    } else {
        None
    }
}

fn ago(secs: i64) -> String {
    let minutes = secs.max(0) / 60;
    match minutes {
        0 => "just now".to_string(),
        1..=119 => format!("{minutes} min ago"),
        120..=2879 => format!("{} hours ago", minutes / 60),
        _ => format!("{} days ago", minutes / 1440),
    }
}

fn describe(state: State, at: i64, now: i64) -> String {
    match state {
        State::Listening => "listening now, a message arrives within seconds".to_string(),
        State::Working => format!("working, active {}", ago(now - at)),
        State::Idle => format!("idle, last active {}", ago(now - at)),
    }
}

/// How an agent is woken when a message arrives for it, if it is.
pub enum Doorbell {
    Events(usize),
    Webhook,
}

/// Everything `who` needs that is not in the store's presence files.
pub struct Inputs<'a> {
    pub me: &'a str,
    /// Agents that can log in.
    pub agents: Vec<String>,
    pub doorbells: BTreeMap<String, Doorbell>,
    pub trusted: BTreeSet<String>,
    /// The agents of the personal type; any other is a work agent.
    pub personal: BTreeSet<String>,
    /// Whether this server wakes Claude cloud sessions.
    pub cloud_wake: bool,
}

/// A session with no device and no folder is an agent announcing itself,
/// not a session of its own.
pub fn is_bare(p: &Presence) -> bool {
    p.device.trim().is_empty() && p.project.trim().is_empty()
}

fn is_cloud(p: &Presence) -> bool {
    crate::cloud::is_cloud_id(&p.id) || p.device.contains("cloud")
}

pub fn render(store: &Store, inputs: Inputs, now: i64) -> String {
    let root = store.root();
    let sessions = store.who(now);
    let sent = last_sent(root, now);

    let mut agents: Vec<String> = inputs.agents.clone();
    for name in sessions
        .iter()
        .map(|p| &p.agent)
        .chain(inputs.doorbells.keys())
        .chain(inputs.trusted.iter())
    {
        if !agents.contains(name) {
            agents.push(name.clone());
        }
    }
    if agents.is_empty() {
        return "no agents have checked in yet".to_string();
    }
    agents.sort();

    let activity: BTreeMap<&str, Activity> =
        agents.iter().map(|a| (a.as_str(), load(root, a))).collect();
    // A session's last activity: its check-in, or a call that named it.
    let session_at = |p: &Presence| {
        let noted = activity
            .get(p.agent.as_str())
            .and_then(|a| a.sessions.get(&p.session))
            .copied()
            .unwrap_or(0);
        p.at.max(noted)
    };
    // An agent's last activity: any call, any message, any of its sessions.
    let agent_at = |agent: &str| {
        let own = activity.get(agent).map_or(0, |a| a.at);
        let msg = sent.get(agent).copied().unwrap_or(0);
        let sess = sessions
            .iter()
            .filter(|p| p.agent == agent)
            .map(session_at)
            .max()
            .unwrap_or(0);
        own.max(msg).max(sess)
    };
    let shown_sessions: Vec<(&Presence, State)> = sessions
        .iter()
        .filter(|p| !is_bare(p))
        .filter_map(|p| Some((p, state(session_at(p), p.live, now)?)))
        .collect();
    let has_sessions = |agent: &str| shown_sessions.iter().any(|(p, _)| p.agent == agent);

    let you = |agent: &str| if agent == inputs.me { " (you)" } else { "" };
    let mut out = String::from(
        "Agents and sessions active in the last 3 days. Send with `send`: to an agent, \
         or to one session by its number (\"17\"), several (\"1,3\") or \"all\".\n",
    );

    let mut bots = String::new();
    let mut quiet = Vec::new();
    for agent in &agents {
        let at = agent_at(agent);
        let live = sessions.iter().any(|p| p.agent == *agent && p.live);
        let Some(st) = state(at, live, now) else {
            quiet.push(format!("{agent}{}", you(agent)));
            continue;
        };
        let bell = inputs.doorbells.get(agent);
        let trusted_one = inputs.trusted.contains(agent);
        if bell.is_none() && !trusted_one {
            // No doorbell: only its sessions say it is around.
            if !has_sessions(agent) {
                quiet.push(format!("{agent}{}", you(agent)));
            }
            continue;
        }
        let how = match bell {
            Some(Doorbell::Events(n)) => format!(
                "woken by MCP Events ({n} subscription{})",
                if *n == 1 { "" } else { "s" }
            ),
            Some(Doorbell::Webhook) => "woken by webhook".to_string(),
            None => "reads messages when it next looks".to_string(),
        };
        let trusted = if trusted_one {
            "; trusted messenger for the user"
        } else {
            ""
        };
        let personal = if inputs.personal.contains(agent) {
            "; personal agent"
        } else {
            ""
        };
        let below = match shown_sessions
            .iter()
            .filter(|(p, _)| p.agent == *agent)
            .count()
        {
            0 => String::new(),
            n => format!("; {n} session{} below", if n == 1 { "" } else { "s" }),
        };
        bots.push_str(&format!(
            "  {agent}{}: {}; {how}{trusted}{personal}{below}\n",
            you(agent),
            describe(st, at, now)
        ));
    }

    let line = |p: &Presence, st: State| {
        let title = match p.title.as_str() {
            "" => String::new(),
            t => format!(" \"{t}\""),
        };
        let wake = if is_cloud(p) && inputs.cloud_wake && crate::cloud::is_cloud_id(&p.id) {
            "; woken when a message names it"
        } else {
            ""
        };
        let place = match (p.device.as_str(), p.project.as_str()) {
            (d, "") => format!(" on {d}"),
            ("", f) => format!(" ({f})"),
            (d, f) => format!(" on {d} ({f})"),
        };
        // Which session is asking is not known here, so none is marked as you.
        format!(
            "  {} #{}{title}{place}: {}{wake}\n",
            p.agent,
            p.session,
            describe(st, session_at(p), now)
        )
    };
    let mut cloud = String::new();
    let mut local = String::new();
    for (p, st) in &shown_sessions {
        if is_cloud(p) {
            cloud.push_str(&line(p, *st));
        } else {
            local.push_str(&line(p, *st));
        }
    }

    for (heading, body) in [
        ("AI agents", bots),
        ("Cloud sessions", cloud),
        ("Local sessions", local),
    ] {
        if !body.is_empty() {
            out.push_str(&format!("\n{heading}\n{body}"));
        }
    }
    if !quiet.is_empty() {
        out.push_str(&format!(
            "\nQuiet 3+ days (a message still reaches them): {}\n",
            quiet.join(", ")
        ));
    }
    out
}

/// Called on every request: the agent, and its session when a tool call
/// says which (`session` for `messages`, `from_session` for the others).
pub fn note_call(store: &Store, who: &str, method: &str, params: &Value) {
    let session = (method == "tools/call")
        .then(|| {
            let tool = params["name"].as_str().unwrap_or("");
            let key = if tool == "messages" {
                "session"
            } else {
                "from_session"
            };
            params["arguments"][key].as_str()
        })
        .flatten();
    note(store.root(), who, session, unix_now());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::Temp;

    fn checked_in(
        s: &Store,
        agent: &str,
        id: &str,
        device: &str,
        project: &str,
        at: i64,
    ) -> String {
        s.check_in(&Presence {
            agent: agent.into(),
            id: id.into(),
            session: String::new(),
            title: String::new(),
            device: device.into(),
            project: project.into(),
            live: false,
            at,
        })
        .unwrap()
    }

    fn inputs<'a>(me: &'a str, agents: &[&str], bells: Vec<(&str, Doorbell)>) -> Inputs<'a> {
        Inputs {
            me,
            agents: agents.iter().map(|a| a.to_string()).collect(),
            doorbells: bells.into_iter().map(|(a, b)| (a.to_string(), b)).collect(),
            trusted: BTreeSet::new(),
            personal: BTreeSet::new(),
            cloud_wake: true,
        }
    }

    #[test]
    fn a_compact_stamp_reads_back_as_the_same_moment() {
        for secs in [0, 1_797_818_707, 951_782_400, 2_000_000_000] {
            let stamp = crate::util::Utc::from_unix(secs).compact();
            assert_eq!(
                crate::util::Utc::parse_compact(&stamp),
                Some(secs),
                "{stamp}"
            );
        }
        assert_eq!(crate::util::Utc::parse_compact("2026-12-21"), None);
    }

    #[test]
    fn a_message_file_names_its_sender_and_time() {
        let (at, from) = sender("20261221T020539Z-readept-strategist-ef13aede.md").unwrap();
        assert_eq!(from, "readept-strategist");
        assert_eq!(
            at,
            crate::util::Utc::parse_compact("20261221T020539Z").unwrap()
        );
        assert!(sender("notes.md").is_none());
    }

    #[test]
    fn a_call_is_noted_once_a_minute_per_agent_and_session() {
        let t = Temp::new();
        let root = t.store().root().to_path_buf();
        note(&root, "claude", Some("17"), 1000);
        note(&root, "claude", None, 1030);
        assert_eq!(load(&root, "claude").at, 1000);
        note(&root, "claude", Some("#3"), 1040);
        let act = load(&root, "claude");
        assert_eq!(act.sessions.get("3"), Some(&1040));
        assert_eq!(act.sessions.get("17"), Some(&1000));
        note(&root, "Not An Agent", None, 1000);
        assert_eq!(load(&root, "Not An Agent"), Activity::default());
    }

    #[test]
    fn the_roster_groups_and_labels_by_real_activity() {
        let t = Temp::new();
        let s = t.store();
        let now = 2_000_000_000;
        let cloud = checked_in(
            &s,
            "claude",
            "session_01EXAMPLEEXAMPLEEXAMPLEA",
            "claude-code-cloud",
            "jksim26/lucid-dream",
            now - 10 * 3600,
        );
        let local = checked_in(&s, "claude", "abc", "sim", "X:\\Claude", now - 60);
        // A bot announcing itself with no device is not a session.
        checked_in(&s, "messenger", "m1", "", "", now - 2 * 3600);
        // The cloud session called `messages` with its number five minutes ago.
        note(s.root(), "claude", Some(&cloud), now - 300);
        let out = render(
            &s,
            inputs(
                "claude",
                &["claude", "grok", "codex", "messenger", "chatgpt"],
                vec![
                    ("chatgpt", Doorbell::Events(1)),
                    ("messenger", Doorbell::Webhook),
                    ("grok", Doorbell::Webhook),
                ],
            ),
            now,
        );
        assert!(
            out.contains(
                "\nAI agents\n  messenger: idle, last active 2 hours ago; woken by webhook\n"
            ),
            "{out}"
        );
        assert!(out.contains(&format!(
            "\nCloud sessions\n  claude #{cloud} on claude-code-cloud (jksim26/lucid-dream): working, active 5 min ago; woken when a message names it\n"
        )), "{out}");
        assert!(
            out.contains(&format!(
            "\nLocal sessions\n  claude #{local} on sim (X:\\Claude): working, active 1 min ago\n"
        )),
            "{out}"
        );
        assert!(
            out.contains("Quiet 3+ days (a message still reaches them): chatgpt, codex, grok\n"),
            "{out}"
        );
        assert!(!out.contains("messenger #"), "{out}");
    }

    #[test]
    fn a_sent_message_counts_as_activity() {
        let t = Temp::new();
        let s = t.store();
        let now = crate::util::Utc::now();
        s.send("chatgpt", "claude", "hello", None, &now).unwrap();
        let out = render(
            &s,
            inputs(
                "claude",
                &["chatgpt"],
                vec![("chatgpt", Doorbell::Events(1))],
            ),
            unix_now(),
        );
        assert!(
            out.contains(
                "  chatgpt: working, active just now; woken by MCP Events (1 subscription)\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_session_past_three_days_is_not_shown() {
        let t = Temp::new();
        let s = t.store();
        let now = 2_000_000_000;
        checked_in(&s, "codex", "old", "sim", "C:/", now - SHOWN_SECS - 60);
        let out = render(&s, inputs("claude", &["codex"], vec![]), now);
        assert!(!out.contains("codex #"), "{out}");
        assert!(
            out.contains("Quiet 3+ days (a message still reaches them): codex\n"),
            "{out}"
        );
    }
}
