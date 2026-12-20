//! The terminal and the event loop of the message viewer: keys multiplexed with a refresh tick
//! (the store, reconciled with the agents). Run in a pane (`tx inbox ui`, a layout's
//! `command: tx inbox ui`), `f`/`a`/`p`/`A`/`o` act on this terminal and `q` quits. As the resident
//! behind the popup (`_inbox-resident`), the viewer cannot reach the outer client: it leaves
//! `<what> <target>` in [`GOTO_OPTION`] on its own session and detaches, and `_inbox-attach`,
//! running on the outer client, does it; `q` detaches and the process waits to be attached again.
//!
//! `--pane list` writes the selection to [`crate::focus`] on startup and on every change;
//! `--pane detail` reads the store and that file every [`DETAIL_TICK`] and shows what the list
//! selected, without reconciling (the list pane does that).

use std::io;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyEventKind};
use tx_client::show::Show;
use tx_client::tmux::Ui;
use tx_core::{LlmEngineState, TxCore};

use std::collections::BTreeMap;

use crate::artifacts::{ARTIFACTS_PLUGIN, ArtifactIndex};
use crate::focus::{self, Focus};
use crate::service::{self, DEFAULT_SNOOZE_MINUTES, agent_of};
use crate::store::{Status, Store};
use crate::ui::{self, Action, App, Pane};

/// How often the store is read again while idle.
pub const TICK: Duration = Duration::from_secs(2);
/// How often a detail pane reads the store and the list pane's focus.
pub const DETAIL_TICK: Duration = Duration::from_millis(100);
/// How much of an artifact the detail previews.
const PREVIEW_LINES: usize = 12;
/// Session option on the resident's session: `<show> <agent>`, `artifacts <agent>` or `artifact <id>`.
pub const GOTO_OPTION: &str = "@tx_inbox_goto";
pub const GOTO_ARTIFACT: &str = "artifact";
pub const GOTO_ARTIFACTS: &str = "artifacts";

/// Shared handles for the running viewer loop.
struct Context<'a> {
    core: &'a TxCore,
    ui: &'a Ui,
    store: &'a Store,
    resident: Option<&'a str>,
}

pub fn run(core: &TxCore, resident: Option<&str>, pane: Pane) -> io::Result<()> {
    let ui = Ui::from_core(core);
    let store = service::store(core);
    let now = tx_core::events::now();
    let mut app = match pane {
        Pane::Detail => {
            let mut app = App::new(&store.read()?, now, pane);
            follow_focus(&mut app, &store, now)?;
            app
        }
        Pane::Both | Pane::List => App::new(&service::reconcile(core, &store, now)?, now, pane),
    };
    let mut enricher = Enricher::default();
    enricher.enrich(&mut app, core);
    let mut terminal = ratatui::try_init()?;
    let context = Context {
        core,
        ui: &ui,
        store: &store,
        resident,
    };
    let result = event_loop(&mut terminal, &mut app, &context, &mut enricher);
    ratatui::restore();
    result
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    context: &Context<'_>,
    enricher: &mut Enricher,
) -> io::Result<()> {
    let tick = match app.pane {
        Pane::Detail => DETAIL_TICK,
        Pane::Both | Pane::List => TICK,
    };
    let mut next_tick = Instant::now() + tick;
    let mut pending: Option<Event> = None;
    // The focus last written by a list pane; `None` until the first write.
    let mut published: Option<Option<String>> = None;
    loop {
        if app.pane == Pane::List {
            publish_focus(app, context.store, &mut published)?;
        }
        if let Some(artifact) = app.artifact_to_preview() {
            let preview = artifact_preview(context.core, &artifact);
            app.artifact_previews.insert(artifact, preview);
        }
        terminal.draw(|frame| ui::render(app, frame))?;
        let event = match pending.take() {
            Some(event) => Some(event),
            None => {
                let wait = next_tick.saturating_duration_since(Instant::now());
                if event::poll(wait)? {
                    Some(event::read()?)
                } else {
                    None
                }
            }
        };
        if let Some(Event::Key(key)) = event
            && key.kind == KeyEventKind::Press
        {
            app.handle_key(key);
        }
        if let Some(action) = app.action.take() {
            perform(app, action, context)?;
            next_tick = Instant::now();
        }
        if app.quit {
            let Some(session) = context.resident else {
                return Ok(());
            };
            context
                .ui
                .detach_latest_client(session)
                .map_err(io::Error::other)?;
            app.quit = false;
            pending = wait_while_detached(context.ui, session)?;
            next_tick = Instant::now();
        }
        if Instant::now() >= next_tick {
            let now = tx_core::events::now();
            // A store or focus hiccup keeps the last frame; the next tick retries.
            match app.pane {
                Pane::Detail => {
                    let _ = follow_focus(app, context.store, now);
                }
                Pane::Both | Pane::List => {
                    if let Ok(inbox) = service::reconcile(context.core, context.store, now) {
                        app.refresh(&inbox, now);
                    }
                }
            }
            if enricher.is_due(app) {
                enricher.enrich(app, context.core);
            }
            next_tick = Instant::now() + tick;
        }
    }
}

/// Fills what the view shows beside the store: the senders' live tags and the artifacts each item
/// points at. At most every [`TICK`] (a detail pane reads the store every [`DETAIL_TICK`]), or
/// when other items are shown; artifact titles are read once.
#[derive(Default)]
struct Enricher {
    titles: BTreeMap<String, Option<String>>,
    last: Option<(Instant, Vec<String>)>,
}

impl Enricher {
    fn shown(app: &App) -> Vec<String> {
        app.open_items.iter().map(|item| item.id.clone()).collect()
    }

    fn is_due(&self, app: &App) -> bool {
        match &self.last {
            Some((at, shown)) => at.elapsed() >= TICK || *shown != Self::shown(app),
            None => true,
        }
    }

    fn enrich(&mut self, app: &mut App, core: &TxCore) {
        let index = ArtifactIndex::load(&core.config().plugin_data_dir(ARTIFACTS_PLUGIN));
        app.artifacts = app
            .open_items
            .iter()
            .map(|item| (item.id.clone(), index.refs(item, &mut self.titles)))
            .collect();
        app.agent_tags = app
            .open_items
            .iter()
            .filter_map(|item| {
                let agent = agent_of(core, item.agent_id.as_deref()?)?;
                Some((item.agent.clone(), agent.tags))
            })
            .collect();
        self.last = Some((Instant::now(), Self::shown(app)));
    }
}

/// A detail pane: the store as last written, and the item the list pane selected.
fn follow_focus(app: &mut App, store: &Store, now: f64) -> io::Result<()> {
    let inbox = store.read()?;
    let focused = focus::read(store.directory())?.and_then(|focus| focus.item_id);
    app.refresh(&inbox, now);
    app.follow(focused.as_deref());
    Ok(())
}

/// A list pane: writes the selection when it changed since the last write.
fn publish_focus(
    app: &App,
    store: &Store,
    published: &mut Option<Option<String>>,
) -> io::Result<()> {
    let selected = app.selected_item().map(|item| item.id.clone());
    if published.as_ref() == Some(&selected) {
        return Ok(());
    }
    focus::write(
        store.directory(),
        &Focus {
            item_id: selected.clone(),
            updated_at: tx_core::events::now(),
        },
    )?;
    *published = Some(selected);
    Ok(())
}

/// The first lines of an artifact's current revision (`tx artifact path <id>`), for the detail.
fn artifact_preview(core: &TxCore, artifact: &str) -> String {
    let unavailable = || "(preview unavailable)".to_owned();
    let Ok(output) = Command::new(tx_core::sdk::tx_bin())
        .args(core.config().cli_arguments())
        .args(["artifact", "path", artifact])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return unavailable();
    };
    if !output.status.success() {
        return unavailable();
    }
    let directory = std::path::PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let current = std::fs::read_dir(&directory).ok().and_then(|entries| {
        entries.flatten().map(|entry| entry.path()).find(|path| {
            path.is_file()
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("current."))
        })
    });
    match current.and_then(|path| std::fs::read_to_string(path).ok()) {
        Some(text) => preview_of(&text),
        None => unavailable(),
    }
}

/// The first [`PREVIEW_LINES`] lines, control characters dropped, `…` when there is more.
pub fn preview_of(text: &str) -> String {
    let mut lines: Vec<String> = text
        .lines()
        .take(PREVIEW_LINES)
        .map(|line| {
            line.chars()
                .filter(|character| !character.is_control())
                .collect()
        })
        .collect();
    if text.lines().count() > PREVIEW_LINES {
        lines.push("…".to_owned());
    }
    lines.join("\n")
}

/// Parks a detached resident with no redraws until attached again; the key that woke it.
fn wait_while_detached(ui: &Ui, session: &str) -> io::Result<Option<Event>> {
    const CHECK_INTERVAL: Duration = Duration::from_millis(1_500);
    while !ui.session_attached(session) {
        if event::poll(CHECK_INTERVAL)? {
            match event::read()? {
                Event::FocusGained | Event::Resize(..) => return Ok(None),
                event @ Event::Key(_) => return Ok(Some(event)),
                _ => {}
            }
        }
    }
    Ok(None)
}

fn perform(app: &mut App, action: Action, context: &Context<'_>) -> io::Result<()> {
    let now = tx_core::events::now();
    let outcome = match action {
        Action::Seen(id) => {
            service::set_status(context.core, context.store, &id, Status::Seen, None, now).map(drop)
        }
        Action::Dismiss(id) => service::set_status(
            context.core,
            context.store,
            &id,
            Status::Dismissed,
            None,
            now,
        )
        .map(drop),
        Action::Snooze(id) => service::snooze(
            context.core,
            context.store,
            &id,
            DEFAULT_SNOOZE_MINUTES,
            now,
        )
        .map(drop),
        Action::Reply { id, text } => service::reply(context.core, context.store, &id, &text, now)
            .map(|item| app.notice = Some(format!("→ {}: {}", item.agent, item.status.as_str()))),
        Action::ShowAgent { id, show } => show_agent(app, &id, show, context, now),
        Action::Artifacts(id) => open_agent_artifacts(app, &id, context),
        Action::OpenArtifact(artifact) => open_artifact(&artifact, context),
    };
    if let Err(reason) = outcome {
        app.notice = Some(reason);
    }
    Ok(())
}

fn hand_over(ui: &Ui, session: &str, pick: &str) -> Result<(), String> {
    ui.set_session_option(session, GOTO_OPTION, pick)
        .map_err(|error| error.to_string())?;
    ui.detach_latest_client(session)
        .map_err(|error| error.to_string())
}

/// Shows the item's agent (`Show::Focus`, `Show::AttachTo`, `Show::Popup`) and marks it seen.
fn show_agent(
    app: &App,
    id: &str,
    show: Show,
    context: &Context<'_>,
    now: f64,
) -> Result<(), String> {
    let item = app
        .items
        .iter()
        .find(|item| item.id == id)
        .ok_or_else(|| "item gone".to_owned())?;
    let agent = item
        .agent_id
        .as_deref()
        .and_then(|agent_id| agent_of(context.core, agent_id))
        .or_else(|| agent_of(context.core, &item.agent))
        .filter(|agent| agent.state != LlmEngineState::Ended)
        .ok_or_else(|| format!("{}: not a running agent", item.agent))?;
    service::set_status(context.core, context.store, id, Status::Seen, None, now)?;
    match context.resident {
        Some(session) => hand_over(
            context.ui,
            session,
            &format!("{} {}", show.name(), agent.name),
        ),
        None => {
            let client = context
                .ui
                .display_message("#{client_name}", None)
                .ok_or_else(|| "not inside tmux".to_owned())?;
            let pane = context.ui.current_pane_id();
            context
                .ui
                .show_session(&client, show, &agent.name, pane.as_deref())
        }
    }
}

/// `tx ui artifacts <agent> --client <client> [--pane <pane>]`, as argv words.
pub fn agent_artifacts_argv(
    core: &TxCore,
    agent: &str,
    client: &str,
    pane: Option<&str>,
) -> Vec<String> {
    let mut words = vec![tx_core::sdk::tx_bin().to_string_lossy().into_owned()];
    words.extend(core.config().cli_arguments().iter().cloned());
    words.extend([
        "ui".to_owned(),
        "artifacts".to_owned(),
        agent.to_owned(),
        "--client".to_owned(),
        client.to_owned(),
    ]);
    if let Some(pane) = pane {
        words.extend(["--pane".to_owned(), pane.to_owned()]);
    }
    words
}

/// Opens the artifacts menu for `agent` on `client` via `tx ui artifacts`.
pub fn open_agent_artifacts_now(
    core: &TxCore,
    agent: &str,
    client: &str,
    pane: Option<&str>,
) -> Result<(), String> {
    let words = agent_artifacts_argv(core, agent, client, pane);
    let output = Command::new(&words[0])
        .args(&words[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr)
            .lines()
            .rfind(|line| !line.trim().is_empty())
            .unwrap_or("failed")
            .to_owned())
    }
}

/// Opens the item's agent's artifacts menu (`A`), falling back to the item's first attached or
/// mentioned artifact when the item is not backed by a tx agent.
fn open_agent_artifacts(app: &App, id: &str, context: &Context<'_>) -> Result<(), String> {
    let item = app
        .items
        .iter()
        .find(|item| item.id == id)
        .ok_or_else(|| "item gone".to_owned())?;
    let agent = item
        .agent_id
        .as_deref()
        .and_then(|agent_id| agent_of(context.core, agent_id))
        .or_else(|| agent_of(context.core, &item.agent));
    let Some(agent) = agent else {
        if let Some(artifact) = app.first_artifact(item) {
            return open_artifact(&artifact, context);
        }
        return Err(format!("{}: not a tx agent", item.agent));
    };
    match context.resident {
        Some(session) => hand_over(
            context.ui,
            session,
            &format!("{GOTO_ARTIFACTS} {}", agent.id),
        ),
        None => {
            let client = context
                .ui
                .display_message("#{client_name}", None)
                .ok_or_else(|| "not inside tmux".to_owned())?;
            let pane = context.ui.current_pane_id();
            open_agent_artifacts_now(context.core, agent.id.as_str(), &client, pane.as_deref())
        }
    }
}

/// `tx artifact open <id>`, the command the artifacts plugin owns.
pub fn artifact_command(core: &TxCore, artifact: &str) -> Command {
    let mut command = Command::new(tx_core::sdk::tx_bin());
    command
        .args(core.config().cli_arguments())
        .args(["artifact", "open", artifact])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

pub fn open_artifact_now(core: &TxCore, artifact: &str) -> Result<(), String> {
    let output = artifact_command(core, artifact)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn open_artifact(artifact: &str, context: &Context<'_>) -> Result<(), String> {
    match context.resident {
        Some(session) => hand_over(context.ui, session, &format!("{GOTO_ARTIFACT} {artifact}")),
        None => open_artifact_now(context.core, artifact),
    }
}
