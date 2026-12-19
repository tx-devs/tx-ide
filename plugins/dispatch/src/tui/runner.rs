//! Terminal setup and event loop for the dispatch TUI.
//!
//! Runs `tx dispatch watch --json` (and `tx inbox watch --json` when active) on background
//! threads, executes every mutation asynchronously via `tx` CLI subprocesses so the input bar
//! never blocks, and parks cleanly with zero active watchers while a resident popup is detached.

use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyEventKind};
use tx_client::show::Show;
use tx_client::tmux::Ui;
use tx_core::TxCore;

use super::app::{App, UiCommand};
use super::client::{self, BackendMessage, InboxAvailability, TxInvocation, WatchHandle};
use super::{GOTO_OPTION, PANE_OPTION, ui};

const EVENT_POLL: Duration = Duration::from_millis(50);
const REFRESH_TICK: Duration = Duration::from_secs(3);
const DETACHED_POLL: Duration = Duration::from_millis(1_500);

/// Detaches the most recent client attached to the resident session; other clients stay attached.
pub fn detach_session(tmux: &Ui, session: &str) -> io::Result<()> {
    tmux.detach_latest_client(session).map_err(io::Error::other)
}

/// Runs the dispatch TUI. When `resident` is `Some(session)`, `q` / `Esc` / `Ctrl+C` and `g`
/// detach the client instead of exiting the process.
pub fn run(core: &TxCore, resident: Option<&str>) -> io::Result<()> {
    let tmux = Ui::from_core(core);
    let invocation = TxInvocation::from_core(core);
    let initial_availability = if invocation.has_inbox {
        InboxAvailability::Available
    } else {
        InboxAvailability::Unavailable
    };
    let mut app = App::new(initial_availability, tx_core::events::now());
    let (sender, receiver) = mpsc::channel::<BackendMessage>();

    let mut watchers = start_watchers(&invocation, &sender);
    spawn_refresh(&invocation, &sender);

    let mut terminal = ratatui::try_init()?;
    let result = event_loop(
        &mut terminal,
        &mut app,
        &invocation,
        &sender,
        &receiver,
        core,
        &tmux,
        resident,
        &mut watchers,
    );
    stop_watchers(&mut watchers);
    ratatui::restore();
    result
}

struct Watchers {
    dispatch: Option<WatchHandle>,
    inbox: Option<WatchHandle>,
}

fn start_watchers(invocation: &TxInvocation, sender: &Sender<BackendMessage>) -> Watchers {
    Watchers {
        dispatch: client::spawn_dispatch_watch(invocation, sender.clone()),
        inbox: client::spawn_inbox_watch(invocation, sender.clone()),
    }
}

fn stop_watchers(watchers: &mut Watchers) {
    if let Some(handle) = watchers.dispatch.take() {
        handle.stop();
    }
    if let Some(handle) = watchers.inbox.take() {
        handle.stop();
    }
}

fn spawn_refresh(invocation: &TxInvocation, sender: &Sender<BackendMessage>) {
    let invocation = invocation.clone();
    let sender = sender.clone();
    thread::spawn(move || {
        if let Ok(threads) = client::fetch_threads(&invocation) {
            let _ = sender.send(BackendMessage::ThreadsSnapshot(threads));
        }
        let (availability, items) = client::fetch_inbox(&invocation);
        let _ = sender.send(BackendMessage::InboxSnapshot {
            availability,
            items,
        });
    });
}

fn spawn_explanation_fetch(
    invocation: &TxInvocation,
    sender: &Sender<BackendMessage>,
    id: crate::types::DispatchId,
) {
    let invocation = invocation.clone();
    let sender = sender.clone();
    thread::spawn(move || {
        if let Ok(entries) = client::fetch_explanation(&invocation, id) {
            let _ = sender.send(BackendMessage::Explanation { id, entries });
        }
    });
}

fn spawn_artifact_fetch(
    invocation: &TxInvocation,
    sender: &Sender<BackendMessage>,
    artifact_id: String,
) {
    let invocation = invocation.clone();
    let sender = sender.clone();
    thread::spawn(move || {
        let preview = client::fetch_artifact_preview(&invocation, &artifact_id)
            .unwrap_or_else(|| "(preview unavailable)".to_owned());
        let _ = sender.send(BackendMessage::ArtifactPreview {
            artifact_id,
            preview,
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    invocation: &TxInvocation,
    sender: &Sender<BackendMessage>,
    receiver: &Receiver<BackendMessage>,
    core: &TxCore,
    tmux: &Ui,
    resident: Option<&str>,
    watchers: &mut Watchers,
) -> io::Result<()> {
    let mut next_refresh = Instant::now() + REFRESH_TICK;
    let mut pending_event: Option<Event> = None;

    while !app.quit {
        while let Ok(message) = receiver.try_recv() {
            app.apply_backend_message(message);
        }
        if let Some(id) = app.next_explanation_to_fetch() {
            spawn_explanation_fetch(invocation, sender, id);
        }
        if let Some(artifact_id) = app.next_artifact_to_fetch() {
            spawn_artifact_fetch(invocation, sender, artifact_id);
        }
        app.now = tx_core::events::now();
        terminal.draw(|frame| ui::render(app, frame))?;

        let first_event = match pending_event.take() {
            Some(event) => Some(event),
            None => {
                if event::poll(EVENT_POLL)? {
                    Some(event::read()?)
                } else {
                    None
                }
            }
        };
        if let Some(event) = first_event {
            handle_terminal_event(app, event);
            while event::poll(Duration::ZERO)? {
                handle_terminal_event(app, event::read()?);
            }
        }

        for command in app.drain_commands() {
            execute_command(app, command, invocation, sender, core, tmux, resident)?;
        }

        if Instant::now() >= next_refresh {
            spawn_refresh(invocation, sender);
            next_refresh = Instant::now() + REFRESH_TICK;
        }

        if app.quit
            && let Some(session) = resident
        {
            stop_watchers(watchers);
            detach_session(tmux, session)?;
            app.quit = false;
            pending_event = wait_while_detached(tmux, session)?;
            *watchers = start_watchers(invocation, sender);
            spawn_refresh(invocation, sender);
            next_refresh = Instant::now() + REFRESH_TICK;
        }
    }
    Ok(())
}

fn handle_terminal_event(app: &mut App, event: Event) {
    if let Event::Key(key) = event
        && key.kind != KeyEventKind::Release
    {
        app.handle_key(key);
    }
}

fn execute_command(
    app: &mut App,
    command: UiCommand,
    invocation: &TxInvocation,
    sender: &Sender<BackendMessage>,
    core: &TxCore,
    tmux: &Ui,
    resident: Option<&str>,
) -> io::Result<()> {
    match command {
        UiCommand::GotoAgent(agent) => {
            jump_to_agent(app, &agent, core, tmux, resident)?;
        }
        UiCommand::SubmitLine { text, inbox_item } => {
            let pane = match resident {
                Some(session) => tmux.session_option(session, PANE_OPTION),
                None => tmux.current_pane_id(),
            };
            let invocation = invocation.clone();
            let sender = sender.clone();
            thread::spawn(move || {
                let result = client::submit_dispatch(
                    &invocation,
                    &text,
                    inbox_item.as_deref(),
                    pane.as_deref(),
                );
                let _ = sender.send(BackendMessage::Submitted { result });
            });
        }
        UiCommand::ConfirmThread(id) => {
            spawn_action(invocation, sender, format!("confirm #{id}"), move |inv| {
                client::confirm_thread(inv, id)
            });
        }
        UiCommand::RedirectThread { id, agent } => {
            let label = format!("redirect #{id} → {agent}");
            spawn_action(invocation, sender, label, move |inv| {
                client::redirect_thread(inv, id, &agent)
            });
        }
        UiCommand::MergeFork(id) => {
            spawn_action(invocation, sender, format!("merge #{id}"), move |inv| {
                client::merge_fork(inv, id)
            });
        }
        UiCommand::DismissInbox(item_id) => {
            spawn_action(invocation, sender, "dismiss".to_owned(), move |inv| {
                client::dismiss_inbox(inv, &item_id)
            });
        }
        UiCommand::SnoozeInbox(item_id) => {
            spawn_action(invocation, sender, "snooze".to_owned(), move |inv| {
                client::snooze_inbox(inv, &item_id)
            });
        }
        UiCommand::MarkInboxSeen(item_id) => {
            spawn_action(invocation, sender, "seen".to_owned(), move |inv| {
                client::mark_inbox_seen(inv, &item_id)
            });
        }
    }
    Ok(())
}

fn spawn_action(
    invocation: &TxInvocation,
    sender: &Sender<BackendMessage>,
    description: String,
    action: impl FnOnce(&TxInvocation) -> Result<String, String> + Send + 'static,
) {
    let invocation = invocation.clone();
    let sender = sender.clone();
    thread::spawn(move || {
        let result = action(&invocation);
        let _ = sender.send(BackendMessage::ActionOutcome {
            description,
            result,
        });
    });
}

/// Jumps to `agent`: in resident mode, writes `GOTO_OPTION` and detaches so `_dispatch-attach`
/// switches the outer client; in standalone mode, calls `show_session` directly.
fn jump_to_agent(
    app: &mut App,
    agent: &str,
    core: &TxCore,
    tmux: &Ui,
    resident: Option<&str>,
) -> io::Result<()> {
    let outcome = match resident {
        Some(session) => tmux
            .set_session_option(
                session,
                GOTO_OPTION,
                &format!("{} {agent}", Show::Focus.name()),
            )
            .map_err(|error| error.to_string())
            .and_then(|()| detach_session(tmux, session).map_err(|error| error.to_string())),
        None => show_here(core, tmux, Show::Focus, agent),
    };
    if let Err(reason) = outcome {
        app.notice = Some(format!("{agent}: {reason}"));
    }
    Ok(())
}

fn show_here(core: &TxCore, tmux: &Ui, show: Show, name: &str) -> Result<(), String> {
    let session = if tx_client::remote::split_target(name).is_some() {
        tx_client::remote::ensure_proxy(core, tmux, name)?
    } else {
        name.to_owned()
    };
    let client = tmux
        .display_message("#{client_name}", None)
        .ok_or_else(|| "not inside tmux".to_owned())?;
    let pane = tmux.current_pane_id();
    tmux.show_session(&client, show, &session, pane.as_deref())
}

/// Parks a detached resident TUI with zero redraws or watchers until re-attached.
/// Returns the waking input event so the first key pressed on re-attach is never dropped.
fn wait_while_detached(tmux: &Ui, session: &str) -> io::Result<Option<Event>> {
    while !tmux.session_attached(session) {
        if event::poll(DETACHED_POLL)? {
            match event::read()? {
                Event::FocusGained | Event::Resize(..) => return Ok(None),
                event @ (Event::Key(_) | Event::Mouse(_)) => return Ok(Some(event)),
                _ => {}
            }
        }
    }
    Ok(None)
}
