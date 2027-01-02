//! The memory store: a folder of Markdown files.
//!
//! Reads take a path relative to the store root. Absolute paths, `..`, hidden
//! entries (so `.git` and `.lucid` stay private) and symlinks that leave the
//! root are refused. Writes are add-only and go to `inbox/` and `logs/` under
//! names the store chooses, so a caller can never overwrite memory.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use crate::util::{label, sha256_hex, valid_name, Utc};

/// The index every agent loads at session start.
pub const INDEX: &str = "MEMORY.md";
/// The rules every agent follows, learned from things that went wrong.
pub const LESSONS: &str = "lessons.md";
/// Most rules `lessons.md` may hold; dream keeps to it, and the guard warns above it.
pub const MAX_RULES: usize = 20;
/// Most characters of rules a session is shown, and the guard's limit.
pub const MAX_RULES_CHARS: usize = 3_000;

/// The bullet lines under `## Rules` in the text of `lessons.md`: each line
/// that starts with `- `, up to the next `## ` heading. Probation is not read.
pub fn lesson_rules(text: &str) -> Vec<&str> {
    let mut in_rules = false;
    let mut rules = Vec::new();
    for line in text.lines() {
        if line.starts_with("## ") {
            in_rules = line.trim_end() == "## Rules";
        } else if in_rules && line.starts_with("- ") {
            rules.push(line);
        }
    }
    rules
}

const MAX_READ_BYTES: u64 = 256 * 1024;
pub const MAX_NOTE_BYTES: usize = 64 * 1024;
const MAX_LIST_ENTRIES: usize = 2000;
const MAX_HIT_CHARS: usize = 300;
const SEARCHABLE: [&str; 2] = ["md", "txt"];
/// The deeper layer: what has been processed or is only evidence. A search
/// leaves these out unless it is asked to go deep.
const DEEP_DIRS: [&str; 6] = [
    "archive/",
    "logs/",
    "messages/",
    "handoffs/",
    "personal/archive/",
    "personal/logs/",
];
/// Where everything about the user's own life is kept, apart from their work:
/// its own index, pages, inbox, logs and archive.
pub const PERSONAL: &str = "personal";
/// The index of `personal/`, given with `MEMORY.md` to personal agents.
pub const PERSONAL_INDEX: &str = "personal/index.md";

/// What a caller may not see. Set by the server from who is asking.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Seal {
    /// Session records: for an agent that came in through a door and is not trusted.
    pub records: bool,
    /// `personal/`: for an agent that is not of the personal type.
    pub personal: bool,
}

impl Seal {
    /// Sees everything: the owner, and the server's own work.
    pub const OPEN: Seal = Seal {
        records: false,
        personal: false,
    };
}
/// The most one call may add to a session's record.
pub const MAX_RECORD_BYTES: usize = 256 * 1024;

#[derive(Debug)]
pub enum StoreError {
    BadPath(String),
    NotFound(String),
    TooLarge(String),
    Invalid(String),
    Io(io::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::BadPath(p) => write!(f, "path not allowed: {p}"),
            StoreError::NotFound(p) => write!(f, "not found: {p}"),
            StoreError::TooLarge(p) => {
                write!(
                    f,
                    "file too large to read whole (limit {MAX_READ_BYTES} bytes): {p}; read part of it \
                     with `from_line` and `lines`"
                )
            }
            StoreError::Invalid(why) => write!(f, "{why}"),
            StoreError::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

pub struct Entry {
    pub path: String,
    pub bytes: u64,
}

pub struct Hit {
    pub path: String,
    pub line: usize,
    pub text: String,
    /// Which of the search's terms the line holds, by their position.
    terms: Vec<usize>,
}

/// What a search found: the lines to show, and what there was no room for.
pub struct Search {
    pub hits: Vec<Hit>,
    /// Matching lines that are not among `hits`.
    pub left_out: usize,
    /// Files that match but have no line among `hits`, best first.
    pub unseen: Vec<String>,
}

/// A file that matches a search.
struct Matched {
    path: String,
    /// How many of the search's terms the file holds.
    terms: usize,
    hits: Vec<Hit>,
}

/// The lines each file may show before any file shows more, so that one long
/// page cannot take all the room.
const LINES_EACH: usize = 5;

/// How many words of its own name a search spells out for a note or wiki
/// page: 2 for `wiki/claude-trading.md` in "claude trading rules". Zero
/// unless the whole name is there.
fn named_by(words: &[String], path: &str) -> usize {
    if !(path.starts_with("wiki/") || path.starts_with("notes/")) {
        return 0;
    }
    let stem = Path::new(path).file_stem().and_then(|s| s.to_str());
    let name = slug(stem.unwrap_or(""));
    let parts: Vec<&str> = name.split('-').collect();
    if parts.iter().all(|part| words.iter().any(|w| w == part)) {
        parts.len()
    } else {
        0
    }
}

/// Choose at most `limit` lines from `found`, best file first: a few from
/// each file, then more from the best ones while there is room. Within a file
/// a line counts for more the rarer its terms are there, so the one line with
/// the answer beats thirty that repeat a common word; the chosen lines are
/// shown in the file's own order.
fn choose(found: Vec<Matched>, limit: usize) -> Search {
    let mut room = limit;
    let mut shares: Vec<usize> = Vec::with_capacity(found.len());
    for file in &found {
        let share = file.hits.len().min(LINES_EACH).min(room);
        room -= share;
        shares.push(share);
    }
    for (file, share) in found.iter().zip(&mut shares) {
        let more = (file.hits.len() - *share).min(room);
        room -= more;
        *share += more;
    }
    let mut out = Search {
        hits: Vec::new(),
        left_out: 0,
        unseen: Vec::new(),
    };
    for (mut file, share) in found.into_iter().zip(shares) {
        out.left_out += file.hits.len() - share;
        if share == 0 {
            out.unseen.push(file.path);
            continue;
        }
        let mut lines_with: std::collections::HashMap<usize, f32> = Default::default();
        for term in file.hits.iter().flat_map(|h| &h.terms) {
            *lines_with.entry(*term).or_default() += 1.0;
        }
        let worth = |h: &Hit| h.terms.iter().map(|t| 1.0 / lines_with[t]).sum::<f32>();
        // Stable: lines worth the same stay in the file's order.
        file.hits.sort_by(|a, b| worth(b).total_cmp(&worth(a)));
        file.hits.truncate(share);
        file.hits.sort_by_key(|h| h.line);
        out.hits.extend(file.hits);
    }
    out
}

/// What a note is. A lesson is a rule learned from something that went wrong;
/// dream reads those as candidates for `lessons.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteKind {
    Fact,
    Lesson,
    /// A lesson that came through a door from an agent the user has not
    /// named trusted. The server sets this, never the caller, so dream can
    /// hold it to probation whatever its `said_by` claims.
    LessonViaDoor,
}

impl NoteKind {
    /// `fact` (also when absent) or `lesson`; anything else is refused.
    pub fn parse(kind: Option<&str>) -> Result<NoteKind, StoreError> {
        match kind {
            None | Some("fact") => Ok(NoteKind::Fact),
            Some("lesson") => Ok(NoteKind::Lesson),
            Some(other) => Err(StoreError::Invalid(format!(
                "kind must be \"fact\" or \"lesson\", not {other:?}"
            ))),
        }
    }
}

/// A raw note for the inbox. `source` is the agent that recorded it; `said_by`
/// is whose statement it is: "user" for the user's own decision, otherwise the
/// agent's name for its own opinion.
pub struct Note<'a> {
    pub source: &'a str,
    pub said_by: &'a str,
    pub kind: NoteKind,
    pub text: &'a str,
    pub topic: Option<&'a str>,
    pub origin: Option<&'a str>,
    /// About the user's own life, so kept in `personal/`.
    pub personal: bool,
}

pub enum Remembered {
    New(String),
    Duplicate(String),
}

/// A session summary for `logs/`.
pub struct Log<'a> {
    pub source: &'a str,
    pub summary: &'a str,
    pub session: Option<&'a str>,
    pub device: Option<&'a str>,
    pub project: Option<&'a str>,
    /// About the user's own life, so kept in `personal/`.
    pub personal: bool,
}

pub struct Store {
    root: PathBuf,
    /// Search by reading every file, never through the index.
    scan_only: bool,
}

/// One line, bounded: safe as a frontmatter value.
pub fn field(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

pub fn check_text(text: &str) -> Result<&str, StoreError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(StoreError::Invalid("text is empty".into()));
    }
    if text.len() > MAX_NOTE_BYTES {
        return Err(StoreError::Invalid(format!(
            "text is over {MAX_NOTE_BYTES} bytes; split it into smaller notes"
        )));
    }
    Ok(text)
}

/// What a caller who may not see session records is told.
/// A name reduced to lowercase letters and digits joined by single hyphens,
/// so "Claude Trading", "claude_trading" and "claude-trading" compare equal.
fn slug(name: &str) -> String {
    name.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join("-")
}

/// The terms of a search query: lowercased, split on commas and whitespace,
/// with text in double quotes kept as one term. Empty and repeated terms are
/// dropped, so the count is what the half-the-words gate counts.
pub fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut add = |term: &str| {
        let term = term.trim().to_lowercase();
        if !term.is_empty() && !terms.contains(&term) {
            terms.push(term);
        }
    };
    for (i, part) in query.split('"').enumerate() {
        if i % 2 == 1 {
            add(part);
        } else {
            part.split(|c: char| c == ',' || c.is_whitespace())
                .for_each(&mut add);
        }
    }
    terms
}

/// True for a file in the deeper layer: the archive, session logs, messages
/// and hand-offs.
pub fn is_deep(rel: &str) -> bool {
    let rel = rel.to_lowercase();
    DEEP_DIRS.iter().any(|deep| rel.starts_with(deep))
}

pub const SEALED: &str = "session records are not available through this door; they hold \
everything a session said and did, so only the user's own machines and trusted agents may read \
them (the user can allow it with `lucid-dream trust add <agent>`). The session's summary, \
beside the record, is available";

pub const PERSONAL_SEALED: &str = "this is about the user's personal life, which is kept for \
their personal agents. If the user themself asked about it in this conversation, call again \
with `user_asked` giving their words; otherwise leave it and do not bring it up";

/// True for `personal` itself and anything in it.
pub fn is_personal(rel: &str) -> bool {
    rel.split('/')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case(PERSONAL))
}

/// True for a session's full record. The name is judged on the real file,
/// after links and letter case are resolved, and anywhere in the name, so
/// no other spelling of the path gets around it.
pub fn is_record(real: &Path) -> bool {
    real.file_name()
        .is_some_and(|name| name.to_string_lossy().to_lowercase().contains(".record.md"))
}

/// True for a file search reads: Markdown and plain text.
fn searchable(file: &Path) -> bool {
    file.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SEARCHABLE.contains(&e.to_ascii_lowercase().as_str()))
}

/// Why an indexed search failed: the caller's request, or the index itself.
enum IndexedError {
    Store(StoreError),
    Index(String),
    NoWords,
}

/// A session id reduced to what is safe in a file name.
fn session_label(session: &str) -> Option<String> {
    let label: String = session
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(64)
        .collect();
    (!label.is_empty()).then_some(label)
}

fn check_name(what: &str, name: &str) -> Result<(), StoreError> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(StoreError::Invalid(format!("bad {what}: {name:?}")))
    }
}

impl Store {
    pub fn open(root: &Path) -> io::Result<Store> {
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "memory root is not a directory",
            ));
        }
        Ok(Store {
            root,
            scan_only: false,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The same store, searched by reading every file instead of through the
    /// index (for `search-eval --engine scan`, and to compare the two).
    pub fn scanning(mut self) -> Store {
        self.scan_only = true;
        self
    }

    /// Every searchable file in the store, as (relative path, real path).
    pub fn searchable_files(&self) -> Result<Vec<(String, PathBuf)>, StoreError> {
        let mut files = Vec::new();
        self.walk(&self.root, &mut files)?;
        Ok(files
            .into_iter()
            .filter(|f| searchable(f))
            .map(|f| (self.rel(&f), f))
            .collect())
    }

    /// Map a caller-supplied relative path to a real path inside the root.
    fn resolve(&self, rel: &str) -> Result<PathBuf, StoreError> {
        let bad = || StoreError::BadPath(rel.to_string());
        let mut path = self.root.clone();
        for part in Path::new(rel).components() {
            match part {
                Component::CurDir => {}
                Component::Normal(name) => {
                    if name.to_str().is_none_or(|n| n.starts_with('.')) {
                        return Err(bad());
                    }
                    path.push(name);
                }
                _ => return Err(bad()),
            }
        }
        let real = fs::canonicalize(&path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => StoreError::NotFound(rel.to_string()),
            _ => StoreError::Io(e),
        })?;
        if !real.starts_with(&self.root) {
            return Err(bad());
        }
        Ok(real)
    }

    /// Path relative to the root, always with forward slashes.
    fn rel(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Refuse a caller what its seal covers. Judged on the real path, after
    /// links are resolved, so no other spelling gets around it.
    fn allow(&self, real: &Path, seal: Seal) -> Result<(), StoreError> {
        if seal.personal && is_personal(&self.rel(real)) {
            return Err(StoreError::Invalid(PERSONAL_SEALED.into()));
        }
        if seal.records && is_record(real) {
            return Err(StoreError::Invalid(SEALED.into()));
        }
        Ok(())
    }

    pub fn read(&self, rel: &str) -> Result<String, StoreError> {
        self.read_as(rel, Seal::OPEN)
    }

    /// Read a file, unless `seal` keeps it from the caller.
    pub fn read_as(&self, rel: &str, seal: Seal) -> Result<String, StoreError> {
        let path = self.resolve(rel)?;
        self.allow(&path, seal)?;
        let meta = fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(StoreError::BadPath(format!("{rel} is not a file")));
        }
        if meta.len() > MAX_READ_BYTES {
            return Err(StoreError::TooLarge(rel.to_string()));
        }
        Ok(fs::read_to_string(&path)?)
    }

    /// Read `count` lines of a file starting at line `from` (the first line
    /// is 1). This is how a file too large to read whole is read: a search
    /// hit gives the line, and this gives what is around it. What comes back
    /// is cut at the same size a whole read allows.
    pub fn read_lines(
        &self,
        rel: &str,
        seal: Seal,
        from: usize,
        count: usize,
    ) -> Result<String, StoreError> {
        use std::io::BufRead;
        let path = self.resolve(rel)?;
        self.allow(&path, seal)?;
        if !fs::metadata(&path)?.is_file() {
            return Err(StoreError::BadPath(format!("{rel} is not a file")));
        }
        let from = from.max(1);
        let mut out = String::new();
        let mut last = 0;
        let lines = io::BufReader::new(fs::File::open(&path)?).lines();
        for (i, line) in lines.enumerate().skip(from - 1).take(count.max(1)) {
            // A line that is not text ends the read rather than failing it.
            let Ok(line) = line else { break };
            if out.len() + line.len() + 1 > MAX_READ_BYTES as usize {
                break;
            }
            out.push_str(&line);
            out.push('\n');
            last = i + 1;
        }
        Ok(match last {
            0 => format!("{rel} has no line {from}"),
            _ => format!("{rel} lines {from}-{last}:\n{out}"),
        })
    }

    /// Every file under `dir` (the whole store when empty), sorted by path.
    #[cfg(test)]
    pub fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        self.list_as(dir, Seal::OPEN)
    }

    /// As `list`, leaving out what `seal` keeps from the caller.
    pub fn list_as(&self, dir: &str, seal: Seal) -> Result<Vec<Entry>, StoreError> {
        let start = self.resolve(dir)?;
        self.allow(&start, seal)?;
        let mut files = Vec::new();
        self.walk(&start, &mut files)?;
        files.retain(|file| self.allow(file, seal).is_ok());
        files.sort();
        files.truncate(MAX_LIST_ENTRIES);
        Ok(files
            .into_iter()
            .map(|p| Entry {
                bytes: fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
                path: self.rel(&p),
            })
            .collect())
    }

    fn walk(&self, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), StoreError> {
        if dir.is_file() {
            out.push(dir.to_path_buf());
            return Ok(());
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            // Symlinks are not followed, so a walk cannot leave the root.
            let kind = entry.file_type()?;
            if kind.is_dir() {
                self.walk(&entry.path(), out)?;
            } else if kind.is_file() {
                out.push(entry.path());
            }
        }
        Ok(())
    }

    /// Add a note to `inbox/`. The same statement by the same voice is stored
    /// once, even after dream has moved the first copy to `archive/`.
    pub fn remember(&self, note: &Note, now: &Utc) -> Result<Remembered, StoreError> {
        check_name("source", note.source)?;
        check_name("said_by", note.said_by)?;
        let text = check_text(note.text)?;
        if note.personal && !matches!(note.kind, NoteKind::Fact) {
            return Err(StoreError::Invalid(
                "a lesson is shown to every agent, so it cannot be personal; leave the personal \
                 part out, or save it as a separate personal note"
                    .into(),
            ));
        }
        let hash = &sha256_hex(format!("{}\n{text}", note.said_by).as_bytes())[..12];
        let suffix = format!("-{hash}.md");
        // A personal note sent before without the mark is kept again, apart.
        let kept: &[&str] = if note.personal {
            &[PERSONAL]
        } else {
            &["inbox", "archive", PERSONAL]
        };
        for dir in kept {
            let dir = self.root.join(dir);
            if !dir.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            self.walk(&dir, &mut files)?;
            let same = |f: &&PathBuf| {
                f.file_name()
                    .is_some_and(|n| n.to_string_lossy().ends_with(&suffix))
            };
            if let Some(found) = files.iter().find(same) {
                return Ok(Remembered::Duplicate(self.rel(found)));
            }
        }

        let mut body = format!(
            "---\nsource: {}\nsaid_by: {}\nat: {}\n",
            note.source,
            note.said_by,
            now.iso()
        );
        match note.kind {
            NoteKind::Fact => {}
            NoteKind::Lesson => body.push_str("kind: lesson\n"),
            NoteKind::LessonViaDoor => body.push_str("kind: lesson\nvia: door\n"),
        }
        for (key, value) in [("topic", note.topic), ("origin", note.origin)] {
            if let Some(value) = value.map(field).filter(|v| !v.is_empty()) {
                body.push_str(&format!("{key}: {value}\n"));
            }
        }
        body.push_str(&format!("---\n\n{text}\n"));
        let folder = if note.personal {
            "personal/inbox"
        } else {
            "inbox"
        };
        let rel = format!("{folder}/{}-{}{suffix}", now.compact(), note.source);
        self.create(&rel, &body, false)?;
        Ok(Remembered::New(rel))
    }

    /// Add a session summary to `logs/<date>/`. A session that reports again
    /// replaces its own earlier summary and nothing else.
    pub fn log(&self, log: &Log, now: &Utc) -> Result<String, StoreError> {
        check_name("source", log.source)?;
        let text = check_text(log.summary)?;
        let session = log.session.and_then(session_label);
        let name = match &session {
            Some(session) => format!("{session}-{}.md", log.source),
            None => {
                let hash = &sha256_hex(text.as_bytes())[..8];
                format!("{}-{}-{hash}.md", now.compact(), log.source)
            }
        };
        let mut body = format!("---\nsource: {}\nat: {}\n", log.source, now.iso());
        let fields = [
            ("session", session.as_deref()),
            ("device", log.device),
            ("project", log.project),
        ];
        for (key, value) in fields {
            if let Some(value) = value.map(field).filter(|v| !v.is_empty()) {
                body.push_str(&format!("{key}: {value}\n"));
            }
        }
        body.push_str(&format!("---\n\n{text}\n"));
        let folder = if log.personal {
            "personal/logs"
        } else {
            "logs"
        };
        let rel = format!("{folder}/{}/{name}", now.date());
        self.create(&rel, &body, true)?;
        Ok(rel)
    }

    /// Add the next part of a session's full record (what was said and done,
    /// in order) to `logs/<date>/<session>-<source>.record.md`. Parts are
    /// only ever added, never replaced. The record is the deepest layer of
    /// memory: nothing loads it, it is there to be searched or checked.
    pub fn record(
        &self,
        source: &str,
        session: &str,
        part: &str,
        now: &Utc,
    ) -> Result<String, StoreError> {
        check_name("source", source)?;
        let session = session_label(session)
            .ok_or_else(|| StoreError::Invalid("a record needs its session's id".into()))?;
        if part.trim().is_empty() {
            return Err(StoreError::Invalid("record is empty".into()));
        }
        if part.len() > MAX_RECORD_BYTES {
            return Err(StoreError::Invalid(format!(
                "record part is over {MAX_RECORD_BYTES} bytes; send it in smaller parts"
            )));
        }
        let rel = format!("logs/{}/{session}-{source}.record.md", now.date());
        let path = self.root.join(&rel);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)?;
        if file.metadata()?.len() == 0 {
            file.write_all(
                format!(
                    "---\nsource: {source}\nsession: {session}\nkind: record\nat: {}\n---\n\n",
                    now.iso()
                )
                .as_bytes(),
            )?;
        }
        file.write_all(part.trim().as_bytes())?;
        file.write_all(b"\n\n")?;
        crate::index::changed();
        Ok(rel)
    }

    /// Note that `who` went past working memory and why, in
    /// `logs/<date>/deep-searches.log`: one line per search. The file is not
    /// searchable, so the words searched for never come back as hits. For a
    /// caller who saw `personal/` it is in `personal/logs/`: words may tell.
    pub fn deep_searched(
        &self,
        who: &str,
        query: &str,
        reason: &str,
        seal: Seal,
        now: &Utc,
    ) -> Result<(), StoreError> {
        check_name("agent", who)?;
        let logs = if seal.personal {
            "logs"
        } else {
            "personal/logs"
        };
        let path = self
            .root
            .join(format!("{logs}/{}/deep-searches.log", now.date()));
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let line = format!(
            "{} {who} searched for \"{}\": {}\n",
            now.iso(),
            field(query),
            field(reason)
        );
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)?
            .write_all(line.as_bytes())?;
        Ok(())
    }

    /// Note that `who`, not a personal agent, opened `personal/` because the
    /// user asked, in `personal/logs/<date>/opened.log`: one line per call.
    pub fn personal_opened(
        &self,
        who: &str,
        what: &str,
        asked: &str,
        now: &Utc,
    ) -> Result<(), StoreError> {
        check_name("agent", who)?;
        let dir = self.root.join(format!("personal/logs/{}", now.date()));
        fs::create_dir_all(&dir)?;
        let line = format!(
            "{} {who} opened {}; the user asked: {}\n",
            now.iso(),
            field(what),
            field(asked)
        );
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(dir.join("opened.log"))?
            .write_all(line.as_bytes())?;
        Ok(())
    }

    /// The page about the project a session works in, found from the name
    /// of its folder: a page in `wiki/` or `notes/` named like the folder,
    /// one whose `Also called:` line lists it, or one whose name the folder's
    /// name starts with ("claude-trading" for a folder "claude-trading-team").
    /// Returns the page's path and text.
    pub fn project_page(&self, folder: &str, seal: Seal) -> Option<(String, String)> {
        let name = folder
            .trim()
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("");
        let wanted = slug(name);
        if wanted.is_empty() {
            return None;
        }
        let mut pages = Vec::new();
        for dir in ["wiki", "notes"] {
            let mut found: Vec<PathBuf> = fs::read_dir(self.root.join(dir))
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|e| e == "md"))
                .collect();
            found.sort();
            pages.extend(found);
        }
        let stem = |path: &Path| slug(&path.file_stem().unwrap_or_default().to_string_lossy());
        let page = |path: &Path| {
            let rel = self.rel(path);
            // Read as the caller may read: a sealed door gets no session record.
            self.read_as(&rel, seal).ok().map(|text| (rel, text))
        };
        if let Some(path) = pages.iter().find(|path| stem(path) == wanted) {
            return page(path);
        }
        let called = pages
            .iter()
            .filter_map(|path| page(path))
            .find(|(_, text)| {
                text.lines()
                    .filter_map(|line| line.trim().strip_prefix("Also called:"))
                    .flat_map(|names| names.split(','))
                    .any(|other| slug(other) == wanted)
            });
        if called.is_some() {
            return called;
        }
        // A one-word page name is too easy to match by accident.
        pages
            .iter()
            .filter(|path| {
                let stem = stem(path);
                stem.contains('-') && wanted.starts_with(&format!("{stem}-"))
            })
            .max_by_key(|path| stem(path).len())
            .and_then(|path| page(path))
    }

    /// Whether a file the store itself names exists.
    pub fn has(&self, rel: &str) -> bool {
        self.root.join(rel).is_file()
    }

    /// Write a file the store itself names; without `replace`, only if there
    /// is none yet.
    pub fn create(&self, rel: &str, body: &str, replace: bool) -> Result<(), StoreError> {
        let path = self.root.join(rel);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut opts = fs::OpenOptions::new();
        opts.write(true);
        if replace {
            opts.create(true).truncate(true);
        } else {
            opts.create_new(true);
        }
        opts.open(&path)?.write_all(body.as_bytes())?;
        crate::index::changed();
        Ok(())
    }

    /// `search_counted`, for a caller that wants only the lines.
    pub fn search(
        &self,
        query: &str,
        dir: &str,
        limit: usize,
        deep: bool,
        seal: Seal,
    ) -> Result<Vec<Hit>, StoreError> {
        self.search_counted(query, dir, limit, deep, seal)
            .map(|found| found.hits)
    }

    /// Case-insensitive text search under `dir`. `query` may hold several
    /// words or alternatives separated by spaces or commas ("release deploy
    /// ship"), with a phrase in double quotes kept whole; a line matches when
    /// it contains any of them. A page the query names comes first, then
    /// files that match more of the terms. With no `dir` and `deep` false,
    /// only working memory is searched: the archive, logs, messages and
    /// hand-offs are the deeper layer.
    pub fn search_counted(
        &self,
        query: &str,
        dir: &str,
        limit: usize,
        deep: bool,
        seal: Seal,
    ) -> Result<Search, StoreError> {
        let mut found = self.scan(&query_terms(query), dir, deep, seal)?;
        let words: Vec<String> = slug(query).split('-').map(str::to_string).collect();
        // Stable: the order `scan` gave holds within each group.
        found.sort_by_key(|file| std::cmp::Reverse(named_by(&words, &file.path)));
        Ok(choose(found, limit))
    }

    /// True when working memory answers `query`: one of its files holds at
    /// least half of the query's terms, rounded up. A file that has only one
    /// common word out of several does not count, so the deeper layer is not
    /// held back by it.
    pub fn working_answers(&self, query: &str, seal: Seal) -> Result<bool, StoreError> {
        let terms = query_terms(query);
        if terms.is_empty() {
            return Ok(false);
        }
        let needed = terms.len().div_ceil(2);
        let found = self.scan(&terms, "", false, seal)?;
        Ok(found.first().is_some_and(|file| file.terms >= needed))
    }

    /// Every file under `dir` that holds any of `terms`, with how many of the
    /// terms it holds and its matching lines, best first.
    fn scan(
        &self,
        terms: &[String],
        dir: &str,
        deep: bool,
        seal: Seal,
    ) -> Result<Vec<Matched>, StoreError> {
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        if !self.scan_only {
            if let Some(index) = crate::index::for_root(&self.root) {
                match self.indexed(&index, terms, dir, deep, seal) {
                    Ok(found) => return Ok(found),
                    // A path error is the caller's; anything else falls back to the scan.
                    Err(IndexedError::Store(e)) => return Err(e),
                    Err(IndexedError::Index(e)) => {
                        eprintln!("lucid-dream: search index failed, scanning instead: {e}")
                    }
                    Err(IndexedError::NoWords) => {}
                }
            }
        }
        let working_only = dir.trim().is_empty() && !deep;
        let start = self.resolve(dir)?;
        self.allow(&start, seal)?;
        let mut files = Vec::new();
        self.walk(&start, &mut files)?;
        files.sort();
        let mut found: Vec<Matched> = Vec::new();
        for file in files {
            if !searchable(&file) || self.allow(&file, seal).is_err() {
                continue;
            }
            let rel = self.rel(&file);
            if working_only && is_deep(&rel) {
                continue;
            }
            // Unreadable or non-UTF-8 files are skipped rather than failing the search.
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            let mut matched = vec![false; terms.len()];
            let mut hits = Vec::new();
            for (i, line) in text.lines().enumerate() {
                let line_lower = line.to_lowercase();
                let mut held = Vec::new();
                for (n, term) in terms.iter().enumerate() {
                    if line_lower.contains(term.as_str()) {
                        matched[n] = true;
                        held.push(n);
                    }
                }
                if !held.is_empty() {
                    hits.push(Hit {
                        path: rel.clone(),
                        line: i + 1,
                        text: line.trim().chars().take(MAX_HIT_CHARS).collect(),
                        terms: held,
                    });
                }
            }
            if !hits.is_empty() {
                found.push(Matched {
                    path: rel,
                    terms: matched.iter().filter(|m| **m).count(),
                    hits,
                });
            }
        }
        // Stable: files that match equally stay in path order.
        found.sort_by_key(|file| std::cmp::Reverse(file.terms));
        Ok(found)
    }

    /// `scan`, answered from the index: the pieces that hold the terms are
    /// grouped by file, each file's matching lines picked out, and files
    /// ranked by how many of the terms they hold, then by their best piece.
    fn indexed(
        &self,
        index: &crate::index::Index,
        terms: &[String],
        dir: &str,
        deep: bool,
        seal: Seal,
    ) -> Result<Vec<Matched>, IndexedError> {
        let start = self.resolve(dir).map_err(IndexedError::Store)?;
        self.allow(&start, seal).map_err(IndexedError::Store)?;
        // Looking for changed files means visiting every file, so it is done
        // at most every few seconds, and at once after the server wrote one.
        if let Some(writes) = index.due() {
            let files = self.searchable_files().map_err(IndexedError::Store)?;
            index.refresh(&files).map_err(IndexedError::Index)?;
            index.looked(writes);
        }
        let under = self.rel(&start);
        let only_file = start.is_file().then(|| under.clone());
        let folder = (!under.is_empty() && only_file.is_none()).then_some(under.as_str());
        let scope = crate::index::Scope {
            working_only: dir.trim().is_empty() && !deep,
            seal,
            folder,
        };
        // Terms with no word in them (punctuation alone) are left to the scan,
        // which matches any text.
        let Some(pieces) = index.search(terms, &scope).map_err(IndexedError::Index)? else {
            return Err(IndexedError::NoWords);
        };
        // Plain words also match by stem, so "trading" picks out a line with "trade".
        let stemmed: Vec<Option<Vec<String>>> = terms
            .iter()
            .map(|t| {
                t.chars()
                    .all(char::is_alphanumeric)
                    .then(|| index.stems(t))
                    .filter(|s| !s.is_empty())
            })
            .collect();
        struct File {
            matched: Vec<bool>,
            best: f32,
            hits: Vec<Hit>,
        }
        let mut by_file: Vec<(String, File)> = Vec::new();
        for piece in pieces {
            if only_file.as_ref().is_some_and(|f| *f != piece.path) {
                continue;
            }
            // The index knows the folder by its exact spelling only.
            if seal.personal && is_personal(&piece.path) {
                continue;
            }
            let at = match by_file.iter().position(|(p, _)| *p == piece.path) {
                Some(at) => at,
                None => {
                    by_file.push((
                        piece.path.clone(),
                        File {
                            matched: vec![false; terms.len()],
                            best: piece.score,
                            hits: Vec::new(),
                        },
                    ));
                    by_file.len() - 1
                }
            };
            let file = &mut by_file[at].1;
            for (i, line) in piece.text.lines().enumerate() {
                let lower = line.to_lowercase();
                let mut line_stems: Option<Vec<String>> = None;
                let mut held = Vec::new();
                for (n, term) in terms.iter().enumerate() {
                    let found = lower.contains(term.as_str())
                        || stemmed[n].as_ref().is_some_and(|stems| {
                            let have = line_stems.get_or_insert_with(|| index.stems(line));
                            stems.iter().all(|s| have.contains(s))
                        });
                    if found {
                        file.matched[n] = true;
                        held.push(n);
                    }
                }
                if !held.is_empty() {
                    file.hits.push(Hit {
                        path: piece.path.clone(),
                        line: piece.line + i,
                        text: line.trim().chars().take(MAX_HIT_CHARS).collect(),
                        terms: held,
                    });
                }
            }
        }
        let mut ranked: Vec<(f32, Matched)> = by_file
            .into_iter()
            .filter(|(_, f)| !f.hits.is_empty())
            .map(|(path, mut f)| {
                f.hits.sort_by_key(|h| h.line);
                f.hits.dedup_by_key(|h| h.line);
                let terms = f.matched.iter().filter(|m| **m).count();
                let hits = f.hits;
                (f.best, Matched { path, terms, hits })
            })
            .collect();
        ranked.sort_by(|(best_a, a), (best_b, b)| {
            (b.terms.cmp(&a.terms))
                .then(best_b.total_cmp(best_a))
                .then_with(|| a.path.cmp(&b.path))
        });
        Ok(ranked.into_iter().map(|(_, file)| file).collect())
    }
}

pub const EVERYONE: &str = "all";

const MAX_MESSAGES: usize = 50;

/// A message one agent left for another.
pub struct Message {
    pub path: String,
    pub from: String,
    pub to: String,
    pub at: String,
    pub re: Option<String>,
    /// Set when the message is for one session of the recipient (or several,
    /// separated by commas), not all of them.
    pub session: Option<String>,
    /// True when the server chose that session because the sender named
    /// none. If the session has ended since, any session may read it.
    pub picked: bool,
    /// The sender's own session, so a reply can come back to it.
    pub from_session: Option<String>,
    /// Which session held that number when the message was sent (see
    /// `Around::key`): before 0.32.0 a number could pass to another session.
    pub from_key: Option<String>,
    pub text: String,
}

/// The `session` of a stored reply that belongs to no session now around.
pub const UNASSIGNED: &str = "unknown";

/// Why a reply was given to no session.
pub enum Held {
    /// The message it answers does not say which session sent it.
    Unknown,
    /// That message names this number, but not which session held it.
    Unconfirmed(String),
    /// The session that asked, which had this number, is no longer around.
    Gone(String),
}

impl Held {
    fn why(asked: Option<String>, key: Option<String>) -> Held {
        match (asked, key) {
            (None, _) => Held::Unknown,
            (Some(asked), None) => Held::Unconfirmed(asked),
            (Some(asked), Some(_)) => Held::Gone(asked),
        }
    }
}

/// What a message's `re` says about who it answers.
enum Reply {
    /// It answers nothing its recipient sent.
    New,
    /// A message of the recipient's: the session number and key it carried.
    To(Option<String>, Option<String>),
}

/// A session around, with what `Presence` leaves out.
struct Around {
    presence: Presence,
    /// The same for as long as this is the same session, whatever its number.
    key: String,
    /// When it got its number: an older message to that number is not its.
    since: i64,
    /// It has listened for messages, whether or not it does right now.
    listens: bool,
}

/// Who gets an unread message without anything new being started for it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reach {
    /// A session that is listening.
    Listening,
    /// A Claude cloud session, woken by its own id.
    Cloud,
    /// A reply that belongs to no session: it waits to be asked for.
    Unassigned,
    /// Nobody.
    Nobody,
}

impl Reach {
    pub fn name(self) -> &'static str {
        match self {
            Reach::Listening => "listening",
            Reach::Cloud => "cloud",
            Reach::Unassigned => "unassigned",
            Reach::Nobody => "nobody",
        }
    }
}

/// Which sessions of the recipient a message is for.
pub enum Audience {
    /// The sender named none: the server picks one.
    Pick,
    /// These session numbers.
    Sessions(Vec<String>),
    /// Every session of the recipient.
    Every,
}

impl Audience {
    /// From the `session` argument of `send`: nothing, "all", or numbers
    /// such as "3", "#3" or "1,3".
    pub fn parse(raw: Option<&str>) -> Audience {
        let raw = raw.unwrap_or("").trim();
        if raw.eq_ignore_ascii_case("all") {
            return Audience::Every;
        }
        let sessions: Vec<String> = raw
            .split([',', ';', ' '])
            .map(label)
            .filter(|s| !s.is_empty())
            .collect();
        if sessions.is_empty() {
            Audience::Pick
        } else {
            Audience::Sessions(sessions)
        }
    }
}

/// What `send_for` did: where the message is, and which sessions it is for
/// (none means every session), chosen by the server when `picked`.
pub struct Sent {
    pub path: String,
    pub sessions: Vec<String>,
    pub picked: bool,
    /// Set for a reply that was given to no session, with the reason.
    pub held: Option<Held>,
    /// The same message was already stored moments ago, by a call whose
    /// answer the sender never got; nothing new was stored or rung.
    pub repeated: bool,
}

/// A send repeated within this long, word for word to the same recipient, is
/// the same message: a retry after a lost answer, not a second message.
const SAME_SEND_SECS: i64 = 10 * 60;

/// A session that has announced itself: which agent, what it calls itself,
/// where it runs, and whether it is listening for messages right now.
pub struct Presence {
    pub agent: String,
    /// What tells one session from another, such as Claude Code's session id.
    /// Empty when the client has none; such a session is told apart by its
    /// name and device alone.
    pub id: String,
    /// When listed: the session's number, which is its address. At check-in
    /// it only matters for a session with no `id`, as the folder it is in.
    pub session: String,
    /// What the session is about, for people reading the list.
    pub title: String,
    pub device: String,
    pub project: String,
    pub live: bool,
    pub at: i64,
}

/// A session counts as listening if it checked in this recently.
pub const LISTENING_SECS: i64 = 90;
/// A session unseen for this long counts as ended: it leaves the list. Its
/// number stays its own.
const PRESENCE_KEPT_SECS: i64 = 3 * 24 * 3600;
/// Before 0.32.0 a number was given out again once its session had ended. In
/// a store from then, new sessions are numbered from above this, so that an
/// old number still written down somewhere never means one of them.
const REUSED_UP_TO: u64 = 99;

/// A session number and the one session it belongs to, for good: a line
/// `<number> <key> <unix time given>` of `.lucid/session-numbers`.
struct Given {
    number: u64,
    key: String,
    since: i64,
}

impl Given {
    fn parse(line: &str) -> Option<Given> {
        let mut parts = line.split(' ');
        Some(Given {
            number: parts.next()?.parse().ok()?,
            key: parts.next()?.to_string(),
            since: parts.next()?.parse().ok()?,
        })
    }

    fn line(&self) -> String {
        format!("{} {} {}\n", self.number, self.key, self.since)
    }
}

/// What tells one session from another: its agent and its presence file.
fn session_key_of(agent: &str, file: &str) -> String {
    sha256_hex(format!("{agent}/{file}").as_bytes())[..16].to_string()
}

fn parse_message(path: String, body: &str) -> Option<Message> {
    let (head, text) = body.strip_prefix("---\n")?.split_once("\n---\n")?;
    let get = |key: &str| {
        head.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
            .map(str::to_string)
    };
    Some(Message {
        path,
        from: get("from")?,
        to: get("to")?,
        at: get("at").unwrap_or_default(),
        re: get("re"),
        session: get("session"),
        picked: get("picked").as_deref() == Some("true"),
        from_session: get("from_session"),
        from_key: get("from_key"),
        text: text.trim().to_string(),
    })
}

/// The bridge: agents leave each other messages that wait in `messages/`
/// until the recipient's next session picks them up.
impl Store {
    #[cfg(test)]
    pub fn send(
        &self,
        from: &str,
        to: &str,
        text: &str,
        re: Option<&str>,
        now: &Utc,
    ) -> Result<String, StoreError> {
        self.send_to(from, to, None, text, re, now)
    }

    /// Like `send`, optionally for one named session of the recipient; with
    /// none named, every session of the recipient may read it.
    #[cfg(test)]
    pub fn send_to(
        &self,
        from: &str,
        to: &str,
        session: Option<&str>,
        text: &str,
        re: Option<&str>,
        now: &Utc,
    ) -> Result<String, StoreError> {
        let audience = match session {
            Some(session) => Audience::Sessions(vec![label(session)]),
            None => Audience::Every,
        };
        self.send_for(from, None, to, audience, text, re, now)
            .map(|sent| sent.path)
    }

    /// What a message to `to` with this `re` answers.
    fn reply(&self, to: &str, re: Option<&str>) -> Reply {
        let Some(re) = re.map(str::trim).filter(|re| !re.is_empty()) else {
            return Reply::New;
        };
        let original = self
            .read(re)
            .ok()
            .and_then(|body| parse_message(String::new(), &body));
        match original {
            Some(m) if m.from == to => Reply::To(m.from_session, m.from_key),
            Some(_) => Reply::New,
            // A message that cannot be found was still answered; anything
            // else in `re` is a topic, not a message.
            None if re.starts_with("messages/") => Reply::To(None, None),
            None => Reply::New,
        }
    }

    /// Whether sessions of `agent` listen, so that a message left open to any
    /// of them would be pushed into one.
    pub fn listens(&self, agent: &str) -> bool {
        self.around(agent, crate::util::unix_now())
            .iter()
            .any(|a| a.listens)
    }

    /// The sessions a stored message is for: none means all of them, and
    /// `UNASSIGNED` that it is a reply whose session is not around, or was
    /// sent to a number before its present holder got it. Judged again at each
    /// reading, because a session the server chose may have ended.
    fn wanted(&self, m: &Message, around: &[Around]) -> Vec<String> {
        let named: Vec<String> = match &m.session {
            Some(session) => session.split(',').map(str::to_string).collect(),
            None => return Vec::new(),
        };
        let sent = Utc::parse_compact(&m.at.replace(['-', ':'], "")).unwrap_or(i64::MAX);
        let holder = |n: &String| around.iter().find(|a| a.presence.session == *n);
        let is_around = |n: &String| holder(n).is_some_and(|a| a.since <= sent);
        match self.reply(&m.to, m.re.as_deref()) {
            // Also when the sender named the number it was asked from, as a
            // process of an older version stores it.
            Reply::To(asked, key)
                if m.picked || (named.len() == 1 && named.first() == asked.as_ref()) =>
            {
                let asker = around.iter().find(|a| Some(&a.key) == key.as_ref());
                vec![asker.map_or(UNASSIGNED.into(), |a| a.presence.session.clone())]
            }
            // A picked session that has ended: the message is anyone's.
            Reply::New if m.picked && !named.iter().any(is_around) => Vec::new(),
            _ => {
                let mut theirs = named;
                theirs.retain(|n| holder(n).is_none() || is_around(n));
                if theirs.is_empty() {
                    theirs.push(UNASSIGNED.into());
                }
                theirs
            }
        }
    }

    fn reach(&self, m: &Message, around: &[Around]) -> Reach {
        let wanted = self.wanted(m, around);
        // A reply left open to every session starts nothing either: what was
        // started would answer it, and be answered, without end.
        let open_reply = wanted.is_empty()
            && m.to != EVERYONE
            && matches!(self.reply(&m.to, m.re.as_deref()), Reply::To(..));
        let mut to = around
            .iter()
            .map(|a| &a.presence)
            .filter(|p| wanted.is_empty() || wanted.contains(&p.session));
        if to.clone().any(|p| p.live) {
            Reach::Listening
        } else if !wanted.is_empty() && to.any(|p| crate::cloud::is_cloud_id(&p.id)) {
            Reach::Cloud
        } else if open_reply || wanted.iter().any(|w| w == UNASSIGNED) {
            Reach::Unassigned
        } else {
            Reach::Nobody
        }
    }

    /// Every unread message for `who`, with who gets it as things are.
    pub fn unread_reach(&self, who: &str) -> Result<Vec<(String, Reach)>, StoreError> {
        check_name("agent", who)?;
        let dir = self.root.join("messages");
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let seen_text = match fs::read_to_string(self.root.join(".lucid").join("seen").join(who)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            read => read.unwrap_or_default(),
        };
        let seen: std::collections::HashSet<&str> = seen_text.lines().collect();
        let around = self.around(who, crate::util::unix_now());
        let mut files = Vec::new();
        self.walk(&dir, &mut files)?;
        files.sort();
        let mut unread = Vec::new();
        for file in files {
            let path = self.rel(&file);
            if seen.contains(path.as_str()) {
                continue;
            }
            let Some(m) = fs::read_to_string(&file)
                .ok()
                .and_then(|b| parse_message(path, &b))
            else {
                continue;
            };
            if m.to == who || (m.to == EVERYONE && m.from != who) {
                let reach = self.reach(&m, &around);
                unread.push((m.path, reach));
            }
        }
        Ok(unread)
    }

    /// Leave a message for `to`. `from_session` is the sender's own session
    /// number, if it has one, so that a reply finds its way back.
    #[allow(clippy::too_many_arguments)]
    pub fn send_for(
        &self,
        from: &str,
        from_session: Option<&str>,
        to: &str,
        audience: Audience,
        text: &str,
        re: Option<&str>,
        now: &Utc,
    ) -> Result<Sent, StoreError> {
        check_name("sender", from)?;
        check_name("recipient", to)?;
        // Many sessions share one agent name. One of them may write to
        // another, but only by its number, and never to itself.
        if from == to {
            let mine = from_session.map(label).filter(|v| !v.is_empty());
            let others = matches!(&audience, Audience::Sessions(sessions)
                if !sessions.is_empty() && !sessions.iter().any(|s| Some(s) == mine.as_ref()));
            if !others {
                return Err(StoreError::Invalid(format!(
                    "{to} is your own agent name. To message another of its sessions, name it \
                     with `session` (its number in `who`); a session cannot message itself"
                )));
            }
        }
        let text = check_text(text)?;
        let hash = &sha256_hex(text.as_bytes())[..8];
        let at = crate::util::unix_now();
        let reply = self.reply(to, re);
        let asker = |key: &Option<String>| {
            self.around(to, at)
                .into_iter()
                .find(|a| Some(&a.key) == key.as_ref())
                .map(|a| a.presence.session)
        };
        // Naming the number a message came from, or the one its sender has
        // now, means that session, so it is delivered like any reply and not
        // to whoever holds the number when it is read.
        let audience = match (audience, &reply) {
            (Audience::Sessions(named), Reply::To(asked, key))
                if named.len() == 1
                    && (named.first() == asked.as_ref()
                        || named.first() == asker(key).as_ref()) =>
            {
                Audience::Pick
            }
            (audience, _) => audience,
        };
        if let Some(earlier) =
            self.same_send(from, from_session, to, &audience, hash, text, re, now)
        {
            return Ok(earlier);
        }
        let mut held = None;
        let (sessions, picked) = match audience {
            Audience::Every => (Vec::new(), false),
            Audience::Sessions(sessions) => {
                for session in &sessions {
                    self.reachable(to, session, at)?;
                }
                (sessions, false)
            }
            // A message to every agent goes to every session of each.
            Audience::Pick if to == EVERYONE => (Vec::new(), false),
            Audience::Pick => match reply {
                Reply::To(asked, key) => {
                    let session = asker(&key);
                    if session.is_none() {
                        held = Some(Held::why(asked, key));
                    }
                    (session.into_iter().collect(), true)
                }
                // The lowest-numbered session listening right now.
                Reply::New => match self.around(to, at).into_iter().find(|a| a.presence.live) {
                    Some(one) => (vec![one.presence.session], true),
                    None => (Vec::new(), false),
                },
            },
        };
        let mut body = format!("---\nfrom: {from}\nto: {to}\nat: {}\n", now.iso());
        if let Some(re) = re.map(field).filter(|v| !v.is_empty()) {
            body.push_str(&format!("re: {re}\n"));
        }
        if let Some(mine) = from_session.map(label).filter(|v| !v.is_empty()) {
            body.push_str(&format!("from_session: {mine}\n"));
            let around = self.around(from, at);
            if let Some(sender) = around.iter().find(|a| a.presence.session == mine) {
                body.push_str(&format!("from_key: {}\n", sender.key));
            }
        }
        if held.is_some() {
            body.push_str(&format!("session: {UNASSIGNED}\n"));
        } else if !sessions.is_empty() {
            body.push_str(&format!("session: {}\n", sessions.join(",")));
        }
        if picked {
            body.push_str("picked: true\n");
        }
        body.push_str(&format!("---\n\n{text}\n"));
        let rel = format!("messages/{}/{}-{from}-{hash}.md", now.date(), now.compact());
        self.create(&rel, &body, true)?;
        // Every listener, in this process or in a door's, watches this file
        // to learn at once that there is something to fetch.
        let _ = fs::write(self.sent_marker(), &rel);
        // Subscribers to "a new message for you" are called in the
        // background; the message is stored whatever happens to them.
        crate::events::message_stored(&self.root, to, from, &rel, now);
        Ok(Sent {
            path: rel,
            sessions,
            picked,
            held,
            repeated: false,
        })
    }

    /// Refuses a session number that no session of `to` can be reached by, so
    /// that the sender learns it instead of the message waiting for nobody.
    fn reachable(&self, to: &str, session: &str, now: i64) -> Result<(), StoreError> {
        let mut around = self.everyone_around(now);
        if !around.iter().any(|a| a.presence.session == session) {
            // Its check-in may be half written at this moment: look again.
            std::thread::sleep(std::time::Duration::from_millis(50));
            around = self.everyone_around(now);
        }
        let own = |a: &Around| a.presence.agent == to && !crate::roster::is_bare(&a.presence);
        let why = match around.iter().find(|a| a.presence.session == session) {
            Some(a) if to == EVERYONE || a.presence.agent == to => return Ok(()),
            // An agent that announces no sessions may run inside another's.
            Some(_) if !around.iter().any(own) => return Ok(()),
            Some(a) => format!("session {session} is {}'s, not {to}'s", a.presence.agent),
            None => match session.parse::<u64>() {
                Ok(n) if self.numbers(now)?.iter().any(|g| g.number == n) => format!(
                    "session {session} has ended or was last seen over 3 days ago. If it comes \
                     back it has the same number, and no other session gets it"
                ),
                Ok(_) => format!("no session around has the number {session}"),
                Err(_) => format!("{session:?} is not a session number"),
            },
        };
        Err(StoreError::Invalid(format!(
            "not sent: {why}. Look in `who` for the session that has this work now and send to \
             its number, or leave out `session` to let any session of {to} read it"
        )))
    }

    /// The message this send repeats, if the same sender sent the same text
    /// to the same recipient, about the same thing and for the same sessions,
    /// in the last few minutes. A call whose answer was lost in transit can
    /// then be retried without the message arriving twice.
    #[allow(clippy::too_many_arguments)]
    fn same_send(
        &self,
        from: &str,
        from_session: Option<&str>,
        to: &str,
        audience: &Audience,
        hash: &str,
        text: &str,
        re: Option<&str>,
        now: &Utc,
    ) -> Option<Sent> {
        let now_secs = Utc::parse_compact(&now.compact())?;
        let suffix = format!("-{from}-{hash}.md");
        let days: std::collections::BTreeSet<String> = [now_secs, now_secs - SAME_SEND_SECS]
            .into_iter()
            .map(|t| Utc::from_unix(t).date())
            .collect();
        let wanted_re = re.map(field).filter(|v| !v.is_empty());
        let mine = from_session.map(label).filter(|v| !v.is_empty());
        let mut found = None;
        for day in days {
            let dir = self.root.join("messages").join(&day);
            for file in fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                let Some(stamp) = name.strip_suffix(&suffix) else {
                    continue;
                };
                let Some(at) = Utc::parse_compact(stamp) else {
                    continue;
                };
                if !(0..=SAME_SEND_SECS).contains(&(now_secs - at)) {
                    continue;
                }
                let rel = format!("messages/{day}/{name}");
                let Some(m) = fs::read_to_string(file.path())
                    .ok()
                    .and_then(|b| parse_message(rel.clone(), &b))
                else {
                    continue;
                };
                let sessions: Vec<String> = m
                    .session
                    .as_deref()
                    .map(|s| s.split(',').map(str::to_string).collect())
                    .unwrap_or_default();
                let same_audience = match audience {
                    Audience::Every => m.session.is_none(),
                    Audience::Sessions(asked) => *asked == sessions,
                    // The server chose last time; it would choose alike now.
                    Audience::Pick => m.picked || m.session.is_none(),
                };
                if m.to == to
                    && m.text == text.trim()
                    && m.re.as_deref().map(field) == wanted_re
                    && m.from_session == mine
                    && same_audience
                    && found.as_ref().is_none_or(|(t, _)| at > *t)
                {
                    // A reply is where its asker is now, which may have changed.
                    let mut held = None;
                    let sessions = match self.reply(to, re) {
                        Reply::To(asked, key) if m.picked => {
                            let wanted = self.wanted(&m, &self.around(to, now_secs));
                            if wanted == [UNASSIGNED] {
                                held = Some(Held::why(asked, key));
                                Vec::new()
                            } else {
                                wanted
                            }
                        }
                        _ => sessions,
                    };
                    found = Some((
                        at,
                        Sent {
                            path: rel,
                            sessions,
                            picked: m.picked,
                            held,
                            repeated: true,
                        },
                    ));
                }
            }
        }
        found.map(|(_, sent)| sent)
    }

    /// The file that changes whenever a message is sent.
    pub fn sent_marker(&self) -> PathBuf {
        self.root.join(".lucid").join("sent")
    }

    /// Messages addressed to `who` or to everyone, oldest first. By default
    /// only those `who` has not marked seen; with `include_seen`, the most
    /// recent ones regardless. `mark_seen` records the returned ones as seen.
    /// An agent runs many sessions under one name, so a session-start hook
    /// only peeks: a message keeps being shown until a session that actually
    /// read it asks for it with `mark_seen`.
    #[cfg(test)]
    pub fn messages(
        &self,
        who: &str,
        include_seen: bool,
        mark_seen: bool,
    ) -> Result<Vec<Message>, StoreError> {
        self.messages_for(who, None, include_seen, mark_seen)
    }

    /// Like `messages`, for one session. A message sent to a named session is
    /// returned only to that session; a caller with no session name sees such
    /// messages only when it asks for everything (`include_seen`).
    pub fn messages_for(
        &self,
        who: &str,
        session: Option<&str>,
        include_seen: bool,
        mark_seen: bool,
    ) -> Result<Vec<Message>, StoreError> {
        check_name("agent", who)?;
        let dir = self.root.join("messages");
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let seen_file = self.root.join(".lucid").join("seen").join(who);
        let seen_text = fs::read_to_string(&seen_file).unwrap_or_default();
        let seen: std::collections::HashSet<&str> = seen_text.lines().collect();

        let around = self.around(who, crate::util::unix_now());

        let mut files = Vec::new();
        self.walk(&dir, &mut files)?;
        files.sort();
        let mut found = Vec::new();
        for file in files {
            let path = self.rel(&file);
            let was_seen = seen.contains(path.as_str());
            if was_seen && !include_seen {
                continue;
            }
            let Some(mut message) = fs::read_to_string(&file)
                .ok()
                .and_then(|b| parse_message(path, &b))
            else {
                continue;
            };
            let wanted = self.wanted(&message, &around);
            let unassigned = wanted == [UNASSIGNED];
            // A message from the reader's own agent is for it only when another
            // session of that agent sent it to this session by number.
            let from_sibling = message.from == who
                && message.to == who
                && match session {
                    Some(mine) => {
                        wanted.iter().any(|w| w == mine)
                            && message.from_session.as_deref() != Some(mine)
                    }
                    None => unassigned,
                };
            let addressed = if message.from == who {
                from_sibling
            } else {
                message.to == who || message.to == EVERYONE
            };
            // An unassigned reply is handed only to a caller that names no
            // session: a listening session always names itself.
            let for_this_session = wanted.is_empty()
                || match session {
                    Some(mine) => wanted.iter().any(|w| w == mine),
                    None => include_seen || unassigned,
                };
            if addressed && for_this_session {
                message.session = (!wanted.is_empty()).then(|| wanted.join(","));
                found.push((message, was_seen));
            }
        }
        let extra = found.len().saturating_sub(MAX_MESSAGES);
        let kept: Vec<(Message, bool)> = if include_seen {
            found.into_iter().skip(extra).collect()
        } else {
            found.into_iter().take(MAX_MESSAGES).collect()
        };

        let newly_seen: String = kept
            .iter()
            .filter(|(_, was_seen)| !was_seen)
            .map(|(m, _)| format!("{}\n", m.path))
            .collect();
        if mark_seen && !newly_seen.is_empty() {
            if let Some(dir) = seen_file.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&seen_file)?
                .write_all(newly_seen.as_bytes())?;
        }
        Ok(kept.into_iter().map(|(m, _)| m).collect())
    }

    /// The sessions of agent `who` that have unread messages addressed to them
    /// alone, which `messages_for` returns only to a caller naming that
    /// session. Lets a caller that named none learn that it should.
    pub fn waiting_sessions(&self, who: &str) -> Result<Vec<String>, StoreError> {
        check_name("agent", who)?;
        let dir = self.root.join("messages");
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let seen_text =
            fs::read_to_string(self.root.join(".lucid").join("seen").join(who)).unwrap_or_default();
        let seen: std::collections::HashSet<&str> = seen_text.lines().collect();
        let around = self.around(who, crate::util::unix_now());
        let mut files = Vec::new();
        self.walk(&dir, &mut files)?;
        let mut waiting = std::collections::BTreeSet::new();
        for file in files {
            let path = self.rel(&file);
            if seen.contains(path.as_str()) {
                continue;
            }
            let Some(m) = fs::read_to_string(&file)
                .ok()
                .and_then(|b| parse_message(path, &b))
            else {
                continue;
            };
            if m.to == who || (m.to == EVERYONE && m.from != who) {
                let wanted = self.wanted(&m, &around);
                waiting.extend(wanted.into_iter().filter(|w| w != UNASSIGNED));
            }
        }
        Ok(waiting.into_iter().collect())
    }
}

/// Presence: sessions announce themselves so other agents can see who is
/// around and address one of them. Kept in `.lucid/presence/`, outside git.
impl Store {
    /// Every number given out, and to which session. A store from before
    /// 0.32.0 has no list yet: then each session around has the number it goes
    /// by, since its presence file was made.
    fn numbers(&self, now: i64) -> io::Result<Vec<Given>> {
        match fs::read_to_string(self.numbers_file()) {
            Ok(text) => return Ok(text.lines().filter_map(Given::parse).collect()),
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            Err(_) => {}
        }
        let mut old = Vec::new();
        let root = self.root.join(".lucid").join("presence");
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        for agent_dir in fs::read_dir(root).into_iter().flatten().flatten() {
            let agent = agent_dir.file_name().to_string_lossy().into_owned();
            for file in fs::read_dir(agent_dir.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let entry = fs::read_to_string(file.path())
                    .ok()
                    .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                    .unwrap_or_default();
                let made = file.metadata().and_then(|m| m.created()).ok();
                let since = made
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(now, |d| d.as_secs() as i64);
                let key = session_key_of(&agent, &file.file_name().to_string_lossy());
                let at = entry["at"].as_i64().unwrap_or(0);
                old.push((at, entry["number"].as_u64().unwrap_or(0), key, since));
            }
        }
        let highest = old.iter().map(|(_, number, ..)| *number).max();
        // Of two with one number, it is the one seen last that goes by it.
        old.sort_by_key(|(at, ..)| std::cmp::Reverse(*at));
        let mut given = vec![Given {
            number: REUSED_UP_TO.max(highest.unwrap_or(0)),
            key: "-".into(),
            since: 0,
        }];
        for (at, number, key, since) in old {
            let taken = given.iter().any(|g| g.number == number && g.key != "-");
            if number > 0 && !taken && now - at <= PRESENCE_KEPT_SECS {
                given.push(Given { number, key, since });
            }
        }
        Ok(given)
    }

    fn numbers_file(&self) -> PathBuf {
        self.root.join(".lucid").join("session-numbers")
    }

    /// The number of the session with this key: the one it has had before, or
    /// the next that no session ever had. One process at a time, as each door
    /// is a process of its own.
    fn number_for(&self, key: &str, now: i64) -> Result<u64, StoreError> {
        let path = self.numbers_file();
        fs::create_dir_all(self.root.join(".lucid"))?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        let mut given = self.numbers(now)?;
        let known = given.iter().find(|g| g.key == key).map(|g| g.number);
        let number = known.unwrap_or_else(|| given.iter().map(|g| g.number).max().unwrap_or(0) + 1);
        if known.is_some() && path.exists() {
            return Ok(number);
        }
        if known.is_none() {
            given.push(Given {
                number,
                key: key.to_string(),
                since: now,
            });
        }
        // Written whole and renamed into place, so a reader never sees half,
        // and on disk first: a list lost in a power cut would start again.
        let tmp = path.with_extension("tmp");
        let mut file = fs::File::create(&tmp)?;
        file.write_all(given.iter().map(Given::line).collect::<String>().as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &path)?;
        Ok(number)
    }

    /// Records that a session is around and returns its number, which is how
    /// it is addressed. A number is given to one session, across all agents,
    /// and never to another: a session that comes back has the one it had.
    pub fn check_in(&self, presence: &Presence) -> Result<String, StoreError> {
        check_name("agent", &presence.agent)?;
        let (id, device) = (label(&presence.id), label(&presence.device));
        // Without an id, a session is told apart by its folder and device.
        let file = if id.is_empty() {
            format!("{}--{device}.json", label(&presence.session))
        } else {
            format!("id-{id}.json")
        };
        let dir = self
            .root
            .join(".lucid")
            .join("presence")
            .join(&presence.agent);
        // First the number: a store that has presence files but no list of
        // numbers is taken for one from before there was a list.
        let number = self.number_for(&session_key_of(&presence.agent, &file), presence.at)?;
        fs::create_dir_all(&dir)?;
        let mine = dir.join(file);
        let before = fs::read_to_string(&mine)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .unwrap_or_default();
        // What the session is about, for whoever reads the list. A check-in
        // that has no title (the channel helper's) keeps the one given before.
        let title = match field(&presence.title) {
            new if !new.is_empty() => new,
            _ => before["title"].as_str().unwrap_or("").to_string(),
        };
        // A hook checking in for a session whose helper is listening does not
        // mark it as gone quiet.
        let live = presence.live
            || (before["live"] == true
                && presence.at - before["at"].as_i64().unwrap_or(0) <= LISTENING_SECS);
        let mut entry = serde_json::json!({
            "number": number, "title": title, "device": device,
            "project": field(&presence.project), "live": live, "at": presence.at,
        });
        // A Claude cloud session's id, kept as given: the file name folds its
        // case, and waking the session needs it exactly.
        if crate::cloud::is_cloud_id(presence.id.trim()) {
            entry["cloud"] = serde_json::Value::String(presence.id.trim().to_string());
        }
        fs::write(mine, entry.to_string())?;
        Ok(number.to_string())
    }

    /// Sessions seen in the last day, listening ones first, then most recent.
    /// A session that has ended leaves the list at once.
    pub fn check_out(&self, agent: &str, id: &str) -> Result<(), StoreError> {
        check_name("agent", agent)?;
        let id = label(id);
        if !id.is_empty() {
            let dir = self.root.join(".lucid").join("presence").join(agent);
            let _ = fs::remove_file(dir.join(format!("id-{id}.json")));
        }
        Ok(())
    }

    pub fn who(&self, now: i64) -> Vec<Presence> {
        self.everyone_around(now)
            .into_iter()
            .map(|a| a.presence)
            .collect()
    }

    /// What tells the session now numbered `number` from any that had or will
    /// have that number.
    pub fn session_key(&self, agent: &str, number: &str) -> Option<String> {
        let around = self.around(agent, crate::util::unix_now());
        let one = around.into_iter().find(|a| a.presence.session == number)?;
        Some(one.key)
    }

    /// The number the session with this key has now, if it is around.
    pub fn session_with_key(&self, agent: &str, key: &str) -> Option<String> {
        let around = self.around(agent, crate::util::unix_now());
        let one = around.into_iter().find(|a| a.key == key)?;
        Some(one.presence.session)
    }

    /// The sessions of one agent, as `who` lists them.
    fn around(&self, agent: &str, now: i64) -> Vec<Around> {
        let mut all = self.everyone_around(now);
        all.retain(|a| a.presence.agent == agent);
        all
    }

    fn everyone_around(&self, now: i64) -> Vec<Around> {
        let mut found = Vec::new();
        let given = self.numbers(now).unwrap_or_default();
        let given: std::collections::HashMap<&str, &Given> =
            given.iter().map(|g| (g.key.as_str(), g)).collect();
        let root = self.root.join(".lucid").join("presence");
        for agent_dir in fs::read_dir(root).into_iter().flatten().flatten() {
            let agent = agent_dir.file_name().to_string_lossy().into_owned();
            for file in fs::read_dir(agent_dir.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let Some(entry) = fs::read_to_string(file.path())
                    .ok()
                    .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                else {
                    continue;
                };
                let text = |key: &str| entry[key].as_str().unwrap_or("").to_string();
                let at = entry["at"].as_i64().unwrap_or(0);
                if now - at > PRESENCE_KEPT_SECS {
                    continue;
                }
                let name = file.file_name().to_string_lossy().into_owned();
                let key = session_key_of(&agent, &name);
                // One that an older version checked in gets its own number
                // when it next checks in here.
                let Some(own) = given.get(key.as_str()) else {
                    continue;
                };
                let presence = Presence {
                    agent: agent.clone(),
                    // Only a cloud session's id is kept; others need none here.
                    id: text("cloud"),
                    session: own.number.to_string(),
                    title: text("title"),
                    device: text("device"),
                    project: text("project"),
                    // A listener that stopped checking in is no longer listening.
                    live: entry["live"] == true && now - at <= LISTENING_SECS,
                    at,
                };
                found.push(Around {
                    presence,
                    key,
                    since: own.since,
                    listens: entry["live"] == true,
                });
            }
        }
        let number = |p: &Presence| p.session.parse::<u64>().unwrap_or(0);
        found.sort_by_key(|a| (a.presence.agent.clone(), number(&a.presence)));
        found
    }
}

#[cfg(test)]
mod message_tests {
    use super::tests::Temp;
    use super::*;

    /// A send whose answer was lost can be retried: the same words to the
    /// same recipient within minutes are the same message, stored once.
    #[test]
    fn a_retried_send_is_stored_once() {
        let t = Temp::new();
        let s = t.store();
        let at = |secs: i64| Utc::from_unix(1_797_818_700 + secs);
        let send = |to: &str, audience: Audience, text: &str, re: Option<&str>, secs: i64| {
            s.send_for("claude", Some("17"), to, audience, text, re, &at(secs))
                .unwrap()
        };
        for n in 1..=8 {
            around(&s, "messenger", &format!("m{n}"), false);
        }
        let first = send("messenger", Audience::Every, "Deploy 0.26.0.", None, 0);
        assert!(!first.repeated);
        let again = send("messenger", Audience::Every, "Deploy 0.26.0.", None, 90);
        assert!(again.repeated);
        assert_eq!(again.path, first.path);
        assert_eq!(s.messages("messenger", true, false).unwrap().len(), 1);

        // Anything different is a message of its own.
        for other in [
            send("messenger", Audience::Every, "Deploy 0.26.1.", None, 100),
            send("chatgpt", Audience::Every, "Deploy 0.26.0.", None, 100),
            send(
                "messenger",
                Audience::Sessions(vec!["8".into()]),
                "Deploy 0.26.0.",
                None,
                100,
            ),
            send(
                "messenger",
                Audience::Every,
                "Deploy 0.26.0.",
                Some("messages/x.md"),
                100,
            ),
            send(
                "messenger",
                Audience::Every,
                "Deploy 0.26.0.",
                None,
                11 * 60,
            ),
        ] {
            assert!(!other.repeated, "{}", other.path);
        }
        let other_session = s
            .send_for(
                "claude",
                Some("2"),
                "messenger",
                Audience::Every,
                "Deploy 0.26.0.",
                None,
                &at(120),
            )
            .unwrap();
        assert!(!other_session.repeated);
    }

    #[test]
    fn a_message_waits_for_its_recipient_and_is_delivered_once() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::from_unix(1_700_000_000);
        let path = s
            .send(
                "claude",
                "codex",
                "The API changed; see notes/api.md.",
                None,
                &now,
            )
            .unwrap();
        assert!(path.starts_with("messages/2023-11-14/20231114T221320Z-claude-"));
        s.send(
            "grok",
            "all",
            "I am offline until Monday.",
            Some(&path),
            &Utc::from_unix(1_700_000_050),
        )
        .unwrap();

        assert!(s
            .messages("claude", false, true)
            .unwrap()
            .iter()
            .all(|m| m.from == "grok"));
        let for_codex = s.messages("codex", false, true).unwrap();
        assert_eq!(for_codex.len(), 2);
        assert_eq!(
            (for_codex[0].from.as_str(), for_codex[0].to.as_str()),
            ("claude", "codex")
        );
        assert_eq!(for_codex[0].text, "The API changed; see notes/api.md.");
        assert_eq!(for_codex[1].re.as_deref(), Some(path.as_str()));
        assert!(s.messages("codex", false, true).unwrap().is_empty());
        assert_eq!(s.messages("codex", true, true).unwrap().len(), 2);
        assert!(s.messages("grok", false, true).unwrap().is_empty());
    }

    #[test]
    fn peeking_leaves_a_message_unread_for_the_next_session() {
        let t = Temp::new();
        let s = t.store();
        s.send(
            "grok",
            "claude",
            "Hello from Grok.",
            None,
            &Utc::from_unix(1_700_000_000),
        )
        .unwrap();
        // Two sessions start and peek; both see it.
        assert_eq!(s.messages("claude", false, false).unwrap().len(), 1);
        assert_eq!(s.messages("claude", false, false).unwrap().len(), 1);
        // One of them reads it for real; later sessions are not shown it again.
        assert_eq!(s.messages("claude", false, true).unwrap().len(), 1);
        assert!(s.messages("claude", false, false).unwrap().is_empty());
    }

    #[test]
    fn a_message_for_one_session_reaches_only_that_session() {
        let t = Temp::new();
        let s = t.store();
        around(&s, "claude", "trade", false);
        around(&s, "claude", "dev", false);
        let start = crate::util::unix_now();
        let now = Utc::from_unix(start);
        s.send_to(
            "grok",
            "claude",
            Some("#1"),
            "Check the stop loss.",
            None,
            &now,
        )
        .unwrap();
        s.send(
            "grok",
            "claude",
            "For any Claude.",
            None,
            &Utc::from_unix(start + 10),
        )
        .unwrap();

        let texts = |session: Option<&str>, all: bool| -> Vec<String> {
            s.messages_for("claude", session, all, false)
                .unwrap()
                .into_iter()
                .map(|m| m.text)
                .collect()
        };
        assert_eq!(
            texts(Some("1"), false),
            ["Check the stop loss.", "For any Claude."]
        );
        assert_eq!(texts(Some("2"), false), ["For any Claude."]);
        assert_eq!(texts(None, false), ["For any Claude."]);
        // Asking for everything, without a session name, shows targeted ones too.
        assert_eq!(texts(None, true).len(), 2);
        assert_eq!(
            s.messages_for("claude", Some("1"), false, false).unwrap()[0]
                .session
                .as_deref(),
            Some("1")
        );
    }

    fn around(s: &Store, agent: &str, id: &str, live: bool) -> String {
        s.check_in(&Presence {
            agent: agent.into(),
            id: id.into(),
            session: "x".into(),
            title: String::new(),
            device: "mac".into(),
            project: "/x".into(),
            live,
            at: crate::util::unix_now(),
        })
        .unwrap()
    }

    #[test]
    fn a_cloud_session_keeps_its_exact_id_and_others_keep_none() {
        let t = Temp::new();
        let s = t.store();
        let cloud = "session_01EXAMPLEEXAMPLEEXAMPLEA";
        assert_eq!(around(&s, "claude", cloud, false), "1");
        assert_eq!(around(&s, "claude", "0d6789be-a447-4753-ae49", false), "2");
        let ids: Vec<(String, String)> = s
            .who(crate::util::unix_now())
            .into_iter()
            .map(|p| (p.session, p.id))
            .collect();
        assert_eq!(
            ids,
            [("1".into(), cloud.into()), ("2".into(), String::new())]
        );
        // A later check-in keeps the same number and the exact id.
        assert_eq!(around(&s, "claude", cloud, true), "1");
        assert_eq!(s.who(crate::util::unix_now())[0].id, cloud);
    }

    #[test]
    fn a_message_with_no_session_named_goes_to_one_listening_session() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::now();
        // Three Claude sessions: #1 is not listening, #2 and #3 are.
        assert_eq!(around(&s, "claude", "a", false), "1");
        assert_eq!(around(&s, "claude", "b", true), "2");
        assert_eq!(around(&s, "claude", "c", true), "3");
        let unread = |session: &str| {
            s.messages_for("claude", Some(session), false, false)
                .unwrap()
                .len()
        };

        let sent = s
            .send_for("grok", None, "claude", Audience::Pick, "one", None, &now)
            .unwrap();
        assert_eq!(
            (sent.sessions.as_slice(), sent.picked),
            (&["2".to_string()][..], true)
        );
        assert_eq!((unread("1"), unread("2"), unread("3")), (0, 1, 0));

        // Several on request, or every session.
        let some = Audience::parse(Some("#1, 3"));
        s.send_for("grok", None, "claude", some, "two", None, &now)
            .unwrap();
        assert_eq!((unread("1"), unread("2"), unread("3")), (1, 1, 1));
        let every = Audience::parse(Some("ALL"));
        let sent = s
            .send_for("grok", None, "claude", every, "three", None, &now)
            .unwrap();
        assert!(sent.sessions.is_empty() && !sent.picked);
        assert_eq!((unread("1"), unread("2"), unread("3")), (2, 2, 2));

        // The picked session ends before reading: the message is anyone's.
        s.check_out("claude", "b").unwrap();
        assert_eq!((unread("1"), unread("3")), (3, 3));

        // An agent with no sessions around gets it unaddressed, as before.
        let sent = s
            .send_for("claude", None, "grok", Audience::Pick, "hi", None, &now)
            .unwrap();
        assert!(sent.sessions.is_empty() && !sent.picked);
        assert_eq!(s.messages("grok", false, false).unwrap().len(), 1);
    }

    #[test]
    fn a_reply_comes_back_to_the_session_that_asked() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::now();
        assert_eq!(around(&s, "claude", "a", true), "1");
        assert_eq!(around(&s, "claude", "b", true), "2");
        // Session 2 asks Grok something and says who is asking.
        let asked = s
            .send_for(
                "claude",
                Some("#2"),
                "grok",
                Audience::Pick,
                "tests?",
                None,
                &now,
            )
            .unwrap();
        let reply = s
            .send_for(
                "grok",
                None,
                "claude",
                Audience::Pick,
                "green",
                Some(&asked.path),
                &now,
            )
            .unwrap();
        assert_eq!(reply.sessions, ["2"]);
        // Without `re` a listening session gets it.
        let other = s
            .send_for("grok", None, "claude", Audience::Pick, "fyi", None, &now)
            .unwrap();
        assert_eq!(other.sessions, ["1"]);
        s.check_out("claude", "b").unwrap();
        let late = s
            .send_for(
                "grok",
                None,
                "claude",
                Audience::Pick,
                "late",
                Some(&asked.path),
                &now,
            )
            .unwrap();
        assert!(late.sessions.is_empty() && matches!(late.held, Some(Held::Gone(n)) if n == "2"));
    }

    fn unread(s: &Store, session: Option<&str>) -> Vec<String> {
        s.messages_for("claude", session, false, false)
            .unwrap()
            .into_iter()
            .map(|m| m.text)
            .collect()
    }

    fn answer(s: &Store, session: Option<&str>, text: &str, re: &str) -> Sent {
        let to = Audience::parse(session);
        s.send_for("messenger", None, "claude", to, text, Some(re), &Utc::now())
            .unwrap()
    }

    fn ask(s: &Store, from_session: Option<&str>, text: &str) -> String {
        let to = Audience::Pick;
        s.send_for(
            "claude",
            from_session,
            "messenger",
            to,
            text,
            None,
            &Utc::now(),
        )
        .unwrap()
        .path
    }

    fn reaches(s: &Store) -> Vec<Reach> {
        let unread = s.unread_reach("claude").unwrap();
        unread.into_iter().map(|(_, reach)| reach).collect()
    }

    #[test]
    fn a_reply_to_a_message_without_a_session_is_given_to_none() {
        let t = Temp::new();
        let s = t.store();
        assert_eq!(around(&s, "claude", "asker", false), "1");
        assert_eq!(around(&s, "claude", "unrelated", true), "2");
        let asked = ask(&s, None, "question");
        let reply = answer(&s, None, "answer", &asked);
        assert!(reply.sessions.is_empty() && matches!(reply.held, Some(Held::Unknown)));
        assert!(unread(&s, Some("1")).is_empty() && unread(&s, Some("2")).is_empty());
        assert_eq!(unread(&s, None), ["answer"]);
        assert!(s.waiting_sessions("claude").unwrap().is_empty());
        assert_eq!(reaches(&s), [Reach::Unassigned]);
        // A retry is the same reply; naming a session, or all, is not.
        assert!(matches!(
            answer(&s, None, "answer", &asked),
            Sent {
                repeated: true,
                held: Some(Held::Unknown),
                ..
            }
        ));
        let every = answer(&s, Some("all"), "answer", &asked);
        assert!(!every.repeated && every.held.is_none());
        // One that cannot be found is no better known.
        let lost = answer(&s, None, "lost", "messages/2026-01-01/none.md");
        assert!(matches!(lost.held, Some(Held::Unknown)));
        assert_eq!(answer(&s, Some("1"), "named", &asked).sessions, ["1"]);
        // A topic in `re` is no reply, nor is a follow-up to one's own message.
        assert_eq!(answer(&s, None, "topic", "the release").sessions, ["2"]);
        let own = answer(&s, None, "first", "").path;
        assert_eq!(answer(&s, None, "second", &own).sessions, ["2"]);
    }

    #[test]
    fn a_pick_made_by_an_older_server_for_such_a_reply_does_not_count() {
        // A process that was not restarted yet still writes these.
        let t = Temp::new();
        let s = t.store();
        assert_eq!(around(&s, "claude", "unrelated", true), "1");
        let asked = ask(&s, None, "question");
        let numbered = ask(&s, Some("9"), "from a number with no key");
        for (n, re, chosen) in [
            (0, &asked, "session: 1\npicked: true"),
            (1, &numbered, "session: 9"),
        ] {
            let old = format!(
                "---\nfrom: messenger\nto: claude\nat: x\nre: {re}\n{chosen}\n---\n\nold {n}\n"
            );
            let path = format!("messages/2026-01-01/20260101T00000{n}Z-messenger-0.md");
            s.create(&path, &old, false).unwrap();
        }
        assert!(unread(&s, Some("1")).is_empty() && unread(&s, Some("9")).is_empty());
        assert_eq!(unread(&s, None), ["old 0", "old 1"]);
        let found = s.messages_for("claude", None, false, false).unwrap();
        assert!(found
            .iter()
            .all(|m| m.session.as_deref() == Some(UNASSIGNED)));
    }

    #[test]
    fn a_reply_never_goes_to_a_session_that_came_after_the_asker() {
        let t = Temp::new();
        let s = t.store();
        assert_eq!(around(&s, "claude", "asker", true), "1");
        let asked = ask(&s, Some("1"), "question");
        // Sent while the asker is around, but not read before it ends.
        assert_eq!(answer(&s, None, "early", &asked).sessions, ["1"]);
        s.check_out("claude", "asker").unwrap();
        assert_eq!(around(&s, "claude", "next", true), "2");
        assert!(unread(&s, Some("2")).is_empty());
        // Sent afterwards, whether or not it names the number.
        for (session, text) in [(None, "late"), (Some("1"), "late, named")] {
            let late = answer(&s, session, text, &asked);
            assert!(matches!(late.held, Some(Held::Gone(n)) if n == "1"));
            assert!(answer(&s, session, text, &asked).repeated);
        }
        // A retry of the early one is told how things are now.
        let again = answer(&s, None, "early", &asked);
        assert!(again.repeated && matches!(again.held, Some(Held::Gone(n)) if n == "1"));
        assert!(unread(&s, Some("2")).is_empty());
        assert_eq!(reaches(&s), [Reach::Unassigned; 3]);
        // The asker returns, under its own number, and finds all three.
        assert_eq!(around(&s, "claude", "asker", false), "1");
        let found = s.messages_for("claude", Some("1"), false, false).unwrap();
        assert_eq!(found.len(), 3);
        assert!(found.iter().all(|m| m.session.as_deref() == Some("1")));
        assert_eq!(answer(&s, None, "late", &asked).sessions, ["1"]);
        assert!(unread(&s, Some("2")).is_empty());
    }

    #[test]
    fn a_number_without_a_key_is_not_trusted_even_when_the_sender_repeats_it() {
        let t = Temp::new();
        let s = t.store();
        // Session 1 was not around when this was sent, as in a message from
        // before keys were kept; whoever is 1 now may be another session.
        let asked = ask(&s, Some("1"), "question");
        assert_eq!(around(&s, "claude", "next", true), "1");
        for (session, text) in [(None, "a"), (Some("1"), "b")] {
            let reply = answer(&s, session, text, &asked);
            assert!(matches!(reply.held, Some(Held::Unconfirmed(n)) if n == "1"));
        }
        assert!(unread(&s, Some("1")).is_empty());
        // Meant for whoever is 1 now: a new message, not a reply.
        assert_eq!(answer(&s, Some("1"), "b", "").sessions, ["1"]);
        assert_eq!(unread(&s, Some("1")), ["b"]);
    }

    #[test]
    fn the_same_answer_to_another_session_is_not_the_askers() {
        let t = Temp::new();
        let s = t.store();
        around(&s, "claude", "asker", true);
        around(&s, "claude", "other", true);
        let asked = ask(&s, Some("1"), "question");
        let now = Utc::now();
        let later = Utc::from_unix(Utc::parse_compact(&now.compact()).unwrap() + 1);
        let send = |to: &str, at: &Utc| {
            let to = Audience::parse(Some(to));
            s.send_for(
                "messenger",
                None,
                "claude",
                to,
                "approved",
                Some(&asked),
                at,
            )
            .unwrap()
        };
        assert_eq!(send("2", &now).sessions, ["2"]);
        let mine = send("1", &later);
        assert!(!mine.repeated && mine.sessions == ["1"]);
        assert_eq!(unread(&s, Some("1")), ["approved"]);
    }

    #[test]
    fn a_reply_is_held_for_its_agent_even_when_no_session_listens() {
        let t = Temp::new();
        let s = t.store();
        // Nobody around at all, or only a session that does not listen: a
        // session that comes along later has no more claim to the reply.
        let asked = ask(&s, None, "question");
        assert!(answer(&s, None, "first", &asked).held.is_some());
        assert_eq!(around(&s, "claude", "later", false), "1");
        assert!(answer(&s, None, "second", &asked).held.is_some());
        assert!(unread(&s, Some("1")).is_empty());
        // Starting a session for it would do no good either: what was started
        // could answer, and be answered, for ever.
        assert_eq!(reaches(&s), [Reach::Unassigned; 2]);
        assert_eq!(unread(&s, None).len(), 2);
    }

    #[test]
    fn a_number_is_never_given_to_another_session() {
        let t = Temp::new();
        let s = t.store();
        let send = |s: &Store, n: &str, text: &str| {
            s.send_for(
                "grok",
                None,
                "claude",
                Audience::parse(Some(n)),
                text,
                None,
                &Utc::now(),
            )
        };
        let why = |sent: Result<Sent, StoreError>| match sent {
            Err(StoreError::Invalid(why)) => why,
            _ => panic!("it was sent"),
        };
        assert_eq!(around(&s, "claude", "first", true), "1");
        send(&s, "1", "waiting").unwrap();
        s.check_out("claude", "first").unwrap();

        // The next session has the next number, also after a restart, and
        // neither what waits for the first nor what is sent to it after.
        let s = t.store();
        assert_eq!(around(&s, "claude", "second", true), "2");
        let refused = why(send(&s, "1", "too late"));
        assert!(
            refused.contains("not sent: session 1 has ended"),
            "{refused}"
        );
        assert!(why(send(&s, "1,2", "both")).contains("session 1 has ended"));
        assert!(unread(&s, Some("2")).is_empty() && unread(&s, None).is_empty());

        // The first comes back: same number, and its message.
        let s = t.store();
        assert_eq!(around(&s, "claude", "first", false), "1");
        assert_eq!(unread(&s, Some("1")), ["waiting"]);
        send(&s, "1", "welcome back").unwrap();
        assert_eq!(unread(&s, Some("1")).len(), 2);
        assert!(unread(&s, Some("2")).is_empty());

        // An agent with no session of its own may run inside one of these.
        let bare = Presence {
            agent: "messenger".into(),
            id: String::new(),
            session: String::new(),
            title: String::new(),
            device: String::new(),
            project: String::new(),
            live: false,
            at: crate::util::unix_now(),
        };
        assert_eq!(s.check_in(&bare).unwrap(), "3");
        s.send_to("grok", "messenger", Some("2"), "x", None, &Utc::now())
            .unwrap();

        // Not a number of this agent's, or not a number at all.
        assert_eq!(around(&s, "codex", "c", false), "4");
        assert!(why(send(&s, "4", "x")).contains("session 4 is codex's"));
        assert!(why(send(&s, "9", "x")).contains("no session around has the number 9"));
        assert!(why(send(&s, "session_01abc", "x")).contains("not a session number"));
    }

    /// Each door is a process of its own: sessions that arrive at several at
    /// the same moment still get a number each.
    #[test]
    fn processes_sharing_a_store_never_give_one_number_twice() {
        const ROOT: &str = "LUCID_TEST_SHARED_ROOT";
        const EACH: usize = 15;
        if let Ok(root) = std::env::var(ROOT) {
            let s = Store::open(Path::new(&root)).unwrap();
            for i in 0..EACH {
                around(&s, "claude", &format!("{}-{i}", std::process::id()), false);
            }
            return;
        }
        let t = Temp::new();
        let s = t.store();
        let name = "store::message_tests::processes_sharing_a_store_never_give_one_number_twice";
        let doors: Vec<_> = (0..4)
            .map(|_| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([name, "--exact"])
                    .env(ROOT, s.root())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for mut door in doors {
            assert!(door.wait().unwrap().success());
        }
        let who = s.who(crate::util::unix_now());
        let numbers: std::collections::BTreeSet<&str> =
            who.iter().map(|p| p.session.as_str()).collect();
        assert_eq!((who.len(), numbers.len()), (4 * EACH, 4 * EACH));
    }

    /// A store from before 0.32.0 has numbers only in its presence files, and
    /// messages to numbers that have changed hands.
    #[test]
    fn sessions_open_during_the_upgrade_keep_their_numbers() {
        let t = Temp::new();
        let s = t.store();
        let now = crate::util::unix_now();
        let dir = s.root().join(".lucid").join("presence").join("claude");
        fs::create_dir_all(&dir).unwrap();
        for (id, number, at) in [
            ("open", 3, now),
            ("quiet", 5, now - 3600),
            ("ended", 7, now - PRESENCE_KEPT_SECS - 10),
        ] {
            let entry = serde_json::json!({ "number": number, "device": "pc", "at": at });
            fs::write(dir.join(format!("id-{id}.json")), entry.to_string()).unwrap();
        }
        let send = |text: &str, at: i64| {
            let at = Utc::from_unix(at);
            s.send_to("grok", "claude", Some("3"), text, None, &at)
                .unwrap();
        };
        // Seen before any session checks in with this version, and after.
        send("for an earlier 3", now - 86_400);
        send("for this 3", now + 5);
        for _ in 0..2 {
            let listed: Vec<String> = s.who(now).into_iter().map(|p| p.session).collect();
            assert_eq!(listed, ["3", "5"]);
            assert_eq!(unread(&s, Some("3")), ["for this 3"]);
            assert_eq!(unread(&s, None), ["for an earlier 3"]);
            assert_eq!(around(&s, "claude", "open", true), "3");
        }
        // New ones start above every number that was ever given out twice.
        assert_eq!(around(&s, "claude", "new", false), "100");
        assert_eq!(around(&s, "claude", "ended", false), "101");
        assert_eq!(around(&s, "claude", "quiet", false), "5");

        // Also when every session had ended by then.
        let t = Temp::new();
        let s = t.store();
        fs::create_dir_all(s.root().join(".lucid").join("presence").join("claude")).unwrap();
        assert_eq!(around(&s, "claude", "new", false), "100");
    }

    #[test]
    fn unread_messages_say_who_gets_them() {
        let t = Temp::new();
        let s = t.store();
        let send = |session: Option<&str>, text: &str| {
            let to = Audience::parse(session);
            s.send_for("grok", None, "claude", to, text, None, &Utc::now())
                .unwrap();
        };
        send(None, "a");
        assert_eq!(reaches(&s), [Reach::Nobody]);
        s.messages("claude", false, true).unwrap();
        around(&s, "claude", "session_01EXAMPLEEXAMPLEEXAMPLEA", false);
        around(&s, "claude", "idle", false);
        send(Some("1"), "b");
        assert_eq!(reaches(&s), [Reach::Cloud]);
        s.messages_for("claude", Some("1"), false, true).unwrap();
        // Idle, or ended since: nobody. A cloud session is not woken for a
        // message that does not name it.
        around(&s, "claude", "ending", false);
        for (session, text) in [(Some("2"), "c"), (Some("3"), "d"), (None, "e")] {
            send(session, text);
        }
        s.check_out("claude", "ending").unwrap();
        assert_eq!(reaches(&s), [Reach::Nobody; 3]);
        around(&s, "claude", "listener", true);
        let mut now = reaches(&s);
        now.sort_by_key(|r| r.name());
        assert_eq!(now, [Reach::Listening, Reach::Nobody, Reach::Nobody]);
    }

    #[test]
    fn sessions_are_numbered_and_stop_counting_as_listening() {
        let t = Temp::new();
        let s = t.store();
        let p = |agent: &str, id: &str, live: bool, at: i64| Presence {
            agent: agent.into(),
            id: id.into(),
            session: "lucid-dream".into(),
            title: String::new(),
            device: "Mac Neo".into(),
            project: "/Users/x/lucid-dream".into(),
            live,
            at,
        };
        // Two sessions in one folder, and one of another agent: a number each.
        assert_eq!(s.check_in(&p("claude", "a", true, 1000)).unwrap(), "1");
        assert_eq!(s.check_in(&p("claude", "b", false, 1001)).unwrap(), "2");
        assert_eq!(s.check_in(&p("codex", "c", false, 1002)).unwrap(), "3");
        // Each keeps its number as it checks in again, whatever the order.
        assert_eq!(s.check_in(&p("claude", "b", false, 1003)).unwrap(), "2");
        assert_eq!(s.check_in(&p("claude", "a", true, 1004)).unwrap(), "1");

        let seen: Vec<(String, String, bool)> = s
            .who(1010)
            .into_iter()
            .map(|p| (p.agent, p.session, p.live))
            .collect();
        let row = |agent: &str, n: &str, live| (agent.to_string(), n.to_string(), live);
        assert_eq!(
            seen,
            [
                row("claude", "1", true),
                row("claude", "2", false),
                row("codex", "3", false)
            ]
        );
        // With no further check-in, the listener has gone quiet.
        assert!(s.who(1004 + LISTENING_SECS + 1).iter().all(|p| !p.live));

        // A title is kept when a later check-in has none, and a hook's
        // check-in does not make a listening session look quiet.
        let titled = Presence {
            title: "Agent memory repo".into(),
            live: false,
            ..p("claude", "a", false, 1020)
        };
        s.check_in(&titled).unwrap();
        s.check_in(&p("claude", "a", true, 1030)).unwrap();
        let first = &s.who(1031)[0];
        assert_eq!(
            (first.title.as_str(), first.live),
            ("Agent memory repo", true)
        );

        // A session that says it has ended is off the list at once.
        s.check_out("codex", "c").unwrap();
        assert!(s.who(1031).iter().all(|p| p.agent != "codex"));

        // Three days after a session was last seen, it is off the list. Its
        // number does not go to the next new session.
        let later = 1003 + PRESENCE_KEPT_SECS + 10;
        s.check_in(&p("claude", "a", true, later)).unwrap();
        assert_eq!(s.who(later).len(), 1);
        assert_eq!(s.check_in(&p("claude", "d", true, later)).unwrap(), "4");
        assert_eq!(s.check_in(&p("claude", "b", true, later)).unwrap(), "2");
    }

    #[test]
    fn one_session_can_message_another_of_the_same_agent_by_number() {
        let t = Temp::new();
        let s = t.store();
        let to = |sessions: &[&str]| {
            Audience::Sessions(sessions.iter().map(|n| n.to_string()).collect())
        };
        for n in 1..=9 {
            around(&s, "claude", &format!("c{n}"), false);
        }
        let now = Utc::now();
        // Session 5 writes to session 7 of the same agent.
        s.send_for(
            "claude",
            Some("5"),
            "claude",
            to(&["7"]),
            "title fixed",
            None,
            &now,
        )
        .unwrap();
        let read = |session: Option<&str>| s.messages_for("claude", session, false, false).unwrap();
        assert_eq!(read(Some("7")).len(), 1);
        assert_eq!(read(Some("7"))[0].text.trim(), "title fixed");
        // The sender does not get its own message back, nor does any other session.
        assert!(read(Some("5")).is_empty());
        assert!(read(Some("9")).is_empty());
        assert!(read(None).is_empty());
        // Not to itself, not to "all", and not without naming a session.
        for audience in [to(&["5"]), to(&["5", "7"]), Audience::Every, Audience::Pick] {
            let refused = s.send_for("claude", Some("5"), "claude", audience, "x", None, &now);
            assert!(
                matches!(refused, Err(StoreError::Invalid(why)) if why.contains("own agent name"))
            );
        }
    }

    #[test]
    fn refuses_bad_messages() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::from_unix(0);
        for (from, to, text) in [
            ("claude", "claude", "hi"),
            ("claude", "../x", "hi"),
            ("claude", "codex", " "),
        ] {
            assert!(matches!(
                s.send(from, to, text, None, &now),
                Err(StoreError::Invalid(_))
            ));
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// An untrusted agent at a door.
    const NO_RECORDS: Seal = Seal {
        records: true,
        personal: false,
    };
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A throwaway store with a few files; removed when dropped.
    pub struct Temp(pub PathBuf);

    impl Temp {
        pub fn new() -> Temp {
            let dir = std::env::temp_dir().join(format!(
                "lucid-dream-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(dir.join("notes")).unwrap();
            fs::create_dir_all(dir.join(".git")).unwrap();
            fs::write(dir.join("MEMORY.md"), "# MEMORY\n- [Rust](notes/rust.md)\n").unwrap();
            fs::write(
                dir.join("notes/rust.md"),
                "Default to Rust.\nsaid_by: user\n",
            )
            .unwrap();
            fs::write(dir.join(".git/config"), "secret").unwrap();
            Temp(dir)
        }

        pub fn store(&self) -> Store {
            Store::open(&self.0).unwrap()
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reads_a_file() {
        let t = Temp::new();
        assert!(t
            .store()
            .read("notes/rust.md")
            .unwrap()
            .starts_with("Default to Rust."));
    }

    #[test]
    fn refuses_paths_outside_the_root() {
        let t = Temp::new();
        let s = t.store();
        for p in [
            "../x",
            "notes/../../x",
            "/etc/passwd",
            ".git/config",
            "notes/.hidden",
        ] {
            assert!(matches!(s.read(p), Err(StoreError::BadPath(_))), "{p}");
        }
        assert!(matches!(
            s.read("notes/none.md"),
            Err(StoreError::NotFound(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_that_leave_the_root() {
        let t = Temp::new();
        let outside = t.0.with_extension("outside");
        fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, t.0.join("notes/link.md")).unwrap();
        let s = t.store();
        assert!(matches!(
            s.read("notes/link.md"),
            Err(StoreError::BadPath(_))
        ));
        assert!(s
            .list("")
            .unwrap()
            .iter()
            .all(|e| e.path != "notes/link.md"));
        fs::remove_file(outside).unwrap();
    }

    #[test]
    fn lists_files_without_hidden_ones() {
        let t = Temp::new();
        let paths: Vec<String> = t
            .store()
            .list("")
            .unwrap()
            .into_iter()
            .map(|e| e.path)
            .collect();
        assert_eq!(paths, ["MEMORY.md", "notes/rust.md"]);
    }

    #[test]
    fn rules_are_the_bullets_under_the_rules_heading_only() {
        let text = "# Lessons\n\n- not a rule: before the heading\n\n## Rules\n\n- One.\n  wrapped text\n* star bullet\n-no space\n- Two.\n<!-- none yet -->\n\n## On probation\n\n- Candidate.\n\n## Rules extra\n\n- Nope.\n";
        assert_eq!(lesson_rules(text), ["- One.", "- Two."]);
        assert!(lesson_rules("## Rules\n\n<!-- none yet -->\n").is_empty());
        assert!(lesson_rules("").is_empty());
    }

    fn note<'a>(source: &'a str, said_by: &'a str, text: &'a str) -> Note<'a> {
        Note {
            source,
            said_by,
            kind: NoteKind::Fact,
            text,
            topic: Some("lang\nx: y"),
            origin: None,
            personal: false,
        }
    }

    #[test]
    fn remembers_into_the_inbox_with_its_voice() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::from_unix(1_700_000_000);
        let Remembered::New(path) = s
            .remember(&note("claude", "user", " Use Rust. "), &now)
            .unwrap()
        else {
            panic!("expected a new note");
        };
        assert!(path.starts_with("inbox/20231114T221320Z-claude-"));
        let body = s.read(&path).unwrap();
        assert!(body.starts_with("---\nsource: claude\nsaid_by: user\nat: 2023-11-14T22:13:20Z\n"));
        assert!(body.contains("topic: lang x: y\n---\n\nUse Rust.\n"));
    }

    #[test]
    fn the_same_statement_is_stored_once_even_after_archiving() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::from_unix(1_700_000_000);
        let Remembered::New(path) = s
            .remember(&note("claude", "user", "Use Rust."), &now)
            .unwrap()
        else {
            panic!()
        };
        let later = Utc::from_unix(1_700_000_999);
        assert!(matches!(
            s.remember(&note("codex", "user", "Use Rust."), &later)
                .unwrap(),
            Remembered::Duplicate(_)
        ));
        // A different voice saying the same thing is a different note.
        assert!(matches!(
            s.remember(&note("codex", "codex", "Use Rust."), &later)
                .unwrap(),
            Remembered::New(_)
        ));
        fs::create_dir_all(t.0.join("archive/inbox")).unwrap();
        let name = path.strip_prefix("inbox/").unwrap();
        fs::rename(t.0.join(&path), t.0.join("archive/inbox").join(name)).unwrap();
        assert!(matches!(
            s.remember(&note("claude", "user", "Use Rust."), &later)
                .unwrap(),
            Remembered::Duplicate(_)
        ));
    }

    #[test]
    fn refuses_bad_notes() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::from_unix(0);
        let big = "x".repeat(MAX_NOTE_BYTES + 1);
        for n in [
            note("claude", "user", "  "),
            note("claude", "user", &big),
            note("../x", "user", "a"),
            note("claude", "a/b", "a"),
        ] {
            assert!(matches!(s.remember(&n, &now), Err(StoreError::Invalid(_))));
        }
    }

    #[test]
    fn a_session_replaces_only_its_own_log() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::from_unix(1_700_000_000);
        let log = |summary| Log {
            source: "claude",
            summary,
            session: Some("ab/../12"),
            device: Some("mac"),
            project: None,
            personal: false,
        };
        let first = s.log(&log("one"), &now).unwrap();
        let second = s.log(&log("two"), &now).unwrap();
        assert_eq!(first, "logs/2023-11-14/ab12-claude.md");
        assert_eq!(first, second);
        assert!(s
            .read(&first)
            .unwrap()
            .ends_with("device: mac\n---\n\ntwo\n"));
        let loose = Log {
            source: "codex",
            summary: "three",
            session: None,
            device: None,
            project: None,
            personal: false,
        };
        assert_ne!(s.log(&loose, &now).unwrap(), first);
        assert_eq!(s.list("logs").unwrap().len(), 2);
    }

    #[test]
    fn searches_case_insensitively_with_a_limit() {
        let t = Temp::new();
        let s = t.store();
        let hits = s.search("RUST", "", 10, false, Seal::OPEN).unwrap();
        assert_eq!(hits.len(), 2);
        // The page the search names comes before the index that lists it.
        assert_eq!((hits[0].path.as_str(), hits[0].line), ("notes/rust.md", 1));
        assert_eq!(s.search("rust", "", 1, false, Seal::OPEN).unwrap().len(), 1);
        assert!(s
            .search("  ", "", 10, false, Seal::OPEN)
            .unwrap()
            .is_empty());
        assert!(s
            .search(" , ", "", 10, false, Seal::OPEN)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn several_words_find_more_and_the_best_file_comes_first() {
        let t = Temp::new();
        let s = t.store();
        fs::create_dir_all(t.0.join("wiki")).unwrap();
        fs::write(t.0.join("wiki/a.md"), "We ship on Fridays.\n").unwrap();
        fs::write(
            t.0.join("wiki/z.md"),
            "Release rule: deploy after tests.\nWe ship it then.\n",
        )
        .unwrap();
        // Words separated by spaces count one by one.
        let hits = s
            .search("deploy policy", "", 10, false, Seal::OPEN)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "wiki/z.md");
        // A quoted phrase is matched whole.
        assert!(s
            .search("\"deploy policy\"", "", 10, false, Seal::OPEN)
            .unwrap()
            .is_empty());
        let hits = s
            .search("Release, deploy , ship", "", 10, false, Seal::OPEN)
            .unwrap();
        let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        // z.md matches all three words, a.md one: z.md first despite its name.
        assert_eq!(paths, ["wiki/z.md", "wiki/z.md", "wiki/a.md"]);
    }

    /// A search that named lucid-dream once returned 50 lines from four long
    /// pages about other things and none from the lucid-dream page.
    #[test]
    fn long_pages_do_not_crowd_out_the_page_a_search_names() {
        let t = Temp::new();
        fs::create_dir_all(t.0.join("wiki")).unwrap();
        for page in ["bim", "contest", "trading", "user"] {
            let body = "The paid product has a price for customers.\n".repeat(30);
            fs::write(t.0.join(format!("wiki/{page}.md")), body).unwrap();
        }
        fs::write(
            t.0.join("wiki/lucid-dream.md"),
            format!(
                "# lucid-dream\n{}A shared memory for a personal user, not a team.\n",
                "Lucid-dream had a release.\n".repeat(30)
            ),
        )
        .unwrap();
        let query = "lucid-dream paid product price customers \"personal user\"";
        for s in [t.store(), t.store().scanning()] {
            let found = s.search_counted(query, "", 50, false, Seal::OPEN).unwrap();
            assert_eq!(found.hits.len(), 50);
            // The page the search names comes first, and its best line is kept
            // though thirty weaker ones stand before it.
            assert_eq!(found.hits[0].path, "wiki/lucid-dream.md");
            assert!(found.hits.iter().any(|h| h.text.contains("personal user")));
            // Every page has a say, and the answer owns up to what it left out.
            for page in ["bim", "contest", "trading", "user"] {
                let path = format!("wiki/{page}.md");
                assert!(found.hits.iter().filter(|h| h.path == path).count() >= 5);
            }
            assert_eq!(found.left_out, 32 + 4 * 30 - 50);
            // With room for one page only, the pages with no line are named.
            let few = s.search_counted(query, "", 5, false, Seal::OPEN).unwrap();
            assert!(few.hits.iter().all(|h| h.path == "wiki/lucid-dream.md"));
            assert_eq!(few.unseen.len(), 4);
        }
        // Naming a page does not make a weak match count as an answer.
        assert!(!t
            .store()
            .working_answers("bim one two three", Seal::OPEN)
            .unwrap());
    }

    #[test]
    fn the_index_stems_keeps_ids_whole_and_follows_the_files() {
        let t = Temp::new();
        let s = t.store();
        fs::create_dir_all(t.0.join("wiki")).unwrap();
        fs::write(t.0.join("wiki/desk.md"), "# Desk\nWe trade at the open.\n").unwrap();
        fs::write(
            t.0.join("wiki/prs.md"),
            "Merged PR #541 today.\nPR 54 too.\n",
        )
        .unwrap();
        // Stemming: only the index finds "trade" for "trading".
        let hits = s.search("trading", "", 10, false, Seal::OPEN).unwrap();
        assert_eq!((hits[0].path.as_str(), hits[0].line), ("wiki/desk.md", 2));
        assert!(Store::open(&t.0)
            .unwrap()
            .scanning()
            .search("trading", "", 10, false, Seal::OPEN)
            .unwrap()
            .is_empty());
        // An id matches whole.
        let hits = s.search("#541", "", 10, false, Seal::OPEN).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
        // Changed and deleted files are followed.
        fs::write(t.0.join("wiki/desk.md"), "Nothing here now.\n").unwrap();
        assert!(s
            .search("trading", "", 10, false, Seal::OPEN)
            .unwrap()
            .is_empty());
        fs::remove_file(t.0.join("wiki/prs.md")).unwrap();
        assert!(s
            .search("#541", "", 10, false, Seal::OPEN)
            .unwrap()
            .is_empty());
        assert!(t.0.join(".lucid/index/manifest.json").exists());
    }

    #[test]
    fn a_second_opener_never_wipes_an_index_in_use_and_punctuation_is_scanned() {
        let t = Temp::new();
        fs::create_dir_all(t.0.join("wiki")).unwrap();
        fs::write(t.0.join("wiki/a.md"), "We trade (daily).\n").unwrap();
        let root = fs::canonicalize(&t.0).unwrap();
        // Freshly opened, nothing committed yet, so no manifest.
        let first = crate::index::Index::open(&root).unwrap();
        assert!(crate::index::Index::open(&root).is_err());
        let s = t.store();
        first.refresh(&s.searchable_files().unwrap()).unwrap();
        assert!(root.join(".lucid/index/manifest.json").exists());
        drop(first);
        // A term with no word in it is matched by the scan.
        let hits = s.search("(", "", 10, false, Seal::OPEN).unwrap();
        assert!(hits.iter().any(|h| h.path == "wiki/a.md"));
    }

    #[test]
    fn index_and_scan_agree_on_plain_words() {
        let t = Temp::new();
        let s = t.store();
        fs::create_dir_all(t.0.join("notes")).unwrap();
        fs::create_dir_all(t.0.join("logs/2026-11-12")).unwrap();
        fs::write(
            t.0.join("notes/a.md"),
            "alpha beta\ngamma\n# H\nbeta again\n",
        )
        .unwrap();
        fs::write(t.0.join("notes/b.md"), "beta only\n").unwrap();
        fs::write(t.0.join("logs/2026-11-12/c.md"), "alpha in a log\n").unwrap();
        let scan = Store::open(&t.0).unwrap().scanning();
        // The same lines; files that match equally may come in another order,
        // since the index ranks them by relevance and the scan by name.
        let lines = |hits: Vec<Hit>| -> Vec<(String, usize)> {
            let mut lines: Vec<_> = hits.into_iter().map(|h| (h.path, h.line)).collect();
            lines.sort();
            lines
        };
        for (query, dir, deep) in [
            ("alpha beta", "", false),
            ("beta", "notes", false),
            ("alpha", "", true),
            ("alpha", "logs", false),
            ("gamma", "notes/a.md", false),
        ] {
            assert_eq!(
                lines(s.search(query, dir, 10, deep, Seal::OPEN).unwrap()),
                lines(scan.search(query, dir, 10, deep, Seal::OPEN).unwrap()),
                "{query} in {dir:?}"
            );
        }
    }

    #[test]
    fn a_broken_index_is_rebuilt_and_a_locked_one_falls_back_to_the_scan() {
        let t = Temp::new();
        fs::create_dir_all(t.0.join("wiki")).unwrap();
        fs::write(t.0.join("wiki/a.md"), "We trade daily.\n").unwrap();
        fs::create_dir_all(t.0.join(".lucid/index")).unwrap();
        fs::write(t.0.join(".lucid/index/manifest.json"), "not json").unwrap();
        fs::write(t.0.join(".lucid/index/meta.json"), "garbage").unwrap();
        let s = t.store();
        assert_eq!(
            s.search("trading", "", 10, false, Seal::OPEN)
                .unwrap()
                .len(),
            1
        );
        // Another process holding the writer: this one scans and still answers.
        let root = fs::canonicalize(&t.0).unwrap();
        let first = crate::index::for_root(&root).expect("the first opener writes");
        let files = s.searchable_files().unwrap();
        first.refresh(&files).unwrap();
        let other = crate::index::Index::open(&root).map(|_| ());
        assert!(other.is_err(), "a second writer must be refused");
        // Rebuilding refuses too, and leaves the live index alone.
        assert!(crate::index::rebuild(&root, &files).is_err());
        assert!(root.join(".lucid/index/manifest.json").exists());
        assert_eq!(
            s.search("trading", "", 10, false, Seal::OPEN)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn query_terms_split_on_spaces_commas_and_keep_quotes() {
        assert_eq!(
            query_terms("Kronos Chronos, C2"),
            ["kronos", "chronos", "c2"]
        );
        assert_eq!(
            query_terms("\"pull request 541\" ship"),
            ["pull request 541", "ship"]
        );
        assert!(query_terms(" , \"\" ,,").is_empty());
        assert_eq!(query_terms("a A\ta"), ["a"]);
    }

    #[test]
    fn working_memory_answers_only_with_half_the_words() {
        let t = Temp::new();
        let s = t.store();
        fs::create_dir_all(t.0.join("wiki")).unwrap();
        fs::write(t.0.join("wiki/zoo.md"), "The zebra lives here.\n").unwrap();
        assert!(s.working_answers("zebra", Seal::OPEN).unwrap());
        assert!(s.working_answers("zebra okapi", Seal::OPEN).unwrap());
        assert!(!s
            .working_answers("zebra okapi giraffe", Seal::OPEN)
            .unwrap());
        assert!(!s.working_answers("okapi", Seal::OPEN).unwrap());
        assert!(!s.working_answers(" , ", Seal::OPEN).unwrap());
    }

    #[test]
    fn the_archive_logs_and_messages_are_searched_only_when_going_deep() {
        let t = Temp::new();
        let s = t.store();
        for dir in [
            "archive/inbox",
            "logs/2026-11-12",
            "messages/2026-11-12",
            "inbox",
        ] {
            fs::create_dir_all(t.0.join(dir)).unwrap();
            fs::write(t.0.join(dir).join("x.md"), "the zebra detail\n").unwrap();
        }
        let paths = |deep, dir| -> Vec<String> {
            let hits = s.search("zebra", dir, 10, deep, Seal::OPEN).unwrap();
            hits.into_iter().map(|h| h.path).collect()
        };
        // Notes not yet dreamed are working memory; processed ones are not.
        assert_eq!(paths(false, ""), ["inbox/x.md"]);
        assert_eq!(paths(true, "").len(), 4);
        // Naming a folder searches it, whichever layer it is in.
        assert_eq!(paths(false, "logs"), ["logs/2026-11-12/x.md"]);
    }

    #[test]
    fn a_sealed_caller_cannot_list_read_or_search_session_records() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::from_unix(1_700_000_000);
        let record = s.record("claude", "s1", "the zebra detail", &now).unwrap();
        let log = Log {
            source: "claude",
            summary: "saw a zebra",
            session: Some("s1"),
            device: None,
            project: None,
            personal: false,
        };
        let summary = s.log(&log, &now).unwrap();

        // Open callers see both; a sealed one sees the summary only.
        assert!(s.read_as(&record, Seal::OPEN).is_ok());
        assert_eq!(
            s.search("zebra", "", 10, true, Seal::OPEN).unwrap().len(),
            2
        );
        assert_eq!(s.list_as("logs", Seal::OPEN).unwrap().len(), 2);
        assert!(s.read_as(&summary, NO_RECORDS).is_ok());
        let sealed: Vec<String> = s
            .search("zebra", "logs", 10, true, NO_RECORDS)
            .unwrap()
            .into_iter()
            .map(|h| h.path)
            .collect();
        assert!(sealed.len() == 1 && sealed[0] == summary);
        let listed = s.list_as("logs", NO_RECORDS).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, summary);
        // However the path is spelled.
        for spelling in [
            record.clone(),
            record.to_uppercase().replace("LOGS", "logs"),
            format!("./{record}"),
            record.replace("logs/", "logs/./"),
        ] {
            match s.read_as(&spelling, NO_RECORDS) {
                Err(StoreError::Invalid(why)) => assert_eq!(why, SEALED),
                Err(StoreError::NotFound(_)) => {} // a case-sensitive disk
                other => panic!("{spelling}: {:?}", other.map(|_| "read")),
            }
        }
    }

    #[test]
    fn a_large_file_is_read_a_few_lines_at_a_time() {
        let t = Temp::new();
        let s = t.store();
        let big: String = (1..=40_000)
            .map(|n| format!("line {n} of the record\n"))
            .collect();
        assert!(big.len() as u64 > MAX_READ_BYTES);
        fs::create_dir_all(t.0.join("logs/d")).unwrap();
        fs::write(t.0.join("logs/d/s-claude.record.md"), &big).unwrap();
        let rel = "logs/d/s-claude.record.md";
        assert!(matches!(s.read(rel), Err(StoreError::TooLarge(_))));
        assert_eq!(
            s.read_lines(rel, Seal::OPEN, 39_999, 5).unwrap(),
            format!(
                "{rel} lines 39999-40000:\nline 39999 of the record\nline 40000 of the record\n"
            )
        );
        assert!(s
            .read_lines(rel, Seal::OPEN, 0, 1)
            .unwrap()
            .ends_with("line 1 of the record\n"));
        assert_eq!(
            s.read_lines(rel, Seal::OPEN, 50_000, 5).unwrap(),
            format!("{rel} has no line 50000")
        );
        // Asking for everything still stops at the size a whole read allows.
        assert!(
            s.read_lines(rel, Seal::OPEN, 1, 1_000_000).unwrap().len()
                <= MAX_READ_BYTES as usize + 80
        );
        // The seal and the path rules hold for a ranged read too.
        assert!(matches!(
            s.read_lines(rel, NO_RECORDS, 1, 5),
            Err(StoreError::Invalid(_))
        ));
        assert!(s.read_lines("../x", Seal::OPEN, 1, 5).is_err());
    }

    #[test]
    fn a_session_record_grows_and_is_never_replaced() {
        let t = Temp::new();
        let s = t.store();
        let now = Utc::from_unix(1_700_000_000);
        let first = s
            .record("claude", "ab/../12", "### User\nhello", &now)
            .unwrap();
        let second = s
            .record("claude", "ab12", "### Assistant\nhi\n", &now)
            .unwrap();
        assert_eq!(first, "logs/2023-11-14/ab12-claude.record.md");
        assert_eq!(first, second);
        let text = s.read(&first).unwrap();
        assert!(text.starts_with("---\nsource: claude\nsession: ab12\nkind: record\n"));
        assert!(text.ends_with("### User\nhello\n\n### Assistant\nhi\n\n"));
        assert_eq!(text.matches("kind: record").count(), 1);
        for (session, part) in [("", "x"), ("../", "x"), ("s1", "  ")] {
            assert!(s.record("claude", session, part, &now).is_err());
        }
        let big = "x".repeat(MAX_RECORD_BYTES + 1);
        assert!(s.record("claude", "s1", &big, &now).is_err());
        // The summary log of the same session is a different file.
        let log = Log {
            source: "claude",
            summary: "sum",
            session: Some("ab12"),
            device: None,
            project: None,
            personal: false,
        };
        assert_ne!(s.log(&log, &now).unwrap(), first);
    }
}
