//! `tx tune diagnose <agent>`: how a real agent's session went, read from its transcript.

use tx_core::{TxCore, VerbError, VerbIo};

pub fn run(_core: &TxCore, io: &mut VerbIo<'_>, _argv: &[String]) -> Result<i32, VerbError> {
    let _ = writeln!(io.stderr, "tune diagnose: not built yet");
    Ok(1)
}
