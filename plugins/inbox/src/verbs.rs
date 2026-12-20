//! `tx inbox …` (the CLI and the message viewer in a pane), `_inbox-resident` (the viewer a
//! popup attaches to), `_inbox-open` (prefix+I: the popup on the client the key was pressed on)
//! and `_inbox-attach` (inside the popup: start or attach the resident, then do what a pick in it
//! asked for). The resident verbs follow `plugins/timeline`.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tx_client::render::reltime;
use tx_client::show::Show;
use tx_client::tmux::{Ui, shell_quote};
use tx_client::views::{self, ViewKind, ViewRequest};
use tx_core::{LlmEngineState, TxCore, Verb, VerbError, VerbIo};

use crate::run::{self, GOTO_ARTIFACT, GOTO_ARTIFACTS, GOTO_OPTION};
use crate::service::{self, DEFAULT_SNOOZE_MINUTES, agent_of};
use crate::store::{self, Inbox, Item, Kind, Post, Priority, Source, Status};
use crate::ui::Pane;
use crate::{PLUGIN_ID, bar};

pub const RESIDENT_VERB: &str = "_inbox-resident";
const ATTACH_VERB: &str = "_inbox-attach";
/// The tmux session (a view, not a record) hosting the resident inbox.
pub const POPUP_SESSION: &str = "tx-inbox";
const BUILD_OPTION: &str = "@tx_inbox_build";
const POPUP_LOCK: &str = "popup.lock";
const POPUP_COLUMNS: &str = "110";
const POPUP_ROWS: &str = "30";
/// The popup's inside, less its border and the status line: the resident's window is exactly this.
const POPUP_INSIDE_COLUMNS: &str = "108";
const POPUP_INSIDE_ROWS: &str = "27";
/// How often `watch` looks at the store.
const WATCH_INTERVAL: Duration = Duration::from_millis(500);

const INBOX_USAGE: &str = "inbox [ls [--all] [--json] | show <item> | post [--title T] --summary T [--prompt T] [--artifact ID]… | reply <item> -- T | dismiss | snooze | mark-seen | next | watch | bar | ui [--pane both|list|detail]]   the operator's inbox";
const USAGE: &str = "\
usage: tx inbox [ls] [--all] [--json]
       tx inbox show <item> [--json]
       tx inbox post [--title <text>] --summary <text> [--prompt <text>] [--agent <name>] [--kind <kind>]
                     [--artifact <id>]...
                     [--priority urgent|normal|low] [--meta <json>] [--dispatch-id <id>] [--json]
       tx inbox reply <item> -- <text>
       tx inbox dismiss <item>
       tx inbox snooze <item> [--minutes N]
       tx inbox mark-seen <item>
       tx inbox next [<client>]
       tx inbox watch [--json]
       tx inbox bar
       tx inbox ui [--pane both|list|detail]
<item> is an item id, a unique id prefix (4+ characters), or the agent of an open item.
<kind> is waiting, done, decision, blocked, fyi (the default), dispatch-ack, dispatch-question or answer.
";

pub fn verbs() -> Vec<Arc<dyn Verb>> {
    vec![
        Arc::new(InboxVerb),
        Arc::new(Resident),
        Arc::new(InboxOpen),
        Arc::new(InboxAttach),
    ]
}

fn failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(error.to_string())
}

fn say(out: &mut dyn Write, text: &str) -> Result<(), VerbError> {
    out.write_all(text.as_bytes()).map_err(failed)
}

fn misuse(io: &mut VerbIo<'_>, message: &str) -> Result<i32, VerbError> {
    say(io.stderr, &format!("tx inbox: {message}\n{USAGE}"))?;
    Ok(2)
}

fn json_line(io: &mut VerbIo<'_>, value: &impl serde::Serialize) -> Result<(), VerbError> {
    let text = serde_json::to_string(value).map_err(failed)?;
    say(io.stdout, &format!("{text}\n"))
}

/// One tab-separated line: id prefix, status, priority, kind, agent, summary, artifact.
pub fn item_line(item: &Item) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
        &item.id[..8],
        item.status.as_str(),
        item.priority.as_str(),
        item.kind.as_str(),
        item.agent,
        item.display_summary(),
        item.artifact.as_deref().unwrap_or("")
    )
}

fn item_detail(item: &Item, now: f64) -> String {
    let mut text = format!(
        "{}\n{}\nagent: {}\nkind: {}  status: {}  priority: {}\nupdated {}, created {}\n",
        item.id,
        item.display_title(),
        item.agent,
        item.kind.as_str(),
        item.status.as_str(),
        item.priority.as_str(),
        reltime(Some(item.updated_at), now),
        reltime(Some(item.created_at), now),
    );
    for artifact in item.attachments() {
        text.push_str(&format!("artifact: {artifact}\n"));
    }
    if let Some(prompt) = item
        .prompt
        .as_deref()
        .filter(|prompt| !prompt.trim().is_empty())
    {
        text.push_str(&format!("\nYou > {prompt}\n"));
    }
    text.push_str(&format!(
        "\n{}\n",
        crate::last_reply::summarize(&item.summary)
    ));
    if !item.history.is_empty() {
        text.push_str("\nhistory:\n");
        for entry in item.history.iter().rev() {
            text.push_str(&format!(
                "  {} {} {}: {}",
                reltime(Some(entry.at), now),
                entry.status.as_str(),
                entry.kind.as_str(),
                crate::last_reply::summarize_line(&entry.summary)
            ));
            if let Some(note) = &entry.note {
                text.push_str(&format!(" — {}", crate::last_reply::summarize_line(note)));
            }
            text.push('\n');
        }
    }
    text
}

/// Splits `argv` into its bare words and the given boolean `switches` that are present.
fn flags<'a>(
    argv: &'a [String],
    switches: &[&str],
) -> Result<(Vec<&'a str>, Vec<&'a str>), String> {
    let mut words = Vec::new();
    let mut present = Vec::new();
    for word in argv {
        if switches.contains(&word.as_str()) {
            present.push(word.as_str());
        } else if word.starts_with("--") {
            return Err(format!("unknown argument '{word}'"));
        } else {
            words.push(word.as_str());
        }
    }
    Ok((words, present))
}

/// The flags of `post`, as given.
#[derive(Debug, Default, PartialEq)]
pub struct PostArguments {
    pub summary: Option<String>,
    pub prompt: Option<String>,
    pub agent: Option<String>,
    pub kind: Option<Kind>,
    pub title: Option<String>,
    /// `--artifact`, repeatable.
    pub artifacts: Vec<String>,
    pub priority: Option<Priority>,
    pub meta: Option<Value>,
    pub dispatch_id: Option<String>,
    pub json: bool,
}

pub fn parse_post(argv: &[String]) -> Result<PostArguments, String> {
    let mut arguments = PostArguments::default();
    let mut words = argv.iter();
    while let Some(flag) = words.next() {
        if flag == "--json" {
            arguments.json = true;
            continue;
        }
        let value = words
            .next()
            .ok_or_else(|| format!("argument {flag}: expected a value"))?
            .clone();
        match flag.as_str() {
            "--summary" => arguments.summary = Some(value),
            "--prompt" => arguments.prompt = Some(value),
            "--agent" => arguments.agent = Some(value),
            "--kind" => {
                arguments.kind = Some(
                    Kind::parse(&value).ok_or_else(|| format!("--kind: unknown kind '{value}'"))?,
                )
            }
            "--title" => {
                let normalized = store::normalize_title(&value);
                let length = normalized.chars().count();
                if length > store::TITLE_CHARACTERS {
                    return Err(format!(
                        "--title must be at most {} characters (got {length})",
                        store::TITLE_CHARACTERS
                    ));
                }
                arguments.title = (!normalized.is_empty()).then_some(normalized);
            }
            "--artifact" => arguments.artifacts.push(value),
            "--priority" => {
                arguments.priority = Some(Priority::parse(&value).ok_or_else(|| {
                    format!("--priority: expected urgent, normal or low, got '{value}'")
                })?)
            }
            "--meta" => {
                arguments.meta =
                    Some(serde_json::from_str(&value).map_err(|error| format!("--meta: {error}"))?)
            }
            "--dispatch-id" => arguments.dispatch_id = Some(value),
            _ => return Err(format!("unknown argument '{flag}'")),
        }
    }
    Ok(arguments)
}

/// `meta` with `--dispatch-id` written into it: a number when it reads as one.
pub fn merged_meta(
    meta: Option<Value>,
    dispatch_id: Option<String>,
) -> Result<Option<Value>, String> {
    let Some(dispatch_id) = dispatch_id else {
        return Ok(meta);
    };
    let mut meta = match meta {
        None => serde_json::Map::new(),
        Some(Value::Object(map)) => map,
        Some(other) => {
            return Err(format!(
                "--meta must be a JSON object with --dispatch-id, got {other}"
            ));
        }
    };
    if let Some(existing) = store::dispatch_id(Some(&Value::Object(meta.clone())))
        && existing != dispatch_id
    {
        return Err(format!(
            "--dispatch-id {dispatch_id} differs from meta.dispatch_id {existing}"
        ));
    }
    let value = dispatch_id
        .parse::<u64>()
        .map_or_else(|_| Value::String(dispatch_id.clone()), Value::from);
    meta.insert("dispatch_id".to_owned(), value);
    Ok(Some(Value::Object(meta)))
}

/// The NDJSON events between two readings of the store: `upsert` for an item that is new or
/// changed, `removed` for one that is gone.
pub fn watch_events(previous: &BTreeMap<String, Item>, current: &Inbox) -> Vec<Value> {
    let mut events = Vec::new();
    for item in &current.items {
        if previous.get(&item.id) != Some(item) {
            events.push(json!({"event": "upsert", "item": item}));
        }
    }
    for id in previous.keys() {
        if !current.items.iter().any(|item| &item.id == id) {
            events.push(json!({"event": "removed", "id": id}));
        }
    }
    events
}

fn by_id(inbox: &Inbox) -> BTreeMap<String, Item> {
    inbox
        .items
        .iter()
        .map(|item| (item.id.clone(), item.clone()))
        .collect()
}

struct InboxVerb;

impl InboxVerb {
    fn ls(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let (words, present) = match flags(argv, &["--all", "--json"]) {
            Ok(parsed) => parsed,
            Err(message) => return misuse(io, &message),
        };
        if !words.is_empty() {
            return misuse(io, &format!("unexpected '{}'", words[0]));
        }
        let store = service::store(core);
        let inbox = service::reconcile(core, &store, tx_core::events::now()).map_err(failed)?;
        let items = inbox.sorted(present.contains(&"--all"));
        if present.contains(&"--json") {
            json_line(io, &items)?;
        } else {
            let text: String = items.iter().map(|item| item_line(item)).collect();
            say(io.stdout, &text)?;
        }
        Ok(0)
    }

    fn show(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let (words, present) = match flags(argv, &["--json"]) {
            Ok(parsed) => parsed,
            Err(message) => return misuse(io, &message),
        };
        let [query] = words.as_slice() else {
            return misuse(io, "show takes one <item>");
        };
        let now = tx_core::events::now();
        let inbox = service::reconcile(core, &service::store(core), now).map_err(failed)?;
        let index = inbox.find(query).map_err(failed)?;
        let item = &inbox.items[index];
        if present.contains(&"--json") {
            json_line(io, item)?;
        } else {
            say(io.stdout, &item_detail(item, now))?;
        }
        Ok(0)
    }

    fn post(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let arguments = match parse_post(argv) {
            Ok(arguments) => arguments,
            Err(message) => return misuse(io, &message),
        };
        let Some(summary) = arguments.summary else {
            return misuse(io, "post needs --summary");
        };
        let meta = match merged_meta(arguments.meta, arguments.dispatch_id) {
            Ok(meta) => meta,
            Err(message) => return misuse(io, &message),
        };
        let (agent, live_agent) = match arguments.agent {
            Some(agent) => {
                let live_agent = agent_of(core, &agent);
                (agent, live_agent)
            }
            None => match std::env::var(tx_core::core::SESSION_ID_ENV) {
                Ok(session) => {
                    let record = core.get_agent(&core.resolve(&session)?)?;
                    (record.name.clone(), Some(record))
                }
                Err(_) => return misuse(io, "post needs --agent outside an agent's session"),
            },
        };
        let agent_id = live_agent.as_ref().map(|record| record.id.to_string());
        let prompt = match arguments.prompt {
            Some(text) => crate::last_reply::clean_prompt(&text),
            None => live_agent
                .as_ref()
                .and_then(|record| crate::last_reply::current_prompt(core, record)),
        };
        let post = Post {
            agent,
            agent_id,
            kind: arguments.kind.unwrap_or(Kind::Fyi),
            title: arguments.title,
            summary,
            prompt,
            artifacts: arguments.artifacts,
            priority: arguments.priority.unwrap_or_default(),
            meta,
            source: Source::Post,
        };
        let item = service::post(core, &service::store(core), post, tx_core::events::now())
            .map_err(failed)?;
        if arguments.json {
            json_line(io, &item)?;
        } else {
            say(io.stdout, &format!("{}\n", item.id))?;
        }
        Ok(0)
    }

    fn reply(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let (query, text) = match argv {
            [query, separator, text @ ..] if separator == "--" && !text.is_empty() => {
                (query, text.join(" "))
            }
            _ => return misuse(io, "reply takes <item> -- <text>"),
        };
        let item = service::reply(
            core,
            &service::store(core),
            query,
            &text,
            tx_core::events::now(),
        )
        .map_err(failed)?;
        say(
            io.stdout,
            &format!("{}: {}\n", item.agent, item.status.as_str()),
        )?;
        Ok(0)
    }

    fn set_status(
        core: &TxCore,
        io: &mut VerbIo<'_>,
        argv: &[String],
        status: Status,
    ) -> Result<i32, VerbError> {
        let [query] = argv else {
            return misuse(io, "takes one <item>");
        };
        let item = service::set_status(
            core,
            &service::store(core),
            query,
            status,
            None,
            tx_core::events::now(),
        )
        .map_err(failed)?;
        say(io.stdout, &item_line(&item))?;
        Ok(0)
    }

    fn snooze(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let (query, minutes) = match argv {
            [query] => (query, DEFAULT_SNOOZE_MINUTES),
            [query, flag, minutes] if flag == "--minutes" => match minutes.parse::<f64>() {
                Ok(minutes) if minutes.is_finite() && minutes > 0.0 => (query, minutes),
                _ => {
                    return misuse(
                        io,
                        &format!("--minutes: expected a positive number, got '{minutes}'"),
                    );
                }
            },
            _ => return misuse(io, "snooze takes <item> [--minutes N]"),
        };
        let item = service::snooze(
            core,
            &service::store(core),
            query,
            minutes,
            tx_core::events::now(),
        )
        .map_err(failed)?;
        say(io.stdout, &item_line(&item))?;
        Ok(0)
    }

    /// The first open item: shown on `client`'s terminal (its agent's pane, else a popup), or
    /// printed without one.
    fn next(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let client = match argv {
            [] => None,
            [client] => Some(client.as_str()),
            _ => return misuse(io, "next takes [<client>]"),
        };
        let next =
            service::next(core, &service::store(core), tx_core::events::now()).map_err(failed)?;
        let ui = Ui::from_core(core);
        match (next, client) {
            (None, Some(client)) => {
                ui.quiet(&["display-message", "-c", client, "inbox: nothing needs you"]);
            }
            (None, None) => say(io.stdout, "nothing needs you\n")?,
            (Some(item), None) => say(io.stdout, &item_line(&item))?,
            (Some(item), Some(client)) => {
                let agent = item
                    .agent_id
                    .as_deref()
                    .and_then(|agent_id| agent_of(core, agent_id))
                    .filter(|agent| agent.state != LlmEngineState::Ended);
                match agent {
                    Some(agent) => ui
                        .focus_session(client, &agent.name)
                        .or_else(|_| ui.show_session(client, Show::Popup, &agent.name, None))
                        .map_err(failed)?,
                    None => ui.display_status(
                        client,
                        &format!("inbox: {}: {}", item.agent, item.display_summary()),
                    ),
                }
            }
        }
        Ok(0)
    }

    /// One `snapshot` line, then the changes as NDJSON (or one text line per changed item)
    /// until the reader goes away.
    fn watch(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let json = match argv {
            [] => false,
            [flag] if flag == "--json" => true,
            _ => return misuse(io, "watch takes [--json]"),
        };
        let store = service::store(core);
        let wake = |store: &store::Store| {
            store.update(|inbox| {
                inbox.wake(tx_core::events::now());
                inbox.clone()
            })
        };
        let inbox = wake(&store).map_err(failed)?;
        let snapshot = if json {
            format!(
                "{}\n",
                json!({"event": "snapshot", "items": inbox.sorted(false)})
            )
        } else {
            inbox
                .sorted(false)
                .iter()
                .map(|item| item_line(item))
                .collect()
        };
        if say(io.stdout, &snapshot)
            .and_then(|()| io.stdout.flush().map_err(failed))
            .is_err()
        {
            return Ok(0);
        }
        let mut previous = by_id(&inbox);
        loop {
            std::thread::sleep(WATCH_INTERVAL);
            let current = wake(&store).map_err(failed)?;
            let mut text = String::new();
            for event in watch_events(&previous, &current) {
                if json {
                    text.push_str(&format!("{event}\n"));
                } else if let Some(item) = current
                    .items
                    .iter()
                    .find(|item| Some(item.id.as_str()) == event["item"]["id"].as_str())
                {
                    text.push_str(&item_line(item));
                }
            }
            if !text.is_empty()
                && say(io.stdout, &text)
                    .and_then(|()| io.stdout.flush().map_err(failed))
                    .is_err()
            {
                return Ok(0);
            }
            previous = by_id(&current);
        }
    }
}

impl Verb for InboxVerb {
    fn name(&self) -> &'static str {
        "inbox"
    }

    fn usage(&self) -> &'static str {
        INBOX_USAGE
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let rest = argv.get(1..).unwrap_or_default();
        match argv.first().map(String::as_str) {
            None => Self::ls(core, io, &[]),
            Some(flag) if flag.starts_with("--") => Self::ls(core, io, argv),
            Some("ls") => Self::ls(core, io, rest),
            Some("show") => Self::show(core, io, rest),
            Some("post") => Self::post(core, io, rest),
            Some("reply") => Self::reply(core, io, rest),
            Some("dismiss") => Self::set_status(core, io, rest, Status::Dismissed),
            Some("mark-seen") => Self::set_status(core, io, rest, Status::Seen),
            Some("snooze") => Self::snooze(core, io, rest),
            Some("next") => Self::next(core, io, rest),
            Some("watch") => Self::watch(core, io, rest),
            Some("bar") if rest.is_empty() => {
                let inbox = service::reconcile(core, &service::store(core), tx_core::events::now())
                    .map_err(failed)?;
                say(io.stdout, &format!("{}\n", bar::render(&inbox)))?;
                Ok(0)
            }
            Some("ui") => {
                let pane = match rest {
                    [] => Pane::Both,
                    [flag, value] if flag == "--pane" => match Pane::parse(value) {
                        Some(pane) => pane,
                        None => {
                            return misuse(
                                io,
                                &format!("--pane is both, list or detail, got '{value}'"),
                            );
                        }
                    },
                    _ => return misuse(io, "usage: tx inbox ui [--pane both|list|detail]"),
                };
                run::run(core, None, pane).map_err(failed)?;
                Ok(0)
            }
            Some(other) => misuse(io, &format!("unknown subcommand '{other}'")),
        }
    }
}

struct Resident;

impl Verb for Resident {
    fn name(&self) -> &'static str {
        RESIDENT_VERB
    }

    fn usage(&self) -> &'static str {
        "_inbox-resident   the popup's resident inbox; q detaches (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        if !argv.is_empty() {
            say(io.stderr, "usage: tx _inbox-resident\n")?;
            return Ok(2);
        }
        run::run(core, Some(POPUP_SESSION), Pane::Both).map_err(failed)?;
        Ok(0)
    }
}

/// `<tx> <cli_arguments> <arguments>`, as argv.
fn tx_argv(core: &TxCore, arguments: &[&str]) -> Vec<String> {
    let mut words = vec![tx_core::sdk::tx_bin().to_string_lossy().into_owned()];
    words.extend(core.config().cli_arguments().iter().cloned());
    words.extend(arguments.iter().map(|word| (*word).to_owned()));
    words
}

fn build_stamp() -> String {
    let Ok(executable) = std::env::current_exe() else {
        return String::new();
    };
    let Ok(metadata) = std::fs::metadata(executable) else {
        return String::new();
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs());
    format!("{}:{modified}", metadata.len())
}

/// Starts the resident view unless it runs the current binary, and sizes its window to the
/// popup's inside. Callers hold the popup lock.
fn ensure_resident(core: &TxCore, ui: &Ui) -> Result<(), VerbError> {
    let stamp = build_stamp();
    if ui.has_session(POPUP_SESSION)
        && ui.session_option(POPUP_SESSION, BUILD_OPTION).as_deref() != Some(stamp.as_str())
    {
        let _ = views::close(ui, POPUP_SESSION);
    }
    if !ui.has_session(POPUP_SESSION) {
        let argv = tx_argv(core, &[RESIDENT_VERB]);
        views::open(
            ui,
            &ViewRequest {
                name: POPUP_SESSION,
                kind: ViewKind::Inbox,
                program: &argv[0],
                arguments: &argv[1..],
                working_directory: &core.config().directories.data,
                tags: &[],
                parent_id: None,
                bound: None,
            },
        )
        .map_err(failed)?;
        // Status stays on: switched to via prefix+s, the resident reads as a real tx session.
        ui.set_session_option(POPUP_SESSION, BUILD_OPTION, &stamp)
            .map_err(failed)?;
    }
    let window = format!("={POPUP_SESSION}:");
    ui.run(&[
        "resize-window",
        "-t",
        &window,
        "-x",
        POPUP_INSIDE_COLUMNS,
        "-y",
        POPUP_INSIDE_ROWS,
    ])
    .map_err(failed)?;
    Ok(())
}

/// `_inbox-open <pane> <client>`: prefix+I. A popup cannot expand formats in its command, so
/// the bind runs this through `run-shell` with the pane and client the key was pressed on.
struct InboxOpen;

impl Verb for InboxOpen {
    fn name(&self) -> &'static str {
        "_inbox-open"
    }

    fn usage(&self) -> &'static str {
        "_inbox-open <pane> <client>   prefix+I: the resident inbox in a popup (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [pane, client] = argv else {
            say(io.stderr, "usage: tx _inbox-open <pane> <client>\n")?;
            return Ok(2);
        };
        let command = tx_argv(core, &[ATTACH_VERB, pane, client])
            .iter()
            .map(|word| shell_quote(word))
            .collect::<Vec<_>>()
            .join(" ");
        let title = "#[#{@tx-accent-style}] #{@tx-mark}#[default] Inbox ";
        Ui::from_core(core)
            .run(&[
                "display-popup",
                "-c",
                client,
                "-E",
                "-w",
                POPUP_COLUMNS,
                "-h",
                POPUP_ROWS,
                "-x",
                "C",
                "-y",
                "1",
                "-T",
                title,
                &command,
            ])
            .map_err(failed)?;
        Ok(0)
    }
}

/// The popup is a client of the persistent resident inbox. A pick in it (f, a, p, A, o) is carried
/// out once the attach returns, on the outer client: `<pane> <client>` are where prefix+I was
/// pressed; without them, the caller's client.
struct InboxAttach;

impl Verb for InboxAttach {
    fn name(&self) -> &'static str {
        ATTACH_VERB
    }

    fn usage(&self) -> &'static str {
        "_inbox-attach [<pane> <client>]   start or attach the resident inbox; q detaches (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let (pane, client) = match argv {
            [] => (None, None),
            [pane, client] => (Some(pane.as_str()), Some(client.clone())),
            _ => {
                say(io.stderr, "usage: tx _inbox-attach [<pane> <client>]\n")?;
                return Ok(2);
            }
        };
        let ui = Ui::from_core(core);
        let directory = core.config().plugin_data_dir(PLUGIN_ID);
        std::fs::create_dir_all(&directory)
            .map_err(|error| failed(format!("{}: {error}", directory.display())))?;
        // Two clients opening at once must reuse the same session.
        let lock_path = directory.join(POPUP_LOCK);
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| failed(format!("{}: {error}", lock_path.display())))?;
        lock.lock().map_err(failed)?;
        ensure_resident(core, &ui)?;
        drop(lock);
        let attached_client = client.or_else(|| ui.display_message("#{client_name}", None));
        let target_session = format!("={POPUP_SESSION}:");
        let status = ui
            .command(&["attach-session", "-t", &format!("={POPUP_SESSION}")])
            .stdin(Stdio::inherit())
            .env_remove("TMUX")
            .status()
            .map_err(failed)?;
        // A pick in the resident left `<what> <target>` behind and detached us.
        if let Some(pick) = ui.session_option(POPUP_SESSION, GOTO_OPTION) {
            ui.quiet(&["set-option", "-u", "-t", &target_session, GOTO_OPTION]);
            let (what, target) = pick
                .split_once(' ')
                .ok_or_else(|| failed(format!("{GOTO_OPTION}: {pick:?}")))?;
            let client = attached_client.ok_or_else(|| failed("not inside tmux"))?;
            let outcome = if what == GOTO_ARTIFACT {
                run::open_artifact_now(core, target)
            } else if what == GOTO_ARTIFACTS {
                let command = run::agent_artifacts_argv(core, target, &client, pane)
                    .iter()
                    .map(|word| shell_quote(word))
                    .collect::<Vec<_>>()
                    .join(" ");
                ui.run_after_popup(&client, &command)
            } else {
                let show =
                    Show::parse(what).ok_or_else(|| failed(format!("{GOTO_OPTION}: {pick:?}")))?;
                ui.show_session(&client, show, target, pane)
            };
            if let Err(reason) = outcome {
                ui.display_status(&client, &format!("inbox: {target}: {reason}"));
            }
        }
        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn post_flags() {
        let arguments = parse_post(&argv(&[
            "--summary",
            "done",
            "--prompt",
            "ship it",
            "--kind",
            "dispatch-question",
            "--priority",
            "urgent",
            "--meta",
            r#"{"thread":1}"#,
            "--dispatch-id",
            "7",
            "--json",
        ]))
        .unwrap();
        assert_eq!(arguments.prompt.as_deref(), Some("ship it"));
        assert_eq!(arguments.kind, Some(Kind::DispatchQuestion));
        assert_eq!(arguments.priority, Some(Priority::Urgent));
        assert!(arguments.json);
        assert!(parse_post(&argv(&["--kind", "nope"])).is_err());
        assert!(parse_post(&argv(&["--meta", "{bad"])).is_err());
        assert!(parse_post(&argv(&["--summary"])).is_err());
        let ok_title = "a".repeat(store::TITLE_CHARACTERS);
        assert_eq!(
            parse_post(&argv(&["--summary", "ok", "--title", &ok_title]))
                .unwrap()
                .title
                .as_deref(),
            Some(ok_title.as_str())
        );
        let too_long = "a".repeat(store::TITLE_CHARACTERS + 1);
        let error = parse_post(&argv(&["--summary", "ok", "--title", &too_long])).unwrap_err();
        assert!(
            error.contains("--title must be at most 80 characters (got 81)"),
            "{error}"
        );
    }

    #[test]
    fn dispatch_id_goes_into_meta() {
        assert_eq!(
            merged_meta(Some(json!({"thread": 1})), Some("7".to_owned())).unwrap(),
            Some(json!({"thread": 1, "dispatch_id": 7}))
        );
        assert_eq!(
            merged_meta(None, Some("q-7".to_owned())).unwrap(),
            Some(json!({"dispatch_id": "q-7"}))
        );
        assert_eq!(
            merged_meta(Some(json!({"dispatch_id": 7})), Some("7".to_owned())).unwrap(),
            Some(json!({"dispatch_id": 7}))
        );
        assert!(merged_meta(Some(json!({"dispatch_id": 8})), Some("7".to_owned())).is_err());
        assert!(merged_meta(Some(json!([1])), Some("7".to_owned())).is_err());
        assert_eq!(
            merged_meta(Some(json!([1])), None).unwrap(),
            Some(json!([1]))
        );
    }
}
