//! Pure CLI subprocess client for the dispatch TUI (principle P5: strict UI isolation).
//!
//! Reads only `tx dispatch ls|explain|watch --json`, and runs every mutation via `tx` subprocesses
//! respecting `tx_core::sdk::tx_bin()` and `core.config().cli_arguments()`. The inbox is its own
//! resident session (`tx-inbox`); this client never reads or writes it.
//! Zero routing, Jev, store or git logic lives here.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};

use serde_json::Value;
use tx_core::TxCore;

use crate::types::{DispatchId, LedgerEntry, SessionLifecycleEvent, Thread, WatchEvent};

/// How to spawn `tx` subprocesses for this server/config.
#[derive(Clone, Debug)]
pub struct TxInvocation {
    pub program: PathBuf,
    pub arguments: Vec<String>,
}

impl TxInvocation {
    pub fn from_core(core: &TxCore) -> Self {
        Self {
            program: tx_core::sdk::tx_bin(),
            arguments: core.config().cli_arguments(),
        }
    }

    pub fn command(&self, extra: &[&str]) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.arguments);
        command.args(extra);
        command
    }

    fn run_capture(&self, extra: &[&str]) -> Result<String, String> {
        let output = self
            .command(extra)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("tx {}: {error}", extra.first().copied().unwrap_or("")))?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("command failed")
            .trim();
        Err(detail.to_owned())
    }
}

/// Drops control characters and collapses whitespace for safe terminal rendering.
pub fn sanitize_single_line(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut previous_space = true;
    for character in text.chars() {
        if character.is_control() {
            if !previous_space && (character == '\n' || character == '\r' || character == '\t') {
                output.push(' ');
                previous_space = true;
            }
            continue;
        }
        if character.is_whitespace() {
            if !previous_space {
                output.push(' ');
                previous_space = true;
            }
        } else {
            output.push(character);
            previous_space = false;
        }
    }
    output.trim_end().to_owned()
}

/// Background messages sent into the TUI event loop.
#[derive(Clone, Debug)]
pub enum BackendMessage {
    ThreadsSnapshot(Vec<Thread>),
    SessionEventsSnapshot(Vec<SessionLifecycleEvent>),
    DispatchWatch(Box<WatchEvent>),
    Explanation {
        id: DispatchId,
        entries: Vec<LedgerEntry>,
    },
    Submitted {
        result: Result<DispatchId, String>,
    },
    ActionOutcome {
        description: String,
        result: Result<String, String>,
    },
}

/// Parse `tx dispatch ls --json`.
pub fn parse_threads_json(text: &str) -> Result<Vec<Thread>, String> {
    serde_json::from_str(text).map_err(|error| format!("parse dispatch ls: {error}"))
}

/// Parse `tx dispatch events --json`.
pub fn parse_session_events_json(text: &str) -> Result<Vec<SessionLifecycleEvent>, String> {
    serde_json::from_str(text).map_err(|error| format!("parse dispatch events: {error}"))
}

/// Parse `tx dispatch explain <id> --json`.
pub fn parse_explain_json(text: &str) -> Result<Vec<LedgerEntry>, String> {
    serde_json::from_str(text).map_err(|error| format!("parse dispatch explain: {error}"))
}

/// Parse `tx dispatch --json -- <line>` stdout (`{"id": 42}` or fallback `#42`).
pub fn parse_enqueue_output(text: &str) -> Result<DispatchId, String> {
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && let Some(id) = value.get("id").and_then(Value::as_u64)
    {
        return Ok(id);
    }
    if let Some(rest) = trimmed.strip_prefix('#')
        && let Ok(id) = rest.trim().parse::<DispatchId>()
    {
        return Ok(id);
    }
    Err(format!("unexpected dispatch output: {trimmed:?}"))
}

/// Read current dispatch threads via `tx dispatch ls --json`.
pub fn fetch_threads(invocation: &TxInvocation) -> Result<Vec<Thread>, String> {
    let output = invocation.run_capture(&["dispatch", "ls", "--json"])?;
    parse_threads_json(&output)
}

/// Read recent global session lifecycle events via `tx dispatch events --json`.
pub fn fetch_session_events(
    invocation: &TxInvocation,
) -> Result<Vec<SessionLifecycleEvent>, String> {
    let output = invocation.run_capture(&["dispatch", "events", "--json"])?;
    parse_session_events_json(&output)
}

/// Read routing explanation via `tx dispatch explain <id> --json`.
pub fn fetch_explanation(
    invocation: &TxInvocation,
    id: DispatchId,
) -> Result<Vec<LedgerEntry>, String> {
    let id_text = id.to_string();
    let output = invocation.run_capture(&["dispatch", "explain", &id_text, "--json"])?;
    parse_explain_json(&output)
}

/// Submit a line non-blockingly via `tx dispatch --json [--pane PANE] -- LINE`.
pub fn submit_dispatch(
    invocation: &TxInvocation,
    text: &str,
    pane: Option<&str>,
) -> Result<DispatchId, String> {
    let mut arguments = vec!["dispatch", "--json"];
    if let Some(pane) = pane {
        arguments.push("--pane");
        arguments.push(pane);
    }
    arguments.push("--");
    arguments.push(text);
    let output = invocation.run_capture(&arguments)?;
    parse_enqueue_output(&output)
}

pub fn confirm_thread(invocation: &TxInvocation, id: DispatchId) -> Result<String, String> {
    let id_text = id.to_string();
    invocation.run_capture(&["dispatch", "confirm", &id_text])
}

pub fn redirect_thread(
    invocation: &TxInvocation,
    id: DispatchId,
    agent: &str,
) -> Result<String, String> {
    let id_text = id.to_string();
    invocation.run_capture(&["dispatch", "redirect", &id_text, agent])
}

pub fn close_thread(invocation: &TxInvocation, id: DispatchId) -> Result<String, String> {
    let id_text = id.to_string();
    invocation.run_capture(&["dispatch", "close-thread", &id_text])
}

pub fn merge_fork(invocation: &TxInvocation, id: DispatchId) -> Result<String, String> {
    let id_text = id.to_string();
    invocation.run_capture(&["dispatch", "merge-fork", &id_text])
}

/// Handle to a background `tx … watch --json` child process that stops cleanly on drop.
pub struct WatchHandle {
    stop: Arc<AtomicBool>,
    child_id: Option<u32>,
    thread: Option<JoinHandle<()>>,
}

impl WatchHandle {
    pub fn stop(mut self) {
        self.terminate();
    }

    fn terminate(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(pid) = self.child_id.take() {
            // Send SIGTERM to the watch child so its blocking read unblocks immediately.
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn spawn_watch_child(invocation: &TxInvocation, arguments: &[&str]) -> Option<Child> {
    invocation
        .command(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// Start a background `tx dispatch watch --json` stream.
pub fn spawn_dispatch_watch(
    invocation: &TxInvocation,
    sender: Sender<BackendMessage>,
) -> Option<WatchHandle> {
    let mut child = spawn_watch_child(invocation, &["dispatch", "watch", "--json"])?;
    let pid = child.id();
    let stdout = child.stdout.take()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let thread = thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let Ok(line) = line else {
                break;
            };
            if let Ok(event) = serde_json::from_str::<WatchEvent>(&line)
                && sender
                    .send(BackendMessage::DispatchWatch(Box::new(event)))
                    .is_err()
            {
                break;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    });
    Some(WatchHandle {
        stop,
        child_id: Some(pid),
        thread: Some(thread),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enqueue_output_parses_json_and_hash_forms() {
        assert_eq!(parse_enqueue_output("{\"id\":42}\n").unwrap(), 42);
        assert_eq!(parse_enqueue_output("#7\n").unwrap(), 7);
        assert!(parse_enqueue_output("bad output").is_err());
    }
}
