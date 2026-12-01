//! `tx tune probe <definition>`: what the engine sends for a definition, part by part.

use tx_core::{TxCore, VerbError, VerbIo};

pub fn run(_core: &TxCore, io: &mut VerbIo<'_>, _argv: &[String]) -> Result<i32, VerbError> {
    let _ = writeln!(io.stderr, "tune probe: not built yet");
    Ok(1)
}
