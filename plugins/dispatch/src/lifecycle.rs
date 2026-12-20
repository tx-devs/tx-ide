//! Global `tx-core` session lifecycle events read from `<data>/log.jsonl`.
//!
//! Only lifecycle event types (`created`, `forked`, `respawned`, `stopped`, `exited`,
//! `archive-failed`) are surfaced — noisy `state-changed` lines are skipped, and dispatch's own
//! throwaway helper agents (`dispatch-ask-*`, `dispatch-spawn-*`, `dispatch-job-*`,
//! `dispatch-qa-*`, `dispatch-change-*`, `<parent>-qa-<N>`, `<parent>-change-<N>`) are filtered
//! out because their lifecycle is already recorded on their dispatch thread's `Thread.events`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde::Deserialize;

use crate::types::SessionLifecycleEvent;

/// Default number of recent global session lifecycle events returned by `events` and `watch`.
pub const DEFAULT_EVENTS_LIMIT: usize = 50;

/// Event types from `<data>/log.jsonl` surfaced in the lifecycle feed.
pub const LIFECYCLE_TYPES: [&str; 6] = [
    "created",
    "forked",
    "respawned",
    "stopped",
    "exited",
    "archive-failed",
];

const HELPER_PREFIXES: [&str; 5] = [
    "dispatch-ask-",
    "dispatch-spawn-",
    "dispatch-job-",
    "dispatch-qa-",
    "dispatch-change-",
];

/// Whether `kind` is one of the surfaced session lifecycle event types.
pub fn is_lifecycle_type(kind: &str) -> bool {
    LIFECYCLE_TYPES.contains(&kind)
}

fn has_numbered_infix(name: &str, infix: &str) -> bool {
    let Some((prefix, suffix)) = name.rsplit_once(infix) else {
        return false;
    };
    !prefix.is_empty() && !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether `agent` is a throwaway dispatch helper already logged inside `Thread.events`.
pub fn is_dispatch_helper(agent: &str) -> bool {
    HELPER_PREFIXES
        .iter()
        .any(|prefix| agent.starts_with(prefix))
        || has_numbered_infix(agent, "-qa-")
        || has_numbered_infix(agent, "-change-")
}

/// One line of `tx-core`'s `<data>/log.jsonl`.
#[derive(Deserialize)]
struct RawLogLine {
    ts: f64,
    #[serde(rename = "type")]
    event_type: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default, alias = "detail")]
    msg: String,
}

/// Incremental reader for `<data>/log.jsonl` with rotation handling and `id -> name` resolution
/// for `forked` events.
#[derive(Clone, Debug, Default)]
pub struct LifecycleReader {
    id_to_name: BTreeMap<String, String>,
    offset: u64,
    inode: Option<(u64, u64)>,
}

impl LifecycleReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads `<data>/log.jsonl` from the beginning and returns up to the last `limit` matching
    /// lifecycle events in chronological order, advancing the cursor for subsequent [`Self::poll_new`].
    pub fn read_initial(
        &mut self,
        path: &Path,
        limit: usize,
        resolve_id: impl Fn(&str) -> Option<String>,
    ) -> Vec<SessionLifecycleEvent> {
        self.offset = 0;
        self.inode = None;
        let mut events = self.read_from_offset(path, resolve_id);
        if events.len() > limit {
            events.drain(0..events.len() - limit);
        }
        events
    }

    /// Reads any newly appended lifecycle events from `<data>/log.jsonl` since the last read,
    /// resetting cleanly if the log was rotated or truncated.
    pub fn poll_new(
        &mut self,
        path: &Path,
        resolve_id: impl Fn(&str) -> Option<String>,
    ) -> Vec<SessionLifecycleEvent> {
        self.read_from_offset(path, resolve_id)
    }

    fn read_from_offset(
        &mut self,
        path: &Path,
        resolve_id: impl Fn(&str) -> Option<String>,
    ) -> Vec<SessionLifecycleEvent> {
        let Ok(file) = File::open(path) else {
            return Vec::new();
        };
        let Ok(metadata) = file.metadata() else {
            return Vec::new();
        };
        let identity = (metadata.dev(), metadata.ino());
        if self.inode != Some(identity) || metadata.len() < self.offset {
            self.offset = 0;
            self.inode = Some(identity);
        }
        if metadata.len() == self.offset {
            return Vec::new();
        }
        let mut reader = BufReader::new(file);
        if reader.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut events = Vec::new();
        let mut buffer = String::new();
        loop {
            buffer.clear();
            let Ok(bytes_read) = reader.read_line(&mut buffer) else {
                break;
            };
            if bytes_read == 0 {
                break;
            }
            // Wait for a complete newline-terminated line so a concurrent partial write is never lost.
            if !buffer.ends_with('\n') {
                break;
            }
            self.offset += bytes_read as u64;
            let trimmed = buffer.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(raw) = serde_json::from_str::<RawLogLine>(trimmed) else {
                continue;
            };
            if !raw.id.is_empty() && !raw.name.is_empty() {
                self.id_to_name.insert(raw.id.clone(), raw.name.clone());
            }
            if !is_lifecycle_type(&raw.event_type)
                || raw.name.is_empty()
                || is_dispatch_helper(&raw.name)
            {
                continue;
            }
            let detail = if raw.event_type == "forked" && !raw.msg.is_empty() {
                self.id_to_name
                    .get(&raw.msg)
                    .cloned()
                    .or_else(|| resolve_id(&raw.msg))
                    .unwrap_or(raw.msg)
            } else {
                raw.msg
            };
            events.push(SessionLifecycleEvent {
                at: raw.ts,
                kind: raw.event_type,
                agent: raw.name,
                detail,
            });
        }
        events
    }
}

/// Convenience one-shot read of the most recent `limit` global session lifecycle events.
pub fn read_recent(
    path: &Path,
    limit: usize,
    resolve_id: impl Fn(&str) -> Option<String>,
) -> Vec<SessionLifecycleEvent> {
    LifecycleReader::new().read_initial(path, limit, resolve_id)
}

/// Concise human-readable description of a session lifecycle event (`forked alpha → alpha-fork`,
/// `exited understand-tx-ide`, etc.).
pub fn describe_event(event: &SessionLifecycleEvent) -> String {
    match event.kind.as_str() {
        "forked" if !event.detail.is_empty() => {
            format!("forked {} → {}", event.detail, event.agent)
        }
        "archive-failed" if !event.detail.is_empty() => {
            format!("archive-failed {}: {}", event.agent, event.detail)
        }
        _ => format!("{} {}", event.kind, event.agent),
    }
}

/// Plain-text line for `tx dispatch events` and `tx dispatch watch`.
pub fn format_event_line(event: &SessionLifecycleEvent) -> String {
    format!(
        "{}  ·  {}",
        crate::tui::ui::format_clock(event.at),
        describe_event(event)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn helper_deduplication_matches_all_dispatch_helpers_and_keeps_real_agents() {
        for helper in [
            "dispatch-ask-71",
            "dispatch-spawn-61",
            "dispatch-job-5",
            "dispatch-qa-12",
            "dispatch-change-9",
            "alpha-qa-16",
            "add-rate-limiting-qa-4",
            "alpha-change-23",
        ] {
            assert!(is_dispatch_helper(helper), "expected helper: {helper}");
        }
        for real in [
            "alpha",
            "understand-tx-ide",
            "readme-audit-summary",
            "alpha-fork",
            "qa-runner",
            "my-qa-agent",
            "fix-change-log",
            "dispatch-ui-polish",
        ] {
            assert!(!is_dispatch_helper(real), "expected real agent: {real}");
        }
    }

    #[test]
    fn parses_lifecycle_events_skips_state_changed_dedups_helpers_and_resolves_fork_parent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let lines = [
            r#"{"ts":1000.0,"actor":"","type":"created","id":"id-alpha","name":"alpha","msg":""}"#,
            r#"{"ts":1001.0,"actor":"","type":"state-changed","id":"id-alpha","name":"alpha","msg":"starting → working"}"#,
            r#"{"ts":1002.0,"actor":"","type":"created","id":"id-ask","name":"dispatch-ask-71","msg":""}"#,
            r#"{"ts":1003.0,"actor":"","type":"stopped","id":"id-ask","name":"dispatch-ask-71","msg":""}"#,
            r#"{"ts":1004.0,"actor":"","type":"forked","id":"id-qa","name":"alpha-qa-16","msg":"id-alpha"}"#,
            r#"{"ts":1005.0,"actor":"","type":"forked","id":"id-chg","name":"alpha-change-23","msg":"id-alpha"}"#,
            r#"{"ts":1006.0,"actor":"","type":"forked","id":"id-user-fork","name":"alpha-fork","msg":"id-alpha"}"#,
            r#"{"ts":1007.0,"actor":"","type":"created","id":"id-spawn","name":"dispatch-spawn-61","msg":""}"#,
            r#"{"ts":1008.0,"actor":"","type":"created","id":"id-job","name":"dispatch-job-9","msg":""}"#,
            r#"{"ts":1009.0,"actor":"","type":"exited","id":"id-u","name":"understand-tx-ide","msg":""}"#,
            r#"{"ts":1010.0,"actor":"","type":"respawned","id":"id-u","name":"understand-tx-ide","msg":""}"#,
            r#"{"ts":1011.0,"actor":"","type":"stopped","id":"id-r","name":"readme-audit-summary","msg":""}"#,
            r#"{"ts":1012.0,"actor":"","type":"archive-failed","id":"id-r","name":"readme-audit-summary","msg":"disk full"}"#,
            r#"{"ts":1013.0,"actor":"","type":"message-sent","id":"id-alpha","name":"alpha","msg":"hi"}"#,
            r#"not-json-at-all"#,
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

        let mut reader = LifecycleReader::new();
        let initial = reader.read_initial(&path, 50, |_| None);
        assert_eq!(
            initial,
            vec![
                SessionLifecycleEvent {
                    at: 1000.0,
                    kind: "created".to_owned(),
                    agent: "alpha".to_owned(),
                    detail: String::new(),
                },
                SessionLifecycleEvent {
                    at: 1006.0,
                    kind: "forked".to_owned(),
                    agent: "alpha-fork".to_owned(),
                    detail: "alpha".to_owned(),
                },
                SessionLifecycleEvent {
                    at: 1009.0,
                    kind: "exited".to_owned(),
                    agent: "understand-tx-ide".to_owned(),
                    detail: String::new(),
                },
                SessionLifecycleEvent {
                    at: 1010.0,
                    kind: "respawned".to_owned(),
                    agent: "understand-tx-ide".to_owned(),
                    detail: String::new(),
                },
                SessionLifecycleEvent {
                    at: 1011.0,
                    kind: "stopped".to_owned(),
                    agent: "readme-audit-summary".to_owned(),
                    detail: String::new(),
                },
                SessionLifecycleEvent {
                    at: 1012.0,
                    kind: "archive-failed".to_owned(),
                    agent: "readme-audit-summary".to_owned(),
                    detail: "disk full".to_owned(),
                },
            ]
        );
        assert_eq!(describe_event(&initial[1]), "forked alpha → alpha-fork");
        assert_eq!(describe_event(&initial[2]), "exited understand-tx-ide");
        assert_eq!(
            describe_event(&initial[5]),
            "archive-failed readme-audit-summary: disk full"
        );

        // Appending a new event is picked up by poll_new without re-reading old events.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(
            file,
            r#"{{"ts":1020.0,"actor":"","type":"stopped","id":"id-alpha","name":"alpha","msg":""}}"#
        )
        .unwrap();
        let next = reader.poll_new(&path, |_| None);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].kind, "stopped");
        assert_eq!(next[0].agent, "alpha");

        // Respects limit on read_recent.
        let limited = read_recent(&path, 2, |_| None);
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0].kind, "archive-failed");
        assert_eq!(limited[1].agent, "alpha");
    }
}
