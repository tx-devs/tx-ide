//! Pure CLI subprocess client for the dispatch TUI (principle P5: strict UI isolation).
//!
//! Reads only `tx dispatch ls|explain|watch --json` and `tx inbox ls|watch --json` (plus optional
//! read-only artifact preview via `tx artifact path <id>`), and runs every mutation via `tx`
//! subprocesses respecting `tx_core::sdk::tx_bin()` and `core.config().cli_arguments()`.
//! Zero routing, Jev, store or git logic lives here.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tx_core::TxCore;

use crate::types::{DispatchId, LedgerEntry, Thread, WatchEvent};

const MAX_ARTIFACT_PREVIEW_LINES: usize = 16;
const MAX_ARTIFACT_PREVIEW_CHARS: usize = 1_200;

/// How to spawn `tx` subprocesses for this server/config.
#[derive(Clone, Debug)]
pub struct TxInvocation {
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub has_inbox: bool,
    pub has_artifact: bool,
}

impl TxInvocation {
    pub fn from_core(core: &TxCore) -> Self {
        Self {
            program: tx_core::sdk::tx_bin(),
            arguments: core.config().cli_arguments(),
            has_inbox: core.verb("inbox").is_some(),
            has_artifact: core.verb("artifact").is_some(),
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

/// Whether the `inbox` plugin is active for this server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxAvailability {
    Available,
    Unavailable,
}

/// History record on an inbox item (mirrors `plugins/inbox` JSON output).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InboxHistoryEntry {
    pub at: f64,
    pub kind: String,
    pub summary: String,
    #[serde(default)]
    pub artifact: Option<String>,
    #[serde(default)]
    pub priority: String,
    pub status: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// One inbox item as returned by `tx inbox ls --json` / `tx inbox watch --json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InboxItem {
    pub id: String,
    #[serde(default)]
    pub key: String,
    pub agent: String,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub artifact: Option<String>,
    #[serde(default = "default_priority")]
    pub priority: String,
    #[serde(default = "default_status")]
    pub status: String,
    #[serde(default)]
    pub snooze_until: Option<f64>,
    #[serde(default)]
    pub meta: Option<Value>,
    #[serde(default)]
    pub history: Vec<InboxHistoryEntry>,
    #[serde(default)]
    pub created_at: f64,
    #[serde(default)]
    pub updated_at: f64,
}

fn default_priority() -> String {
    "normal".to_owned()
}

fn default_status() -> String {
    "new".to_owned()
}

impl InboxItem {
    pub fn is_open(&self) -> bool {
        !matches!(self.status.as_str(), "answered" | "dismissed")
    }

    pub fn is_active(&self) -> bool {
        self.is_open() && self.status != "snoozed"
    }

    pub fn is_unread(&self) -> bool {
        self.status == "new"
    }

    /// Waiting/question/blocked/decision items sort above done/fyi/ack/answer.
    pub fn kind_rank(&self) -> u8 {
        match self.kind.as_str() {
            "waiting" | "dispatch-question" | "blocked" | "decision" => 0,
            _ => 1,
        }
    }

    pub fn priority_rank(&self) -> u8 {
        match self.priority.as_str() {
            "urgent" => 0,
            "normal" => 1,
            "low" => 2,
            _ => 1,
        }
    }

    /// Optional `meta.dispatch_id` if this inbox item belongs to a dispatch thread.
    pub fn dispatch_id(&self) -> Option<DispatchId> {
        let value = self.meta.as_ref()?.get("dispatch_id")?;
        match value {
            Value::Number(number) => number.as_u64(),
            Value::String(text) => text.parse().ok(),
            _ => None,
        }
    }

    /// Collapsed single-line summary stripped of terminal control characters.
    pub fn display_summary(&self) -> String {
        sanitize_single_line(&self.summary)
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

/// Events emitted by `tx inbox watch --json`.
#[derive(Clone, Debug, PartialEq)]
pub enum InboxWatchEvent {
    Upsert(Box<InboxItem>),
    Removed(String),
}

/// Background messages sent into the TUI event loop.
#[derive(Clone, Debug)]
pub enum BackendMessage {
    ThreadsSnapshot(Vec<Thread>),
    DispatchWatch(Box<WatchEvent>),
    InboxSnapshot {
        availability: InboxAvailability,
        items: Vec<InboxItem>,
    },
    InboxWatch(InboxWatchEvent),
    Explanation {
        id: DispatchId,
        entries: Vec<LedgerEntry>,
    },
    ArtifactPreview {
        artifact_id: String,
        preview: String,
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

/// Parse `tx inbox ls --json` leniently so partial items do not break the view.
pub fn parse_inbox_items_json(text: &str) -> Result<Vec<InboxItem>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("parse inbox ls: {error}"))?;
    let Some(array) = value.as_array() else {
        return Err("inbox ls did not return a JSON array".to_owned());
    };
    let mut items = Vec::with_capacity(array.len());
    for raw in array {
        if let Some(item) = parse_inbox_item_value(raw) {
            items.push(item);
        }
    }
    Ok(items)
}

fn parse_inbox_item_value(value: &Value) -> Option<InboxItem> {
    if let Ok(item) = serde_json::from_value::<InboxItem>(value.clone()) {
        return Some(item);
    }
    let string_field = |key: &str| match value.get(key)? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    };
    Some(InboxItem {
        id: string_field("id")?,
        key: string_field("key").unwrap_or_default(),
        agent: string_field("agent")?,
        agent_id: string_field("agent_id"),
        kind: string_field("kind").unwrap_or_else(|| "fyi".to_owned()),
        summary: string_field("summary").unwrap_or_default(),
        artifact: string_field("artifact"),
        priority: string_field("priority").unwrap_or_else(default_priority),
        status: string_field("status").unwrap_or_else(default_status),
        snooze_until: value.get("snooze_until").and_then(Value::as_f64),
        meta: value.get("meta").cloned(),
        history: Vec::new(),
        created_at: value
            .get("created_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        updated_at: value
            .get("updated_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    })
}

/// Parse one NDJSON line from `tx inbox watch --json`.
pub fn parse_inbox_watch_line(line: &str) -> Option<InboxWatchEvent> {
    let value: Value = serde_json::from_str(line).ok()?;
    match value.get("event")?.as_str()? {
        "upsert" => Some(InboxWatchEvent::Upsert(Box::new(parse_inbox_item_value(
            value.get("item")?,
        )?))),
        "removed" => {
            let id = match value.get("id")? {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                _ => return None,
            };
            Some(InboxWatchEvent::Removed(id))
        }
        _ => None,
    }
}

/// Read current dispatch threads via `tx dispatch ls --json`.
pub fn fetch_threads(invocation: &TxInvocation) -> Result<Vec<Thread>, String> {
    let output = invocation.run_capture(&["dispatch", "ls", "--json"])?;
    parse_threads_json(&output)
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

/// Read open inbox items via `tx inbox ls --json`, degrading cleanly if inbox is unavailable.
pub fn fetch_inbox(invocation: &TxInvocation) -> (InboxAvailability, Vec<InboxItem>) {
    if !invocation.has_inbox {
        return (InboxAvailability::Unavailable, Vec::new());
    }
    match invocation.run_capture(&["inbox", "ls", "--json"]) {
        Ok(output) => match parse_inbox_items_json(&output) {
            Ok(items) => (InboxAvailability::Available, items),
            Err(_) => (InboxAvailability::Unavailable, Vec::new()),
        },
        Err(_) => (InboxAvailability::Unavailable, Vec::new()),
    }
}

/// Read a short read-only preview of an artifact via `tx artifact path <id>`.
pub fn fetch_artifact_preview(invocation: &TxInvocation, artifact_id: &str) -> Option<String> {
    if !invocation.has_artifact {
        return None;
    }
    let directory_text = invocation
        .run_capture(&["artifact", "path", artifact_id])
        .ok()?;
    let directory = PathBuf::from(directory_text.trim());
    let entries = std::fs::read_dir(&directory).ok()?;
    let mut current_file = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("current.") && entry.path().is_file() {
            current_file = Some(entry.path());
            break;
        }
    }
    let content = std::fs::read_to_string(current_file?).ok()?;
    let mut preview = String::new();
    for (lines_taken, line) in content.lines().enumerate() {
        if lines_taken >= MAX_ARTIFACT_PREVIEW_LINES || preview.len() >= MAX_ARTIFACT_PREVIEW_CHARS
        {
            preview.push_str("…\n");
            break;
        }
        let cleaned = sanitize_single_line(line);
        preview.push_str(&cleaned);
        preview.push('\n');
    }
    Some(preview.trim_end().to_owned())
}

/// Submit a line non-blockingly via `tx dispatch --json [--inbox-item ID] [--pane PANE] -- LINE`.
pub fn submit_dispatch(
    invocation: &TxInvocation,
    text: &str,
    inbox_item: Option<&str>,
    pane: Option<&str>,
) -> Result<DispatchId, String> {
    let mut arguments = vec!["dispatch", "--json"];
    if let Some(item) = inbox_item {
        arguments.push("--inbox-item");
        arguments.push(item);
    }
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

pub fn merge_fork(invocation: &TxInvocation, id: DispatchId) -> Result<String, String> {
    let id_text = id.to_string();
    invocation.run_capture(&["dispatch", "merge-fork", &id_text])
}

pub fn dismiss_inbox(invocation: &TxInvocation, item_id: &str) -> Result<String, String> {
    if !invocation.has_inbox {
        return Err("inbox plugin is not installed".to_owned());
    }
    invocation.run_capture(&["inbox", "dismiss", item_id])
}

pub fn snooze_inbox(invocation: &TxInvocation, item_id: &str) -> Result<String, String> {
    if !invocation.has_inbox {
        return Err("inbox plugin is not installed".to_owned());
    }
    invocation.run_capture(&["inbox", "snooze", item_id])
}

pub fn mark_inbox_seen(invocation: &TxInvocation, item_id: &str) -> Result<String, String> {
    if !invocation.has_inbox {
        return Err("inbox plugin is not installed".to_owned());
    }
    invocation.run_capture(&["inbox", "mark-seen", item_id])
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

/// Start a background `tx inbox watch --json` stream when the inbox plugin is active.
pub fn spawn_inbox_watch(
    invocation: &TxInvocation,
    sender: Sender<BackendMessage>,
) -> Option<WatchHandle> {
    if !invocation.has_inbox {
        return None;
    }
    let mut child = spawn_watch_child(invocation, &["inbox", "watch", "--json"])?;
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
            if let Some(event) = parse_inbox_watch_line(&line)
                && sender.send(BackendMessage::InboxWatch(event)).is_err()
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

    #[test]
    fn inbox_items_parse_full_and_partial_records() {
        let json = r#"[
            {
                "id": "abc12345",
                "key": "agent:alpha",
                "agent": "alpha",
                "kind": "waiting",
                "summary": "Need confirmation\non retry backoff",
                "artifact": "art-1",
                "priority": "urgent",
                "status": "new",
                "meta": {"dispatch_id": 12},
                "history": [{"at": 100.0, "kind": "done", "summary": "earlier", "priority": "normal", "status": "seen"}],
                "created_at": 100.0,
                "updated_at": 200.0
            },
            {
                "id": 99,
                "agent": "beta",
                "summary": "minimal item"
            }
        ]"#;
        let items = parse_inbox_items_json(json).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].dispatch_id(), Some(12));
        assert_eq!(
            items[0].display_summary(),
            "Need confirmation on retry backoff"
        );
        assert_eq!(items[0].history.len(), 1);
        assert_eq!(items[1].id, "99");
        assert_eq!(items[1].priority, "normal");
        assert_eq!(items[1].status, "new");
    }

    #[test]
    fn inbox_watch_lines_parse_upsert_and_removed() {
        let upsert = parse_inbox_watch_line(
            r#"{"event":"upsert","item":{"id":"i1","agent":"alpha","kind":"waiting","summary":"hi","status":"new"}}"#,
        );
        assert!(matches!(upsert, Some(InboxWatchEvent::Upsert(item)) if item.id == "i1"));
        let removed = parse_inbox_watch_line(r#"{"event":"removed","id":"i1"}"#);
        assert_eq!(removed, Some(InboxWatchEvent::Removed("i1".to_owned())));
        assert!(parse_inbox_watch_line("not json").is_none());
    }
}
