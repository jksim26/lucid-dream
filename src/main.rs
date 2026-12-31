//! lucid-dream: one shared memory that every agent reads and dream tidies.

mod brief;
mod channel;
mod client;
mod cloud;
mod doctor;
mod dream;
mod eval;
mod events;
mod handoff;
mod hooks;
mod http;
mod import;
mod index;
mod init;
mod kinds;
mod mcp;
mod oauth;
mod pair;
mod roster;
mod setup;
mod store;
mod tokens;
mod trust;
mod upgrade;
mod upstream;
mod util;
mod view;
mod watchdog;
mod webhook;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use serde_json::Value;

use client::Client;
use kinds::Kind;
use store::Store;
use tokens::Tokens;

const DEFAULT_BIND: &str = "127.0.0.1:7878";
const HOOK_TIMEOUT: Duration = Duration::from_secs(3);
const IMPORT_TIMEOUT: Duration = Duration::from_secs(30);

const USAGE: &str = "\
lucid-dream: one shared memory that every agent reads and dream tidies

On the machine that holds the memory:
  lucid-dream quickstart <dir> --agents grok,chatgpt,codex
                                                create the store, issue a token per agent
                                                and print the commands to run next
  lucid-dream init <dir>                        create a memory store (folders + git)
  lucid-dream token add <agent> [--label L] [--type personal|work] --root <dir>
                                                issue a token (shown once)
  lucid-dream pair <agent> [--label L] [--minutes N] [--type personal|work] --root <dir>
                                                print a one-time code the agent exchanges for
                                                its own token at /pair, so you never copy one
  lucid-dream pair chatgpt|muse|gemini --oauth --root <dir>
                                                print a one-time code for the sign-in page
                                                of a direct ChatGPT, Muse or Gemini connection
  lucid-dream view --root <dir> [--end]         print a one-time code to read the memory in a
                                                browser, at /view on the server's address;
                                                --end signs every browser out
  lucid-dream oauth status|revoke --root <dir>  show or end the OAuth sign-ins of ChatGPT, Muse
                                                and Gemini
  lucid-dream oauth allow <url> --root <dir>    let Gemini sign in: save the redirect URI its app
                                                shows; only that exact one is accepted
  lucid-dream brief grok|chatgpt --root <dir> [--host NAME]
                                                print a block to paste into that agent: its
                                                address and a fresh pairing code, no token
  lucid-dream token remove <agent> [--label L] --root <dir>  revoke a token
  lucid-dream token list --root <dir>           list tokens as agent/label
  lucid-dream serve --root <dir> [--bind ADDR]  serve MCP over HTTP at /mcp
  lucid-dream serve --root <dir> --doors grok=7882,chatgpt=7883
                                                also open a door per cloud agent, each on its
                                                own local port and accepting only that token
  lucid-dream serve --root <dir> --dream-at 03:00 [--dream-with \"codex exec ...\"]
                                                also tidy the memory every day at that time
                                                on this machine's clock; no scheduler needed
  lucid-dream serve --root <dir> --auto-upgrade  install new releases itself, once a day after
                                                the dream, and restart (off unless asked for)
  lucid-dream serve --root <dir> --dream-at 03:00 --backup-to <folder>
                                                after each dream, copy the whole memory into
                                                that folder as one file (a synced or second
                                                disk folder); restore with git clone
  lucid-dream serve --root <dir> --bind ADDR --only <agent>/<label>
                                                a door by itself: accepts that one token only
  lucid-dream serve ... --cloud-wake claude     wake a Claude cloud session that checked in
                                                with its id when a message names it, by
                                                running claude -p --cloud <id> here
  lucid-dream serve ... --chatgpt-oauth https://<host>:<port>/oauth/mcp
                                                let ChatGPT, Muse and Gemini sign in on its door
                                                and use /oauth/mcp; /mcp keeps its bearer
                                                token.
                                                On a lone --only door of another agent it
                                                shares that door's address
  lucid-dream serve --root <dir> --bind ADDR --public
                                                a server on the internet with no home PC: one
                                                address for every agent, HTTPS in front of it.
                                                Each token gets what it would through a door
  lucid-dream serve --root <dir> --stdio [--as <agent>]
  lucid-dream dream --root <dir> [--dry-run] [--backup-to <folder>]
                                                consolidate the inbox and commit
  lucid-dream dream --root <dir> --also \"<request>\"
                                                the same, with one extra request for this
                                                run only, such as going back over pages
  lucid-dream webhook set <agent> --url URL --root <dir>
                                                wake that agent when it gets a message;
                                                its Authorization value is read from
                                                LUCID_WEBHOOK_AUTH, never the command line
  lucid-dream webhook test|remove <agent> --root <dir>
  lucid-dream webhook list --root <dir>
  lucid-dream trust add|remove <agent> --root <dir>
                                                name an agent your trusted messenger: its
                                                requests count as yours for routine actions
  lucid-dream trust list --root <dir>
  lucid-dream type <agent> personal|work --root <dir>
                                                say what an agent is for. A personal one gets
                                                what personal/ holds about your own life; any
                                                other, and any new one, is a work agent and
                                                does not
  lucid-dream type list --root <dir>

On any device:
  lucid-dream setup --url URL [--plan]           connect Claude Code on this machine: adds
                                                the hooks and the MCP server (token from
                                                LUCID_TOKEN, or typed in); --plan only shows
  lucid-dream setup --codex --url URL [--plan]   connect the Codex CLI instead: adds the MCP
                                                server to its config and the memory rule to
                                                its AGENTS.md (token from LUCID_TOKEN_CODEX)
  lucid-dream reindex --root <dir>               rebuild the search index from the memory files
                                                (it lives in <root>/.lucid/index; deleting it
                                                loses nothing)
  lucid-dream search-eval --root <dir> [--file F] [--engine index|scan]
                                                score search on a question file
                                                (default <root>/search-eval.tsv: query, tab,
                                                expected paths)
  lucid-dream doctor [--root <dir>] [--url URL]  check this machine's connection, hooks and
                                                version, and the store when given; changes
                                                nothing
  lucid-dream upgrade [--check]                 replace this program with the latest release
  lucid-dream upgrade --auto on|off|status      let this machine upgrade itself, about once a day
                                                (checksum verified); --check only looks
  lucid-dream uninstall [--plan]                take the hooks and the MCP server back out of
                                                Claude Code; the memory is not touched
  lucid-dream record off|on|status [<folder>]    stop (or resume) sending full session
                                                records from that project folder on this
                                                machine; summaries are still sent
  lucid-dream hook session-start [--url URL]    print the memory index (Claude Code hook)
  lucid-dream hook stop [--url URL]             send a session summary (Claude Code hook)
  lucid-dream hook wait [--url URL]             wait for a message, then wake the session
                                                (Claude Code hook with asyncRewake)
  lucid-dream hook session-end [--url URL]      take the session off the `who` list
                                                (the plugins call these with --agent
                                                claude-plugin or --agent codex)
  lucid-dream import <path>... [--said-by WHO] (--root <dir> | --url URL)
  lucid-dream import --auto [--plan] [--yes] (--root <dir> | --url URL)
                                                find the memory Claude Code and Codex already
                                                keep on this machine, show it, and import it
  lucid-dream call <tool> ['<json>'] (--url URL | --root <dir>)
                                                use one memory tool from a shell, for any
                                                agent without MCP: call index, call search
                                                '{\"query\": \"release, deploy\"}'
  lucid-dream rule [--mcp]                       print the rule to paste into an agent's
                                                instructions file (AGENTS.md and the like)
  lucid-dream who [--root <dir> | --url URL]    List the agents and their sessions
  lucid-dream unreached <agent> --root <dir>     as JSON for scripts: the agent's listening
                                                sessions, and for each unread message who gets
                                                it: listening, cloud, unassigned (a reply whose
                                                session is unknown or gone) or nobody
  lucid-dream watchdog --check pc=http://<pc>:7878/health[,n8n=http://<pc>:5678/healthz]
                       [--fails 2] [--state FILE] [--env-file FILE]
                                                for a machine other than the one it watches:
                                                poll those addresses once, and post one line to
                                                Slack or Telegram when one has failed twice in a
                                                row, and one when it answers again. Run it every
                                                minute (`--print-plist` prints the launchd
                                                agent; `--test-alert` sends a test line).
                                                Alert addresses and tokens: LUCID_ALERT_SLACK_URL,
                                                LUCID_ALERT_TELEGRAM_TOKEN + _CHAT, from the
                                                environment or the env file
  lucid-dream channel [--url URL]               Claude Code channel: pushes new messages
                                                into a running session (research preview)

Environment:
  LUCID_ROOT       memory store, instead of --root
  LUCID_BIND       listen address, instead of --bind (default 127.0.0.1:7878)
  LUCID_URL        server endpoint for hooks and import, e.g. http://my-pc:7878/mcp
  LUCID_TOKEN      this device's agent token, for hooks and import
  LUCID_BACKUP_DIR folder for a backup after each dream, instead of --backup-to
  LUCID_DREAM_MODEL the Claude model for dream: sonnet, haiku, opus, a full model name, or
                   `default` for Claude Code's own setting. Unset, it is sonnet, and
                   opus when more than 40 notes wait. Also --dream-model
  LUCID_DREAM_CODEX_MODEL the model for a bare `codex` dream (default gpt-6.1-sol)
  LUCID_DREAM_CMD  agent command for dream; the prompt is appended (default: claude -p).
                   Several, separated by ||, are tried in order until one succeeds,
                   e.g. \"claude || codex\". A bare `claude` or `codex` is the built-in
                   command for that agent, with its model chosen as below

lucid-dream --version prints the installed version.
";

fn main() -> ExitCode {
    let mut raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.is_empty() || raw.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if raw.iter().any(|a| a == "--version" || a == "-V") {
        println!("lucid-dream {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let command = raw.remove(0);
    // Hooks must never fail a session: report nothing and exit cleanly.
    if command == "hook" {
        if let Err(message) = hook(raw) {
            if std::env::var_os("LUCID_DEBUG").is_some() {
                eprintln!("lucid-dream hook: {message}");
            }
        }
        return ExitCode::SUCCESS;
    }
    let result = match command.as_str() {
        "init" => cmd_init(raw),
        "quickstart" => cmd_quickstart(raw),
        "token" => cmd_token(raw),
        "pair" => cmd_pair(raw),
        "view" => cmd_view(raw),
        "oauth" => cmd_oauth(raw),
        "brief" => cmd_brief(raw),
        "serve" => cmd_serve(raw),
        "dream" => cmd_dream(raw),
        "import" => cmd_import(raw),
        "call" => cmd_call(raw),
        "rule" => cmd_rule(raw),
        "webhook" => cmd_webhook(raw),
        "channel" => cmd_channel(raw),
        "who" => cmd_who(raw),
        "unreached" => cmd_unreached(raw),
        "watchdog" => cmd_watchdog(raw),
        "trust" => cmd_trust(raw),
        "type" => cmd_type(raw),
        "record" => cmd_record(raw),
        "setup" => cmd_setup(raw),
        "uninstall" => cmd_uninstall(raw),
        "upgrade" => cmd_upgrade(raw),
        "search-eval" => cmd_search_eval(raw),
        "reindex" => cmd_reindex(raw),
        "doctor" => return cmd_doctor(raw),
        other => Err(format!("unknown command: {other}\n\n{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("lucid-dream: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Parsed command line: positional words, `--key value` options, bare switches.
struct Args {
    words: Vec<String>,
    options: HashMap<String, String>,
    switches: HashSet<String>,
}

impl Args {
    fn parse(raw: Vec<String>, options: &[&str], switches: &[&str]) -> Result<Args, String> {
        let mut args = Args {
            words: Vec::new(),
            options: HashMap::new(),
            switches: HashSet::new(),
        };
        let mut raw = raw.into_iter();
        while let Some(arg) = raw.next() {
            if options.contains(&arg.as_str()) {
                let value = raw.next().ok_or(format!("{arg} needs a value"))?;
                args.options.insert(arg, value);
            } else if switches.contains(&arg.as_str()) {
                args.switches.insert(arg);
            } else if arg.starts_with("--") {
                return Err(format!("unknown option: {arg}"));
            } else {
                args.words.push(arg);
            }
        }
        Ok(args)
    }

    fn option(&self, name: &str) -> Option<String> {
        self.options.get(name).cloned()
    }

    fn root(&self) -> Result<PathBuf, String> {
        self.option("--root")
            .or_else(|| env("LUCID_ROOT"))
            .map(PathBuf::from)
            .ok_or_else(|| "no memory store; pass --root or set LUCID_ROOT".to_string())
    }

    /// `--type`, for the commands that let an agent in.
    fn kind(&self) -> Result<Option<Kind>, String> {
        self.option("--type").map(|k| Kind::parse(&k)).transpose()
    }

    fn store(&self) -> Result<Store, String> {
        let root = self.root()?;
        Store::open(&root).map_err(|e| format!("cannot open memory store {}: {e}", root.display()))
    }
}

/// `search-eval`: score search on the user's own question file.
fn cmd_search_eval(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root", "--file", "--engine"], &[])?;
    let store = match args.option("--engine").as_deref() {
        None | Some("index") => args.store()?,
        Some("scan") => args.store()?.scanning(),
        Some(other) => return Err(format!("unknown engine: {other} (use index or scan)")),
    };
    let file = args
        .option("--file")
        .map(PathBuf::from)
        .unwrap_or_else(|| store.root().join("search-eval.tsv"));
    let questions = std::fs::read_to_string(&file)
        .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    print!("{}", eval::run(&store, &questions)?);
    Ok(())
}

/// `reindex`: rebuild the search index from the memory files.
fn cmd_reindex(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root"], &[])?;
    let store = args.store()?;
    let files = store.searchable_files().map_err(|e| e.to_string())?;
    let pieces = index::rebuild(store.root(), &files)?;
    println!("indexed {} files in {pieces} pieces", files.len());
    Ok(())
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// `watchdog`: one pass of the checks, for a scheduler to run every minute.
fn cmd_watchdog(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(
        raw.clone(),
        &["--check", "--fails", "--state", "--env-file"],
        &["--print-plist", "--test-alert"],
    )?;
    let checks = watchdog::parse_checks(&args.option("--check").ok_or("watchdog needs --check")?)?;
    let home = env("HOME")
        .or_else(|| env("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or("no home folder (HOME is not set)")?;
    if args.switches.contains("--print-plist") {
        let bin = std::env::current_exe().map_err(|e| e.to_string())?;
        let rest: Vec<String> = raw.into_iter().filter(|a| a != "--print-plist").collect();
        let log = home.join("Library/Logs/lucid-dream-watchdog.log");
        print!(
            "{}",
            watchdog::launchd_plist(&bin.to_string_lossy(), &rest, &log.to_string_lossy())
        );
        return Ok(());
    }
    let env_file = args
        .option("--env-file")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config/lucid-dream/watchdog.env"));
    let from_file = match std::fs::read_to_string(&env_file) {
        Ok(text) => watchdog::parse_env_file(&text),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound && args.option("--env-file").is_none() =>
        {
            HashMap::new()
        }
        Err(e) => return Err(format!("cannot read {}: {e}", env_file.display())),
    };
    let alerts =
        watchdog::Alerts::from_lookup(|key| env(key).or_else(|| from_file.get(key).cloned()))?;
    if args.switches.contains("--test-alert") {
        alerts.send("lucid-dream watchdog: test line, the alert channel works")?;
        println!("test line sent");
        return Ok(());
    }
    let fails = match args.option("--fails") {
        None => watchdog::DEFAULT_FAILS,
        Some(n) => n
            .parse::<u32>()
            .ok()
            .filter(|n| *n >= 1)
            .ok_or("--fails must be a whole number, 1 or more")?,
    };
    let config = watchdog::Config {
        checks,
        fails,
        state_path: args
            .option("--state")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state/lucid-dream/watchdog.json")),
        alerts,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    for line in watchdog::run_once(&config, now)? {
        println!("{line}");
    }
    Ok(())
}

fn cmd_init(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &[], &[])?;
    let [dir] = args.words.as_slice() else {
        return Err("usage: lucid-dream init <dir>".into());
    };
    init::run(std::path::Path::new(dir))?;
    println!("memory store ready at {dir}");
    Ok(())
}

fn cmd_token(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root", "--label", "--type"], &[])?;
    let store = args.store()?;
    let file = tokens::path(store.root());
    let kind = args.kind()?;
    let label = args
        .option("--label")
        .unwrap_or_else(|| tokens::DEFAULT_LABEL.to_string());
    let words: Vec<&str> = args.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["add", agent] => {
            let token = Tokens::add(&file, agent, &label)?;
            if let Some(kind) = kind {
                kinds::set(store.root(), agent, kind)?;
            }
            eprintln!("token {agent}/{label} (shown once; give it only to that client):");
            println!("{token}");
            Ok(())
        }
        ["remove", agent] => {
            if Tokens::remove(&file, agent, &label)? {
                println!("revoked {agent}/{label}");
                Ok(())
            } else {
                Err(format!("no token {agent}/{label}"))
            }
        }
        ["list"] => {
            for (agent, label) in Tokens::load(&file).map_err(|e| e.to_string())?.entries() {
                println!("{agent}/{label}");
            }
            Ok(())
        }
        _ => Err("usage: lucid-dream token add|remove <agent> [--label L] | token list".into()),
    }
}

/// Make a one-time code that an agent exchanges for its own token.
fn cmd_pair(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(
        raw,
        &["--root", "--label", "--minutes", "--type"],
        &["--oauth"],
    )?;
    let store = args.store()?;
    let kind = args.kind()?;
    let [agent] = args.words.as_slice() else {
        return Err(
            "usage: lucid-dream pair <agent> [--label L] [--minutes N] --root <dir>".into(),
        );
    };
    let set_kind = || kind.map_or(Ok(()), |kind| kinds::set(store.root(), agent, kind));
    if args.switches.contains("--oauth") {
        if !oauth::AGENTS.contains(&agent.as_str()) || args.option("--label").is_some() {
            return Err(
                "--oauth makes a sign-in code for chatgpt, muse or gemini only, without --label"
                    .into(),
            );
        }
        let minutes = match args.option("--minutes") {
            Some(m) => m.parse::<i64>().map_err(|_| "bad --minutes".to_string())?,
            None => 10,
        };
        let code = pair::create(store.root(), agent, pair::LOGIN_LABEL, minutes)?;
        set_kind()?;
        eprintln!(
            "sign-in code for {agent}'s direct connection (works once, for {minutes} minutes; \
             paste it on the lucid-dream sign-in page {agent} opens):"
        );
        println!("{code}");
        if agent == "gemini" && oauth::gemini_callback(store.root()).is_none() {
            eprintln!(
                "Gemini cannot connect yet: first save the redirect URI its app shows with \
                 `lucid-dream oauth allow <url>`."
            );
        }
        return Ok(());
    }
    let label = args
        .option("--label")
        .unwrap_or_else(|| tokens::DEFAULT_LABEL.to_string());
    let minutes = match args.option("--minutes") {
        Some(m) => m.parse::<i64>().map_err(|_| "bad --minutes".to_string())?,
        None => pair::DEFAULT_MINUTES,
    };
    let code = pair::create(store.root(), agent, &label, minutes)?;
    set_kind()?;
    eprintln!(
        "pairing code for {agent}/{label} (works once, for {minutes} minutes; it replaces that \
         agent's current token when used):"
    );
    println!("{code}");
    eprintln!(
        "The agent gets its token with a GET of <its address>/pair/{code}, or a POST of \
         {{\"code\": \"{code}\"}} to <its address>/pair."
    );
    Ok(())
}

/// Make a one-time code that signs a browser in to the page at /view.
fn cmd_view(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root"], &["--end"])?;
    let store = args.store()?;
    if args.switches.contains("--end") {
        view::sign_out(store.root(), None).map_err(|e| e.to_string())?;
        println!("every browser is signed out of /view");
        return Ok(());
    }
    const MINUTES: i64 = 10;
    let code = pair::create(store.root(), view::WHO, pair::LOGIN_LABEL, MINUTES)?;
    eprintln!(
        "Open /view on this server's address (http://{DEFAULT_BIND}/view on this machine, unless \
         you changed it) and type this code. It works once, for {MINUTES} minutes:"
    );
    println!("{code}");
    Ok(())
}

fn cmd_oauth(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root"], &[])?;
    let store = args.store()?;
    match args.words.as_slice() {
        [w] if w == "status" => println!("{}", oauth::status(store.root())),
        [w] if w == "revoke" => {
            oauth::revoke(store.root())?;
            println!("every OAuth sign-in has ended; /mcp and its tokens are untouched");
        }
        [w, url] if w == "allow" => {
            let still_signed_in = oauth::allow_gemini(store.root(), url)?;
            println!("Gemini may now sign in at that redirect URI, and at no other");
            if still_signed_in {
                println!(
                    "The Gemini sign-in made at the earlier one still works; `oauth revoke` ends \
                     it, along with every other agent's"
                );
            }
        }
        _ => return Err("usage: lucid-dream oauth status|revoke|allow <url> --root <dir>".into()),
    }
    Ok(())
}

/// The public address of an agent's door: `https://<host>:<port>`.
fn door_address(agent: &str, host: Option<String>) -> Result<String, String> {
    let (_, _, public) = DOORS
        .iter()
        .find(|(name, _, _)| *name == agent)
        .ok_or("briefs exist for grok and chatgpt; connect other agents with `setup`")?;
    let host = host.or_else(brief::tailscale_host).ok_or(
        "cannot tell this machine's public name; pass --host <name>, e.g. \
         my-pc.my-tailnet.ts.net",
    )?;
    Ok(format!("https://{host}:{public}"))
}

/// Print what to paste into a cloud agent so it connects itself.
fn cmd_brief(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root", "--host", "--minutes"], &[])?;
    let store = args.store()?;
    let [agent] = args.words.as_slice() else {
        return Err("usage: lucid-dream brief grok|chatgpt --root <dir> [--host NAME]".into());
    };
    let address = door_address(agent, args.option("--host"))?;
    let minutes = match args.option("--minutes") {
        Some(m) => m.parse::<i64>().map_err(|_| "bad --minutes".to_string())?,
        None => pair::DEFAULT_MINUTES,
    };
    let code = pair::create(store.root(), agent, tokens::DEFAULT_LABEL, minutes)?;
    let text = match agent.as_str() {
        "grok" => brief::grok(&address, &code),
        _ => brief::chatgpt(&address, &code),
    };
    eprintln!(
        "Paste everything below into {agent}. Its code works once, for {minutes} minutes, and \
         replaces that agent's current token when used. The server must be running.\n"
    );
    print!("{text}");
    Ok(())
}

fn cmd_serve(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(
        raw,
        &[
            "--root",
            "--bind",
            "--as",
            "--only",
            "--doors",
            "--dream-at",
            "--dream-with",
            "--dream-model",
            "--backup-to",
            "--chatgpt-oauth",
            "--cloud-wake",
        ],
        &["--stdio", "--auto-upgrade", "--public"],
    )?;
    let store = args.store()?;
    // `--cloud-wake claude`: wake Claude cloud sessions that checked in with
    // their own id, by queueing a nudge into them with `claude -p --cloud`.
    if let Some(command) = args.option("--cloud-wake") {
        std::env::set_var(cloud::ENV, command);
    }
    if args.switches.contains("--stdio") {
        let who = args
            .option("--as")
            .unwrap_or_else(|| http::LOCAL.to_string());
        if !util::valid_name(&who) || who == "user" {
            return Err(format!("bad agent name for --as: {who}"));
        }
        return serve_stdio(&store, &who).map_err(|e| format!("stdio: {e}"));
    }
    let bind = args
        .option("--bind")
        .or_else(|| env("LUCID_BIND"))
        .unwrap_or_else(|| DEFAULT_BIND.into());
    let addr: SocketAddr = bind
        .parse()
        .map_err(|_| format!("bad bind address: {bind}"))?;
    // `--only claude/phone` makes this listener a door for that one token.
    let only = args
        .option("--only")
        .map(|only| match only.split_once('/') {
            Some((agent, label)) => (agent.to_string(), label.to_string()),
            None => (only, tokens::DEFAULT_LABEL.to_string()),
        });
    // `--public`: a server on the internet, with one address for everyone.
    let public = args.switches.contains("--public");
    if public && (only.is_some() || args.option("--doors").is_some()) {
        return Err("--public is one address for every agent; leave out --only and --doors".into());
    }
    let tokens = tokens::path(store.root());
    let root = store.root().to_path_buf();
    // `--chatgpt-oauth <public /oauth/mcp address>`: ChatGPT may sign in on
    // its door, a loopback door a tunnel points at: the ChatGPT door, or a
    // lone door of another agent that shares its public address.
    let oauth_at = args
        .option("--chatgpt-oauth")
        .or_else(|| env("LUCID_OAUTH_RESOURCE"));
    if let Some(at) = &oauth_at {
        oauth::Config::new(at)?;
    }
    let oauth_for = |addr: &SocketAddr, only: &Option<(String, String)>| {
        let door = only.as_ref().is_some_and(|(a, _)| a == "chatgpt");
        match &oauth_at {
            Some(at) if public => oauth::Config::new(at).ok(),
            Some(at) if door && addr.ip().is_loopback() => oauth::Config::new(at).ok(),
            _ => None,
        }
    };
    let main_oauth = oauth_for(&addr, &only);
    let mut listeners = vec![(
        addr,
        http::App {
            store,
            tokens: tokens.clone(),
            // A proxy on this machine makes the whole internet look local.
            loopback: addr.ip().is_loopback() && !public,
            only,
            public,
            oauth: main_oauth,
        },
    )];
    // `--doors grok=7882,chatgpt=7883`: a door per cloud client, in this same
    // process, each on its own loopback port for a tunnel to point at.
    for (agent, label, port) in doors(&args.option("--doors").unwrap_or_default())? {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let only = Some((agent, label));
        let oauth = oauth_for(&addr, &only);
        listeners.push((
            addr,
            http::App {
                store: Store::open(&root).map_err(|e| e.to_string())?,
                tokens: tokens.clone(),
                loopback: true,
                only,
                public: false,
                oauth,
            },
        ));
    }
    // A lone loopback door may carry ChatGPT's sign-in beside its own token,
    // so one public address (one tunnel port) serves both: its /mcp stays
    // that door's bearer route, /oauth/mcp is ChatGPT's.
    if let (Some(at), [(addr, app)]) = (&oauth_at, listeners.as_mut_slice()) {
        if app.oauth.is_none() && app.only.is_some() && addr.ip().is_loopback() {
            app.oauth = Some(oauth::Config::new(at)?);
        }
    }
    if oauth_at.is_some() && listeners.iter().all(|(_, app)| app.oauth.is_none()) {
        return Err(
            "--chatgpt-oauth needs --public, or a loopback door: --doors chatgpt=PORT, \
                    or a lone --only <agent>/<label> on a loopback address"
                .into(),
        );
    }
    // `--dream-with "codex exec ..."`: the agent for every dream this server
    // starts, by timer or by an agent's request.
    if let Some(command) = args.option("--dream-with") {
        std::env::set_var("LUCID_DREAM_CMD", command);
    }
    // `--dream-model haiku`: the Claude model for those dreams.
    if let Some(model) = args.option("--dream-model") {
        std::env::set_var(dream::MODEL_ENV, model);
    }
    // `--backup-to <folder>`: after each dream, copy the memory there.
    if let Some(folder) = args.option("--backup-to") {
        std::env::set_var(dream::BACKUP_ENV, folder);
    }
    // `--dream-at 03:00`: the server tidies the memory itself every day, so
    // no scheduler has to be set up.
    // `--auto-upgrade`: this server installs new releases itself and restarts.
    // `lucid-dream upgrade --auto on` does the same without changing how the
    // server is started; the watcher below reads that switch each day.
    if args.switches.contains("--auto-upgrade") {
        std::env::set_var(upgrade::AUTO_ENV, "1");
    }
    let dream_at = args
        .option("--dream-at")
        .map(|at| dream::time_of_day(&at))
        .transpose()?;
    upgrade::watch(root.clone(), upgrade::server_time(dream_at));
    if let Some(at) = dream_at {
        eprintln!(
            "lucid-dream: dreaming every day at {:02}:{:02}, this machine's time",
            at.0, at.1
        );
        dream::timer(root.clone(), at);
    }
    http::serve_all(listeners)
}

/// Parse `agent[/label]=port,...` into (agent, label, port).
fn doors(list: &str) -> Result<Vec<(String, String, u16)>, String> {
    list.split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(|door| {
            let bad = || format!("bad door `{door}`; write it as agent=port, e.g. grok=7882");
            let (who, port) = door.split_once('=').ok_or_else(bad)?;
            let port: u16 = port.trim().parse().map_err(|_| bad())?;
            let (agent, label) = match who.trim().split_once('/') {
                Some((agent, label)) => (agent, label),
                None => (who.trim(), tokens::DEFAULT_LABEL),
            };
            if !util::valid_name(agent) || port == 0 {
                return Err(bad());
            }
            Ok((agent.to_string(), label.to_string(), port))
        })
        .collect()
}

/// Ports the guides use for each cloud client's door, and the public port a
/// Tailscale Funnel gives it. Any other agent connects to the main listener.
const DOORS: [(&str, u16, u16); 2] = [("grok", 7882, 8443), ("chatgpt", 7883, 10000)];

/// Everything the machine that holds the memory needs, in one step: the
/// store, a token per agent, and the commands to run next.
fn cmd_quickstart(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--agents"], &["--tunnels"])?;
    let [dir] = args.words.as_slice() else {
        return Err("usage: lucid-dream quickstart <dir> --agents grok,chatgpt,codex".into());
    };
    let agents: Vec<String> = args
        .option("--agents")
        .ok_or("name your agents, e.g. --agents grok,chatgpt,codex")?
        .split(',')
        .map(|a| a.trim().to_lowercase())
        .filter(|a| !a.is_empty())
        .collect();
    if let Some(bad) = agents.iter().find(|a| !util::valid_name(a) || *a == "user") {
        return Err(format!("bad agent name: {bad}"));
    }
    let root = PathBuf::from(dir);
    let existed = root.join("MEMORY.md").exists();
    init::run(&root)?;
    println!(
        "Memory store: {dir} ({})",
        if existed { "already there" } else { "created" }
    );

    let file = tokens::path(&root);
    let have = Tokens::load(&file).map_err(|e| e.to_string())?;
    let cloud = |agent: &str| DOORS.iter().any(|(name, _, _)| *name == agent);
    let local: Vec<&String> = agents.iter().filter(|a| !cloud(a)).collect();
    if !local.is_empty() {
        println!("\nTokens. Each is shown once; give it only to that agent:");
    }
    for agent in local {
        if have.has(agent, tokens::DEFAULT_LABEL) {
            println!(
                "  {agent}: already has one (make another with `token add {agent} --label <name>`)"
            );
        } else {
            let token = Tokens::add(&file, agent, tokens::DEFAULT_LABEL)?;
            println!("  {agent}: {token}");
        }
    }

    let doors: Vec<&(&str, u16, u16)> = DOORS
        .iter()
        .filter(|(agent, _, _)| agents.iter().any(|a| a == agent))
        .collect();
    let mut serve = format!("lucid-dream serve --root {dir}");
    if !doors.is_empty() {
        let list: Vec<String> = doors
            .iter()
            .map(|(a, port, _)| format!("{a}={port}"))
            .collect();
        serve.push_str(&format!(" --doors {}", list.join(",")));
    }
    serve.push_str(" --dream-at 03:00");
    let has = |name: &str| agents.iter().any(|a| a == name);
    if has("codex") && !has("claude") {
        serve.push_str(" --dream-with codex");
    }
    println!(
        "\nNext, start the server and leave it running. It also tidies the memory every \
         night at 03:00:\n  {serve}"
    );
    if !doors.is_empty() {
        println!(
            "\nGrok and ChatGPT call from the internet, so each needs a public HTTPS address \
             that leads only to its own door."
        );
        let host = brief::tailscale_host();
        if args.switches.contains("--tunnels") {
            for (agent, port, public) in &doors {
                let done = std::process::Command::new("tailscale")
                    .args([
                        "funnel",
                        "--bg",
                        &format!("--https={public}"),
                        &port.to_string(),
                    ])
                    .output();
                match done {
                    Ok(out) if out.status.success() => {
                        println!("  tunnel for {agent}: open on public port {public}")
                    }
                    Ok(out) => println!(
                        "  tunnel for {agent}: Tailscale refused: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                    Err(_) => println!(
                        "  tunnel for {agent}: `tailscale` is not installed or not on the PATH"
                    ),
                }
            }
        } else {
            println!(
                "With Tailscale installed (or run this again with --tunnels to do it for you):"
            );
            for (agent, port, public) in &doors {
                println!("  tailscale funnel --bg --https={public} {port}     # {agent}");
            }
        }
        let name = host.unwrap_or_else(|| "<this-machine>.<tailnet>.ts.net".to_string());
        for (agent, _, public) in &doors {
            println!("  {agent}'s address: https://{name}:{public}/mcp");
        }
        println!(
            "\nOnce the server is running, connect each one by pasting a ready-made block \
             into it. The block lets the agent fetch its own token, so you never copy one:"
        );
        for (agent, _, _) in &doors {
            println!("  lucid-dream brief {agent} --root {dir}");
        }
    }
    println!(
        "\nGuides for each agent: https://github.com/jksim26/lucid-dream#connect-the-agents\n\
         Check everything with: lucid-dream doctor --root {dir}"
    );
    Ok(())
}

/// stdio transport: one JSON-RPC message per line.
fn serve_stdio(store: &Store, who: &str) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => mcp::handle(store, who, &msg),
            Err(_) => Some(mcp::error(Value::Null, -32700, "parse error")),
        };
        if let Some(reply) = reply {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

fn cmd_dream(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(
        raw,
        &["--root", "--backup-to", "--dream-model", "--also"],
        &["--dry-run"],
    )?;
    args.store()?;
    // `--also "..."`: something extra for this one run, such as going back
    // over pages. Only here, by hand, on the machine that holds the memory.
    if let Some(also) = args.option("--also") {
        std::env::set_var(dream::ALSO_ENV, also);
    }
    if let Some(model) = args.option("--dream-model") {
        std::env::set_var(dream::MODEL_ENV, model);
    }
    if let Some(folder) = args.option("--backup-to") {
        std::env::set_var(dream::BACKUP_ENV, folder);
    }
    // Hand git and the agent the path as given: a canonical Windows path
    // (\\?\C:\...) is one neither of them accepts as a working directory.
    let root = args.root()?;
    if args.switches.contains("--dry-run") {
        return dream::run(&root, true);
    }
    println!("{}", dream::run_recorded(&root, "hand")?);
    Ok(())
}

fn cmd_import(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(
        raw,
        &["--root", "--url", "--said-by", "--as"],
        &["--auto", "--yes", "--plan"],
    )?;
    if args.switches.contains("--auto") {
        return import_auto(&args);
    }
    if args.words.is_empty() {
        return Err(
            "usage: lucid-dream import <path>... [--said-by WHO] (--root <dir> | --url URL)\n       \
             lucid-dream import --auto [--plan] [--yes] (--root <dir> | --url URL)"
                .into(),
        );
    }
    let said_by = args
        .option("--said-by")
        .unwrap_or_else(|| "user".to_string());
    let local = args.option("--root").is_some()
        || (args.option("--url").is_none() && env("LUCID_URL").is_none());
    let report = if local {
        let store = args.store()?;
        let source = args.option("--as").unwrap_or_else(|| "import".to_string());
        import::run(
            &args.words,
            &import::Sink::Local {
                store: &store,
                source: &source,
            },
            &said_by,
        )?
    } else {
        let client = Client::from_env(args.option("--url"), IMPORT_TIMEOUT)?;
        import::run(&args.words, &import::Sink::Remote(&client), &said_by)?
    };
    println!(
        "imported {} notes into the inbox ({} already there, {} skipped)",
        report.added, report.duplicates, report.skipped
    );
    Ok(())
}

/// `import --auto`: find the memory this machine's agents already keep, show
/// it, and import it once the user agrees.
fn import_auto(args: &Args) -> Result<(), String> {
    let home = env("HOME")
        .or_else(|| env("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or("no home folder")?;
    let claude = env("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    let codex = setup::codex_home().unwrap_or_else(|| home.join(".codex"));
    let found = import::discover(&claude, &codex);
    if found.is_empty() {
        println!(
            "Found no older memory in {} or {}. Saved memories inside ChatGPT or Grok Bot \
             cannot be read from here: ask that agent to save them with `remember` (the \
             block from `lucid-dream brief` asks it to).",
            claude.display(),
            codex.display()
        );
        return Ok(());
    }
    let total: usize = found.iter().map(|f| f.files.len()).sum();
    println!("Found {total} file(s) of older memory:");
    for group in &found {
        let whose = match group.said_by {
            "user" => "your own words".to_string(),
            agent => format!("{agent}'s notes"),
        };
        println!(
            "  {} file(s): {} (imported as {whose})",
            group.files.len(),
            group.what
        );
        for file in group.files.iter().take(5) {
            println!("      {}", file.display());
        }
        if group.files.len() > 5 {
            println!("      ... and {} more", group.files.len() - 5);
        }
    }
    if args.switches.contains("--plan") {
        println!("Nothing was imported (--plan).");
        return Ok(());
    }
    if !args.switches.contains("--yes") {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            println!("Nothing was imported. Run it again with --yes to import these.");
            return Ok(());
        }
        eprint!("Import these into shared memory, for every connected agent to read? [y/N] ");
        let mut answer = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut answer)
            .map_err(|e| e.to_string())?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("Nothing was imported.");
            return Ok(());
        }
    }
    let local = args.option("--root").is_some()
        || (args.option("--url").is_none() && env("LUCID_URL").is_none());
    let (store, client) = if local {
        (Some(args.store()?), None)
    } else {
        let client = Client::from_env(args.option("--url"), IMPORT_TIMEOUT)?;
        (None, Some(client))
    };
    let mut all = import::Report::default();
    for group in &found {
        let paths: Vec<String> = group
            .files
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect();
        let sink = match (&store, &client) {
            (Some(store), _) => import::Sink::Local {
                store,
                source: "import",
            },
            (None, Some(client)) => import::Sink::Remote(client),
            (None, None) => unreachable!("one of the two was made above"),
        };
        let report = import::run(&paths, &sink, group.said_by)?;
        all.added += report.added;
        all.duplicates += report.duplicates;
        all.skipped += report.skipped;
    }
    println!(
        "imported {} notes into the inbox ({} already there, {} skipped). The next dream \
         merges them; `lucid-dream dream` does it now.",
        all.added, all.duplicates, all.skipped
    );
    Ok(())
}

/// The rule that tells an agent how to use the memory, ready to paste into
/// its instructions file.
fn cmd_rule(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &[], &["--mcp"])?;
    print!(
        "{}",
        match args.switches.contains("--mcp") {
            true => include_str!("../clients/codex/AGENTS.md"),
            false => include_str!("../clients/generic/AGENTS.md"),
        }
    );
    Ok(())
}

/// `call <tool> [json]`: use one memory tool from a shell, for an agent that
/// has no MCP client. The arguments are a JSON object, or `-` to read one
/// from stdin.
fn cmd_call(raw: Vec<String>) -> Result<(), String> {
    const HOW: &str = "usage: lucid-dream call <tool> ['<json arguments>' | -] \
                       (--url URL | --root <dir> [--as <agent>])";
    let args = Args::parse(raw, &["--root", "--url", "--as"], &[])?;
    let (tool, given) = match args.words.as_slice() {
        [tool] => (tool, "{}".to_string()),
        [tool, json] if json == "-" => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| e.to_string())?;
            (tool, text)
        }
        [tool, json] => (tool, json.clone()),
        _ => return Err(HOW.into()),
    };
    let arguments: serde_json::Value = serde_json::from_str(&given)
        .ok()
        .filter(serde_json::Value::is_object)
        .ok_or(format!("the arguments must be a JSON object\n{HOW}"))?;
    let local = args.option("--root").is_some()
        || (args.option("--url").is_none() && env("LUCID_URL").is_none());
    let text = if local {
        let who = args
            .option("--as")
            .unwrap_or_else(|| http::LOCAL.to_string());
        if !util::valid_name(&who) || who == "user" {
            return Err(format!("bad agent name for --as: {who}"));
        }
        let msg = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments } });
        let reply = mcp::handle(&args.store()?, &who, &msg).ok_or("no reply")?;
        if let Some(message) = reply["error"]["message"].as_str() {
            return Err(message.to_string());
        }
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if reply["result"]["isError"] == true {
            return Err(text);
        }
        text
    } else {
        Client::from_env(args.option("--url"), IMPORT_TIMEOUT)?.call(tool, arguments)?
    };
    println!("{}", text.trim_end());
    Ok(())
}

/// How often a listener checks for messages when the server's signal does
/// not reach it.
fn poll_interval() -> Duration {
    let seconds = env("LUCID_CHANNEL_POLL")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(20);
    Duration::from_secs(seconds.max(2))
}

fn cmd_channel(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--url"], &[])?;
    let client = Client::from_env(args.option("--url"), HOOK_TIMEOUT)?;
    let project = std::env::current_dir()
        .map(|d| d.display().to_string())
        .unwrap_or_default();
    // Claude Code tells its helpers which session they belong to; the same id
    // reaches the SessionStart hook, so both check in as one session.
    let id = env("CLAUDE_CODE_SESSION_ID")
        .unwrap_or_else(|| format!("{}-{}", std::process::id(), util::unix_now()));
    let me = serde_json::json!({
        "session": hooks::session_name(None), "id": id, "device": hooks::hostname(),
        "project": project, "live": true,
    });
    channel::run(client, poll_interval(), me).map_err(|e| format!("channel: {e}"))
}

/// The session list, for the user: from the store on the PC that holds it,
/// from the server anywhere else.
fn cmd_who(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root", "--url"], &[])?;
    let list = if args.option("--root").is_some() || env("LUCID_ROOT").is_some() {
        mcp::who_is_around(&args.store()?, "")
    } else {
        Client::from_env(args.option("--url"), HOOK_TIMEOUT)?.call("who", serde_json::json!({}))?
    };
    println!("{}", list.trim_end());
    Ok(())
}

/// For a script that a webhook starts: which unread messages of an agent have
/// nobody to receive them. JSON, so that a change of wording in `who` cannot
/// break the script.
fn cmd_unreached(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root"], &[])?;
    let [agent] = args.words.as_slice() else {
        return Err("usage: lucid-dream unreached <agent> --root <dir>".into());
    };
    let store = args.store()?;
    let listening: Vec<String> = store
        .who(util::unix_now())
        .into_iter()
        .filter(|p| p.agent == *agent && p.live)
        .map(|p| p.session)
        .collect();
    let unread: Vec<serde_json::Value> = store
        .unread_reach(agent)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(path, reach)| serde_json::json!({ "path": path, "reach": reach.name() }))
        .collect();
    println!(
        "{}",
        serde_json::json!({ "agent": agent, "listening": listening, "unread": unread })
    );
    Ok(())
}

/// Claude Code's user settings file, or the one named with `--settings`.
fn settings_file(args: &Args) -> Result<PathBuf, String> {
    match args.option("--settings") {
        Some(path) => Ok(PathBuf::from(path)),
        None => {
            // Claude Code keeps its files elsewhere when this is set.
            if let Some(dir) = env("CLAUDE_CONFIG_DIR") {
                return Ok(PathBuf::from(dir).join("settings.json"));
            }
            let home = env("HOME")
                .or_else(|| env("USERPROFILE"))
                .ok_or("no home folder; pass --settings <file>")?;
            Ok(PathBuf::from(home).join(".claude").join("settings.json"))
        }
    }
}

/// Take lucid-dream back out of Claude Code on this machine.
fn cmd_uninstall(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--settings"], &["--plan"])?;
    setup::uninstall(&settings_file(&args)?, args.switches.contains("--plan"))
}

fn cmd_upgrade(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--auto"], &["--check", "--force", "--quiet"])?;
    if let Some(auto) = args.option("--auto") {
        match auto.as_str() {
            "on" => upgrade::set_auto(true)?,
            "off" => upgrade::set_auto(false)?,
            "status" => {}
            other => return Err(format!("--auto takes on, off or status, not `{other}`")),
        }
        println!(
            "Automatic upgrades are {} on this machine.",
            if upgrade::auto_on() { "on" } else { "off" }
        );
        if upgrade::auto_on() {
            println!(
                "A server here looks once a day, after its dream, and restarts itself. Sessions \
                 here look about once a day, in the background."
            );
        }
        if let Some(last) = upgrade::last_auto() {
            println!("Last time: {last}");
        }
        return Ok(());
    }
    if args.switches.contains("--quiet") {
        return upgrade::run_quiet();
    }
    upgrade::run(
        args.switches.contains("--check"),
        args.switches.contains("--force"),
    )
}

/// Check this machine's setup. Exits with failure when something is broken.
fn cmd_doctor(raw: Vec<String>) -> ExitCode {
    let checked = (|| -> Result<bool, String> {
        let args = Args::parse(raw, &["--root", "--url", "--settings"], &["--offline"])?;
        let root = args
            .option("--root")
            .or_else(|| env("LUCID_ROOT"))
            .map(PathBuf::from);
        Ok(doctor::run(&doctor::Options {
            settings: &settings_file(&args)?,
            url: args.option("--url"),
            root: root.as_deref(),
            offline: args.switches.contains("--offline"),
        }))
    })();
    match checked {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("lucid-dream: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Connect Claude Code on this machine to a memory server.
fn cmd_setup(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(
        raw,
        &["--url", "--settings", "--codex-home"],
        &["--plan", "--codex"],
    )?;
    let url = args
        .option("--url")
        .or_else(|| env("LUCID_URL"))
        .ok_or("no server; pass --url http://<pc-name>:7878/mcp")?;
    // `--codex`: the Codex CLI instead of Claude Code. Its token stays in an
    // environment variable that Codex reads; this only names the variable.
    if args.switches.contains("--codex") {
        let home = args
            .option("--codex-home")
            .map(PathBuf::from)
            .or_else(setup::codex_home)
            .ok_or("no home folder; pass --codex-home")?;
        setup::codex(&home, &url, args.switches.contains("--plan"))?;
        match env(setup::CODEX_TOKEN_ENV) {
            Some(token) => {
                let client = Client::with(url.clone(), token, HOOK_TIMEOUT);
                match client.call("who", serde_json::json!({})) {
                    Ok(_) => println!("Server: reachable at {url}, Codex's token accepted"),
                    Err(e) => println!("Server: {e}"),
                }
            }
            None => println!(
                "Next: put Codex's token (from `lucid-dream token add codex` on the memory's \
                 machine) in the environment variable {} where Codex runs.",
                setup::CODEX_TOKEN_ENV
            ),
        }
        return Ok(());
    }
    // The token never goes on the command line: from LUCID_TOKEN, or typed in.
    let token = match env("LUCID_TOKEN") {
        Some(token) => token,
        None => {
            eprint!("Token for this device (from `lucid-dream token add claude` on the PC): ");
            let mut line = String::new();
            std::io::stdin()
                .lock()
                .read_line(&mut line)
                .map_err(|e| e.to_string())?;
            line.trim().to_string()
        }
    };
    if token.is_empty() {
        return Err("no token given".into());
    }
    let settings = settings_file(&args)?;
    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .display()
        .to_string()
        // Claude Code runs hooks through a Unix-style shell on Windows too.
        .replace('\\', "/");
    let dry = args.switches.contains("--plan");
    // Check the server and the token before touching anything.
    let client = Client::with(url.clone(), token.clone(), HOOK_TIMEOUT);
    match client.call("who", serde_json::json!({})) {
        Ok(_) => println!("Server: reachable at {url}, token accepted"),
        Err(e) if dry => println!("Server: {e}"),
        Err(e) => return Err(format!("{e}\nNothing was changed.")),
    }
    setup::run(
        &setup::Plan {
            url,
            token,
            exe,
            settings,
        },
        dry,
    )
}

/// Name an agent the user's trusted messenger, or take that back. Only on
/// the machine that holds the memory: it is the user's decision, not one an
/// agent can make over the network.
/// Turn full session records off or on for a project folder, on this
/// machine. Off is a marker file in the folder; the hook that sends records
/// looks for it there and in every folder above the session's.
fn cmd_record(raw: Vec<String>) -> Result<(), String> {
    const HOW: &str = "usage: lucid-dream record off|on|status [<project folder>]";
    let args = Args::parse(raw, &[], &[])?;
    let words: Vec<&str> = args.words.iter().map(String::as_str).collect();
    let (action, dir) = match words.as_slice() {
        [action] => (*action, std::env::current_dir().map_err(|e| e.to_string())?),
        [action, dir] => (*action, PathBuf::from(dir)),
        _ => return Err(HOW.into()),
    };
    if !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    let marker = dir.join(hooks::RECORD_OFF);
    let io = |e: std::io::Error| format!("{}: {e}", marker.display());
    match action {
        "off" => {
            std::fs::write(
                &marker,
                "lucid-dream: sessions in this folder send no full record\n",
            )
            .map_err(io)?;
            println!(
                "Records are off for {} and every folder under it ({} was added). Sessions \
                 there still send their short summary. Records already stored stay where \
                 they are.",
                dir.display(),
                hooks::RECORD_OFF
            );
        }
        "on" => match std::fs::remove_file(&marker) {
            Ok(()) => println!("Records are on again for {}", dir.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match hooks::record_off(&dir) {
                Some(above) => println!(
                    "Records are off because of {}; turn them on in that folder",
                    above.display()
                ),
                None => println!("Records were already on for {}", dir.display()),
            },
            Err(e) => return Err(io(e)),
        },
        "status" => match hooks::record_off(&dir) {
            Some(marker) => println!("off, because of {}", marker.display()),
            None => println!("on"),
        },
        _ => return Err(HOW.into()),
    }
    Ok(())
}

fn cmd_trust(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root"], &[])?;
    let file = trust::path(args.store()?.root());
    let words: Vec<&str> = args.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["add", agent] => {
            trust::add(&file, agent)?;
            println!(
                "{agent} is now a trusted messenger: other agents are told its requests may \
                 be treated as yours for routine, undoable actions, and it may read \
                 full session records through its door"
            );
            Ok(())
        }
        ["remove", agent] => {
            if trust::remove(&file, agent)? {
                println!("{agent} is no longer a trusted messenger");
                Ok(())
            } else {
                Err(format!("{agent} was not a trusted messenger"))
            }
        }
        ["list"] => {
            for agent in trust::load(&file) {
                println!("{agent}");
            }
            Ok(())
        }
        _ => Err("usage: lucid-dream trust add|remove <agent> | trust list".into()),
    }
}

/// Say what type of agent each is. Like trust, it is the user's decision,
/// so it is made only on the machine that holds the memory.
fn cmd_type(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root"], &[])?;
    let store = args.store()?;
    let root = store.root();
    let words: Vec<&str> = args.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["list"] => {
            let mut agents: Vec<String> = kinds::personal(root);
            let tokens = Tokens::load(&tokens::path(root)).map_err(|e| e.to_string())?;
            agents.extend(tokens.entries().map(|(a, _)| a.to_string()));
            agents.extend(oauth::signed_in(root));
            agents.sort();
            agents.dedup();
            for agent in agents {
                println!("{agent}: {}", kinds::of(root, &agent).name());
            }
            Ok(())
        }
        [agent, kind] => {
            let kind = Kind::parse(kind)?;
            kinds::set(root, agent, kind)?;
            println!(
                "{agent} is a {} agent: {}",
                kind.name(),
                match kind {
                    Kind::Personal => "it is given what personal/ holds, from its next call",
                    Kind::Work => {
                        "it is not shown personal/ unless it says you asked, which is logged in \
                         personal/logs/"
                    }
                }
            );
            Ok(())
        }
        _ => Err("usage: lucid-dream type <agent> personal|work | type list".into()),
    }
}

fn cmd_webhook(raw: Vec<String>) -> Result<(), String> {
    let args = Args::parse(raw, &["--root", "--url"], &[])?;
    let file = webhook::path(args.store()?.root());
    let words: Vec<&str> = args.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["set", agent] => {
            let url = args.option("--url").ok_or("webhook set needs --url")?;
            let authorization = env("LUCID_WEBHOOK_AUTH");
            let with = if authorization.is_some() {
                "with"
            } else {
                "without"
            };
            webhook::set(&file, agent, &url, authorization)?;
            println!(
                "{agent} will be woken when it gets a message ({with} an Authorization value)"
            );
            Ok(())
        }
        ["test", agent] => {
            let hooks = webhook::load(&file);
            let hook = hooks.get(*agent).ok_or(format!("no webhook for {agent}"))?;
            let status = webhook::post(hook, &webhook::payload(agent, "lucid-dream-test"))?;
            println!("webhook for {agent} answered {status}");
            Ok(())
        }
        ["remove", agent] => {
            if webhook::remove(&file, agent)? {
                println!("removed the webhook for {agent}");
                Ok(())
            } else {
                Err(format!("no webhook for {agent}"))
            }
        }
        ["list"] => {
            for (agent, hook) in webhook::load(&file) {
                // The address is a secret: show only which service it points at.
                let host = hook.url.split('/').nth(2).unwrap_or("?");
                let auth = if hook.authorization.is_some() {
                    "with"
                } else {
                    "no"
                };
                println!("{agent}  {host}  ({auth} Authorization)");
            }
            Ok(())
        }
        _ => Err("usage: lucid-dream webhook set|test|remove <agent> | webhook list".into()),
    }
}

fn hook(raw: Vec<String>) -> Result<(), String> {
    // Inside a dream run: do not inject the index or log the dream as a session.
    if std::env::var_os(dream::DREAMING_ENV).is_some() {
        return Ok(());
    }
    let args = Args::parse(raw, &["--url", "--agent"], &[])?;
    let agent = args.option("--agent");
    // A plugin's hooks stand aside where `setup` already put the same hooks
    // in Claude Code's settings, so nothing is logged or woken twice.
    if agent.as_deref() == Some("claude-plugin") {
        let settings = settings_file(&args)
            .ok()
            .and_then(|file| std::fs::read_to_string(file).ok())
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        if settings.is_some_and(|settings| setup::has_hooks(&settings)) {
            return Ok(());
        }
    }
    let client = Client::for_agent(args.option("--url"), HOOK_TIMEOUT, agent.as_deref())?;
    match args.words.first().map(String::as_str) {
        Some("session-start") => {
            // Claude Code passes details on stdin; a person running this by hand passes nothing.
            let mut input = String::new();
            if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                let _ = std::io::stdin().read_to_string(&mut input);
            }
            hooks::session_start(&client, &input)
        }
        Some("stop") => {
            let mut input = String::new();
            std::io::stdin()
                .read_to_string(&mut input)
                .map_err(|e| e.to_string())?;
            // Only Claude Code has a session title to set, and only it is known
            // to read a "block" from this hook the way the title request needs.
            hooks::stop(&client, &input, agent.as_deref() != Some("codex"))
        }
        // Run with `asyncRewake`: waits for a message, then wakes the session.
        Some("wait") => {
            let mut input = String::new();
            std::io::stdin()
                .read_to_string(&mut input)
                .map_err(|e| e.to_string())?;
            hooks::wait(std::sync::Arc::new(client), &input, poll_interval())
        }
        Some("session-end") => {
            let mut input = String::new();
            std::io::stdin()
                .read_to_string(&mut input)
                .map_err(|e| e.to_string())?;
            hooks::session_end(&client, &input)
        }
        _ => Err("usage: lucid-dream hook session-start | stop | wait | session-end".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_doors() {
        assert_eq!(
            doors("grok=7882, claude/phone=7881,").unwrap(),
            [
                ("grok".to_string(), "default".to_string(), 7882),
                ("claude".to_string(), "phone".to_string(), 7881),
            ]
        );
        assert!(doors("").unwrap().is_empty());
        for bad in ["grok", "grok=abc", "grok=0", "=7882", "gr ok=7882"] {
            assert!(doors(bad).is_err(), "{bad}");
        }
    }
}
