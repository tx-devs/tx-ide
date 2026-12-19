//! The persistent `tx`-session front-door TUI (`tx dispatch ui`, `_dispatch-resident`,
//! `_dispatch-open`, `_dispatch-attach`).
//!
//! Strict UI isolation (P5): reads only [`crate::types`] via `tx dispatch ls|explain|watch --json`
//! and acts only through CLI verbs; the inbox is its own resident session (`tx-inbox`). Runs as a
//! resident `tx` view (`tx-dispatch`, `ViewKind::Dispatch`) with the status line on, switchable
//! via `prefix+s`, embeddable in layouts via `command: tx dispatch ui`, and reachable in a popup
//! via `keys.open` (`@tx-key-dispatch-open`).

pub mod app;
pub mod client;
pub mod runner;
pub mod ui;

use std::fs::OpenOptions;
use std::process::Stdio;

use tx_client::show::Show;
use tx_client::theme::popup_title;
use tx_client::tmux::{Ui, shell_quote};
use tx_client::views::{self, ViewKind, ViewRequest};
use tx_core::{TxCore, VerbIo};

use crate::{Error, PLUGIN_ID, Result};

/// The tmux session (a view, not a record) hosting the resident front-door TUI.
pub const POPUP_SESSION: &str = "tx-dispatch";
pub const RESIDENT_VERB: &str = "_dispatch-resident";
const ATTACH_VERB: &str = "_dispatch-attach";
pub const BUILD_OPTION: &str = "@tx_dispatch_build";
pub const GOTO_OPTION: &str = "@tx_dispatch_goto";
pub const CLIENT_OPTION: &str = "@tx_dispatch_client";
pub const PANE_OPTION: &str = "@tx_dispatch_pane";
const POPUP_LOCK: &str = "popup.lock";
const POPUP_COLUMNS: &str = "124";
const POPUP_ROWS: &str = "34";
/// The popup's inside, less its border and the status line: the window is sized to this on attach.
const POPUP_INSIDE_COLUMNS: &str = "122";
const POPUP_INSIDE_ROWS: &str = "31";

fn failed(error: impl std::fmt::Display) -> Error {
    Error::failed(error.to_string())
}

/// `<tx> <cli_arguments> <arguments>`, as argv.
fn tx_argv(core: &TxCore, arguments: &[&str]) -> Vec<String> {
    let mut words = vec![tx_core::sdk::tx_bin().to_string_lossy().into_owned()];
    words.extend(core.config().cli_arguments().iter().cloned());
    words.extend(arguments.iter().map(|word| (*word).to_owned()));
    words
}

/// `<tx> <cli_arguments> <arguments>`, as one shell-quoted command string.
fn tx_command(core: &TxCore, arguments: &[&str]) -> String {
    tx_argv(core, arguments)
        .iter()
        .map(|word| shell_quote(word))
        .collect::<Vec<_>>()
        .join(" ")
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

/// Starts the resident view unless it is already running with the current binary, and resizes its
/// window to the popup's interior on every attach. Callers hold `popup.lock`.
pub fn ensure_resident(core: &TxCore, ui: &Ui) -> Result<()> {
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
                kind: ViewKind::Dispatch,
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

/// `tx dispatch ui` (`resident: false`) and `_dispatch-resident` (`resident: true`).
pub fn run(core: &TxCore, _io: &mut VerbIo<'_>, resident: bool) -> Result<i32> {
    let session = resident.then_some(POPUP_SESSION);
    runner::run(core, session).map_err(failed)?;
    Ok(0)
}

/// `_dispatch-open <pane> <client>`: opens the resident TUI inside a tmux popup.
pub fn open(core: &TxCore, _io: &mut VerbIo<'_>, pane: &str, client: &str) -> Result<i32> {
    let command = tx_command(core, &[ATTACH_VERB, pane, client]);
    let title = popup_title("dispatch");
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
            &title,
            &command,
        ])
        .map_err(failed)?;
    Ok(0)
}

/// `_dispatch-attach [<pane> <client>]`: starts or attaches the resident TUI, then executes any
/// `GOTO_OPTION` jump left behind when the resident detached.
pub fn attach(
    core: &TxCore,
    _io: &mut VerbIo<'_>,
    pane: Option<&str>,
    client: Option<&str>,
) -> Result<i32> {
    let ui = Ui::from_core(core);
    let directory = core.config().plugin_data_dir(PLUGIN_ID);
    std::fs::create_dir_all(&directory)
        .map_err(|error| failed(format!("{}: {error}", directory.display())))?;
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

    let attached_client = client
        .map(str::to_owned)
        .or_else(|| ui.display_message("#{client_name}", None));
    let target_session = format!("={POPUP_SESSION}:");
    match attached_client.as_deref() {
        Some(attached_client) => {
            let _ = ui.set_session_option(POPUP_SESSION, CLIENT_OPTION, attached_client);
        }
        None => {
            ui.quiet(&["set-option", "-u", "-t", &target_session, CLIENT_OPTION]);
        }
    }
    match pane {
        Some(pane) => {
            let _ = ui.set_session_option(POPUP_SESSION, PANE_OPTION, pane);
        }
        None => {
            ui.quiet(&["set-option", "-u", "-t", &target_session, PANE_OPTION]);
        }
    }

    let status = ui
        .command(&["attach-session", "-t", &format!("={POPUP_SESSION}")])
        .stdin(Stdio::inherit())
        .env_remove("TMUX")
        .status()
        .map_err(failed)?;

    if let Some(pick) = ui.session_option(POPUP_SESSION, GOTO_OPTION) {
        ui.quiet(&["set-option", "-u", "-t", &target_session, GOTO_OPTION]);
        let (show, name) = pick
            .split_once(' ')
            .ok_or_else(|| failed(format!("{GOTO_OPTION}: {pick:?}")))?;
        let client = attached_client.ok_or_else(|| failed("not inside tmux"))?;
        let show = Show::parse(show).ok_or_else(|| failed(format!("{GOTO_OPTION}: {pick:?}")))?;
        let target = if tx_client::remote::split_target(name).is_some() {
            match tx_client::remote::ensure_proxy(core, &ui, name) {
                Ok(session) => session,
                Err(reason) => {
                    ui.display_status(&client, &format!("dispatch: {name}: {reason}"));
                    return Ok(1);
                }
            }
        } else {
            name.to_owned()
        };
        if let Err(reason) = ui.show_session(&client, show, &target, pane) {
            ui.display_status(&client, &format!("dispatch: {name}: {reason}"));
        }
    }
    Ok(status.code().unwrap_or(1))
}
