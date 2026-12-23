//! Remembers where tx can't run, so that the background leaves such a host alone and `tx remote ls`
//! can say why. ssh works there, so nothing about the connection tells.

use tx_client::remote::{
    atomic_write_bytes, ensure_artifact_watcher, stop_artifact_watcher, unavailable_path,
    watch_connected_path,
};
use tx_core::TxCore;

use crate::ssh::SshError;

/// Passes on what a command on `host_name` gave, and remembers what it says about tx there. An
/// error of tx itself also shows that tx runs; a host that can't be reached shows nothing.
pub fn noted<T>(
    core: &TxCore,
    host_name: &str,
    outcome: Result<T, SshError>,
) -> Result<T, SshError> {
    match &outcome {
        Err(SshError::Unavailable { reason, .. }) => record(core, host_name, reason),
        Ok(_) | Err(SshError::Remote { .. } | SshError::Malformed { .. }) => {
            clear(core, host_name);
        }
        Err(
            SshError::Unreachable { .. } | SshError::Spawn(_) | SshError::SocketDirectory { .. },
        ) => {}
    }
    outcome
}

/// Remembers that tx can't run on `host_name`. A watcher that still runs there ends, since it needs
/// tx for every event, and the next one catches up on what it missed. When the watcher itself calls
/// this, the signal is its own and only confirms that it ends.
pub fn record(core: &TxCore, host_name: &str, reason: &str) {
    let _ = atomic_write_bytes(&unavailable_path(core, host_name), reason.as_bytes());
    stop_artifact_watcher(core, host_name);
    let _ = std::fs::remove_file(watch_connected_path(core, host_name));
}

/// Forgets that tx couldn't run on `host_name`, and starts the watcher that was held back.
pub fn clear(core: &TxCore, host_name: &str) {
    if std::fs::remove_file(unavailable_path(core, host_name)).is_ok() {
        ensure_artifact_watcher(core, host_name);
    }
}
