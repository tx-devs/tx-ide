//! Ratatui 0.30 rendering for the dispatch front-door chat, in Claude Code's calm palette.
//!
//! Layout, top to bottom:
//! - Header (1 row): title, live and pending counts, a hint when the transcript is scrolled up.
//! - Transcript (the rest): every thread oldest first — `> <line>`, then its outcome in a line or
//!   two (`#N · Sent to alpha.`), then its routing note when `/explain N` asked for it. Follows
//!   the newest thread unless scrolled up.
//! - Choice card (only while a thread waits for the operator): the latest one's question and its
//!   numbered options, `▸` on the one Enter picks, and a hint line.
//! - Input (5 rows inside a border): always focused, wraps, grows to new lines on Alt/Shift+Enter.
//! - Footer (1 row): the last acknowledgement or error, and the keys, ending in `? help`.
//! - `?` on empty input, `/help` or F1: a centered keyboard shortcuts overlay.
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

use crate::types::{
    ClassifierKind, Correction, LedgerEntry, Stage, Thread, ThreadEventKind, ThreadStatus,
};

use super::app::{App, Choice, InputMode, card_question, choices, is_pending, outcome};
use super::client::sanitize_single_line;

/// Rows of text inside the input box.
pub const INPUT_ROWS: u16 = 5;
/// Rows of the decision card that quote the line it is about.
pub const QUOTE_ROWS: usize = 2;
const PROMPT: &str = "> ";
const CONTINUATION: &str = "  ";
const NOTE_INDENT: &str = "    ";

const KEYS_INSERT: &str =
    "Enter send · Alt+Enter newline · Esc NORMAL · PgUp/PgDn scroll · Tab decision · F1 help";
const KEYS_NORMAL: &str =
    "j/k move · Enter pick · y/n 1-9 · h/l decision · t trace · i insert · gg/G · q quit · ? help";
const CARD_HINT_INSERT: &str = "Esc, then: j/k choose · Enter pick · 1-9 · y approve · n cancel";
const CARD_HINT_NORMAL: &str =
    "j/k choose · Enter pick · 1-9 pick · y approve · n cancel · i type a new line";

/// Every binding, grouped, as shown in the `?` / F1 overlay.
pub const SHORTCUTS: &[(&str, &[(&str, &str)])] = &[
    (
        "[INSERT] typing (the default)",
        &[
            ("Enter", "send the line"),
            ("Alt/Shift+Enter, Ctrl+J", "new line"),
            ("←/→ Home/End Ctrl+A/E/W", "move the cursor / delete a word"),
            (
                "Esc",
                "to NORMAL; a reply keeps its draft (empty: back to the card)",
            ),
        ],
    ),
    (
        "[NORMAL] decisions (Decision K/N card)",
        &[
            (
                "h/l, Tab/S-Tab",
                "previous / next decision (Tab in INSERT too)",
            ),
            ("j/k", "move ▸ (no card: scroll the chat)"),
            ("Enter", "pick the ▸ option; Other replies to it in INSERT"),
            ("i / a / o on Other", "reply to it, as Enter does"),
            ("Esc (replying)", "stop replying, back to the card"),
            ("y / n", "approve (confirm and spawn cards) / cancel"),
            ("1-9", "pick that option"),
        ],
    ),
    (
        "[NORMAL] chat",
        &[
            ("Ctrl-u / Ctrl-d", "scroll half a page up / down"),
            (
                "gg / G, PgUp/PgDn",
                "oldest / newest, scroll (either mode, wheel)",
            ),
            ("t", "toggle event trace on the latest thread"),
        ],
    ),
    (
        "[NORMAL] edit the input",
        &[
            (
                "i a I A o",
                "insert at / after the cursor, line start / end, new line",
            ),
            ("w b 0 $", "next / previous word, line start / end"),
            ("x / dd", "delete a character / the line"),
        ],
    ),
    (
        "Commands (type, then Enter)",
        &[
            ("/explain [N]", "show / hide thread N's routing note"),
            ("/trace [N|all]", "show / hide thread step timeline"),
            ("/merge N", "merge thread N's change fork back"),
            ("/help", "toggle this help"),
        ],
    ),
    (
        "Anywhere",
        &[
            ("? (NORMAL), F1", "toggle this help · Esc / ? / q close it"),
            ("q (NORMAL), Ctrl+C", "detach (resident) or quit"),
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

/// Expanded step-by-step timeline for `/trace [N|all]` and NORMAL `t`, with wall-clock time,
/// relative offset, and per-step / live running durations.
pub fn trace_lines(thread: &Thread, now: f64) -> Vec<String> {
    if thread.events.is_empty() {
        return vec!["no events recorded for this thread".to_owned()];
    }
    let mut started_at: BTreeMap<String, f64> = BTreeMap::new();
    let mut last_spawn_job_start: Option<f64> = None;
    let mut rows = Vec::with_capacity(thread.events.len());
    for (index, event) in thread.events.iter().enumerate() {
        let clock = format_clock(event.at);
        let offset = format!("+{}", format_duration(event.at - thread.created_at));
        let later_events = &thread.events[index + 1..];
        let detail = match &event.kind {
            ThreadEventKind::Queued => "queued".to_owned(),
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
                        format_duration(now - event.at)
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
                    | ThreadEventKind::Stopped { agent: other } => other == agent,
                    ThreadEventKind::Spawned { .. } if kind == "spawn-job" => true,
                    ThreadEventKind::Merged { fork, .. } if fork == agent => true,
                    ThreadEventKind::Failed { .. } => true,
                    _ => false,
                });
                let running_part = if kind != "send" && !ended_later && thread.status.is_active() {
                    format!("  [{} running]", format_duration(now - event.at))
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
                format!("merge-queued  {fork} → {parent}")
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
            ThreadEventKind::Stopped { agent } => {
                let duration_part = started_at
                    .get(agent)
                    .map(|start| format!("  [{}]", format_duration(event.at - start)))
                    .unwrap_or_default();
                format!("stopped  {agent}{duration_part}")
            }
            ThreadEventKind::Failed { reason } => {
                format!("failed  {}", sanitize_single_line(reason))
            }
        };
        rows.push(format!("{clock}  {offset:>6}  {detail}"));
    }
    rows
}

/// Every transcript row at `width` columns, oldest thread first.
pub fn transcript_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if app.threads.is_empty() {
        let muted = paint(Role::Muted);
        push_wrapped(
            &mut lines,
            "",
            "Type what you want done and press Enter: it is routed to the right agent, a Q&A or change fork, a new agent, or an IDE job.",
            width,
            muted,
        );
        push_wrapped(&mut lines, "", "? shows every key.", width, muted);
        return lines;
    }
    let user = paint(Role::Text).add_modifier(Modifier::BOLD);
    let note = paint(Role::Muted);
    for (index, thread) in app.threads.iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        for (row, text) in thread.text.lines().enumerate() {
            let prefix = if row == 0 { PROMPT } else { CONTINUATION };
            for wrapped in wrap(prefix, &sanitize_single_line(text), width) {
                // The prompt in the accent, the operator's words crisp.
                lines.push(match wrapped.strip_prefix(PROMPT) {
                    Some(rest) => Line::from(vec![
                        Span::styled(PROMPT, paint(Role::Accent).add_modifier(Modifier::BOLD)),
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
        let style = outcome_style(thread);
        for text in outcome(thread) {
            push_wrapped(&mut lines, CONTINUATION, &text, width, style);
        }
        if app.is_traced(thread.id) {
            for text in trace_lines(thread, app.now) {
                push_wrapped(&mut lines, NOTE_INDENT, &text, width, note);
            }
        }
        if app.explained.contains(&thread.id) {
            for text in explanation_lines(thread, app) {
                push_wrapped(&mut lines, NOTE_INDENT, &text, width, note);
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
            card_question(thread),
            quote_lines(thread, usize::from(area.width.saturating_sub(2))),
            choices(thread),
        )
    });
    let card_rows = card.as_ref().map_or(0, |(_, quote, options)| {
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
    if let Some((question, quote, options)) = card {
        render_card(app, frame, card_area, &question, &quote, &options);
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

/// The pending thread's question, its numbered options with `▸` on the cursor, and a hint.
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
    question: &str,
    quote: &[String],
    options: &[Choice],
) {
    let cursor = app.cursor();
    let mut lines: Vec<Line> = quote
        .iter()
        .map(|row| Line::styled(row.clone(), paint(Role::Text)))
        .collect();
    lines.extend(options.iter().enumerate().map(|(index, option)| {
        let marker = if index == cursor { "▸" } else { " " };
        let text = format!("{marker} {}. {}", index + 1, option.label);
        if index == cursor {
            Line::styled(text, paint(Role::Selection).add_modifier(Modifier::BOLD))
        } else {
            Line::styled(text, paint(Role::Text))
        }
    }));
    let hint = match (app.other_for, app.pending(), app.decision_position()) {
        (Some(other), Some(thread), _) if other == thread.id => {
            "Replying below: an agent name redirects it, anything else replaces it · Esc Esc back to the card"
                .to_owned()
        }
        (_, _, Some((_, count))) if count > 1 => match app.mode {
            InputMode::Insert => format!("{CARD_HINT_INSERT} · Tab next decision"),
            InputMode::Normal => format!("{CARD_HINT_NORMAL} · h/l decision"),
        },
        _ => match app.mode {
            InputMode::Insert => CARD_HINT_INSERT.to_owned(),
            InputMode::Normal => CARD_HINT_NORMAL.to_owned(),
        },
    };
    lines.push(Line::styled(hint, paint(Role::Muted)));
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(paint(Role::Signal))
                .title(Span::styled(
                    match app.decision_position() {
                        Some((position, count)) => {
                            format!(" Decision {position}/{count} · {question} ")
                        }
                        None => format!(" {question} "),
                    },
                    paint(Role::Signal).add_modifier(Modifier::BOLD),
                )),
        ),
        area,
    );
}

fn render_input(app: &App, frame: &mut Frame, area: Rect) {
    let title = match (app.other_for, app.mode, app.pending()) {
        (Some(_), InputMode::Insert, _) => {
            " an agent name redirects, anything else replaces it · Esc NORMAL ".to_owned()
        }
        (Some(_), InputMode::Normal, _) => {
            " i edit · Enter sends · Esc back to the card ".to_owned()
        }
        (None, InputMode::Normal, Some(_)) => " j/k Enter 1-9 y/n answer the card ".to_owned(),
        (None, InputMode::Normal, None) => " i to type · ? help ".to_owned(),
        (None, InputMode::Insert, _) => {
            " Enter sends · Alt+Enter new line · Esc NORMAL ".to_owned()
        }
    };
    let badge_color = match app.mode {
        InputMode::Insert => palette::ACCENT,
        InputMode::Normal => palette::SKY,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(paint(Role::Rule))
        .title(Line::from(vec![
            Span::styled(
                format!(
                    " {} ",
                    app.reply_badge()
                        .unwrap_or_else(|| app.mode.badge().to_owned())
                ),
                Style::default()
                    .fg(badge_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(title, paint(Role::Muted)),
        ]));
    let inner_width = usize::from(area.width.saturating_sub(2));
    let (rows, (cursor_row, cursor_column)) =
        input_layout(&app.input.text, app.input.cursor, inner_width);
    let first_shown = (cursor_row + 1).saturating_sub(usize::from(INPUT_ROWS));
    let prompt_style = paint(Role::Accent).add_modifier(Modifier::BOLD);
    let lines: Vec<Line> = if app.input.is_empty() {
        vec![Line::from(vec![
            Span::styled(PROMPT, prompt_style),
            Span::styled("Type what you want done…", paint(Role::Muted)),
        ])]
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
    let keys = match app.mode {
        InputMode::Insert => KEYS_INSERT,
        InputMode::Normal => KEYS_NORMAL,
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
                    " Keyboard Shortcuts · Esc closes ",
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
        for x in area.x..area.x + area.width {
            if let Some(cell) = buffer.cell((x, y)) {
                row.push_str(cell.symbol());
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
        assert!(text.contains("> Type what you want done…"), "{text}");
        assert!(text.contains("F1 help"), "{text}");
        assert!(text.contains("┌ [INSERT]  Enter sends"), "{text}");
        for gone in [
            "Live Threads",
            "Thread Detail",
            "Routing Explanation",
            "Inbox",
            "▸ 1.",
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
            .position(|line| line.contains("Decision 1/1 · #2 · Start a new agent?"))
            .unwrap_or_else(|| panic!("{text}"));
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[card_top + 1].contains("│> \"start an agent for rate limiting\""),
            "the quoted line under the border: {text}"
        );
        assert!(
            lines[card_top + 2].contains("▸ 1. Yes — spawn new session (via assistant)"),
            "{text}"
        );
        assert!(
            !text.contains("add-rate-limiting"),
            "the router's guessed name is never shown: {text}"
        );
        assert!(lines[card_top + 3].contains("  2. No — cancel"), "{text}");
        assert!(
            lines[card_top + 4].contains("  3. Other — type a target agent or a message below"),
            "{text}"
        );
        assert!(
            lines[card_top + 5]
                .contains("Esc, then: j/k choose · Enter pick · 1-9 · y approve · n cancel"),
            "{text}"
        );
        assert!(
            lines[card_top + 7].contains("[INSERT]"),
            "the card sits right above the input: {text}"
        );
        assert!(text.ends_with("F1 help\n"), "{text}");

        // ↓ moves the ▸.
        let mut moved = conversation();
        moved.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Esc,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        moved.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Down,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = render_snapshot(&moved, 100, 30);
        assert!(text.contains("│▸ 2. No — cancel"), "{text}");
        assert!(
            text.contains("[NORMAL]  j/k Enter 1-9 y/n answer the card"),
            "{text}"
        );
        assert!(text.contains("j/k choose · Enter pick"), "{text}");
        assert!(text.ends_with("? help\n"), "{text}");
        assert!(text.contains("│  1. Yes — spawn new session"), "{text}");

        // Two decisions: K/N in the title, Tab in the hint; Other turns the input into a reply.
        let mut two = conversation();
        two.upsert_thread(sample_thread(5, ThreadStatus::Confirming, Some("alpha")));
        let text = render_snapshot(&two, 110, 32);
        assert!(
            text.contains("Decision 2/2 · #5 · Confirm this write?"),
            "{text}"
        );
        assert!(text.contains("· Tab next decision"), "{text}");
        two.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Esc,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        two.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('3'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = render_snapshot(&two, 110, 32);
        assert!(
            text.contains("[INSERT · Replying to #5: \"task 5\"]"),
            "{text}"
        );
        assert!(
            text.contains("Replying below: an agent name redirects it"),
            "{text}"
        );

        // No pending thread: no card.
        let mut settled = conversation();
        settled.upsert_thread(sample_thread(2, ThreadStatus::Closed, None));
        let text = render_snapshot(&settled, 100, 30);
        assert!(!text.contains("Start a new agent?"), "{text}");
        assert!(text.contains("#2 · Closed."), "{text}");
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
        assert!(text.contains("Keyboard Shortcuts · Esc closes"), "{text}");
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
    fn the_palette_is_calm_no_solid_blocks_accent_prompt_and_mode_badges() {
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
        let (x, y) = find(&buffer, "[INSERT]");
        assert_eq!(buffer[(x, y)].fg, palette::ACCENT, "INSERT badge");
        let (x, y) = find(&buffer, "▸ 1.");
        assert_eq!(buffer[(x, y)].fg, palette::ACCENT, "the selection");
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
        let (x, y) = find(&buffer, "Decision 1/1");
        assert_eq!(buffer[(x - 2, y)].fg, palette::AMBER, "the card's border");
        let (x, y) = find(&buffer, "Enter sends");
        assert_eq!(buffer[(x, y)].fg, palette::MUTED, "hints");
        app.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Esc,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let buffer = draw(&app);
        let (x, y) = find(&buffer, "[NORMAL]");
        assert_eq!(buffer[(x, y)].fg, palette::SKY, "NORMAL badge");
        let mut failed = conversation();
        let mut thread = crate::tui::app::tests::sample_thread(9, ThreadStatus::Failed, Some("x"));
        thread.error = Some("boom".to_owned());
        failed.upsert_thread(thread);
        let buffer = draw(&failed);
        let (x, y) = find(&buffer, "#9 · Failed: boom");
        assert_eq!(buffer[(x, y)].fg, palette::ROSE, "failed");
    }

    #[test]
    fn a_long_line_is_quoted_in_two_rows_and_the_reply_shows_on_the_input_border() {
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
        app.mode = InputMode::Normal;
        app.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('3'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = render_snapshot(&app, 110, 30);
        assert!(
            text.contains(
                "[INSERT · Replying to #7: \"rewrite the whole retry module to use ex…\"]"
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
            running_text.contains(&format!("{clock}   +0.0s  queued")),
            "{running_text}"
        );
        assert!(
            running_text.contains("+0.4s  routed  jev: read (0.98)"),
            "{running_text}"
        );
        assert!(
            running_text
                .contains("started  ask dispatch-ask-10 (claude-sonnet-5-5)  [3.2s running]"),
            "{running_text}"
        );

        // Once answered and stopped, the running marker disappears and durations show on end events.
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
            },
        );
        app.upsert_thread(active);
        let done_text = render_snapshot(&app, 110, 24);
        assert!(!done_text.contains("running]"), "{done_text}");
        assert!(
            done_text.contains("+4.5s  answered  dispatch-ask-10 (claude-sonnet-5-5)  [4.0s]"),
            "{done_text}"
        );
        assert!(
            done_text.contains("+4.6s  stopped  dispatch-ask-10  [4.1s]"),
            "{done_text}"
        );
    }
}
