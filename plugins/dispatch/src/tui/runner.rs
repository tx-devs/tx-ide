//! Terminal setup and event loop for the dispatch TUI.
//!
//! Runs `tx dispatch watch --json` on a background thread, captures the mouse for wheel scrolling, executes every mutation asynchronously via `tx` CLI subprocesses so the input bar
//! never blocks, and parks cleanly with zero active watchers while a resident popup is detached.

use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind, MouseEventKind,
};
use ratatui::crossterm::execute;
use tx_client::tmux::Ui;
use tx_core::TxCore;

use super::app::{App, UiCommand, WHEEL};
use super::client::{self, BackendMessage, TxInvocation, WatchHandle};
use super::{PANE_OPTION, ui};

const EVENT_POLL: Duration = Duration::from_millis(50);
const REFRESH_TICK: Duration = Duration::from_secs(3);
const DETACHED_POLL: Duration = Duration::from_millis(1_500);

/// Detaches the most recent client attached to the resident session; other clients stay attached.
pub fn detach_session(tmux: &Ui, session: &str) -> io::Result<()> {
    tmux.detach_latest_client(session).map_err(io::Error::other)
}

/// Runs the dispatch TUI. When `resident` is `Some(session)`, `Esc` on empty input and `Ctrl+C`
/// detach the client instead of exiting the process.
pub fn run(core: &TxCore, resident: Option<&str>) -> io::Result<()> {
    let tmux = Ui::from_core(core);
    let invocation = TxInvocation::from_core(core);
    let mut app = App::new(tx_core::events::now());
    let (sender, receiver) = mpsc::channel::<BackendMessage>();

    let mut watcher = client::spawn_dispatch_watch(&invocation, sender.clone());
    spawn_refresh(&invocation, &sender);

    let mut terminal = ratatui::try_init()?;
    execute!(io::stdout(), EnableMouseCapture)?;
    let result = event_loop(
        &mut terminal,
        &mut app,
        &invocation,
        &sender,
        &receiver,
        &tmux,
        resident,
        &mut watcher,
    );
    stop_watcher(&mut watcher);
    let _ = execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

fn stop_watcher(watcher: &mut Option<WatchHandle>) {
    if let Some(handle) = watcher.take() {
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
        if let Ok(events) = client::fetch_session_events(&invocation) {
            let _ = sender.send(BackendMessage::SessionEventsSnapshot(events));
        }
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

#[allow(clippy::too_many_arguments)]
fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    invocation: &TxInvocation,
    sender: &Sender<BackendMessage>,
    receiver: &Receiver<BackendMessage>,
    tmux: &Ui,
    resident: Option<&str>,
    watcher: &mut Option<WatchHandle>,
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
            execute_command(command, invocation, sender, tmux, resident);
        }

        if Instant::now() >= next_refresh {
            spawn_refresh(invocation, sender);
            next_refresh = Instant::now() + REFRESH_TICK;
        }

        if app.quit
            && let Some(session) = resident
        {
            stop_watcher(watcher);
            detach_session(tmux, session)?;
            app.quit = false;
            pending_event = wait_while_detached(tmux, session)?;
            *watcher = client::spawn_dispatch_watch(invocation, sender.clone());
            spawn_refresh(invocation, sender);
            next_refresh = Instant::now() + REFRESH_TICK;
        }
    }
    Ok(())
}

fn handle_terminal_event(app: &mut App, event: Event) {
    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => app.handle_key(key),
        Event::Mouse(mouse) => match mouse.kind {
            MouseEventKind::ScrollUp => app.scroll(i32::from(WHEEL)),
            MouseEventKind::ScrollDown => app.scroll(-i32::from(WHEEL)),
            _ => {}
        },
        _ => {}
    }
}

fn execute_command(
    command: UiCommand,
    invocation: &TxInvocation,
    sender: &Sender<BackendMessage>,
    tmux: &Ui,
    resident: Option<&str>,
) {
    match command {
        UiCommand::SubmitLine(text) => {
            let pane = match resident {
                Some(session) => tmux.session_option(session, PANE_OPTION),
                None => tmux.current_pane_id(),
            };
            let invocation = invocation.clone();
            let sender = sender.clone();
            thread::spawn(move || {
                let result = client::submit_dispatch(&invocation, &text, pane.as_deref());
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
        UiCommand::CloseThread(id) => {
            spawn_action(invocation, sender, format!("cancel #{id}"), move |inv| {
                client::close_thread(inv, id)
            });
        }
        UiCommand::MergeFork(id) => {
            spawn_action(invocation, sender, format!("merge #{id}"), move |inv| {
                client::merge_fork(inv, id)
            });
        }
    }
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
