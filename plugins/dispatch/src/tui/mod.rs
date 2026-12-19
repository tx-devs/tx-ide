//! The front-door TUI: a placeholder until PR-3 (`team-dispatch-tui`) fills it in.
//!
//! The contract for PR-3: the TUI reads only [`crate::types`] through `tx dispatch ls|show|
//! explain --json` and `tx dispatch watch --json` (plus `tx inbox ls|watch --json`), and acts only
//! through the CLI verbs (`tx dispatch "<line>"`, `confirm`, `redirect`, `followup`, `promote`,
//! `merge-fork`, `close-thread`). No routing, Jev or git logic lives here. The verbs below already
//! exist in the manifest and call these functions; PR-3 replaces their bodies with the resident
//! view pattern (`tx-dispatch` session, `@tx_dispatch_build`, `@tx_dispatch_goto`, `popup.lock`,
//! `ViewKind::Dispatch`) and binds `keys.open` in `keys/dispatch.tmux`.

use tx_core::{TxCore, VerbIo};

use crate::{Error, Result};

/// The tmux session (a view) the resident TUI will run in.
pub const POPUP_SESSION: &str = "tx-dispatch";

const NOT_YET: &str = "tx dispatch: the front-door TUI is not built yet (PR-3); \
                       use `tx dispatch ls`, `tx dispatch watch --json` meanwhile\n";

fn not_yet(io: &mut VerbIo<'_>) -> Result<i32> {
    io.stderr
        .write_all(NOT_YET.as_bytes())
        .map_err(|error| Error::failed(error.to_string()))?;
    Ok(1)
}

/// `tx dispatch ui` (`resident: false`) and `_dispatch-resident` (`resident: true`).
pub fn run(_core: &TxCore, io: &mut VerbIo<'_>, _resident: bool) -> Result<i32> {
    not_yet(io)
}

/// `_dispatch-open <pane> <client>`: the resident TUI in a popup.
pub fn open(_core: &TxCore, io: &mut VerbIo<'_>, _pane: &str, _client: &str) -> Result<i32> {
    not_yet(io)
}

/// `_dispatch-attach [<pane> <client>]`: start or attach the resident TUI.
pub fn attach(
    _core: &TxCore,
    io: &mut VerbIo<'_>,
    _pane: Option<&str>,
    _client: Option<&str>,
) -> Result<i32> {
    not_yet(io)
}
