//! The background worker: `tx dispatch worker`, started detached by `tx dispatch` when none
//! holds `worker.lock`. It drains the queue every [`POLL`], ticks every [`TICK`], and exits after
//! [`IDLE_EXIT`] with nothing queued and nothing to follow; the next line starts it again.
//!
//! The worker reads the Jev key once, from the environment of the `tx dispatch` call that started
//! it, and records whether it had one in [`WORKER_JEV`]. A later call that has a key while the
//! running worker has none (a key exported since) asks it to exit ([`WORKER_RESTART`]) and starts
//! a fresh one with its own environment. A call without a key never replaces a worker with one.

use std::fs::{self, OpenOptions};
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
/// `on` / `off`: whether the running worker classifies with Jev (never the key itself).
pub const WORKER_JEV: &str = "worker.jev";
/// Present: the running worker exits at its next poll.
pub const WORKER_RESTART: &str = "worker.restart";
/// How long a call waits for a worker it asked to exit.
const RESTART_WAIT: Duration = Duration::from_secs(5);

/// Whether the running worker has a Jev key; `None` before any worker recorded it.
fn running_with_jev(store: &Store) -> Option<bool> {
    match fs::read_to_string(store.path(WORKER_JEV)).ok()?.trim() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

/// Starts `tx dispatch worker` in its own process group, output to `worker.log`, unless one runs
/// (one running without a Jev key is replaced when `jev`: this call has one). Whether one was
/// started.
pub fn ensure_running(core: &TxCore, store: &Store, jev: bool) -> Result<bool> {
    let mut lock = store.try_worker_lock()?;
    if lock.is_none() && jev && running_with_jev(store) == Some(false) {
        fs::write(store.path(WORKER_RESTART), b"")
            .map_err(|error| Error::io(&store.path(WORKER_RESTART), error))?;
        let deadline = Instant::now() + RESTART_WAIT;
        while lock.is_none() && Instant::now() < deadline {
            std::thread::sleep(POLL);
            lock = store.try_worker_lock()?;
        }
    }
    if lock.is_none() {
        return Ok(false);
    }
    drop(lock);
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
    let store = dispatcher.store;
    let restart = store.path(WORKER_RESTART);
    let _ = fs::remove_file(&restart);
    let jev = if dispatcher.classifier.is_some() {
        "on"
    } else {
        "off"
    };
    fs::write(store.path(WORKER_JEV), jev)
        .map_err(|error| Error::io(&store.path(WORKER_JEV), error))?;
    dispatcher.recover(now())?;
    let mut last_work = Instant::now();
    let mut last_tick = Instant::now() - TICK;
    loop {
        if restart.exists() {
            let _ = fs::remove_file(&restart);
            return Ok(());
        }
        if dispatcher.drain(now)? > 0 {
            last_work = Instant::now();
        }
        if last_tick.elapsed() >= TICK {
            if let Err(error) = dispatcher.tick_with(now) {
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
