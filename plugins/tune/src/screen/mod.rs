//! `tx tune ui <agent>`: the toggles of one agent and of its definition as a screen.

use tx_core::{TxCore, VerbError, VerbIo};

pub fn run(_core: &TxCore, io: &mut VerbIo<'_>, _argv: &[String]) -> Result<i32, VerbError> {
    let _ = writeln!(io.stderr, "tune ui: not built yet");
    Ok(1)
}
