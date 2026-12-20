//! The CLI: `tx dispatch <line>` and its subcommands, plus the resident-view verbs the TUI
//! (PR-3) fills in. Every `--json` output is a [`crate::types`] shape.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tx_client::tmux::Ui;
use tx_core::{TxCore, Verb, VerbError, VerbIo};

use crate::lifecycle::{self, DEFAULT_EVENTS_LIMIT, LifecycleReader};
use crate::route::classifier::{Classifier, HeuristicFallbackClassifier, JevClassifier};
use crate::route::{self, RouteInput, cards, eval};
use crate::store::{self, LEDGER_FILE, Store, THREADS_FILE};
use crate::tx::{CoreTx, Tx};
use crate::types::{DispatchId, LedgerEntry, Thread, WatchEvent};
use crate::worker::{self, Dispatcher, Line, daemon};
use crate::{Error, PLUGIN_ID, Result, Settings, ask, focus, fork_merge, tui};

const USAGE: &str = "\
usage: tx dispatch [--] LINE… [--inbox-item ID] [--pane PANE] [--cwd DIR] [--mock] [--sync] [--json]
       tx dispatch ls [--all] [--json] | show ID [--json] | explain ID [--json]
       tx dispatch confirm ID [--cwd DIR] | redirect ID AGENT | close-thread ID
       tx dispatch followup ID -- TEXT… | promote ID | merge-fork ID|FORK [--force-wait]
       tx dispatch route LINE… [--mock] [--json] | eval FILE [--json] | events [--limit N] [--json]
       tx dispatch watch [--json] | worker | ui
";
const SUBCOMMANDS: [&str; 16] = [
    "ls",
    "show",
    "explain",
    "confirm",
    "redirect",
    "close-thread",
    "followup",
    "promote",
    "merge-fork",
    "route",
    "eval",
    "events",
    "watch",
    "worker",
    "ui",
    "help",
];
/// Inactive threads `ls` shows without `--all`.
const RECENT_THREADS: usize = 20;
const WATCH_POLL: Duration = Duration::from_millis(300);
const MERGE_WAIT_POLL: Duration = Duration::from_secs(2);

pub fn verbs(settings: &Settings) -> Vec<Arc<dyn Verb>> {
    vec![
        Arc::new(DispatchVerb {
            settings: settings.clone(),
        }),
        Arc::new(TuiVerb::Resident),
        Arc::new(TuiVerb::Open),
        Arc::new(TuiVerb::Attach),
    ]
}

pub fn store(core: &TxCore) -> Store {
    Store::new(core.config().plugin_data_dir(PLUGIN_ID))
}

fn resolve_agent_name(core: &TxCore, agent_id: &str) -> Option<String> {
    let id = core.resolve(agent_id).ok()?;
    core.get_agent(&id).ok().map(|agent| agent.name)
}

fn failed(error: impl std::fmt::Display) -> Error {
    Error::failed(error.to_string())
}

fn say(out: &mut dyn Write, text: &str) -> Result<()> {
    out.write_all(text.as_bytes()).map_err(failed)
}

fn json_line(out: &mut dyn Write, value: &impl serde::Serialize) -> Result<()> {
    let text = serde_json::to_string(value).map_err(failed)?;
    writeln!(out, "{text}").map_err(failed)
}

fn json_pretty(out: &mut dyn Write, value: &impl serde::Serialize) -> Result<()> {
    let text = serde_json::to_string_pretty(value).map_err(failed)?;
    writeln!(out, "{text}").map_err(failed)
}

/// Flags and words of a subcommand's argv. `--` ends the flags: the rest are words.
struct Arguments {
    words: Vec<String>,
    flags: BTreeMap<String, Option<String>>,
}

impl Arguments {
    /// `with_value` flags take the next word; the other `--x` are switches; an unknown flag is
    /// an error.
    fn parse(
        argv: &[String],
        with_value: &[&str],
        switches: &[&str],
    ) -> std::result::Result<Self, String> {
        let mut words = Vec::new();
        let mut flags = BTreeMap::new();
        let mut argv = argv.iter();
        while let Some(word) = argv.next() {
            if word == "--" {
                words.extend(argv.by_ref().cloned());
                break;
            }
            if with_value.contains(&word.as_str()) {
                let value = argv
                    .next()
                    .ok_or_else(|| format!("{word}: expected a value"))?;
                flags.insert(word.clone(), Some(value.clone()));
            } else if switches.contains(&word.as_str()) {
                flags.insert(word.clone(), None);
            } else if word.starts_with("--") {
                return Err(format!("unknown flag {word}"));
            } else {
                words.push(word.clone());
            }
        }
        Ok(Self { words, flags })
    }

    fn has(&self, flag: &str) -> bool {
        self.flags.contains_key(flag)
    }

    fn value(&self, flag: &str) -> Option<String> {
        self.flags.get(flag).cloned().flatten()
    }

    fn id(&self) -> std::result::Result<DispatchId, String> {
        let word = self.words.first().ok_or("expected a dispatch id")?;
        word.trim_start_matches('#')
            .parse()
            .map_err(|_| format!("not a dispatch id: {word}"))
    }
}

struct DispatchVerb {
    settings: Settings,
}

impl DispatchVerb {
    fn jev(&self) -> Option<JevClassifier> {
        self.settings.jev_api_key().map(|key| JevClassifier {
            url: self.settings.jev_api_url.clone(),
            model: self.settings.jev_model.clone(),
            key,
        })
    }

    fn with_dispatcher<T>(
        &self,
        core: &TxCore,
        run: impl FnOnce(&Dispatcher<'_>) -> Result<T>,
    ) -> Result<T> {
        let store = store(core);
        let tx = CoreTx::new(core);
        let jev = self.jev();
        let dispatcher = Dispatcher {
            store: &store,
            tx: &tx,
            settings: &self.settings,
            classifier: jev.as_ref().map(|jev| jev as &dyn Classifier),
        };
        run(&dispatcher)
    }

    fn enqueue(&self, core: &TxCore, io: &mut VerbIo<'_>, arguments: Arguments) -> Result<i32> {
        let text = arguments.words.join(" ");
        if text.trim().is_empty() {
            say(io.stderr, USAGE)?;
            return Ok(2);
        }
        let pane = arguments.value("--pane");
        let focus = pane
            .as_deref()
            .and_then(|pane| focus::focus(&Ui::from_core(core), pane));
        let cwd = arguments
            .value("--cwd")
            .map(PathBuf::from)
            .or_else(|| focus.as_ref().map(|focus| focus.pane_path.clone()));
        let line = Line {
            text,
            inbox_item: arguments.value("--inbox-item"),
            pane,
            focus_envelope: focus.map(|focus| focus.envelope),
            cwd,
            mock: arguments.has("--mock"),
        };
        let store = store(core);
        let sync = arguments.has("--sync");
        if !sync {
            // Before the line is queued: a worker replaced for a new key never decides it.
            daemon::ensure_running(core, &store, self.jev().is_some())?;
        }
        let item = worker::enqueue(&store, line, tx_core::events::now())?;
        if sync {
            self.with_dispatcher(core, |dispatcher| dispatcher.drain(&tx_core::events::now))?;
        }
        if arguments.has("--json") {
            json_line(io.stdout, &serde_json::json!({ "id": item.id }))?;
        } else {
            say(io.stdout, &format!("#{}\n", item.id))?;
        }
        Ok(0)
    }

    fn ls(&self, core: &TxCore, io: &mut VerbIo<'_>, arguments: Arguments) -> Result<i32> {
        let threads = store(core).threads()?;
        let mut inactive = 0;
        let mut shown: Vec<&Thread> = threads
            .values()
            .rev()
            .filter(|thread| {
                if arguments.has("--all") || thread.status.is_active() {
                    return true;
                }
                inactive += 1;
                inactive <= RECENT_THREADS
            })
            .collect();
        shown.reverse();
        if arguments.has("--json") {
            json_pretty(io.stdout, &shown)?;
            return Ok(0);
        }
        for thread in shown {
            say(io.stdout, &format!("{}\n", thread_line(thread)))?;
        }
        Ok(0)
    }

    fn show(&self, core: &TxCore, io: &mut VerbIo<'_>, arguments: Arguments) -> Result<i32> {
        let id = arguments.id().map_err(Error::failed)?;
        let thread = store(core).thread(id)?;
        if arguments.has("--json") {
            json_pretty(io.stdout, &thread)?;
            return Ok(0);
        }
        let mut text = format!("{}\n", thread_line(&thread));
        if !thread.reason.is_empty() {
            text.push_str(&format!("  why: {}\n", thread.reason));
        }
        if let Some(answer) = &thread.answer {
            text.push_str(&format!(
                "  answer: {}\n",
                answer.replace('\n', "\n          ")
            ));
        }
        if let Some(fork) = &thread.fork {
            text.push_str(&format!(
                "  fork: {} of {} (base {}){}\n",
                fork.fork_agent,
                fork.parent_agent,
                &fork.base_sha[..fork.base_sha.len().min(10)],
                if fork.parent_updated {
                    " · parent updated since"
                } else {
                    ""
                }
            ));
        }
        if let Some(merge) = &thread.merge
            && let Some(note) = &merge.note
        {
            text.push_str(&format!("  merge: {note}\n"));
        }
        if let Some(error) = &thread.error {
            text.push_str(&format!("  error: {error}\n"));
        }
        say(io.stdout, &text)?;
        Ok(0)
    }

    fn explain(&self, core: &TxCore, io: &mut VerbIo<'_>, arguments: Arguments) -> Result<i32> {
        let id = arguments.id().map_err(Error::failed)?;
        let entries: Vec<LedgerEntry> = store(core)
            .ledger()?
            .into_iter()
            .filter(|entry| match entry {
                LedgerEntry::Decision { id: entry_id, .. }
                | LedgerEntry::Correction { id: entry_id, .. } => *entry_id == id,
            })
            .collect();
        if entries.is_empty() {
            return Err(Error::failed(format!("#{id} has no decision yet")));
        }
        if arguments.has("--json") {
            json_pretty(io.stdout, &entries)?;
            return Ok(0);
        }
        for entry in &entries {
            say(io.stdout, &explain_entry(entry))?;
        }
        Ok(0)
    }

    fn route_dry_run(
        &self,
        core: &TxCore,
        io: &mut VerbIo<'_>,
        arguments: Arguments,
    ) -> Result<i32> {
        let text = arguments.words.join(" ");
        if text.trim().is_empty() {
            say(io.stderr, USAGE)?;
            return Ok(2);
        }
        let store = store(core);
        let tx = CoreTx::new(core);
        let threads = store.threads()?;
        let agents = tx.agents()?;
        let inbox = tx.inbox_items();
        let cards = cards::build(&agents, &inbox, &threads, cards::git_info);
        let sticky = store.sticky()?;
        let jev = self.jev();
        let classifier: &dyn Classifier = match &jev {
            Some(jev) if !arguments.has("--mock") => jev,
            _ => &HeuristicFallbackClassifier,
        };
        let id = threads.keys().next_back().copied().unwrap_or(0) + 1;
        let decision = route::route(
            &RouteInput {
                id,
                text: &text,
                inbox_item: arguments.value("--inbox-item").as_deref(),
                focus_envelope: None,
                cwd: arguments.value("--cwd").map(PathBuf::from).as_deref(),
                cards: &cards,
                inbox: &inbox,
                previous: threads.keys().next_back().copied(),
                sticky: sticky.as_ref(),
                sticky_ttl_secs: self.settings.sticky_ttl_secs,
                now: tx_core::events::now(),
            },
            classifier,
        );
        if arguments.has("--json") {
            json_pretty(
                io.stdout,
                &serde_json::json!({ "decision": decision, "cards": cards }),
            )?;
            return Ok(0);
        }
        say(
            io.stdout,
            &format!(
                "action: {}\nstage: {}\nrule: {}\nclassifier: {}\n",
                serde_json::to_string(&decision.action).map_err(failed)?,
                serde_json::to_value(decision.stage)
                    .map_err(failed)?
                    .as_str()
                    .unwrap_or_default(),
                decision.rule,
                decision
                    .classification
                    .as_ref()
                    .map_or("none".to_owned(), |classification| {
                        serde_json::to_value(classification.classifier)
                            .ok()
                            .and_then(|value| value.as_str().map(str::to_owned))
                            .unwrap_or_default()
                    })
            ),
        )?;
        Ok(0)
    }

    fn eval(&self, io: &mut VerbIo<'_>, arguments: Arguments) -> Result<i32> {
        let Some(file) = arguments.words.first() else {
            say(io.stderr, USAGE)?;
            return Ok(2);
        };
        let entries: Vec<LedgerEntry> = store::read_lines(&PathBuf::from(file))?;
        let report = eval::replay(&entries);
        if arguments.has("--json") {
            json_pretty(io.stdout, &report)?;
        } else {
            say(io.stdout, &eval::render(&report))?;
        }
        Ok(0)
    }

    fn events(&self, core: &TxCore, io: &mut VerbIo<'_>, arguments: Arguments) -> Result<i32> {
        let limit = match arguments.value("--limit") {
            Some(text) => text
                .parse::<usize>()
                .map_err(|_| Error::failed(format!("--limit: not a number: {text}")))?,
            None => DEFAULT_EVENTS_LIMIT,
        };
        let log_path = core.config().directories.data.join("log.jsonl");
        let events = lifecycle::read_recent(&log_path, limit, |id| resolve_agent_name(core, id));
        if arguments.has("--json") {
            json_pretty(io.stdout, &events)?;
        } else {
            for event in &events {
                say(
                    io.stdout,
                    &format!("{}\n", lifecycle::format_event_line(event)),
                )?;
            }
        }
        Ok(0)
    }

    /// Prints every thread and recent global session lifecycle events, then each change, ledger
    /// line, and new lifecycle event as it comes, until the reader goes away.
    fn watch(&self, core: &TxCore, io: &mut VerbIo<'_>, arguments: Arguments) -> Result<i32> {
        let store = store(core);
        let json = arguments.has("--json");
        let mut seen: BTreeMap<DispatchId, (f64, usize)> = BTreeMap::new();
        let mut ledger_lines = store.ledger()?.len();
        let log_path = core.config().directories.data.join("log.jsonl");
        let mut lifecycle_reader = LifecycleReader::new();
        let mut first_poll = true;
        loop {
            let mut events = Vec::new();
            if store.path(THREADS_FILE).exists() {
                for thread in store.threads()?.into_values() {
                    let version = (thread.updated_at, thread.events.len());
                    if seen.get(&thread.id) != Some(&version) {
                        seen.insert(thread.id, version);
                        events.push(WatchEvent::Thread { thread });
                    }
                }
            }
            if store.path(LEDGER_FILE).exists() {
                let ledger = store.ledger()?;
                for entry in ledger.iter().skip(ledger_lines).cloned() {
                    events.push(WatchEvent::Ledger { entry });
                }
                ledger_lines = ledger.len();
            }
            let session_events = if first_poll {
                first_poll = false;
                lifecycle_reader.read_initial(&log_path, DEFAULT_EVENTS_LIMIT, |id| {
                    resolve_agent_name(core, id)
                })
            } else {
                lifecycle_reader.poll_new(&log_path, |id| resolve_agent_name(core, id))
            };
            for session_event in session_events {
                events.push(WatchEvent::Session(session_event));
            }
            for event in &events {
                let written = if json {
                    serde_json::to_string(event)
                        .map_err(|error| Error::failed(error.to_string()))
                        .and_then(|text| {
                            writeln!(io.stdout, "{text}")
                                .map_err(|error| Error::failed(error.to_string()))
                        })
                } else {
                    let text = match event {
                        WatchEvent::Thread { thread } => thread_line(thread),
                        WatchEvent::Ledger { entry } => explain_entry(entry).trim_end().to_owned(),
                        WatchEvent::Session(session_event) => {
                            lifecycle::format_event_line(session_event)
                        }
                    };
                    writeln!(io.stdout, "{text}").map_err(|error| Error::failed(error.to_string()))
                };
                if written.is_err() || io.stdout.flush().is_err() {
                    return Ok(0);
                }
            }
            std::thread::sleep(WATCH_POLL);
        }
    }

    fn worker(&self, core: &TxCore, io: &mut VerbIo<'_>) -> Result<i32> {
        let store = store(core);
        let Some(_lock) = store.try_worker_lock()? else {
            say(
                io.stderr,
                "tx dispatch worker: a worker is already running\n",
            )?;
            return Ok(0);
        };
        self.with_dispatcher(core, |dispatcher| {
            daemon::run(dispatcher, &tx_core::events::now)
        })?;
        Ok(0)
    }

    fn merge(&self, core: &TxCore, io: &mut VerbIo<'_>, arguments: Arguments) -> Result<i32> {
        let Some(target) = arguments.words.first() else {
            say(io.stderr, USAGE)?;
            return Ok(2);
        };
        let store = store(core);
        let tx = CoreTx::new(core);
        let id = fork_merge::resolve(&store, target)?;
        let mut thread = fork_merge::merge_fork(&store, &tx, id, tx_core::events::now())?;
        while arguments.has("--force-wait")
            && thread.status == crate::types::ThreadStatus::MergeQueued
        {
            std::thread::sleep(MERGE_WAIT_POLL);
            thread = fork_merge::merge_fork(&store, &tx, id, tx_core::events::now())?;
        }
        say(io.stdout, &format!("{}\n", thread_line(&thread)))?;
        if let Some(note) = thread.merge.as_ref().and_then(|merge| merge.note.as_ref()) {
            say(io.stdout, &format!("  {note}\n"))?;
        }
        daemon::ensure_running(core, &store, self.jev().is_some())?;
        Ok(i32::from(
            thread.status != crate::types::ThreadStatus::Merged
                && thread.status != crate::types::ThreadStatus::MergeQueued,
        ))
    }

    fn run_subcommand(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32> {
        let usage_error = |io: &mut VerbIo<'_>, message: String| -> Result<i32> {
            say(io.stderr, &format!("tx dispatch: {message}\n{USAGE}"))?;
            Ok(2)
        };
        let now = tx_core::events::now;
        let (first, rest) = match argv.split_first() {
            Some((first, rest)) if SUBCOMMANDS.contains(&first.as_str()) => (first.as_str(), rest),
            _ => {
                return match Arguments::parse(
                    argv,
                    &["--inbox-item", "--pane", "--cwd"],
                    &["--mock", "--sync", "--json"],
                ) {
                    Ok(arguments) => self.enqueue(core, io, arguments),
                    Err(message) => usage_error(io, message),
                };
            }
        };
        let parse =
            |with_value: &[&str], switches: &[&str]| Arguments::parse(rest, with_value, switches);
        let arguments = match first {
            "ls" => parse(&[], &["--all", "--json"]),
            "show" | "explain" | "eval" | "watch" => parse(&[], &["--json"]),
            "events" => parse(&["--limit"], &["--json"]),
            "confirm" => parse(&["--cwd"], &[]),
            "merge-fork" => parse(&[], &["--force-wait"]),
            "route" => parse(&["--inbox-item", "--cwd"], &["--mock", "--json"]),
            _ => parse(&[], &[]),
        };
        let arguments = match arguments {
            Ok(arguments) => arguments,
            Err(message) => return usage_error(io, message),
        };
        let id = || arguments.id().map_err(Error::failed);
        match first {
            "help" => {
                say(io.stdout, USAGE)?;
                Ok(0)
            }
            "ls" => self.ls(core, io, arguments),
            "show" => self.show(core, io, arguments),
            "explain" => self.explain(core, io, arguments),
            "route" => self.route_dry_run(core, io, arguments),
            "eval" => self.eval(io, arguments),
            "events" => self.events(core, io, arguments),
            "watch" => self.watch(core, io, arguments),
            "worker" => self.worker(core, io),
            "merge-fork" => self.merge(core, io, arguments),
            "confirm" => {
                let id = id()?;
                let cwd = arguments.value("--cwd").map(PathBuf::from);
                let thread = self
                    .with_dispatcher(core, |dispatcher| dispatcher.confirm_with(id, cwd, &now))?;
                daemon::ensure_running(core, &store(core), self.jev().is_some())?;
                say(io.stdout, &format!("{}\n", thread_line(&thread)))?;
                Ok(0)
            }
            "redirect" => {
                let id = id()?;
                let Some(agent) = arguments.words.get(1) else {
                    return usage_error(io, "redirect: expected ID AGENT".to_owned());
                };
                let thread = self.with_dispatcher(core, |dispatcher| {
                    dispatcher.redirect_with(id, agent, &now)
                })?;
                daemon::ensure_running(core, &store(core), self.jev().is_some())?;
                say(io.stdout, &format!("{}\n", thread_line(&thread)))?;
                Ok(i32::from(
                    thread.status == crate::types::ThreadStatus::Failed,
                ))
            }
            "followup" => {
                let id = id()?;
                let text = arguments.words[1..].join(" ");
                if text.trim().is_empty() {
                    return usage_error(io, "followup: expected ID -- TEXT".to_owned());
                }
                let thread = ask::followup(&store(core), &CoreTx::new(core), id, &text, now())?;
                daemon::ensure_running(core, &store(core), self.jev().is_some())?;
                say(io.stdout, &format!("{}\n", thread_line(&thread)))?;
                Ok(0)
            }
            "promote" => {
                let thread = ask::promote(&store(core), &CoreTx::new(core), id()?, now())?;
                say(io.stdout, &format!("{}\n", thread_line(&thread)))?;
                Ok(0)
            }
            "close-thread" => {
                let thread = ask::close_thread(&store(core), &CoreTx::new(core), id()?, now())?;
                say(io.stdout, &format!("{}\n", thread_line(&thread)))?;
                Ok(0)
            }
            "ui" => tui::run(core, io, false),
            _ => unreachable!("every subcommand is matched"),
        }
    }
}

impl Verb for DispatchVerb {
    fn name(&self) -> &'static str {
        "dispatch"
    }

    fn usage(&self) -> &'static str {
        "dispatch LINE… [--inbox-item ID] [--pane PANE] [--cwd DIR] [--json] | ls | show ID | explain ID | confirm ID | redirect ID AGENT | followup ID -- TEXT | promote ID | close-thread ID | merge-fork ID | route LINE | eval FILE | events [--limit N] [--json] | watch [--json] | worker | ui   the front door: queue a line (prints #id at once) and route it to an agent, a Q&A or change fork, a spawn or an IDE job; inspect, confirm, redirect and merge back"
    }

    fn run(
        &self,
        core: &TxCore,
        io: &mut VerbIo<'_>,
        argv: &[String],
    ) -> std::result::Result<i32, VerbError> {
        if argv.is_empty() {
            say(io.stderr, USAGE)?;
            return Ok(2);
        }
        Ok(self.run_subcommand(core, io, argv)?)
    }
}

/// `#42  sent  → alpha  make the retry policy exponential`
pub fn thread_line(thread: &Thread) -> String {
    let status = serde_json::to_value(thread.status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    let target = thread
        .target
        .as_deref()
        .map(|target| format!("→ {target}  "))
        .unwrap_or_default();
    let stale = if thread.fork.as_ref().is_some_and(|fork| fork.parent_updated) {
        " [parent updated]"
    } else {
        ""
    };
    format!(
        "#{:<4} {status:<17} {target}{}{stale}",
        thread.id, thread.text
    )
}

fn explain_entry(entry: &LedgerEntry) -> String {
    match entry {
        LedgerEntry::Decision {
            id,
            line,
            cards,
            sticky,
            decision,
            shadowed,
            ..
        } => {
            let mut text = format!(
                "#{id} \"{line}\"\n  stage: {}\n  rule: {}\n  action: {}\n",
                serde_json::to_value(decision.stage)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                decision.rule,
                serde_json::to_string(&decision.action).unwrap_or_default(),
            );
            if *shadowed {
                text.push_str("  shadowed: confirm-first held it for `confirm`\n");
            }
            if let Some(classification) = &decision.classification {
                let top = |probabilities: &BTreeMap<String, f64>| {
                    route::policy::ranked(probabilities)
                        .into_iter()
                        .take(3)
                        .map(|(option, probability)| format!("{option} {probability:.2}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                text.push_str(&format!(
                    "  classifier: {}  p(is_read) {:.2}\n  action: {}\n  target: {}\n  project: {}\n",
                    serde_json::to_value(classification.classifier).ok().and_then(|value| value.as_str().map(str::to_owned)).unwrap_or_default(),
                    classification.is_read,
                    top(&classification.action),
                    top(&classification.target),
                    top(&classification.spawn_project),
                ));
            }
            if let Some(sticky) = sticky {
                text.push_str(&format!("  sticky: {}\n", sticky.agent));
            }
            let names: Vec<String> = cards
                .iter()
                .map(|card| format!("{} ({})", card.name, card.state))
                .collect();
            text.push_str(&format!("  cards: {}\n", names.join(", ")));
            text
        }
        LedgerEntry::Correction { id, correction, .. } => {
            format!(
                "#{id} correction: {}\n",
                serde_json::to_string(correction).unwrap_or_default()
            )
        }
    }
}

/// `_dispatch-resident`, `_dispatch-open`, `_dispatch-attach`: the resident TUI's verbs.
enum TuiVerb {
    Resident,
    Open,
    Attach,
}

impl Verb for TuiVerb {
    fn name(&self) -> &'static str {
        match self {
            TuiVerb::Resident => "_dispatch-resident",
            TuiVerb::Open => "_dispatch-open",
            TuiVerb::Attach => "_dispatch-attach",
        }
    }

    fn usage(&self) -> &'static str {
        match self {
            TuiVerb::Resident => {
                "_dispatch-resident   the popup's resident front-door TUI; q detaches (internal)"
            }
            TuiVerb::Open => {
                "_dispatch-open <pane> <client>   the resident front-door TUI in a popup (internal)"
            }
            TuiVerb::Attach => {
                "_dispatch-attach [<pane> <client>]   start or attach the resident front-door TUI; q detaches (internal)"
            }
        }
    }

    fn run(
        &self,
        core: &TxCore,
        io: &mut VerbIo<'_>,
        argv: &[String],
    ) -> std::result::Result<i32, VerbError> {
        match (self, argv) {
            (TuiVerb::Resident, []) => Ok(tui::run(core, io, true)?),
            (TuiVerb::Open, [pane, client]) => Ok(tui::open(core, io, pane, client)?),
            (TuiVerb::Attach, []) => Ok(tui::attach(core, io, None, None)?),
            (TuiVerb::Attach, [pane, client]) => {
                Ok(tui::attach(core, io, Some(pane), Some(client))?)
            }
            _ => {
                say(io.stderr, &format!("usage: tx {}\n", self.usage()))?;
                Ok(2)
            }
        }
    }
}
