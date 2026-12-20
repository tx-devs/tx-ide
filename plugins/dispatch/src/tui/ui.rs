//! Ratatui 0.30 rendering for the dispatch front-door chat, in Claude Code's calm palette.
//!
//! Layout, top to bottom:
//! - Header (1 row): title, live and pending counts, a hint when the transcript is scrolled up.
//! - Transcript (the rest): every thread oldest first — `> <line>`, inline phase milestones, its
//!   outcome (`#N · Sent to alpha.`), and its routing note when `/explain N` asked for it. Follows
//!   the newest thread unless scrolled up.
//! - Decision Box (only while a thread waits for the operator): quoted message, cleanly numbered
//!   options (`1`..`N`), and hints. Pressing `1`–`9` on empty input executes immediately; `Tab` /
//!   `Shift+Tab` cycles between pending questions.
//! - Input (5 rows inside a border): single always-ready composer (`Message`), switching to a
//!   distinct `Answering #N` border and title when `Other` is selected on a decision card.
//! - Footer (1 row): the last acknowledgement or error, and the keys, ending in `F1 help`.
//! - `F1` or `/help`: a centered keyboard shortcuts overlay.
//!
//! Lines are wrapped here (by character), so the transcript's height — and so its scroll range —
//! is exactly what is drawn. The inbox is its own resident session (`tx-inbox`), not part of this.

use std::collections::BTreeMap;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Color;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use tx_client::theme::Role;

use tx_client::palette::calm as palette;

/// The palette for each role this view draws.
fn paint(role: Role) -> Style {
    let foreground = match role {
        Role::Rule | Role::RuleActive => palette::RULE,
        Role::Accent | Role::Selection => palette::ACCENT,
        Role::Muted => palette::MUTED,
        Role::Signal => palette::AMBER,
        Role::Failed => palette::ROSE,
        Role::Info => palette::SAGE,
        Role::Working => palette::SKY,
        _ => Color::Reset,
    };
    Style::default().fg(foreground).bg(Color::Reset)
}

use crate::lifecycle;
use crate::types::{
    ClassifierKind, Correction, LedgerEntry, SessionLifecycleEvent, Stage, Thread, ThreadEventKind,
    ThreadStatus,
};

use super::app::{App, Choice, card_question, choices, is_pending, outcome};
use super::client::sanitize_single_line;

/// Rows of text inside the input box.
pub const INPUT_ROWS: u16 = 5;
/// Rows of the decision card that quote the line it is about.
pub const QUOTE_ROWS: usize = 2;
const PROMPT: &str = "> ";
const CONTINUATION: &str = "  ";
const NOTE_INDENT: &str = "    ";

const KEYS_INPUT: &str =
    "Enter send · Alt+Enter newline · PgUp/PgDn scroll · F1 help · Ctrl+C quit";
const KEYS_PENDING_SINGLE: &str =
    "1-9 answer · Enter send · Alt+Enter newline · PgUp/PgDn scroll · F1 help";
const KEYS_PENDING_MULTI: &str =
    "1-9 answer · Tab next question · Enter send · Alt+Enter newline · F1 help";
const KEYS_ANSWERING: &str =
    "Enter send answer · Esc cancel · Alt+Enter newline · PgUp/PgDn scroll · F1 help";

const INPUT_PLACEHOLDER_CHAT: &str = "Type or speak what you want done…";

/// Every binding, grouped, as shown in the `F1` / `/help` overlay.
pub const SHORTCUTS: &[(&str, &[(&str, &str)])] = &[
    (
        "Chat input (always ready for typing or voice)",
        &[
            ("Enter", "send message (or /command); empty is a no-op"),
            ("Alt/Shift+Enter, Ctrl+J", "insert new line"),
            (
                "←/→ Home/End Ctrl+A/E/W",
                "move cursor / delete previous word",
            ),
            (
                "↑/↓, PgUp/PgDn, Ctrl+U/D",
                "scroll transcript (↑/↓ on single-line input; wheel)",
            ),
        ],
    ),
    (
        "Decision Box (instant keys on empty input)",
        &[
            (
                "1–9 (empty input)",
                "pick option immediately (Other → Answering #N)",
            ),
            ("Tab / Shift+Tab", "cycle between pending questions"),
            ("Ctrl+Y / Ctrl+N (empty)", "confirm (approve cards) / cancel"),
            (
                "Answering #N: Enter",
                "send custom reply, agent, \"yes\", or \"no\"",
            ),
            ("Answering #N: Esc", "cancel Answering #N and clear draft"),
        ],
    ),
    (
        "Slash commands (type, then Enter)",
        &[
            ("/explain [N]", "show / hide thread N's routing note"),
            ("/trace [N|all]", "show / hide thread step timeline"),
            ("/events [on|compact]", "toggle inline lifecycle events"),
            ("/merge N", "merge change fork N back"),
            ("/help · /quit (/q)", "toggle this help / detach or quit"),
        ],
    ),
    (
        "Anywhere",
        &[
            ("F1", "toggle this help (Esc or F1 closes)"),
            ("Ctrl+C", "detach (resident) or quit"),
        ],
    ),
];

/// `text` wrapped to `width` columns at spaces (a word longer than a row is split), the first
/// row after `first`, the rest after spaces of the same width. Never empty: an empty `text` is
/// one row of just the prefix.
fn wrap(first: &str, text: &str, width: usize) -> Vec<String> {
    let indent = " ".repeat(first.chars().count());
    let room = width.saturating_sub(first.chars().count()).max(1);
    let mut rows: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split(' ') {
        let used = current.chars().count();
        let length = word.chars().count();
        if used > 0 && used + 1 + length <= room {
            current.push(' ');
            current.push_str(word);
            continue;
        }
        if used > 0 {
            rows.push(std::mem::take(&mut current));
        }
        let characters: Vec<char> = word.chars().collect();
        let mut pieces = characters.chunks(room).peekable();
        while let Some(piece) = pieces.next() {
            let piece: String = piece.iter().collect();
            if pieces.peek().is_some() {
                rows.push(piece);
            } else {
                current = piece;
            }
        }
    }
    rows.push(current);
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            let prefix = if index == 0 { first } else { &indent };
            format!("{prefix}{row}")
        })
        .collect()
}

fn push_wrapped(
    lines: &mut Vec<Line<'static>>,
    first: &str,
    text: &str,
    width: usize,
    style: Style,
) {
    lines.extend(
        wrap(first, text, width)
            .into_iter()
            .map(|row| Line::styled(row, style)),
    );
}

fn push_two_tone_wrapped(
    lines: &mut Vec<Line<'static>>,
    prefix: &str,
    prefix_style: Style,
    body: &str,
    body_style: Style,
    width: usize,
) {
    let prefix_width = prefix.chars().count();
    let indent = " ".repeat(prefix_width);
    let room = width.saturating_sub(prefix_width).max(1);
    for (index, row) in wrap("", body, room).into_iter().enumerate() {
        let lead = if index == 0 {
            prefix.to_owned()
        } else {
            indent.clone()
        };
        lines.push(Line::from(vec![
            Span::styled(lead, prefix_style),
            Span::styled(row, body_style),
        ]));
    }
}

fn outcome_style(thread: &Thread) -> Style {
    match thread.status {
        _ if is_pending(thread) => paint(Role::Signal).add_modifier(Modifier::BOLD),
        ThreadStatus::Failed | ThreadStatus::MergeConflict | ThreadStatus::MergeBlocked => {
            paint(Role::Failed).add_modifier(Modifier::BOLD)
        }
        ThreadStatus::Closed => paint(Role::Muted),
        _ if thread.status.is_active() => paint(Role::Working),
        _ => paint(Role::Info),
    }
}

/// The routing note under a thread (`/explain N`): why, and each ledger entry.
fn explanation_lines(thread: &Thread, app: &App) -> Vec<String> {
    let mut notes = Vec::new();
    if !thread.reason.is_empty() {
        notes.push(format!("why: {}", sanitize_single_line(&thread.reason)));
    }
    match app.explanations.get(&thread.id) {
        Some(entries) => notes.extend(entries.iter().flat_map(ledger_notes)),
        None => notes.push("loading the routing explanation…".to_owned()),
    }
    notes
}

fn ledger_notes(entry: &LedgerEntry) -> Vec<String> {
    match entry {
        LedgerEntry::Decision {
            decision,
            sticky,
            shadowed,
            ..
        } => {
            let stage = match decision.stage {
                Stage::Prerouter => "prerouter",
                Stage::Classifier => "classifier",
            };
            let mut notes = vec![format!(
                "stage: {stage} · rule: {}",
                sanitize_single_line(&decision.rule)
            )];
            if *shadowed {
                notes.push("confirm-first: held for confirmation".to_owned());
            }
            if let Some(classification) = &decision.classification {
                let kind = match classification.classifier {
                    ClassifierKind::Jev => "jev",
                    ClassifierKind::Fallback => "fallback",
                };
                notes.push(format!(
                    "classifier: {kind} · p(read) {:.2} · action: {} · target: {}",
                    classification.is_read,
                    top_probabilities(&classification.action),
                    top_probabilities(&classification.target),
                ));
            }
            if let Some(sticky) = sticky {
                notes.push(format!("sticky: {}", sticky.agent));
            }
            notes
        }
        LedgerEntry::Correction { correction, .. } => vec![match correction {
            Correction::Confirm => "correction: confirmed".to_owned(),
            Correction::Redirect { target } => format!("correction: redirected → {target}"),
            Correction::Close => "correction: closed".to_owned(),
        }],
    }
}

fn top_probabilities(map: &BTreeMap<String, f64>) -> String {
    let mut pairs: Vec<(&String, &f64)> = map.iter().collect();
    pairs.sort_by(|left, right| right.1.total_cmp(left.1).then_with(|| left.0.cmp(right.0)));
    pairs
        .into_iter()
        .take(3)
        .map(|(name, probability)| format!("{name} {probability:.2}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Formats a non-negative duration in seconds (`4.5s` under a minute, `1m05s` above).
pub fn format_duration(seconds: f64) -> String {
    let seconds = seconds.max(0.0);
    if seconds < 60.0 {
        format!("{seconds:.1}s")
    } else {
        let total = seconds.floor() as u64;
        let minutes = total / 60;
        let remainder = total % 60;
        format!("{minutes}m{remainder:02}s")
    }
}

/// Local wall-clock `HH:MM:SS` for an epoch-seconds timestamp.
pub fn format_clock(timestamp: f64) -> String {
    let seconds = timestamp.floor() as libc::time_t;
    // SAFETY: `tm` is plain data; `localtime_r` fills it from `seconds`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    unsafe { libc::localtime_r(&seconds, &mut tm) };
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn format_routed(
    classifier: &str,
    intent: &str,
    target: Option<&str>,
    confidence: Option<f64>,
) -> String {
    match (target, confidence) {
        (Some(target), Some(confidence)) => {
            format!("{classifier}: {intent} → {target} ({confidence:.2})")
        }
        (Some(target), None) => format!("{classifier}: {intent} → {target}"),
        (None, Some(confidence)) => format!("{classifier}: {intent} ({confidence:.2})"),
        (None, None) => format!("{classifier}: {intent}"),
    }
}

/// Compact 1-line flow breadcrumb shown under `> <user text>`, with live ticking timer while
/// active and final duration once completed.
pub fn breadcrumb(thread: &Thread, now: f64) -> String {
    let elapsed = if thread.status.is_active() {
        format!("{}…", format_duration(now - thread.created_at))
    } else {
        let end = thread
            .events
            .last()
            .map_or(thread.updated_at, |event| event.at);
        format_duration(end - thread.created_at)
    };
    if thread.events.is_empty() {
        let status = serde_json::to_value(thread.status)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let summary = match (&thread.fork, &thread.target) {
            (Some(fork), _) => format!("{status} → {}", fork.fork_agent),
            (None, Some(target)) => format!("{status} → {target}"),
            (None, None) => status,
        };
        return format!("#{}  [{elapsed}] {summary}", thread.id);
    }
    let has_routed = thread
        .events
        .iter()
        .any(|event| matches!(event.kind, ThreadEventKind::Routed { .. }));
    let has_resolved = thread
        .events
        .iter()
        .any(|event| matches!(event.kind, ThreadEventKind::DecisionResolved { .. }));
    let has_spawned = thread
        .events
        .iter()
        .any(|event| matches!(event.kind, ThreadEventKind::Spawned { .. }));
    let has_merged = thread
        .events
        .iter()
        .any(|event| matches!(event.kind, ThreadEventKind::Merged { .. }));
    let has_terminal = thread.events.iter().any(|event| {
        matches!(
            event.kind,
            ThreadEventKind::Answered { .. }
                | ThreadEventKind::Spawned { .. }
                | ThreadEventKind::Merged { .. }
                | ThreadEventKind::MergeBlocked { .. }
                | ThreadEventKind::Failed { .. }
                | ThreadEventKind::DecisionResolved { .. }
        )
    });
    let mut segments: Vec<String> = Vec::new();
    for event in &thread.events {
        match &event.kind {
            ThreadEventKind::Queued => {
                if !has_routed {
                    segments.push("queued".to_owned());
                }
            }
            ThreadEventKind::Routed {
                classifier,
                intent,
                target,
                confidence,
            } => segments.push(format_routed(
                classifier,
                intent,
                target.as_deref(),
                *confidence,
            )),
            ThreadEventKind::AwaitingDecision { kind } => {
                if !has_resolved {
                    segments.push(format!("awaiting {kind}"));
                }
            }
            ThreadEventKind::DecisionResolved { choice, target } => {
                match (choice.as_str(), target.as_deref()) {
                    ("redirected", Some(agent)) => segments.push(format!("redirected → {agent}")),
                    _ => segments.push(choice.clone()),
                }
            }
            ThreadEventKind::Started {
                kind,
                agent,
                model,
                fallback,
                ..
            } => {
                let model_suffix = model
                    .as_deref()
                    .map(|model| format!(" ({model})"))
                    .unwrap_or_default();
                let segment = match kind.as_str() {
                    "qa-fork" | "change-fork" => format!("fork {agent}{model_suffix}"),
                    "ask" if fallback.is_some() => {
                        format!("fork fallback → ask {agent}{model_suffix}")
                    }
                    "ask" => format!("ask {agent}{model_suffix}"),
                    "spawn-job" if has_spawned => "spawn-job".to_owned(),
                    "spawn-job" => format!("spawn-job {agent}{model_suffix}"),
                    "ide-job" => format!("ide-job {agent}{model_suffix}"),
                    "send" => format!("send {agent}{model_suffix}"),
                    other => format!("{other} {agent}{model_suffix}"),
                };
                segments.push(segment);
            }
            ThreadEventKind::Spawned { agent, model, tags } => {
                let tags_suffix = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", tags.join(", "))
                };
                let model_suffix = model
                    .as_deref()
                    .map(|model| format!(" ({model})"))
                    .unwrap_or_default();
                segments.push(format!("{agent}{tags_suffix}{model_suffix}"));
            }
            ThreadEventKind::Answered { .. } => segments.push("answered".to_owned()),
            ThreadEventKind::MergeQueued { parent, .. } => {
                if !has_merged {
                    segments.push(format!("merge queued → {parent}"));
                }
            }
            ThreadEventKind::Merged { parent, .. } => segments.push(format!("merged → {parent}")),
            ThreadEventKind::MergeBlocked { .. } => segments.push("merge blocked".to_owned()),
            ThreadEventKind::Stopped { .. } => {
                if !has_terminal {
                    segments.push("stopped".to_owned());
                }
            }
            ThreadEventKind::Failed { .. } => segments.push("failed".to_owned()),
        }
    }
    format!("#{}  [{elapsed}] {}", thread.id, segments.join(" → "))
}

/// Seconds elapsed since the previous recorded event (or `thread.created_at` for the first).
fn event_delta(thread: &Thread, index: usize) -> f64 {
    let event = &thread.events[index];
    let previous_at = if index == 0 {
        thread.created_at
    } else {
        thread.events[index - 1].at
    };
    (event.at - previous_at).max(0.0)
}

/// Expanded step-by-step timeline for `/trace [N|all]`, with wall-clock time, inter-event delta,
/// and per-step / live running durations.
pub fn trace_lines(thread: &Thread, now: f64) -> Vec<String> {
    if thread.events.is_empty() {
        return vec!["no events recorded for this thread".to_owned()];
    }
    let last_event_at = thread
        .events
        .last()
        .map_or(thread.created_at, |event| event.at);
    let mut started_at: BTreeMap<String, f64> = BTreeMap::new();
    let mut last_spawn_job_start: Option<f64> = None;
    let mut rows = Vec::with_capacity(thread.events.len());
    for (index, event) in thread.events.iter().enumerate() {
        let clock = format_clock(event.at);
        let delta = format_duration(event_delta(thread, index));
        let later_events = &thread.events[index + 1..];
        let detail = match &event.kind {
            ThreadEventKind::Queued => {
                if later_events.is_empty() && thread.status.is_active() {
                    format!("queued  [{} running]", format_duration(now - last_event_at))
                } else {
                    "queued".to_owned()
                }
            }
            ThreadEventKind::Routed {
                classifier,
                intent,
                target,
                confidence,
            } => format!(
                "routed  {}",
                format_routed(classifier, intent, target.as_deref(), *confidence)
            ),
            ThreadEventKind::AwaitingDecision { kind } => {
                let waiting = thread.status.is_active()
                    && !later_events.iter().any(|later| {
                        matches!(
                            later.kind,
                            ThreadEventKind::DecisionResolved { .. }
                                | ThreadEventKind::Failed { .. }
                        )
                    });
                if waiting {
                    format!(
                        "awaiting {kind}  [{} running]",
                        format_duration(now - last_event_at)
                    )
                } else {
                    format!("awaiting {kind}")
                }
            }
            ThreadEventKind::DecisionResolved { choice, target } => match target.as_deref() {
                Some(agent) => format!("decision  {choice} → {agent}"),
                None => format!("decision  {choice}"),
            },
            ThreadEventKind::Started {
                kind,
                agent,
                parent,
                model,
                fallback,
            } => {
                started_at.insert(agent.clone(), event.at);
                if kind == "spawn-job" {
                    last_spawn_job_start = Some(event.at);
                }
                let parent_part = parent
                    .as_deref()
                    .map(|parent| format!(" (of {parent})"))
                    .unwrap_or_default();
                let model_part = model
                    .as_deref()
                    .map(|model| format!(" ({model})"))
                    .unwrap_or_default();
                let fallback_part = fallback
                    .as_deref()
                    .map(|fallback| format!(" · fallback: {}", sanitize_single_line(fallback)))
                    .unwrap_or_default();
                let ended_later = later_events.iter().any(|later| match &later.kind {
                    ThreadEventKind::Answered { agent: other, .. }
                    | ThreadEventKind::Stopped { agent: other, .. } => other == agent,
                    ThreadEventKind::Spawned { .. } if kind == "spawn-job" => true,
                    ThreadEventKind::Merged { fork, .. } if fork == agent => true,
                    ThreadEventKind::Failed { .. } => true,
                    _ => false,
                });
                let running_part = if kind != "send" && !ended_later && thread.status.is_active() {
                    format!("  [{} running]", format_duration(now - last_event_at))
                } else {
                    String::new()
                };
                format!(
                    "started  {kind} {agent}{parent_part}{model_part}{fallback_part}{running_part}"
                )
            }
            ThreadEventKind::Spawned { agent, model, tags } => {
                let tags_part = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", tags.join(", "))
                };
                let model_part = model
                    .as_deref()
                    .map(|model| format!(" ({model})"))
                    .unwrap_or_default();
                let duration_part = last_spawn_job_start
                    .map(|start| format!("  [{}]", format_duration(event.at - start)))
                    .unwrap_or_default();
                format!("spawned  {agent}{tags_part}{model_part}{duration_part}")
            }
            ThreadEventKind::Answered { agent, model } => {
                let model_part = model
                    .as_deref()
                    .map(|model| format!(" ({model})"))
                    .unwrap_or_default();
                let duration_part = started_at
                    .get(agent)
                    .map(|start| format!("  [{}]", format_duration(event.at - start)))
                    .unwrap_or_default();
                format!("answered  {agent}{model_part}{duration_part}")
            }
            ThreadEventKind::MergeQueued { fork, parent } => {
                let waiting = thread.status.is_active()
                    && !later_events.iter().any(|later| {
                        matches!(
                            later.kind,
                            ThreadEventKind::Merged { .. }
                                | ThreadEventKind::MergeBlocked { .. }
                                | ThreadEventKind::Failed { .. }
                        )
                    });
                if waiting {
                    format!(
                        "merge-queued  {fork} → {parent}  [{} running]",
                        format_duration(now - last_event_at)
                    )
                } else {
                    format!("merge-queued  {fork} → {parent}")
                }
            }
            ThreadEventKind::Merged { fork, parent } => {
                let duration_part = started_at
                    .get(fork)
                    .map(|start| format!("  [{}]", format_duration(event.at - start)))
                    .unwrap_or_default();
                format!("merged  {fork} → {parent}{duration_part}")
            }
            ThreadEventKind::MergeBlocked { reason } => {
                format!("merge-blocked  {}", sanitize_single_line(reason))
            }
            ThreadEventKind::Stopped {
                agent,
                worktree_removed,
            } => {
                let worktree_part = if *worktree_removed {
                    " (worktree removed)"
                } else {
                    ""
                };
                let duration_part = started_at
                    .get(agent)
                    .map(|start| format!("  [{}]", format_duration(event.at - start)))
                    .unwrap_or_default();
                format!("stopped  {agent}{worktree_part}{duration_part}")
            }
            ThreadEventKind::Failed { reason } => {
                format!("failed  {}", sanitize_single_line(reason))
            }
        };
        rows.push(format!("{clock}  {delta:>6}  {detail}"));
    }
    rows
}

/// One inline lifecycle milestone row under a chat turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MilestoneLine {
    pub prefix: String,
    pub body: String,
    pub role: Role,
}

fn format_model_suffix(model: Option<&str>) -> String {
    model.map(|model| format!(" ({model})")).unwrap_or_default()
}

fn finished_milestone(started_at: f64, ended_at: f64, body: String, role: Role) -> MilestoneLine {
    let clock = format_clock(started_at);
    let duration = format_duration(ended_at - started_at);
    MilestoneLine {
        prefix: format!("{CONTINUATION}{clock}  {duration:>6}  "),
        body,
        role,
    }
}

fn active_milestone(started_at: f64, now: f64, body: String, role: Role) -> MilestoneLine {
    let clock = format_clock(started_at);
    let duration = format!("{}…", format_duration(now - started_at));
    MilestoneLine {
        prefix: format!("{CONTINUATION}{clock}  {duration:>6}  "),
        body,
        role,
    }
}

enum OpenPhase {
    Queued {
        started_at: f64,
    },
    AwaitingDecision {
        started_at: f64,
        kind: String,
    },
    Started {
        started_at: f64,
        kind: String,
        agent: String,
        parent: Option<String>,
        model: Option<String>,
        fallback: Option<String>,
    },
    MergeQueued {
        started_at: f64,
        fork: String,
        parent: String,
    },
}

impl OpenPhase {
    fn started_at(&self) -> f64 {
        match self {
            Self::Queued { started_at }
            | Self::AwaitingDecision { started_at, .. }
            | Self::Started { started_at, .. }
            | Self::MergeQueued { started_at, .. } => *started_at,
        }
    }

    fn into_label(self) -> (f64, String, Role) {
        match self {
            Self::Queued { started_at } => (started_at, "… queued".to_owned(), Role::Signal),
            Self::AwaitingDecision { started_at, kind } => {
                (started_at, format!("? awaiting {kind}"), Role::Signal)
            }
            Self::Started {
                started_at,
                kind,
                agent,
                parent,
                model,
                fallback,
            } => {
                let model_part = format_model_suffix(model.as_deref());
                let body = match kind.as_str() {
                    "qa-fork" | "change-fork" => match parent.as_deref() {
                        Some(parent) => format!("⑂ fork {parent} → {agent}{model_part}"),
                        None => format!("⑂ fork {agent}{model_part}"),
                    },
                    "ask" if fallback.is_some() => format!(
                        "▸ ask {agent}{model_part} (fallback: {})",
                        sanitize_single_line(fallback.as_deref().unwrap_or_default())
                    ),
                    _ => format!("▸ {kind} {agent}{model_part}"),
                };
                (started_at, body, Role::Working)
            }
            Self::MergeQueued {
                started_at,
                fork,
                parent,
            } => (
                started_at,
                format!("… merge queued {fork} → {parent}"),
                Role::Signal,
            ),
        }
    }
}

fn flush_open_phase(
    open: &mut Option<OpenPhase>,
    ended_at: f64,
    cursor_at: &mut f64,
    rows: &mut Vec<MilestoneLine>,
) {
    let Some(phase) = open.take() else {
        return;
    };
    if matches!(phase, OpenPhase::Queued { .. }) {
        return;
    }
    let (started_at, body, role) = phase.into_label();
    rows.push(finished_milestone(started_at, ended_at, body, role));
    *cursor_at = ended_at.max(*cursor_at);
}

/// Sequential inline lifecycle phases rendered under a turn when `show_events` is on.
/// Partitions the thread timeline from `thread.created_at` to the final event (or `now` while
/// active) with exact per-phase durations and zero hidden gaps.
pub fn inline_milestone_lines(thread: &Thread, now: f64) -> Vec<MilestoneLine> {
    if thread.events.is_empty() {
        return Vec::new();
    }
    let mut cursor_at = thread.created_at;
    let mut open: Option<OpenPhase> = None;
    let mut rows = Vec::new();

    for event in &thread.events {
        match &event.kind {
            ThreadEventKind::Queued => {
                if open.is_none() {
                    open = Some(OpenPhase::Queued {
                        started_at: cursor_at,
                    });
                }
            }
            ThreadEventKind::Routed {
                classifier,
                intent,
                target,
                confidence,
            } => {
                flush_open_phase(&mut open, event.at, &mut cursor_at, &mut rows);
                let detail = format_routed(classifier, intent, target.as_deref(), *confidence);
                rows.push(finished_milestone(
                    cursor_at,
                    event.at,
                    format!("⚡ routed ({detail})"),
                    Role::Muted,
                ));
                cursor_at = event.at.max(cursor_at);
            }
            ThreadEventKind::AwaitingDecision { kind } => {
                flush_open_phase(&mut open, event.at, &mut cursor_at, &mut rows);
                open = Some(OpenPhase::AwaitingDecision {
                    started_at: cursor_at,
                    kind: kind.clone(),
                });
            }
            ThreadEventKind::DecisionResolved { choice, target } => {
                let started_at = match open.take() {
                    Some(
                        OpenPhase::AwaitingDecision { started_at, .. }
                        | OpenPhase::Queued { started_at },
                    ) => started_at,
                    Some(other) => {
                        open = Some(other);
                        flush_open_phase(&mut open, event.at, &mut cursor_at, &mut rows);
                        cursor_at
                    }
                    None => cursor_at,
                };
                let (body, role) = match choice.as_str() {
                    "cancelled" => ("■ cancelled".to_owned(), Role::Muted),
                    "redirected" => match target.as_deref() {
                        Some(agent) => (format!("✓ redirected → {agent}"), Role::Info),
                        None => ("✓ redirected".to_owned(), Role::Info),
                    },
                    _ => match target.as_deref() {
                        Some(agent) => (format!("✓ {choice} → {agent}"), Role::Info),
                        None => (format!("✓ {choice}"), Role::Info),
                    },
                };
                rows.push(finished_milestone(started_at, event.at, body, role));
                cursor_at = event.at.max(cursor_at);
            }
            ThreadEventKind::Started {
                kind,
                agent,
                parent,
                model,
                fallback,
            } => {
                flush_open_phase(&mut open, event.at, &mut cursor_at, &mut rows);
                if kind == "send" {
                    let model_part = format_model_suffix(model.as_deref());
                    rows.push(finished_milestone(
                        cursor_at,
                        event.at,
                        format!("→ sent to {agent}{model_part}"),
                        Role::Info,
                    ));
                    cursor_at = event.at.max(cursor_at);
                } else {
                    open = Some(OpenPhase::Started {
                        started_at: cursor_at,
                        kind: kind.clone(),
                        agent: agent.clone(),
                        parent: parent.clone(),
                        model: model.clone(),
                        fallback: fallback.clone(),
                    });
                }
            }
            ThreadEventKind::Spawned { agent, model, tags } => {
                let tags_part = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", tags.join(", "))
                };
                let model_part = format_model_suffix(model.as_deref());
                let body = format!("+ spawned {agent}{tags_part}{model_part}");
                let started_at = match open.take() {
                    Some(OpenPhase::Started {
                        started_at, kind, ..
                    }) if kind == "spawn-job" => started_at,
                    Some(OpenPhase::Queued { started_at }) => started_at,
                    Some(other) => {
                        open = Some(other);
                        flush_open_phase(&mut open, event.at, &mut cursor_at, &mut rows);
                        cursor_at
                    }
                    None => cursor_at,
                };
                rows.push(finished_milestone(started_at, event.at, body, Role::Info));
                cursor_at = event.at.max(cursor_at);
            }
            ThreadEventKind::Answered { agent, model } => {
                match open.take() {
                    Some(OpenPhase::Started {
                        started_at,
                        kind,
                        agent: started_agent,
                        parent,
                        model: started_model,
                        fallback,
                    }) if started_agent == *agent => {
                        let model_part =
                            format_model_suffix(model.as_deref().or(started_model.as_deref()));
                        let body = match kind.as_str() {
                            "qa-fork" | "change-fork" => match parent.as_deref() {
                                Some(parent) => format!("✓ fork {parent} → {agent}{model_part}"),
                                None => format!("✓ {kind} {agent}{model_part}"),
                            },
                            "ask" if fallback.is_some() => format!(
                                "✓ ask {agent}{model_part} (fallback: {})",
                                sanitize_single_line(fallback.as_deref().unwrap_or_default())
                            ),
                            _ => format!("✓ {kind} {agent}{model_part}"),
                        };
                        rows.push(finished_milestone(started_at, event.at, body, Role::Info));
                    }
                    other => {
                        open = other;
                        flush_open_phase(&mut open, event.at, &mut cursor_at, &mut rows);
                        let model_part = format_model_suffix(model.as_deref());
                        rows.push(finished_milestone(
                            cursor_at,
                            event.at,
                            format!("✓ answered {agent}{model_part}"),
                            Role::Info,
                        ));
                    }
                }
                cursor_at = event.at.max(cursor_at);
            }
            ThreadEventKind::MergeQueued { fork, parent } => {
                flush_open_phase(&mut open, event.at, &mut cursor_at, &mut rows);
                open = Some(OpenPhase::MergeQueued {
                    started_at: cursor_at,
                    fork: fork.clone(),
                    parent: parent.clone(),
                });
            }
            ThreadEventKind::Merged { fork, parent } => {
                let started_at = match open.take() {
                    Some(
                        OpenPhase::MergeQueued { started_at, .. }
                        | OpenPhase::Queued { started_at },
                    ) => started_at,
                    Some(OpenPhase::Started {
                        started_at, agent, ..
                    }) if agent == *fork => started_at,
                    Some(other) => {
                        open = Some(other);
                        flush_open_phase(&mut open, event.at, &mut cursor_at, &mut rows);
                        cursor_at
                    }
                    None => cursor_at,
                };
                rows.push(finished_milestone(
                    started_at,
                    event.at,
                    format!("⇄ merged {fork} → {parent}"),
                    Role::Info,
                ));
                cursor_at = event.at.max(cursor_at);
            }
            ThreadEventKind::MergeBlocked { reason } => {
                let started_at = match open.take() {
                    Some(
                        OpenPhase::MergeQueued { started_at, .. }
                        | OpenPhase::Queued { started_at },
                    ) => started_at,
                    Some(other) => {
                        open = Some(other);
                        flush_open_phase(&mut open, event.at, &mut cursor_at, &mut rows);
                        cursor_at
                    }
                    None => cursor_at,
                };
                rows.push(finished_milestone(
                    started_at,
                    event.at,
                    format!("✗ merge blocked: {}", sanitize_single_line(reason)),
                    Role::Failed,
                ));
                cursor_at = event.at.max(cursor_at);
            }
            ThreadEventKind::Stopped {
                agent,
                worktree_removed,
            } => {
                flush_open_phase(&mut open, event.at, &mut cursor_at, &mut rows);
                let worktree_part = if *worktree_removed {
                    " (worktree removed)"
                } else {
                    ""
                };
                rows.push(finished_milestone(
                    cursor_at,
                    event.at,
                    format!("■ stopped {agent}{worktree_part}"),
                    Role::Muted,
                ));
                cursor_at = event.at.max(cursor_at);
            }
            ThreadEventKind::Failed { reason } => {
                let clean_reason = sanitize_single_line(reason);
                let (started_at, body) = match open.take() {
                    Some(OpenPhase::Started {
                        started_at,
                        kind,
                        agent,
                        ..
                    }) => (started_at, format!("✗ {kind} {agent}: {clean_reason}")),
                    Some(OpenPhase::AwaitingDecision { started_at, kind }) => {
                        (started_at, format!("✗ awaiting {kind}: {clean_reason}"))
                    }
                    Some(OpenPhase::MergeQueued {
                        started_at,
                        fork,
                        parent,
                    }) => (
                        started_at,
                        format!("✗ merge {fork} → {parent}: {clean_reason}"),
                    ),
                    Some(OpenPhase::Queued { started_at }) => {
                        (started_at, format!("✗ failed: {clean_reason}"))
                    }
                    None => (cursor_at, format!("✗ failed: {clean_reason}")),
                };
                rows.push(finished_milestone(started_at, event.at, body, Role::Failed));
                cursor_at = event.at.max(cursor_at);
            }
        }
    }

    if let Some(phase) = open {
        let ended_at = thread.updated_at.max(phase.started_at());
        let (started_at, body, role) = phase.into_label();
        if thread.status.is_active() {
            rows.push(active_milestone(started_at, now, body, role));
        } else {
            rows.push(finished_milestone(started_at, ended_at, body, role));
        }
    }

    rows
}

fn session_event_role(event: &SessionLifecycleEvent) -> Role {
    match event.kind.as_str() {
        "created" => Role::Info,
        "forked" | "respawned" => Role::Working,
        "exited" | "archive-failed" => Role::Failed,
        _ => Role::Muted,
    }
}

fn is_redundant_spawn_created(event: &SessionLifecycleEvent, threads: &[Thread]) -> bool {
    if event.kind != "created" {
        return false;
    }
    threads.iter().any(|thread| {
        thread.events.iter().any(|thread_event| {
            matches!(
                &thread_event.kind,
                ThreadEventKind::Spawned { agent, .. }
                    if agent == &event.agent
                        && thread_event.at >= event.at - 5.0
                        && thread_event.at <= event.at + 120.0
            )
        })
    })
}

enum TimelineEntry {
    Thread(usize),
    Session(usize),
}

/// Every transcript row at `width` columns, oldest entry first (threads interleaved
/// chronologically with standalone global session lifecycle events when `app.show_events` is on).
pub fn transcript_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let visible_sessions: Vec<usize> = if app.show_events {
        app.session_events
            .iter()
            .enumerate()
            .filter(|(_, event)| !is_redundant_spawn_created(event, &app.threads))
            .map(|(index, _)| index)
            .collect()
    } else {
        Vec::new()
    };
    if app.threads.is_empty() && visible_sessions.is_empty() {
        let muted = paint(Role::Muted);
        push_wrapped(
            &mut lines,
            "",
            "Type what you want done and press Enter: it is routed to the right agent, a Q&A or change fork, a new agent, or an IDE job.",
            width,
            muted,
        );
        push_wrapped(
            &mut lines,
            "",
            "F1 or /help shows every key and command.",
            width,
            muted,
        );
        return lines;
    }
    let mut timeline: Vec<(f64, u8, u64, TimelineEntry)> =
        Vec::with_capacity(app.threads.len() + visible_sessions.len());
    for (index, thread) in app.threads.iter().enumerate() {
        timeline.push((
            thread.created_at,
            0,
            thread.id,
            TimelineEntry::Thread(index),
        ));
    }
    for index in visible_sessions {
        let event = &app.session_events[index];
        timeline.push((event.at, 1, index as u64, TimelineEntry::Session(index)));
    }
    timeline.sort_by(|left, right| {
        left.0
            .total_cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
    });

    let user = paint(Role::Text).add_modifier(Modifier::BOLD);
    let note = paint(Role::Muted);
    let mut previous_was_session = false;
    for (position, (_, _, _, entry)) in timeline.into_iter().enumerate() {
        match entry {
            TimelineEntry::Thread(index) => {
                if position > 0 {
                    lines.push(Line::default());
                }
                let thread = &app.threads[index];
                for (row, text) in thread.text.lines().enumerate() {
                    let prefix = if row == 0 { PROMPT } else { CONTINUATION };
                    for wrapped in wrap(prefix, &sanitize_single_line(text), width) {
                        // The prompt in the accent, the operator's words crisp.
                        lines.push(match wrapped.strip_prefix(PROMPT) {
                            Some(rest) => Line::from(vec![
                                Span::styled(
                                    PROMPT,
                                    paint(Role::Accent).add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(rest.to_owned(), user),
                            ]),
                            None => Line::styled(wrapped, user),
                        });
                    }
                }
                push_wrapped(
                    &mut lines,
                    CONTINUATION,
                    &breadcrumb(thread, app.now),
                    width,
                    note,
                );
                if app.is_traced(thread.id) {
                    for text in trace_lines(thread, app.now) {
                        push_wrapped(&mut lines, NOTE_INDENT, &text, width, note);
                    }
                } else if app.show_events {
                    for milestone in inline_milestone_lines(thread, app.now) {
                        push_two_tone_wrapped(
                            &mut lines,
                            &milestone.prefix,
                            note,
                            &milestone.body,
                            paint(milestone.role),
                            width,
                        );
                    }
                }
                let style = outcome_style(thread);
                for text in outcome(thread) {
                    push_wrapped(&mut lines, CONTINUATION, &text, width, style);
                }
                if app.explained.contains(&thread.id) {
                    for text in explanation_lines(thread, app) {
                        push_wrapped(&mut lines, NOTE_INDENT, &text, width, note);
                    }
                }
                previous_was_session = false;
            }
            TimelineEntry::Session(index) => {
                if position > 0 && !previous_was_session {
                    lines.push(Line::default());
                }
                let event = &app.session_events[index];
                let prefix = format!("{CONTINUATION}{}  ·  ", format_clock(event.at));
                let body = sanitize_single_line(&lifecycle::describe_event(event));
                push_two_tone_wrapped(
                    &mut lines,
                    &prefix,
                    note,
                    &body,
                    paint(session_event_role(event)),
                    width,
                );
                previous_was_session = true;
            }
        }
    }
    lines
}

/// The input's rows at `width` columns (`> ` first, then indented), and the cursor's row and
/// column among them.
pub fn input_layout(text: &str, cursor: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    let prefix_width = PROMPT.chars().count();
    let room = width.saturating_sub(prefix_width).max(1);
    let mut rows = vec![PROMPT.to_owned()];
    let mut column = 0;
    let mut position = None;
    for (index, character) in text.chars().enumerate() {
        if index == cursor {
            position = Some((rows.len() - 1, prefix_width + column));
        }
        if character == '\n' {
            rows.push(CONTINUATION.to_owned());
            column = 0;
            continue;
        }
        if column == room {
            rows.push(CONTINUATION.to_owned());
            column = 0;
            if index == cursor {
                position = Some((rows.len() - 1, prefix_width));
            }
        }
        rows.last_mut()
            .expect("there is always a row")
            .push(character);
        column += 1;
    }
    let position = position.unwrap_or_else(|| {
        if column == room {
            rows.push(CONTINUATION.to_owned());
            (rows.len() - 1, prefix_width)
        } else {
            (rows.len() - 1, prefix_width + column)
        }
    });
    (rows, position)
}

pub fn render(app: &App, frame: &mut Frame) {
    let area = frame.area();
    if area.width < 30 || area.height < 14 {
        frame.render_widget(
            Paragraph::new("tx dispatch: terminal too small").style(paint(Role::Muted)),
            area,
        );
        return;
    }
    let card = app.pending().map(|thread| {
        (
            thread.id,
            card_question(thread),
            quote_lines(thread, usize::from(area.width.saturating_sub(2))),
            choices(thread),
        )
    });
    let card_rows = card.as_ref().map_or(0, |(_, _, quote, options)| {
        (quote.len() + options.len()) as u16 + 3
    });
    let [
        header_area,
        transcript_area,
        card_area,
        input_area,
        footer_area,
    ] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(card_rows),
        Constraint::Length(INPUT_ROWS + 2),
        Constraint::Length(1),
    ])
    .areas(area);

    render_transcript(app, frame, transcript_area);
    render_header(app, frame, header_area);
    if let Some((thread_id, question, quote, options)) = card {
        render_card(app, frame, card_area, thread_id, &question, &quote, &options);
    }
    render_input(app, frame, input_area);
    render_footer(app, frame, footer_area);
    if app.show_help {
        render_help(frame, area);
    }
}

fn render_header(app: &App, frame: &mut Frame, area: Rect) {
    let live = app.active_threads_count();
    let pending = app.pending_count();
    let mut spans = vec![
        Span::styled(
            " tx dispatch",
            paint(Role::Accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  │  ", paint(Role::Rule)),
        Span::styled(
            format!("{live} live"),
            if live > 0 {
                paint(Role::Working)
            } else {
                paint(Role::Muted)
            },
        ),
    ];
    if pending > 0 {
        spans.push(Span::styled("  ·  ", paint(Role::Rule)));
        spans.push(Span::styled(
            format!("{pending} awaiting you"),
            paint(Role::Signal).add_modifier(Modifier::BOLD),
        ));
    }
    if !app.show_events {
        spans.push(Span::styled("  ·  ", paint(Role::Rule)));
        spans.push(Span::styled("events: compact", paint(Role::Muted)));
    }
    if app.scroll_from_bottom > 0 {
        spans.push(Span::styled("  ·  ", paint(Role::Rule)));
        spans.push(Span::styled(
            "↑ scrolled — PgDn for newest",
            paint(Role::Info),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_transcript(app: &App, frame: &mut Frame, area: Rect) {
    let lines = transcript_lines(app, usize::from(area.width));
    let total = lines.len() as u16;
    let max_scroll = total.saturating_sub(area.height);
    app.max_scroll.set(max_scroll);
    let scroll = app.scroll_from_bottom.min(max_scroll);
    frame.render_widget(Paragraph::new(lines).scroll((max_scroll - scroll, 0)), area);
}

/// The pending thread's question, its cleanly numbered options, and a hint.
/// The line a decision is about, quoted for its card: `> "<line>"`, at most [`QUOTE_ROWS`] rows
/// at `width`, the last ending in `…` when it is cut.
pub fn quote_lines(thread: &Thread, width: usize) -> Vec<String> {
    let rows = wrap(
        "> ",
        &format!("\"{}\"", sanitize_single_line(&thread.text)),
        width,
    );
    if rows.len() <= QUOTE_ROWS {
        return rows;
    }
    let mut kept: Vec<String> = rows.into_iter().take(QUOTE_ROWS).collect();
    let last = kept.last_mut().expect("QUOTE_ROWS is not zero");
    let room = width.saturating_sub(1);
    *last = last
        .chars()
        .take(room)
        .collect::<String>()
        .trim_end()
        .to_owned();
    last.push('…');
    kept
}

fn render_card(
    app: &App,
    frame: &mut Frame,
    area: Rect,
    thread_id: crate::types::DispatchId,
    question: &str,
    quote: &[String],
    options: &[Choice],
) {
    let answering_this = app.answering == Some(thread_id);
    let max_option = options.len();
    let mut lines: Vec<Line> = quote
        .iter()
        .map(|row| Line::styled(row.clone(), paint(Role::Text)))
        .collect();
    lines.extend(options.iter().enumerate().map(|(index, option)| {
        Line::from(vec![
            Span::styled(
                format!("{}  ", index + 1),
                paint(Role::Accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(option.label.clone(), paint(Role::Text)),
        ])
    }));
    let position_info = app.decision_position();
    let multi = matches!(position_info, Some((_, count)) if count > 1);
    let hint = if answering_this {
        format!("Answering #{thread_id} in input box below · Enter sends · Esc cancels")
    } else if multi {
        format!(
            "Press 1-{max_option} on empty input · Tab / Shift+Tab next question · typing sends new message"
        )
    } else {
        format!("Press 1-{max_option} on empty input · typing below sends a new chat message")
    };
    lines.push(Line::styled(hint, paint(Role::Muted)));

    let border_style = if answering_this {
        paint(Role::Working)
    } else {
        paint(Role::Rule)
    };
    let title_style = if answering_this {
        paint(Role::Working).add_modifier(Modifier::BOLD)
    } else {
        paint(Role::Signal).add_modifier(Modifier::BOLD)
    };
    let title = match position_info {
        Some((position, count)) if count > 1 => Line::from(vec![
            Span::styled(
                format!(" Decision {position}/{count} · {question} "),
                title_style,
            ),
            Span::styled(
                format!("· 1-{max_option} answer · Tab next "),
                paint(Role::Muted),
            ),
        ]),
        _ => Line::from(vec![
            Span::styled(format!(" Decision · {question} "), title_style),
            Span::styled(
                format!("· press 1-{max_option} to answer "),
                paint(Role::Muted),
            ),
        ]),
    };

    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(title),
        ),
        area,
    );
}

fn render_input(app: &App, frame: &mut Frame, area: Rect) {
    let answering_thread = app.answering_thread();
    let (border_style, prompt_style, title, placeholder) = if let Some(thread) = answering_thread {
        let header = app
            .answering_header()
            .unwrap_or_else(|| format!("Answering #{}", thread.id));
        (
            paint(Role::Working),
            paint(Role::Working).add_modifier(Modifier::BOLD),
            Line::from(vec![
                Span::styled(
                    format!(" {header} "),
                    paint(Role::Working).add_modifier(Modifier::BOLD),
                ),
                Span::styled("· Enter sends · Esc cancels ", paint(Role::Muted)),
            ]),
            format!("Speak or type your answer to #{}, then Enter…", thread.id),
        )
    } else if let Some(thread) = app.pending() {
        let max_option = choices(thread).len();
        (
            paint(Role::Accent),
            paint(Role::Accent).add_modifier(Modifier::BOLD),
            Line::from(vec![
                Span::styled(
                    " Message ",
                    paint(Role::Accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled("· ", paint(Role::Muted)),
                Span::styled(
                    format!("1-{max_option} answer #{} ", thread.id),
                    paint(Role::Signal),
                ),
                Span::styled("· Enter sends ", paint(Role::Muted)),
            ]),
            INPUT_PLACEHOLDER_CHAT.to_owned(),
        )
    } else {
        (
            paint(Role::Accent),
            paint(Role::Accent).add_modifier(Modifier::BOLD),
            Line::from(vec![
                Span::styled(
                    " Message ",
                    paint(Role::Accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled("· Enter sends · Alt+Enter newline ", paint(Role::Muted)),
            ]),
            INPUT_PLACEHOLDER_CHAT.to_owned(),
        )
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(title);

    let buffer = &app.input;
    let inner_width = usize::from(area.width.saturating_sub(2));
    let (rows, (cursor_row, cursor_column)) =
        input_layout(&buffer.text, buffer.cursor, inner_width);
    let first_shown = (cursor_row + 1).saturating_sub(usize::from(INPUT_ROWS));
    let lines: Vec<Line> = if buffer.is_empty() {
        wrap(PROMPT, &placeholder, inner_width)
            .into_iter()
            .take(usize::from(INPUT_ROWS))
            .enumerate()
            .map(|(index, row)| {
                if index == 0 {
                    Line::from(vec![
                        Span::styled(PROMPT, prompt_style),
                        Span::styled(row[PROMPT.len()..].to_owned(), paint(Role::Muted)),
                    ])
                } else {
                    Line::styled(row, paint(Role::Muted))
                }
            })
            .collect()
    } else {
        rows.into_iter()
            .skip(first_shown)
            .take(usize::from(INPUT_ROWS))
            .enumerate()
            .map(|(index, row)| {
                if index + first_shown == 0 {
                    Line::from(vec![
                        Span::styled(PROMPT, prompt_style),
                        Span::styled(row[PROMPT.len()..].to_owned(), paint(Role::Text)),
                    ])
                } else {
                    Line::styled(row, paint(Role::Text))
                }
            })
            .collect()
    };
    frame.render_widget(Paragraph::new(lines).block(block), area);
    let x = area.x + 1 + cursor_column as u16;
    let y = area.y + 1 + (cursor_row - first_shown) as u16;
    frame.set_cursor_position(Position::new(
        x.min(area.x + area.width.saturating_sub(2)),
        y,
    ));
}

fn render_footer(app: &App, frame: &mut Frame, area: Rect) {
    let keys = if app.answering_thread().is_some() {
        KEYS_ANSWERING
    } else if matches!(app.decision_position(), Some((_, count)) if count > 1) {
        KEYS_PENDING_MULTI
    } else if app.pending().is_some() {
        KEYS_PENDING_SINGLE
    } else {
        KEYS_INPUT
    };
    let keys = Span::styled(keys, paint(Role::Muted));
    let line = match (&app.notice, &app.last_ack) {
        (Some(notice), _) => Line::from(vec![
            Span::styled(
                format!(" ! {notice} "),
                paint(Role::Failed).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", paint(Role::Rule)),
            keys,
        ]),
        (None, Some(ack)) => Line::from(vec![
            Span::styled(
                format!(" {ack} "),
                paint(Role::Working).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", paint(Role::Rule)),
            keys,
        ]),
        (None, None) => Line::from(vec![Span::raw(" "), keys]),
    };
    frame.render_widget(Paragraph::new(line), area);
}

/// The centered keyboard shortcuts overlay.
fn render_help(frame: &mut Frame, area: Rect) {
    let key_width = SHORTCUTS
        .iter()
        .flat_map(|(_, bindings)| bindings.iter())
        .map(|(keys, _)| keys.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    // No blank lines between groups: the whole table fits the 31-row popup.
    for (group, bindings) in SHORTCUTS.iter() {
        lines.push(Line::styled(
            *group,
            paint(Role::Accent).add_modifier(Modifier::BOLD),
        ));
        for (keys, description) in bindings.iter() {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {keys:<key_width$}  "),
                    paint(Role::Text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(*description, paint(Role::Muted)),
            ]));
        }
    }
    let width = (lines.iter().map(Line::width).max().unwrap_or(0) as u16 + 4).min(area.width);
    let height = (lines.len() as u16 + 2).min(area.height);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(paint(Role::RuleActive))
                .title(Span::styled(
                    " Keyboard Shortcuts · Esc or F1 closes ",
                    paint(Role::Accent).add_modifier(Modifier::BOLD),
                )),
        ),
        popup,
    );
}

/// Renders a ratatui [`Buffer`] to plain text lines for snapshot assertions.
pub fn buffer_text(buffer: &Buffer) -> String {
    let area = buffer.area;
    let mut output = String::new();
    for y in area.y..area.y + area.height {
        let mut row = String::new();
        let mut x = area.x;
        while x < area.x + area.width {
            if let Some(cell) = buffer.cell((x, y)) {
                let symbol = cell.symbol();
                row.push_str(symbol);
                let step = u16::try_from(Span::raw(symbol).width().max(1)).unwrap_or(1);
                x = x.saturating_add(step);
            } else {
                x += 1;
            }
        }
        output.push_str(row.trim_end());
        output.push('\n');
    }
    output
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tui::app::tests::{change_fork, sample_thread};
    use crate::types::{Action, Classification, Decision};

    fn render_snapshot(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
        terminal
            .draw(|frame| render(app, frame))
            .expect("draw frame");
        buffer_text(terminal.backend().buffer())
    }

    fn cursor(app: &App, width: u16, height: u16) -> (u16, u16) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
        terminal
            .draw(|frame| render(app, frame))
            .expect("draw frame");
        let position = terminal.get_cursor_position().unwrap();
        (position.x, position.y)
    }

    fn check_snapshot(name: &str, text: &str) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
        }
        let expected = std::fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!("{}: {error} (UPDATE_SNAPSHOTS=1 writes it)", path.display())
        });
        assert_eq!(
            text, expected,
            "snapshot {name} (UPDATE_SNAPSHOTS=1 rewrites it)"
        );
    }

    fn conversation() -> App {
        let mut app = App::new(1_000.0);
        let mut spawn = sample_thread(2, ThreadStatus::AwaitingApproval, None);
        spawn.text = "start an agent for rate limiting".to_owned();
        spawn.action = Some(Action::Spawn {
            name: "add-rate-limiting".to_owned(),
            project: Some("backend".to_owned()),
            cwd: Some("/src/backend".into()),
        });
        let mut sent = sample_thread(1, ThreadStatus::Sent, Some("alpha"));
        sent.text = "make retry exponential".to_owned();
        let mut answered = sample_thread(3, ThreadStatus::Answered, Some("beta"));
        answered.text = "what is the timeout?".to_owned();
        answered.answer = Some("Timeout defaults to 30s (config.rs).".to_owned());
        let mut fork = change_fork(4, false);
        fork.text = "add jitter while alpha is busy".to_owned();
        app.set_threads(vec![fork, answered, spawn, sent]);
        app
    }

    #[test]
    fn empty_chat_shows_a_welcome_the_input_and_no_panels() {
        let app = App::new(1_000.0);
        let text = render_snapshot(&app, 100, 24);
        assert!(text.contains("tx dispatch"), "{text}");
        assert!(
            text.contains("Type what you want done and press Enter"),
            "{text}"
        );
        assert!(
            text.contains("> Type or speak what you want done…"),
            "{text}"
        );
        assert!(text.contains("F1 help"), "{text}");
        assert!(text.contains("┌ Message · Enter sends"), "{text}");
        for gone in [
            "Live Threads",
            "Thread Detail",
            "Routing Explanation",
            "Inbox",
            "▸ 1.",
            "[INSERT]",
            "[NORMAL]",
        ] {
            assert!(!text.contains(gone), "{gone}: {text}");
        }
        assert_eq!(
            cursor(&app, 100, 24),
            (3, 17),
            "in the input, after the prompt"
        );
    }

    #[test]
    fn the_transcript_reads_oldest_first_with_the_choice_card_over_the_input() {
        let app = conversation();
        let text = render_snapshot(&app, 100, 34);
        check_snapshot("chat-100x34.txt", &text);
        let position = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {text}"))
        };
        assert!(position("> make retry exponential") < position("> start an agent"));
        assert!(position("> start an agent") < position("> what is the timeout?"));
        assert!(position("> what is the timeout?") < position("> add jitter"));
        assert!(text.contains("#1 · Sent to alpha."), "{text}");
        assert!(
            text.contains("#3 · Timeout defaults to 30s (config.rs)."),
            "{text}"
        );
        assert!(
            text.contains("#4 · Forked alpha → alpha-change-4 (busy)."),
            "{text}"
        );
        let card_top = text
            .lines()
            .position(|line| {
                line.contains("Decision · #2 · Start a new agent? · press 1-3 to answer")
            })
            .unwrap_or_else(|| panic!("{text}"));
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[card_top + 1].contains("│> \"start an agent for rate limiting\""),
            "the quoted line under the border: {text}"
        );
        assert!(
            lines[card_top + 2].contains("│1  Yes — spawn new session (via assistant)"),
            "{text}"
        );
        assert!(
            !text.contains("add-rate-limiting"),
            "the router's guessed name is never shown: {text}"
        );
        assert!(lines[card_top + 3].contains("│2  No — cancel"), "{text}");
        assert!(
            lines[card_top + 4].contains("│3  Other — answer in input box"),
            "{text}"
        );
        assert!(
            !text.contains("▸ 1."),
            "no fake ▸ selection cursor on decision options: {text}"
        );
        assert!(
            lines[card_top + 5].contains("Press 1-3 on empty input"),
            "{text}"
        );
        assert!(
            lines[card_top + 7].contains("Message · 1-3 answer #2 · Enter sends"),
            "the card sits right above the input with 1-N answer cue: {text}"
        );
        assert!(text.ends_with("F1 help\n"), "{text}");

        // Pressing 3 (Other) switches the input box into Answering #2 mode; Esc cancels cleanly.
        let mut answering = conversation();
        answering.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('3'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = render_snapshot(&answering, 100, 30);
        assert!(
            text.contains(
                "Answering #2: \"start an agent for rate limiting\" · Enter sends · Esc cancels"
            ),
            "{text}"
        );
        assert!(
            text.contains("> Speak or type your answer to #2, then Enter…"),
            "{text}"
        );
        assert!(text.ends_with("F1 help\n"), "{text}");

        answering.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Esc,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let back = render_snapshot(&answering, 100, 30);
        assert!(back.contains("Message · 1-3 answer #2 · Enter sends"), "{back}");
        assert!(!back.contains("Answering #2:"), "{back}");

        // Two decisions: K/M in the title, Tab cycles between pending questions.
        let mut two = conversation();
        two.upsert_thread(sample_thread(5, ThreadStatus::Confirming, Some("alpha")));
        let text = render_snapshot(&two, 110, 32);
        assert!(
            text.contains("Decision 2/2 · #5 · Confirm this write? · 1-3 answer · Tab next"),
            "{text}"
        );
        assert!(text.contains("1-3 answer #5"), "{text}");
        two.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Tab,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = render_snapshot(&two, 110, 32);
        assert!(
            text.contains("Decision 1/2 · #2 · Start a new agent? · 1-3 answer · Tab next"),
            "{text}"
        );
        assert!(text.contains("1-3 answer #2"), "{text}");

        // No pending thread: no card, normal Message title.
        let mut settled = conversation();
        settled.upsert_thread(sample_thread(2, ThreadStatus::Closed, None));
        let text = render_snapshot(&settled, 100, 30);
        assert!(!text.contains("Start a new agent?"), "{text}");
        assert!(text.contains("#2 · Closed."), "{text}");
        assert!(
            text.contains("Message · Enter sends · Alt+Enter newline"),
            "{text}"
        );
    }

    #[test]
    fn the_transcript_follows_the_newest_and_scrolls_back() {
        let mut app = App::new(1_000.0);
        app.set_threads(
            (1..=12)
                .map(|id| sample_thread(id, ThreadStatus::Sent, Some("alpha")))
                .collect(),
        );
        let text = render_snapshot(&app, 80, 20);
        assert!(text.contains("> task 12"), "{text}");
        assert!(!text.contains("> task 1\n"), "{text}");
        assert!(app.max_scroll.get() > 0);
        app.scroll(i32::from(app.max_scroll.get()));
        let text = render_snapshot(&app, 80, 20);
        assert!(text.contains("> task 1\n"), "{text}");
        assert!(!text.contains("> task 12"), "{text}");
        assert!(text.contains("↑ scrolled — PgDn for newest"), "{text}");
    }

    #[test]
    fn the_input_is_five_rows_wraps_and_keeps_the_cursor_in_view() {
        let mut app = App::new(1_000.0);
        app.input.set("first line\nsecond");
        let text = render_snapshot(&app, 40, 20);
        assert!(text.contains("│> first line"), "{text}");
        assert!(text.contains("│  second"), "{text}");
        assert_eq!(
            cursor(&app, 40, 20),
            (1 + 2 + 6, 14),
            "after `second`, row 2"
        );

        // 38 columns inside, 36 after the prompt: 80 characters wrap to 3 rows.
        let (rows, position) = input_layout(&"x".repeat(80), 80, 38);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1], format!("  {}", "x".repeat(36)));
        assert_eq!(position, (2, 2 + 8));
        let (rows, position) = input_layout(&"x".repeat(36), 36, 38);
        assert_eq!(
            (rows.len(), position),
            (2, (1, 2)),
            "a full row moves the cursor down"
        );
        let (_, position) = input_layout("ab\ncd", 3, 38);
        assert_eq!(position, (1, 2), "right after the newline");

        // Seven rows of text: the last five, with the cursor, are shown.
        app.input.set("1\n2\n3\n4\n5\n6\n7");
        let text = render_snapshot(&app, 40, 20);
        assert!(!text.contains("│> 1"), "{text}");
        assert!(text.contains("│  3") && text.contains("│  7"), "{text}");
        assert_eq!(cursor(&app, 40, 20).1, 12 + 5);
    }

    #[test]
    fn explain_adds_a_compact_routing_note_under_its_thread() {
        let mut app = conversation();
        app.explained.insert(1);
        let text = render_snapshot(&app, 110, 38);
        assert!(text.contains("    why: rule matched"), "{text}");
        assert!(text.contains("loading the routing explanation…"), "{text}");
        app.push_ledger_entry(LedgerEntry::Decision {
            id: 1,
            at: 980.0,
            line: "make retry exponential".to_owned(),
            cards: Vec::new(),
            sticky: None,
            decision: Decision {
                action: Action::Forward {
                    target: "alpha".to_owned(),
                },
                stage: Stage::Classifier,
                rule: "forward p=0.96".to_owned(),
                classification: Some(Classification {
                    classifier: ClassifierKind::Jev,
                    is_read: 0.04,
                    action: BTreeMap::from([("existing_agent".to_owned(), 0.97)]),
                    target: BTreeMap::from([("alpha".to_owned(), 0.96)]),
                    spawn_project: BTreeMap::new(),
                    spawn_effort: 2.0,
                }),
            },
            shadowed: true,
        });
        let text = render_snapshot(&app, 110, 38);
        assert!(
            text.contains("stage: classifier · rule: forward p=0.96"),
            "{text}"
        );
        assert!(text.contains("classifier: jev · p(read) 0.04"), "{text}");
        assert!(
            text.contains("confirm-first: held for confirmation"),
            "{text}"
        );
    }

    #[test]
    fn wrapping_breaks_at_spaces_and_splits_only_long_words() {
        assert_eq!(wrap("> ", "", 10), ["> "]);
        assert_eq!(
            wrap("  ", "one two three four", 12),
            ["  one two", "  three four"]
        );
        assert_eq!(wrap("", "abcdefghij kl", 4), ["abcd", "efgh", "ij", "kl"]);
        assert_eq!(
            wrap(" ", "or type no, <agent>", 12),
            [" or type no,", " <agent>"]
        );
    }

    #[test]
    fn help_overlay_lists_every_binding_centered() {
        let mut app = conversation();
        app.show_help = true;
        let text = render_snapshot(&app, 110, 34);
        assert!(
            text.contains("Keyboard Shortcuts · Esc or F1 closes"),
            "{text}"
        );
        for (_, bindings) in SHORTCUTS {
            for (keys, description) in bindings.iter() {
                assert!(text.contains(keys), "{keys}: {text}");
                assert!(text.contains(description), "{description}: {text}");
            }
        }
        let title_row = text
            .lines()
            .find(|line| line.contains("Keyboard Shortcuts"))
            .unwrap();
        let characters: Vec<char> = title_row.chars().collect();
        let left = characters
            .iter()
            .position(|&character| character == '┌')
            .unwrap();
        let right = 110
            - 1
            - characters
                .iter()
                .position(|&character| character == '┐')
                .unwrap();
        assert!(left.abs_diff(right) <= 1, "not centered: {title_row:?}");
    }

    #[test]
    fn the_palette_is_calm_no_solid_blocks_and_focus_borders_shift_cleanly() {
        let draw = |app: &App| {
            let mut terminal = Terminal::new(TestBackend::new(100, 34)).expect("test backend");
            terminal
                .draw(|frame| render(app, frame))
                .expect("draw frame");
            terminal.backend().buffer().clone()
        };
        let find = |buffer: &Buffer, needle: &str| -> (u16, u16) {
            let text = buffer_text(buffer);
            let (row, line) = text
                .lines()
                .enumerate()
                .find(|(_, line)| line.contains(needle))
                .unwrap_or_else(|| panic!("{needle}: {text}"));
            let column = line[..line.find(needle).unwrap()].chars().count();
            (column as u16, row as u16)
        };
        let mut app = conversation();
        let buffer = draw(&app);
        for cell in buffer.content() {
            assert_eq!(cell.bg, Color::Reset, "no solid blocks: {cell:?}");
        }
        // Normal state: input box border is terracotta ACCENT; Decision Box border is muted RULE,
        // option numbers are bold terracotta ACCENT.
        let (x, y) = find(&buffer, "Message");
        assert_eq!(buffer[(x, y)].fg, palette::ACCENT, "Message title");
        assert_eq!(buffer[(0, y)].fg, palette::ACCENT, "active input border");
        let (_, y) = find(&buffer, "Decision · #2");
        assert_eq!(buffer[(0, y)].fg, palette::RULE, "muted decision border");
        let (x, y) = find(&buffer, "1  Yes");
        assert_eq!(buffer[(x, y)].fg, palette::ACCENT, "terracotta option number");
        let (x, y) = find(&buffer, "> make retry");
        assert_eq!(buffer[(x, y)].fg, palette::ACCENT, "the prompt");
        assert_eq!(
            buffer[(x + 2, y)].fg,
            Color::Reset,
            "the operator's words: crisp default"
        );
        let (x, y) = find(&buffer, "#2 · Waiting for confirmation");
        assert_eq!(buffer[(x, y)].fg, palette::AMBER, "pending");
        let (x, y) = find(&buffer, "#3 · Timeout");
        assert_eq!(buffer[(x, y)].fg, palette::SAGE, "done");
        let (x, y) = find(&buffer, "Enter sends");
        assert_eq!(buffer[(x, y)].fg, palette::MUTED, "hints");

        // Pressing 3 (Other) switches to Answering #2: distinct SKY border and title.
        app.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('3'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let buffer = draw(&app);
        for cell in buffer.content() {
            assert_eq!(cell.bg, Color::Reset, "no solid blocks in answering state");
        }
        let (_, y) = find(&buffer, "Decision · #2");
        assert_eq!(
            buffer[(0, y)].fg,
            palette::SKY,
            "decision box border shifts to sky while answering"
        );
        let (x, y) = find(&buffer, "Answering #2:");
        assert_eq!(buffer[(x, y)].fg, palette::SKY, "Answering header in sky");
        assert_eq!(
            buffer[(0, y)].fg,
            palette::SKY,
            "Answering input border shifts cleanly to sky"
        );

        let mut failed = conversation();
        let mut thread = crate::tui::app::tests::sample_thread(9, ThreadStatus::Failed, Some("x"));
        thread.error = Some("boom".to_owned());
        failed.upsert_thread(thread);
        let buffer = draw(&failed);
        let (x, y) = find(&buffer, "#9 · Failed: boom");
        assert_eq!(buffer[(x, y)].fg, palette::ROSE, "failed");
    }

    #[test]
    fn a_long_line_is_quoted_in_two_rows_and_answering_header_truncates_at_forty_chars() {
        let mut app = App::new(1_000.0);
        let mut long = sample_thread(7, ThreadStatus::Confirming, Some("alpha"));
        long.text = "rewrite the whole retry module to use exponential backoff with full jitter, \
                     keep the public API, add regression tests for every caller and update the docs"
            .to_owned();
        app.set_threads(vec![long.clone()]);
        let rows = quote_lines(&long, 60);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].starts_with("> \"rewrite the whole"), "{rows:?}");
        assert!(
            rows[1].ends_with('…') && rows[1].chars().count() <= 60,
            "{rows:?}"
        );
        let text = render_snapshot(&app, 62, 30);
        assert!(text.contains(&format!("│{}", rows[1])), "{text}");
        app.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('3'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = render_snapshot(&app, 110, 30);
        assert!(
            text.contains(
                "Answering #7: \"rewrite the whole retry module to use ex…\" · Enter sends · Esc cancels"
            ),
            "{text}"
        );
    }

    #[test]
    fn the_help_overlay_fits_the_popup() {
        let mut app = App::new(1_000.0);
        app.show_help = true;
        let text = render_snapshot(&app, 122, 60);
        let lines: Vec<&str> = text.lines().collect();
        let top = lines
            .iter()
            .position(|line| line.contains("Keyboard Shortcuts"))
            .unwrap();
        let bottom = lines
            .iter()
            .skip(top)
            .position(|line| line.contains('└') && line.contains('┘'))
            .unwrap();
        assert!(
            bottom < 31,
            "the overlay is {} rows; the popup has 31",
            bottom + 1
        );
    }

    #[test]
    fn breadcrumbs_render_live_timers_and_completed_flow_summaries() {
        let mut ask_thread = sample_thread(64, ThreadStatus::Reading, None);
        ask_thread.text = "who is idle?".to_owned();
        ask_thread.created_at = 1_000.0;
        ask_thread.updated_at = 1_000.5;
        ask_thread.push_event(1_000.0, ThreadEventKind::Queued);
        ask_thread.push_event(
            1_000.4,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "read".to_owned(),
                target: None,
                confidence: Some(1.0),
            },
        );
        ask_thread.push_event(
            1_000.5,
            ThreadEventKind::Started {
                kind: "ask".to_owned(),
                agent: "dispatch-ask-64".to_owned(),
                parent: None,
                model: Some("claude-sonnet-5-5".to_owned()),
                fallback: None,
            },
        );

        let mut app = App::new(1_003.2);
        app.set_threads(vec![ask_thread.clone()]);
        let live_text = render_snapshot(&app, 110, 24);
        assert!(
            live_text.contains(
                "#64  [3.2s…] jev: read (1.00) → ask dispatch-ask-64 (claude-sonnet-5-5)"
            ),
            "{live_text}"
        );
        app.now = 1_005.7;
        let ticked_text = render_snapshot(&app, 110, 24);
        assert!(ticked_text.contains("#64  [5.7s…]"), "{ticked_text}");

        // Once answered and stopped, the breadcrumb freezes at the final duration.
        ask_thread.status = ThreadStatus::Answered;
        ask_thread.answer = Some("alpha is idle.".to_owned());
        ask_thread.push_event(
            1_004.5,
            ThreadEventKind::Answered {
                agent: "dispatch-ask-64".to_owned(),
                model: Some("claude-sonnet-5-5".to_owned()),
            },
        );
        ask_thread.push_event(
            1_004.5,
            ThreadEventKind::Stopped {
                agent: "dispatch-ask-64".to_owned(),
                worktree_removed: false,
            },
        );
        assert_eq!(
            breadcrumb(&ask_thread, 1_050.0),
            "#64  [4.5s] jev: read (1.00) → ask dispatch-ask-64 (claude-sonnet-5-5) → answered"
        );

        // Targeted Q&A fork breadcrumb.
        let mut qa_thread = sample_thread(16, ThreadStatus::Answered, Some("add-rate-limiting"));
        qa_thread.created_at = 2_000.0;
        qa_thread.push_event(2_000.0, ThreadEventKind::Queued);
        qa_thread.push_event(
            2_000.3,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "read".to_owned(),
                target: Some("add-rate-limiting".to_owned()),
                confidence: Some(0.79),
            },
        );
        qa_thread.push_event(
            2_000.6,
            ThreadEventKind::Started {
                kind: "qa-fork".to_owned(),
                agent: "add-rate-limiting-qa-16".to_owned(),
                parent: Some("add-rate-limiting".to_owned()),
                model: Some("claude-opus-5-5".to_owned()),
                fallback: None,
            },
        );
        qa_thread.push_event(
            2_006.5,
            ThreadEventKind::Answered {
                agent: "add-rate-limiting-qa-16".to_owned(),
                model: Some("claude-opus-5-5".to_owned()),
            },
        );
        assert_eq!(
            breadcrumb(&qa_thread, 2_100.0),
            "#16  [6.5s] jev: read → add-rate-limiting (0.79) → fork add-rate-limiting-qa-16 (claude-opus-5-5) → answered"
        );

        // Spawn breadcrumb.
        let mut spawn_thread = sample_thread(61, ThreadStatus::Done, Some("readme-audit-summary"));
        spawn_thread.created_at = 3_000.0;
        spawn_thread.push_event(3_000.0, ThreadEventKind::Queued);
        spawn_thread.push_event(
            3_000.5,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "spawn".to_owned(),
                target: None,
                confidence: Some(1.0),
            },
        );
        spawn_thread.push_event(
            3_000.5,
            ThreadEventKind::AwaitingDecision {
                kind: "spawn".to_owned(),
            },
        );
        spawn_thread.push_event(
            3_004.0,
            ThreadEventKind::DecisionResolved {
                choice: "confirmed".to_owned(),
                target: None,
            },
        );
        spawn_thread.push_event(
            3_004.2,
            ThreadEventKind::Started {
                kind: "spawn-job".to_owned(),
                agent: "dispatch-spawn-61".to_owned(),
                parent: None,
                model: Some("claude-sonnet-5-5".to_owned()),
                fallback: None,
            },
        );
        spawn_thread.push_event(
            3_018.2,
            ThreadEventKind::Spawned {
                agent: "readme-audit-summary".to_owned(),
                model: Some("gemini-4-neon".to_owned()),
                tags: vec!["project".to_owned()],
            },
        );
        spawn_thread.push_event(
            3_018.2,
            ThreadEventKind::Stopped {
                agent: "dispatch-spawn-61".to_owned(),
                worktree_removed: true,
            },
        );
        assert_eq!(
            breadcrumb(&spawn_thread, 3_100.0),
            "#61  [18.2s] jev: spawn (1.00) → confirmed → spawn-job → readme-audit-summary [project] (gemini-4-neon)"
        );
    }

    #[test]
    fn trace_renders_wall_clock_offsets_step_durations_and_live_running_steps() {
        let mut active = sample_thread(10, ThreadStatus::Reading, None);
        active.text = "status across agents?".to_owned();
        active.created_at = 1_700_000_000.0;
        active.updated_at = 1_700_000_000.5;
        active.push_event(1_700_000_000.0, ThreadEventKind::Queued);
        active.push_event(
            1_700_000_000.4,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "read".to_owned(),
                target: None,
                confidence: Some(0.98),
            },
        );
        active.push_event(
            1_700_000_000.5,
            ThreadEventKind::Started {
                kind: "ask".to_owned(),
                agent: "dispatch-ask-10".to_owned(),
                parent: None,
                model: Some("claude-sonnet-5-5".to_owned()),
                fallback: None,
            },
        );

        let clock = format_clock(1_700_000_000.0);
        assert_eq!(clock.len(), 8);
        assert_eq!(&clock[2..3], ":");
        assert_eq!(&clock[5..6], ":");

        let mut app = App::new(1_700_000_003.7);
        app.set_threads(vec![active.clone()]);
        app.traced.insert(10);
        let running_text = render_snapshot(&app, 110, 24);
        assert!(
            running_text.contains(&format!("{clock}    0.0s  queued")),
            "{running_text}"
        );
        assert!(
            running_text.contains("0.4s  routed  jev: read (0.98)"),
            "{running_text}"
        );
        assert!(
            running_text
                .contains("0.1s  started  ask dispatch-ask-10 (claude-sonnet-5-5)  [3.2s running]"),
            "{running_text}"
        );
        assert!(
            !running_text.contains("+0.0s")
                && !running_text.contains("+0.4s")
                && !running_text.contains("+0.1s"),
            "trace durations must not include + prefix:\n{running_text}"
        );

        // Once answered and stopped, the running marker disappears, Δ shows step-to-step deltas
        // without + prefix, and the final answer renders underneath the trace lines.
        active.status = ThreadStatus::Answered;
        active.answer = Some("all idle.".to_owned());
        active.push_event(
            1_700_000_004.5,
            ThreadEventKind::Answered {
                agent: "dispatch-ask-10".to_owned(),
                model: Some("claude-sonnet-5-5".to_owned()),
            },
        );
        active.push_event(
            1_700_000_004.6,
            ThreadEventKind::Stopped {
                agent: "dispatch-ask-10".to_owned(),
                worktree_removed: false,
            },
        );
        app.upsert_thread(active);
        let done_text = render_snapshot(&app, 110, 24);
        assert!(!done_text.contains("running]"), "{done_text}");
        assert!(
            done_text.contains("4.0s  answered  dispatch-ask-10 (claude-sonnet-5-5)  [4.0s]"),
            "{done_text}"
        );
        assert!(
            done_text.contains("0.1s  stopped  dispatch-ask-10  [4.1s]"),
            "{done_text}"
        );
        assert!(
            !done_text.contains("+4.0s")
                && !done_text.contains("+0.1s")
                && !done_text.contains("4.5s  answered")
                && !done_text.contains("4.6s  stopped"),
            "cumulative offsets and + prefixes should not appear: {done_text}"
        );
        let stopped_position = done_text.find("stopped  dispatch-ask-10").unwrap();
        let answer_position = done_text.find("#10 · all idle.").unwrap();
        assert!(
            stopped_position < answer_position,
            "answer must render below /trace lines:\n{done_text}"
        );
    }

    #[test]
    fn inline_lifecycle_feed_interleaves_chronologically_colors_calmly_and_toggles_compact() {
        let mut spawn_thread = sample_thread(61, ThreadStatus::Done, Some("readme-audit"));
        spawn_thread.text = "start readme audit".to_owned();
        spawn_thread.created_at = 1_700_000_000.0;
        spawn_thread.updated_at = 1_700_000_018.2;
        spawn_thread.answer = Some("Spawned readme-audit.".to_owned());
        spawn_thread.push_event(1_700_000_000.0, ThreadEventKind::Queued);
        spawn_thread.push_event(
            1_700_000_000.3,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "spawn".to_owned(),
                target: None,
                confidence: Some(1.0),
            },
        );
        spawn_thread.push_event(
            1_700_000_000.5,
            ThreadEventKind::AwaitingDecision {
                kind: "spawn".to_owned(),
            },
        );
        spawn_thread.push_event(
            1_700_000_004.0,
            ThreadEventKind::DecisionResolved {
                choice: "confirmed".to_owned(),
                target: None,
            },
        );
        spawn_thread.push_event(
            1_700_000_004.2,
            ThreadEventKind::Started {
                kind: "spawn-job".to_owned(),
                agent: "dispatch-spawn-61".to_owned(),
                parent: None,
                model: Some("claude-sonnet-5-5".to_owned()),
                fallback: None,
            },
        );
        spawn_thread.push_event(
            1_700_000_018.2,
            ThreadEventKind::Spawned {
                agent: "readme-audit".to_owned(),
                model: Some("gemini-4-neon".to_owned()),
                tags: vec!["project".to_owned()],
            },
        );
        spawn_thread.push_event(
            1_700_000_018.2,
            ThreadEventKind::Stopped {
                agent: "dispatch-spawn-61".to_owned(),
                worktree_removed: true,
            },
        );

        let mut active_qa = sample_thread(62, ThreadStatus::QaFork, Some("alpha"));
        active_qa.text = "how does retry work?".to_owned();
        active_qa.created_at = 1_700_000_040.0;
        active_qa.updated_at = 1_700_000_040.5;
        active_qa.push_event(1_700_000_040.0, ThreadEventKind::Queued);
        active_qa.push_event(
            1_700_000_040.5,
            ThreadEventKind::Started {
                kind: "qa-fork".to_owned(),
                agent: "alpha-qa-62".to_owned(),
                parent: Some("alpha".to_owned()),
                model: Some("opus-5-5".to_owned()),
                fallback: None,
            },
        );

        let mut awaiting_thread = sample_thread(65, ThreadStatus::AwaitingApproval, None);
        awaiting_thread.text = "spin up docs worker".to_owned();
        awaiting_thread.created_at = 1_700_000_042.0;
        awaiting_thread.updated_at = 1_700_000_042.3;
        awaiting_thread.push_event(1_700_000_042.0, ThreadEventKind::Queued);
        awaiting_thread.push_event(
            1_700_000_042.3,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "spawn".to_owned(),
                target: None,
                confidence: Some(0.95),
            },
        );
        awaiting_thread.push_event(
            1_700_000_042.4,
            ThreadEventKind::AwaitingDecision {
                kind: "spawn".to_owned(),
            },
        );

        let mut merged_thread = sample_thread(63, ThreadStatus::Merged, Some("alpha"));
        merged_thread.text = "add jitter".to_owned();
        merged_thread.created_at = 1_700_000_050.0;
        merged_thread.updated_at = 1_700_000_055.0;
        merged_thread.push_event(
            1_700_000_055.0,
            ThreadEventKind::Merged {
                fork: "alpha-change-63".to_owned(),
                parent: "alpha".to_owned(),
            },
        );

        let mut failed_thread = sample_thread(64, ThreadStatus::Failed, None);
        failed_thread.text = "broken command".to_owned();
        failed_thread.error = Some("boom".to_owned());
        failed_thread.created_at = 1_700_000_060.0;
        failed_thread.updated_at = 1_700_000_061.0;
        failed_thread.push_event(
            1_700_000_061.0,
            ThreadEventKind::Failed {
                reason: "boom".to_owned(),
            },
        );

        let mut app = App::new(1_700_000_043.7);
        app.set_threads(vec![
            spawn_thread,
            active_qa,
            awaiting_thread,
            merged_thread,
            failed_thread,
        ]);
        app.set_session_events(vec![
            // Redundant created event for readme-audit spawned by thread #61 -> deduplicated.
            SessionLifecycleEvent {
                at: 1_700_000_010.0,
                kind: "created".to_owned(),
                agent: "readme-audit".to_owned(),
                detail: String::new(),
            },
            // Between thread #61 (000) and thread #62 (040).
            SessionLifecycleEvent {
                at: 1_700_000_025.0,
                kind: "exited".to_owned(),
                agent: "understand-tx-ide".to_owned(),
                detail: String::new(),
            },
            SessionLifecycleEvent {
                at: 1_700_000_030.0,
                kind: "forked".to_owned(),
                agent: "alpha-fork".to_owned(),
                detail: "alpha".to_owned(),
            },
            // After thread #64 (060).
            SessionLifecycleEvent {
                at: 1_700_000_070.0,
                kind: "stopped".to_owned(),
                agent: "readme-audit".to_owned(),
                detail: String::new(),
            },
        ]);

        let mut terminal = Terminal::new(TestBackend::new(120, 50)).expect("test backend");
        terminal
            .draw(|frame| render(&app, frame))
            .expect("draw frame");
        let buffer = terminal.backend().buffer().clone();
        let text = buffer_text(&buffer);

        // Zero solid background blocks.
        for cell in buffer.content() {
            assert_eq!(cell.bg, Color::Reset, "calm palette: {cell:?}");
        }

        // Sequential collapsed phases rendered with exact durations, symbols, worktree cleanup,
        // and live ticking duration in the left column (no + prefix, no duplicate suffix).
        assert!(
            text.contains("0.3s  ⚡ routed (jev: spawn (1.00))"),
            "{text}"
        );
        assert!(text.contains("3.7s  ✓ confirmed"), "{text}");
        assert!(
            text.contains("14.2s  + spawned readme-audit [project] (gemini-4-neon)"),
            "{text}"
        );
        assert!(
            text.contains("0.0s  ■ stopped dispatch-spawn-61 (worktree removed)"),
            "{text}"
        );
        assert!(
            text.contains("3.7s…  ⑂ fork alpha → alpha-qa-62 (opus-5-5)"),
            "{text}"
        );
        assert!(
            !text.contains("(opus-5-5)  [") && !text.contains("awaiting spawn  ["),
            "active phase must tick in the left duration column without duplicate suffix:\n{text}"
        );
        assert!(text.contains("1.4s…  ? awaiting spawn"), "{text}");
        assert!(
            text.contains("5.0s  ⇄ merged alpha-change-63 → alpha"),
            "{text}"
        );
        assert!(text.contains("1.0s  ✗ failed: boom"), "{text}");
        // Redundant created event for readme-audit is deduplicated.
        assert!(!text.contains("·  created readme-audit"), "{text}");
        // Collapsed openers do not leak separate rows.
        assert!(!text.contains("started spawn-job"), "{text}");

        // Global session events interleaved in exact chronological order, and each thread's
        // answer lands below its inline events.
        let pos = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("missing {needle:?} in:\n{text}"))
        };
        assert!(pos("> start readme audit") < pos("#61  [18.2s]"));
        assert!(pos("#61  [18.2s]") < pos("0.3s  ⚡ routed (jev: spawn (1.00))"));
        assert!(pos("0.3s  ⚡ routed (jev: spawn (1.00))") < pos("3.7s  ✓ confirmed"));
        assert!(pos("3.7s  ✓ confirmed") < pos("14.2s  + spawned readme-audit"));
        assert!(pos("14.2s  + spawned readme-audit") < pos("0.0s  ■ stopped dispatch-spawn-61"));
        assert!(pos("0.0s  ■ stopped dispatch-spawn-61") < pos("#61 · Spawned readme-audit."));
        assert!(pos("#61 · Spawned readme-audit.") < pos("·  exited understand-tx-ide"));
        assert!(pos("·  exited understand-tx-ide") < pos("·  forked alpha → alpha-fork"));
        assert!(pos("·  forked alpha → alpha-fork") < pos("> how does retry work?"));
        assert!(pos("> broken command") < pos("·  stopped readme-audit"));

        // Verify calm palette colors on key elements.
        let cell_fg = |needle: &str| -> Color {
            let (row, line) = text
                .lines()
                .enumerate()
                .find(|(_, line)| line.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?}"));
            let col = line[..line.find(needle).unwrap()].chars().count();
            buffer[(col as u16, row as u16)].fg
        };
        assert_eq!(cell_fg("⚡ routed (jev: spawn (1.00))"), palette::MUTED);
        assert_eq!(cell_fg("+ spawned readme-audit"), palette::SAGE);
        assert_eq!(cell_fg("⇄ merged alpha-change-63"), palette::SAGE);
        assert_eq!(cell_fg("⑂ fork alpha → alpha-qa-62"), palette::SKY);
        assert_eq!(cell_fg("forked alpha → alpha-fork"), palette::SKY);
        assert_eq!(cell_fg("? awaiting spawn"), palette::AMBER);
        assert_eq!(cell_fg("✗ failed: boom"), palette::ROSE);
        assert_eq!(cell_fg("exited understand-tx-ide"), palette::ROSE);
        assert_eq!(cell_fg("■ stopped dispatch-spawn-61"), palette::MUTED);
        assert_eq!(cell_fg("stopped readme-audit"), palette::MUTED);

        // Toggle to compact mode via `/events compact`: hides inline milestones & global session lines.
        for character in "/events compact".chars() {
            app.handle_key(ratatui::crossterm::event::KeyEvent::new(
                ratatui::crossterm::event::KeyCode::Char(character),
                ratatui::crossterm::event::KeyModifiers::NONE,
            ));
        }
        app.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Enter,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let compact_text = render_snapshot(&app, 120, 50);
        assert!(compact_text.contains("events: compact"), "{compact_text}");
        assert!(
            !compact_text.contains("+ spawned readme-audit"),
            "{compact_text}"
        );
        assert!(
            !compact_text.contains("exited understand-tx-ide"),
            "{compact_text}"
        );
        assert!(
            !compact_text.contains("stopped readme-audit"),
            "{compact_text}"
        );
        // 1-line breadcrumb remains visible in compact mode.
        assert!(compact_text.contains("#61  [18.2s]"), "{compact_text}");
    }

    #[test]
    fn answer_renders_below_inline_events_with_sequential_phases_and_explain_at_bottom() {
        let mut ask_thread = sample_thread(73, ThreadStatus::Reading, None);
        ask_thread.text = "who is idle?".to_owned();
        ask_thread.reason = "read matched".to_owned();
        ask_thread.created_at = 1_700_000_100.0;
        ask_thread.updated_at = 1_700_000_100.6;
        ask_thread.push_event(1_700_000_100.0, ThreadEventKind::Queued);
        ask_thread.push_event(
            1_700_000_100.5,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "read".to_owned(),
                target: None,
                confidence: Some(1.0),
            },
        );
        ask_thread.push_event(
            1_700_000_100.6,
            ThreadEventKind::Started {
                kind: "ask".to_owned(),
                agent: "dispatch-ask-73".to_owned(),
                parent: None,
                model: Some("claude-sonnet-5-5".to_owned()),
                fallback: None,
            },
        );

        // While active, finished `routed` (0.5s) + live ticking `▸ ask …` (2.5s…) partition
        // `[3.0s…]` with zero hidden gap and no duplicate trailing `[2.5s…]` suffix.
        let mut app = App::new(1_700_000_103.0);
        app.set_threads(vec![ask_thread.clone()]);
        let active_text = render_snapshot(&app, 110, 24);
        assert!(active_text.contains("#73  [3.0s…]"), "{active_text}");
        assert!(
            active_text.contains("0.5s  ⚡ routed (jev: read (1.00))"),
            "{active_text}"
        );
        assert!(
            active_text.contains("2.5s…  ▸ ask dispatch-ask-73 (claude-sonnet-5-5)"),
            "{active_text}"
        );
        assert!(
            !active_text.contains("[2.4s…]")
                && !active_text.contains("[2.5s…]")
                && !active_text.contains("+0."),
            "active ask must have no duplicate suffix and no + prefix:\n{active_text}"
        );

        // Once answered and stopped, completed ask renders exactly 3 sequential phase rows
        // (0.5s + 5.9s + 0.1s = 6.5s == [6.5s]), followed by answer, followed by /explain.
        ask_thread.status = ThreadStatus::Answered;
        ask_thread.answer = Some("alpha is idle.".to_owned());
        ask_thread.updated_at = 1_700_000_106.5;
        ask_thread.push_event(
            1_700_000_106.4,
            ThreadEventKind::Answered {
                agent: "dispatch-ask-73".to_owned(),
                model: Some("claude-sonnet-5-5".to_owned()),
            },
        );
        ask_thread.push_event(
            1_700_000_106.5,
            ThreadEventKind::Stopped {
                agent: "dispatch-ask-73".to_owned(),
                worktree_removed: true,
            },
        );
        let milestones = inline_milestone_lines(&ask_thread, 1_700_000_200.0);
        assert_eq!(milestones.len(), 3, "{milestones:?}");
        assert_eq!(
            milestones[0].prefix,
            format!("  {}    0.5s  ", format_clock(1_700_000_100.0))
        );
        assert_eq!(milestones[0].body, "⚡ routed (jev: read (1.00))");
        assert_eq!(
            milestones[1].prefix,
            format!("  {}    5.9s  ", format_clock(1_700_000_100.5))
        );
        assert_eq!(
            milestones[1].body,
            "✓ ask dispatch-ask-73 (claude-sonnet-5-5)"
        );
        assert_eq!(
            milestones[2].prefix,
            format!("  {}    0.1s  ", format_clock(1_700_000_106.4))
        );
        assert_eq!(
            milestones[2].body,
            "■ stopped dispatch-ask-73 (worktree removed)"
        );

        app.upsert_thread(ask_thread);
        app.explained.insert(73);
        let done_text = render_snapshot(&app, 110, 24);

        let pos = |needle: &str| {
            done_text
                .find(needle)
                .unwrap_or_else(|| panic!("missing {needle:?} in:\n{done_text}"))
        };
        let prompt_pos = pos("> who is idle?");
        let crumb_pos = pos("#73  [6.5s]");
        let routed_pos = pos("0.5s  ⚡ routed (jev: read (1.00))");
        let ask_pos = pos("5.9s  ✓ ask dispatch-ask-73 (claude-sonnet-5-5)");
        let stopped_pos = pos("0.1s  ■ stopped dispatch-ask-73 (worktree removed)");
        let answer_pos = pos("#73 · alpha is idle.");
        let explain_pos = pos("why: read matched");

        assert!(prompt_pos < crumb_pos);
        assert!(crumb_pos < routed_pos);
        assert!(routed_pos < ask_pos);
        assert!(ask_pos < stopped_pos);
        assert!(stopped_pos < answer_pos);
        assert!(answer_pos < explain_pos);
        assert!(
            !done_text.contains("+0.") && !done_text.contains("+5.") && !done_text.contains("+6."),
            "inline phase rows must not include + prefix:\n{done_text}"
        );
    }

    #[test]
    fn sequential_phases_collapse_every_flow_with_exact_durations_and_no_gaps() {
        // 1. Queued active -> ticks live in left column; no later events.
        let mut queued = sample_thread(80, ThreadStatus::Queued, None);
        queued.created_at = 1_000.0;
        queued.push_event(1_000.0, ThreadEventKind::Queued);
        let rows = inline_milestone_lines(&queued, 1_000.4);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0],
            MilestoneLine {
                prefix: format!("  {}   0.4s…  ", format_clock(1_000.0)),
                body: "… queued".to_owned(),
                role: Role::Signal,
            }
        );

        // 2. Awaiting -> redirected & awaiting -> cancelled.
        let mut redirected = sample_thread(81, ThreadStatus::Sent, Some("alpha"));
        redirected.created_at = 2_000.0;
        redirected.push_event(2_000.0, ThreadEventKind::Queued);
        redirected.push_event(
            2_000.2,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "ambiguous".to_owned(),
                target: None,
                confidence: Some(0.41),
            },
        );
        redirected.push_event(
            2_000.3,
            ThreadEventKind::AwaitingDecision {
                kind: "target".to_owned(),
            },
        );
        redirected.push_event(
            2_003.2,
            ThreadEventKind::DecisionResolved {
                choice: "redirected".to_owned(),
                target: Some("alpha".to_owned()),
            },
        );
        redirected.push_event(
            2_003.4,
            ThreadEventKind::Started {
                kind: "send".to_owned(),
                agent: "alpha".to_owned(),
                parent: None,
                model: Some("claude-opus-5-5".to_owned()),
                fallback: None,
            },
        );
        let rows = inline_milestone_lines(&redirected, 2_100.0);
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(
            rows[0].prefix,
            format!("  {}    0.2s  ", format_clock(2_000.0))
        );
        assert_eq!(rows[0].body, "⚡ routed (jev: ambiguous (0.41))");
        assert_eq!(
            rows[1].prefix,
            format!("  {}    3.0s  ", format_clock(2_000.2))
        );
        assert_eq!(rows[1].body, "✓ redirected → alpha");
        assert_eq!(rows[1].role, Role::Info);
        assert_eq!(
            rows[2].prefix,
            format!("  {}    0.2s  ", format_clock(2_003.2))
        );
        assert_eq!(rows[2].body, "→ sent to alpha (claude-opus-5-5)");
        assert_eq!(rows[2].role, Role::Info);

        let mut cancelled = sample_thread(82, ThreadStatus::Closed, None);
        cancelled.created_at = 2_100.0;
        cancelled.push_event(2_100.0, ThreadEventKind::Queued);
        cancelled.push_event(
            2_100.3,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "spawn".to_owned(),
                target: None,
                confidence: Some(0.90),
            },
        );
        cancelled.push_event(
            2_100.4,
            ThreadEventKind::AwaitingDecision {
                kind: "spawn".to_owned(),
            },
        );
        cancelled.push_event(
            2_102.3,
            ThreadEventKind::DecisionResolved {
                choice: "cancelled".to_owned(),
                target: None,
            },
        );
        let rows = inline_milestone_lines(&cancelled, 2_200.0);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(
            rows[1].prefix,
            format!("  {}    2.0s  ", format_clock(2_100.3))
        );
        assert_eq!(rows[1].body, "■ cancelled");
        assert_eq!(rows[1].role, Role::Muted);

        // 3. Q&A fork completed + ask with fallback.
        let mut qa_done = sample_thread(83, ThreadStatus::Answered, Some("alpha"));
        qa_done.created_at = 3_000.0;
        qa_done.push_event(3_000.0, ThreadEventKind::Queued);
        qa_done.push_event(
            3_000.3,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "read".to_owned(),
                target: Some("alpha".to_owned()),
                confidence: Some(0.88),
            },
        );
        qa_done.push_event(
            3_000.7,
            ThreadEventKind::Started {
                kind: "qa-fork".to_owned(),
                agent: "alpha-qa-83".to_owned(),
                parent: Some("alpha".to_owned()),
                model: Some("claude-opus-5-5".to_owned()),
                fallback: None,
            },
        );
        qa_done.push_event(
            3_005.3,
            ThreadEventKind::Answered {
                agent: "alpha-qa-83".to_owned(),
                model: Some("claude-opus-5-5".to_owned()),
            },
        );
        let rows = inline_milestone_lines(&qa_done, 3_100.0);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(
            rows[0].prefix,
            format!("  {}    0.3s  ", format_clock(3_000.0))
        );
        assert_eq!(
            rows[1].prefix,
            format!("  {}    5.0s  ", format_clock(3_000.3))
        );
        assert_eq!(rows[1].body, "✓ fork alpha → alpha-qa-83 (claude-opus-5-5)");
        assert_eq!(rows[1].role, Role::Info);

        let mut ask_fallback = sample_thread(84, ThreadStatus::Answered, None);
        ask_fallback.created_at = 3_500.0;
        ask_fallback.push_event(3_500.0, ThreadEventKind::Queued);
        ask_fallback.push_event(
            3_500.2,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "read".to_owned(),
                target: Some("alpha".to_owned()),
                confidence: Some(0.75),
            },
        );
        ask_fallback.push_event(
            3_500.4,
            ThreadEventKind::Started {
                kind: "ask".to_owned(),
                agent: "dispatch-ask-84".to_owned(),
                parent: None,
                model: Some("claude-sonnet-5-5".to_owned()),
                fallback: Some("fork unsupported".to_owned()),
            },
        );
        // Active ask fallback.
        ask_fallback.status = ThreadStatus::Reading;
        let active_rows = inline_milestone_lines(&ask_fallback, 3_502.2);
        assert_eq!(active_rows.len(), 2);
        assert_eq!(
            active_rows[1].body,
            "▸ ask dispatch-ask-84 (claude-sonnet-5-5) (fallback: fork unsupported)"
        );
        assert_eq!(
            active_rows[1].prefix,
            format!("  {}   2.0s…  ", format_clock(3_500.2))
        );
        // Answered ask fallback.
        ask_fallback.status = ThreadStatus::Answered;
        ask_fallback.push_event(
            3_504.2,
            ThreadEventKind::Answered {
                agent: "dispatch-ask-84".to_owned(),
                model: Some("claude-sonnet-5-5".to_owned()),
            },
        );
        let done_rows = inline_milestone_lines(&ask_fallback, 3_600.0);
        assert_eq!(done_rows.len(), 2);
        assert_eq!(
            done_rows[1].body,
            "✓ ask dispatch-ask-84 (claude-sonnet-5-5) (fallback: fork unsupported)"
        );
        assert_eq!(
            done_rows[1].prefix,
            format!("  {}    4.0s  ", format_clock(3_500.2))
        );

        // 4. Change fork -> answered -> merge-queued (active) -> merged -> stopped.
        let mut change = sample_thread(85, ThreadStatus::MergeQueued, Some("alpha"));
        change.created_at = 4_000.0;
        change.push_event(4_000.0, ThreadEventKind::Queued);
        change.push_event(
            4_000.4,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "write".to_owned(),
                target: Some("alpha".to_owned()),
                confidence: Some(0.92),
            },
        );
        change.push_event(
            4_000.8,
            ThreadEventKind::Started {
                kind: "change-fork".to_owned(),
                agent: "alpha-change-85".to_owned(),
                parent: Some("alpha".to_owned()),
                model: Some("claude-opus-5-5".to_owned()),
                fallback: None,
            },
        );
        change.push_event(
            4_010.4,
            ThreadEventKind::Answered {
                agent: "alpha-change-85".to_owned(),
                model: Some("claude-opus-5-5".to_owned()),
            },
        );
        change.push_event(
            4_011.0,
            ThreadEventKind::MergeQueued {
                fork: "alpha-change-85".to_owned(),
                parent: "alpha".to_owned(),
            },
        );
        let active_merge = inline_milestone_lines(&change, 4_012.9);
        assert_eq!(active_merge.len(), 3, "{active_merge:?}");
        assert_eq!(
            active_merge[2].prefix,
            format!("  {}   2.5s…  ", format_clock(4_010.4))
        );
        assert_eq!(
            active_merge[2].body,
            "… merge queued alpha-change-85 → alpha"
        );
        assert_eq!(active_merge[2].role, Role::Signal);

        change.status = ThreadStatus::Merged;
        change.push_event(
            4_014.4,
            ThreadEventKind::Merged {
                fork: "alpha-change-85".to_owned(),
                parent: "alpha".to_owned(),
            },
        );
        change.push_event(
            4_014.6,
            ThreadEventKind::Stopped {
                agent: "alpha-change-85".to_owned(),
                worktree_removed: true,
            },
        );
        let merged_rows = inline_milestone_lines(&change, 4_100.0);
        assert_eq!(merged_rows.len(), 4, "{merged_rows:?}");
        assert_eq!(
            merged_rows[0].prefix,
            format!("  {}    0.4s  ", format_clock(4_000.0))
        );
        assert_eq!(
            merged_rows[1].prefix,
            format!("  {}   10.0s  ", format_clock(4_000.4))
        );
        assert_eq!(
            merged_rows[1].body,
            "✓ fork alpha → alpha-change-85 (claude-opus-5-5)"
        );
        assert_eq!(
            merged_rows[2].prefix,
            format!("  {}    4.0s  ", format_clock(4_010.4))
        );
        assert_eq!(merged_rows[2].body, "⇄ merged alpha-change-85 → alpha");
        assert_eq!(
            merged_rows[3].prefix,
            format!("  {}    0.2s  ", format_clock(4_014.4))
        );
        assert_eq!(
            merged_rows[3].body,
            "■ stopped alpha-change-85 (worktree removed)"
        );
        // 0.4 + 10.0 + 4.0 + 0.2 = 14.6s == breadcrumb [14.6s].
        assert!(breadcrumb(&change, 4_100.0).contains("[14.6s]"));

        // 5. MergeQueued -> MergeBlocked.
        let mut blocked = sample_thread(86, ThreadStatus::MergeBlocked, Some("alpha"));
        blocked.created_at = 5_000.0;
        blocked.push_event(
            5_001.0,
            ThreadEventKind::MergeQueued {
                fork: "alpha-change-86".to_owned(),
                parent: "alpha".to_owned(),
            },
        );
        blocked.push_event(
            5_003.5,
            ThreadEventKind::MergeBlocked {
                reason: "parent worktree dirty".to_owned(),
            },
        );
        let blocked_rows = inline_milestone_lines(&blocked, 5_100.0);
        assert_eq!(blocked_rows.len(), 1);
        assert_eq!(
            blocked_rows[0].prefix,
            format!("  {}    3.5s  ", format_clock(5_000.0))
        );
        assert_eq!(
            blocked_rows[0].body,
            "✗ merge blocked: parent worktree dirty"
        );
        assert_eq!(blocked_rows[0].role, Role::Failed);

        // 6. Failed while Started is open collapses into one failed work phase.
        let mut failed_work = sample_thread(87, ThreadStatus::Failed, None);
        failed_work.created_at = 6_000.0;
        failed_work.push_event(6_000.0, ThreadEventKind::Queued);
        failed_work.push_event(
            6_000.3,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "read".to_owned(),
                target: None,
                confidence: Some(0.95),
            },
        );
        failed_work.push_event(
            6_000.5,
            ThreadEventKind::Started {
                kind: "ask".to_owned(),
                agent: "dispatch-ask-87".to_owned(),
                parent: None,
                model: Some("claude-sonnet-5-5".to_owned()),
                fallback: None,
            },
        );
        failed_work.push_event(
            6_004.3,
            ThreadEventKind::Failed {
                reason: "agent exited".to_owned(),
            },
        );
        let failed_rows = inline_milestone_lines(&failed_work, 6_100.0);
        assert_eq!(failed_rows.len(), 2, "{failed_rows:?}");
        assert_eq!(
            failed_rows[0].prefix,
            format!("  {}    0.3s  ", format_clock(6_000.0))
        );
        assert_eq!(
            failed_rows[1].prefix,
            format!("  {}    4.0s  ", format_clock(6_000.3))
        );
        assert_eq!(failed_rows[1].body, "✗ ask dispatch-ask-87: agent exited");
        assert_eq!(failed_rows[1].role, Role::Failed);

        // 7. Closed fork (Started -> Stopped without Answered) preserves both facts cleanly.
        let mut closed_fork = sample_thread(88, ThreadStatus::Closed, Some("alpha"));
        closed_fork.created_at = 7_000.0;
        closed_fork.push_event(7_000.0, ThreadEventKind::Queued);
        closed_fork.push_event(
            7_000.2,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "read".to_owned(),
                target: Some("alpha".to_owned()),
                confidence: Some(0.8),
            },
        );
        closed_fork.push_event(
            7_000.5,
            ThreadEventKind::Started {
                kind: "qa-fork".to_owned(),
                agent: "alpha-qa-88".to_owned(),
                parent: Some("alpha".to_owned()),
                model: Some("opus-5-5".to_owned()),
                fallback: None,
            },
        );
        closed_fork.push_event(
            7_005.2,
            ThreadEventKind::Stopped {
                agent: "alpha-qa-88".to_owned(),
                worktree_removed: true,
            },
        );
        let closed_rows = inline_milestone_lines(&closed_fork, 7_100.0);
        assert_eq!(closed_rows.len(), 3, "{closed_rows:?}");
        assert_eq!(
            closed_rows[1].prefix,
            format!("  {}    5.0s  ", format_clock(7_000.2))
        );
        assert_eq!(closed_rows[1].body, "⑂ fork alpha → alpha-qa-88 (opus-5-5)");
        assert_eq!(
            closed_rows[2].prefix,
            format!("  {}    0.0s  ", format_clock(7_005.2))
        );
        assert_eq!(
            closed_rows[2].body,
            "■ stopped alpha-qa-88 (worktree removed)"
        );

        // 8. Standalone legacy Answered without preceding Started still renders cleanly.
        let mut legacy = sample_thread(89, ThreadStatus::Answered, None);
        legacy.created_at = 8_000.0;
        legacy.push_event(
            8_002.5,
            ThreadEventKind::Answered {
                agent: "dispatch-ask-89".to_owned(),
                model: Some("claude-sonnet-5-5".to_owned()),
            },
        );
        let legacy_rows = inline_milestone_lines(&legacy, 8_100.0);
        assert_eq!(legacy_rows.len(), 1);
        assert_eq!(
            legacy_rows[0].prefix,
            format!("  {}    2.5s  ", format_clock(8_000.0))
        );
        assert_eq!(
            legacy_rows[0].body,
            "✓ answered dispatch-ask-89 (claude-sonnet-5-5)"
        );
    }
}
