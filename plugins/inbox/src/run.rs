//! The terminal and the event loop of the message viewer: keys multiplexed with a refresh tick
//! (the store, reconciled with the agents). Run in a pane (`tx inbox ui`, a layout's
//! `command: tx inbox ui`), `g` and `o` act on this terminal and `q` quits. As the resident
//! behind the popup (`_inbox-resident`), the viewer cannot reach the outer client: it leaves
//! `<what> <target>` in [`GOTO_OPTION`] on its own session and detaches, and `_inbox-attach`,
//! running on the outer client, does it; `q` detaches and the process waits to be attached again.

use std::io;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyEventKind};
use tx_client::show::Show;
use tx_client::tmux::Ui;
use tx_core::{LlmEngineState, TxCore};

use crate::service::{self, DEFAULT_SNOOZE_MINUTES, agent_of};
use crate::store::{Status, Store};
use crate::ui::{self, Action, App};

/// How often the store is read again while idle.
pub const TICK: Duration = Duration::from_secs(2);
/// Session option on the resident's session: `focus <agent>` or `artifact <id>`.
pub const GOTO_OPTION: &str = "@tx_inbox_goto";
pub const GOTO_ARTIFACT: &str = "artifact";

pub fn run(core: &TxCore, resident: Option<&str>) -> io::Result<()> {
    let ui = Ui::from_core(core);
    let store = service::store(core);
    let now = tx_core::events::now();
    let mut app = App::new(&service::reconcile(core, &store, now)?, now);
    let mut terminal = ratatui::try_init()?;
    let result = event_loop(&mut terminal, &mut app, core, &ui, &store, resident);
    ratatui::restore();
    result
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    core: &TxCore,
    ui: &Ui,
    store: &Store,
    resident: Option<&str>,
) -> io::Result<()> {
    let mut next_tick = Instant::now() + TICK;
    let mut pending: Option<Event> = None;
    loop {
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
            perform(app, action, core, ui, store, resident)?;
            next_tick = Instant::now();
        }
        if app.quit {
            let Some(session) = resident else {
                return Ok(());
            };
            ui.detach_latest_client(session).map_err(io::Error::other)?;
            app.quit = false;
            pending = wait_while_detached(ui, session)?;
            next_tick = Instant::now();
        }
        if Instant::now() >= next_tick {
            let now = tx_core::events::now();
            // A store hiccup keeps the last frame; the next tick retries.
            if let Ok(inbox) = service::reconcile(core, store, now) {
                app.refresh(&inbox, now);
            }
            next_tick = Instant::now() + TICK;
        }
    }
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

fn perform(
    app: &mut App,
    action: Action,
    core: &TxCore,
    ui: &Ui,
    store: &Store,
    resident: Option<&str>,
) -> io::Result<()> {
    let now = tx_core::events::now();
    let outcome = match action {
        Action::Seen(id) => {
            service::set_status(core, store, &id, Status::Seen, None, now).map(drop)
        }
        Action::Dismiss(id) => {
            service::set_status(core, store, &id, Status::Dismissed, None, now).map(drop)
        }
        Action::Snooze(id) => {
            service::snooze(core, store, &id, DEFAULT_SNOOZE_MINUTES, now).map(drop)
        }
        Action::Reply { id, text } => service::reply(core, store, &id, &text, now)
            .map(|item| app.notice = Some(format!("→ {}: {}", item.agent, item.status.as_str()))),
        Action::Goto(id) => goto(app, &id, core, ui, store, resident, now),
        Action::OpenArtifact(id) => open_artifact(app, &id, core, ui, resident),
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

/// Shows the item's agent: the pane already showing it, else from this pane. Marks it seen.
fn goto(
    app: &App,
    id: &str,
    core: &TxCore,
    ui: &Ui,
    store: &Store,
    resident: Option<&str>,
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
        .and_then(|agent_id| agent_of(core, agent_id))
        .filter(|agent| agent.state != LlmEngineState::Ended)
        .ok_or_else(|| format!("{}: not a running agent", item.agent))?;
    service::set_status(core, store, id, Status::Seen, None, now)?;
    match resident {
        Some(session) => hand_over(
            ui,
            session,
            &format!("{} {}", Show::Focus.name(), agent.name),
        ),
        None => {
            let client = ui
                .display_message("#{client_name}", None)
                .ok_or_else(|| "not inside tmux".to_owned())?;
            let pane = ui.current_pane_id();
            ui.show_session(&client, Show::Focus, &agent.name, pane.as_deref())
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

fn open_artifact(
    app: &App,
    id: &str,
    core: &TxCore,
    ui: &Ui,
    resident: Option<&str>,
) -> Result<(), String> {
    let artifact = app
        .items
        .iter()
        .find(|item| item.id == id)
        .and_then(|item| item.artifact.clone())
        .ok_or_else(|| "no artifact on this item".to_owned())?;
    match resident {
        Some(session) => hand_over(ui, session, &format!("{GOTO_ARTIFACT} {artifact}")),
        None => open_artifact_now(core, &artifact),
    }
}
