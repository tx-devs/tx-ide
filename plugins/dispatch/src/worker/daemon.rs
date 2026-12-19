//! The background worker: `tx dispatch worker`, started detached by `tx dispatch` when none
//! holds `worker.lock`. It drains the queue every [`POLL`], ticks every [`TICK`], and exits after
//! [`IDLE_EXIT`] with nothing queued and nothing to follow; the next line starts it again.

use std::fs::OpenOptions;
use std::process::Stdio;
use std::time::{Duration, Instant};

use tx_core::TxCore;

use crate::store::{Store, WORKER_LOG};
use crate::tx::tx_command;
use crate::worker::Dispatcher;
use crate::{Error, Result};

pub const POLL: Duration = Duration::from_millis(250);
pub const TICK: Duration = Duration::from_secs(1);
pub const IDLE_EXIT: Duration = Duration::from_secs(600);
pub const WORKER_VERB: [&str; 2] = ["dispatch", "worker"];

/// Starts `tx dispatch worker` in its own process group, output to `worker.log`, unless one runs.
/// Whether one was started.
pub fn ensure_running(core: &TxCore, store: &Store) -> Result<bool> {
    if store.try_worker_lock()?.is_none() {
        return Ok(false);
    }
    let log_path = store.path(WORKER_LOG);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| Error::io(&log_path, error))?;
    let error_log = log
        .try_clone()
        .map_err(|error| Error::io(&log_path, error))?;
    use std::os::unix::process::CommandExt;
    tx_command(core, &WORKER_VERB)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(error_log)
        .process_group(0)
        .spawn()
        .map_err(|error| Error::failed(format!("tx dispatch worker: {error}")))?;
    Ok(true)
}

/// The loop, for as long as there is work; the caller holds `worker.lock`.
pub fn run(dispatcher: &Dispatcher<'_>, now: &dyn Fn() -> f64) -> Result<()> {
    dispatcher.recover(now())?;
    let mut last_work = Instant::now();
    let mut last_tick = Instant::now() - TICK;
    loop {
        if dispatcher.drain(now)? > 0 {
            last_work = Instant::now();
        }
        if last_tick.elapsed() >= TICK {
            if let Err(error) = dispatcher.tick(now()) {
                eprintln!("tx dispatch worker: tick: {error}");
            }
            last_tick = Instant::now();
            if dispatcher.has_followups(now())? {
                last_work = Instant::now();
            }
        }
        if last_work.elapsed() >= IDLE_EXIT {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}
