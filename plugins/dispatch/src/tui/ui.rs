//! Ratatui 0.30 rendering for the dispatch front-door TUI, honoring tx's active theme palette.
//!
//! Layout:
//! - Header bar (1 row): title, unread inbox count, active threads count, pending confirm count.
//! - Body (left 46% / right 54%):
//!   - Top-left: Inbox list (`waiting`/`dispatch-question` above `done`, priority & unread badges).
//!   - Bottom-left: Live Threads (`#id`, status badge, target agent, `[parent updated]` badge).
//!   - Right: Detail pane (confirm/approval/ask banner when applicable, routing explanation + Q&A
//!     fork / merge state for threads, or summary + artifact preview + history for inbox items).
//! - Bottom: Always-open input bar (3 rows) + keybind/status footer (1 row).

use std::collections::BTreeMap;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use tx_client::render::reltime;
use tx_client::theme::{Role, active};

use crate::types::{
    Action, ClassifierKind, Correction, ForkKind, LedgerEntry, Stage, Thread, ThreadStatus,
};

use super::app::{App, DetailSource, Focus, InputMode, ThreadBadge};
use super::client::{InboxAvailability, InboxItem, sanitize_single_line};

const KEYS_LIST: &str = "Tab focus  j/k move  Enter act  r reply  a ask  M merge  R redirect  d dismiss  s snooze  g goto  q quit";
const KEYS_INPUT: &str = "Enter send  Esc cancel/focus lists  Tab switch pane  Ctrl+C quit";

fn border_style(focused: bool) -> Style {
    let theme = active();
    if focused {
        theme.style(Role::RuleActive)
    } else {
        theme.style(Role::Rule)
    }
}

fn title_style(focused: bool) -> Style {
    let theme = active();
    if focused {
        theme.style(Role::Accent).add_modifier(Modifier::BOLD)
    } else {
        theme.style(Role::Muted)
    }
}

fn highlight_style(focused: bool) -> Style {
    let theme = active();
    if focused {
        theme
            .style(Role::Selection)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else {
        theme.style(Role::Selection).add_modifier(Modifier::BOLD)
    }
}

fn truncate(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= width {
        return text.to_owned();
    }
    if width == 1 {
        return "…".to_owned();
    }
    let mut output: String = text.chars().take(width - 1).collect();
    output.push('…');
    output
}

pub fn render(app: &App, frame: &mut Frame) {
    let area = frame.area();
    if area.width < 24 || area.height < 10 {
        frame.render_widget(
            Paragraph::new("tx dispatch: terminal too small").style(active().style(Role::Muted)),
            area,
        );
        return;
    }

    let [header_area, body_area, input_area, footer_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(6),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .areas(area);

    render_header(app, frame, header_area);

    let [left_area, right_area] =
        Layout::horizontal([Constraint::Percentage(46), Constraint::Percentage(54)])
            .areas(body_area);
    let [inbox_area, threads_area] =
        Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(left_area);

    render_inbox(app, frame, inbox_area);
    render_threads(app, frame, threads_area);
    render_detail(app, frame, right_area);
    render_input(app, frame, input_area);
    render_footer(app, frame, footer_area);
}

fn render_header(app: &App, frame: &mut Frame, area: Rect) {
    let theme = active();
    let unread = app.unread_inbox_count();
    let open_inbox = app.inbox.iter().filter(|item| item.is_active()).count();
    let active_threads = app.active_threads_count();
    let pending_confirm = app.pending_confirm_count();

    let mut spans = vec![
        Span::styled(
            " tx dispatch",
            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  │  ", theme.style(Role::Rule)),
    ];
    match app.inbox_availability {
        InboxAvailability::Available => {
            let unread_style = if unread > 0 {
                theme.style(Role::Signal).add_modifier(Modifier::BOLD)
            } else {
                theme.style(Role::Muted)
            };
            spans.push(Span::styled(
                format!("inbox {open_inbox} ({unread} new)"),
                unread_style,
            ));
        }
        InboxAvailability::Unavailable => {
            spans.push(Span::styled("inbox: standalone", theme.style(Role::Muted)));
        }
    }
    spans.push(Span::styled("  ·  ", theme.style(Role::Rule)));
    spans.push(Span::styled(
        format!("threads {active_threads} live"),
        if active_threads > 0 {
            theme.style(Role::Working)
        } else {
            theme.style(Role::Muted)
        },
    ));
    if pending_confirm > 0 {
        spans.push(Span::styled("  ·  ", theme.style(Role::Rule)));
        spans.push(Span::styled(
            format!("{pending_confirm} awaiting confirm"),
            theme.style(Role::Signal).add_modifier(Modifier::BOLD),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn inbox_status_glyph(status: &str) -> &'static str {
    match status {
        "new" => "●",
        "seen" => "○",
        "discussing" => "◆",
        "snoozed" => "z",
        "answered" => "✓",
        "dismissed" => "×",
        _ => "·",
    }
}

fn inbox_priority_badge(priority: &str) -> (&'static str, Role) {
    match priority {
        "urgent" => ("!", Role::Failed),
        "low" => ("·", Role::Muted),
        _ => (" ", Role::Muted),
    }
}

fn render_inbox(app: &App, frame: &mut Frame, area: Rect) {
    let theme = active();
    let focused = app.focus == Focus::Inbox;
    let unread = app.unread_inbox_count();
    let title = match app.inbox_availability {
        InboxAvailability::Available if unread > 0 => format!(" Inbox ({unread} new) "),
        InboxAvailability::Available => format!(" Inbox ({}) ", app.inbox.len()),
        InboxAvailability::Unavailable => " Inbox (not installed) ".to_owned(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style(focused))
        .title(Span::styled(title, title_style(focused)));

    if app.inbox_availability == InboxAvailability::Unavailable {
        frame.render_widget(
            Paragraph::new("Inbox plugin not installed — running standalone.")
                .style(theme.style(Role::Muted))
                .wrap(Wrap { trim: true })
                .block(block),
            area,
        );
        return;
    }

    if app.inbox.is_empty() {
        frame.render_widget(
            Paragraph::new("Inbox empty — nothing needs you.")
                .style(theme.style(Role::Muted))
                .wrap(Wrap { trim: true })
                .block(block),
            area,
        );
        return;
    }

    let inner_width = area.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = app
        .inbox
        .iter()
        .map(|item| inbox_row(item, inner_width))
        .collect();
    let mut state = ListState::default();
    state.select(Some(app.selected_inbox));
    let list = List::new(items)
        .block(block)
        .highlight_style(highlight_style(focused))
        .highlight_symbol("▸ ");
    frame.render_stateful_widget(list, area, &mut state);
}

fn inbox_row(item: &InboxItem, max_width: usize) -> ListItem<'static> {
    let theme = active();
    let (priority_mark, priority_role) = inbox_priority_badge(&item.priority);
    let glyph_style = match item.status.as_str() {
        "new" => theme.style(Role::Signal).add_modifier(Modifier::BOLD),
        "snoozed" => theme.style(Role::Muted),
        _ => theme.style(Role::Info),
    };
    let kind_style = match item.kind.as_str() {
        "waiting" | "dispatch-question" | "blocked" | "decision" => {
            theme.style(Role::Signal).add_modifier(Modifier::BOLD)
        }
        _ => theme.style(Role::Muted),
    };
    let agent_style = if item.is_unread() {
        theme.style(Role::Text).add_modifier(Modifier::BOLD)
    } else if !item.is_active() {
        theme.style(Role::Muted)
    } else {
        theme.style(Role::Text)
    };
    let artifact_badge = if item.artifact.is_some() { " ▣" } else { "" };
    let kind_short = match item.kind.as_str() {
        "dispatch-question" => "question",
        "dispatch-ack" => "ack",
        other => other,
    };
    let prefix_len = 2 + 2 + 9 + 11 + artifact_badge.chars().count();
    let summary_width = max_width.saturating_sub(prefix_len);
    let summary = truncate(&item.display_summary(), summary_width);

    ListItem::new(Line::from(vec![
        Span::styled(
            format!("{} ", inbox_status_glyph(&item.status)),
            glyph_style,
        ),
        Span::styled(
            format!("{priority_mark} "),
            theme.style(priority_role).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("{:<8} ", truncate(kind_short, 8)), kind_style),
        Span::styled(format!("{:<10} ", truncate(&item.agent, 10)), agent_style),
        Span::styled(summary, theme.style(Role::Text)),
        Span::styled(
            artifact_badge.to_owned(),
            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
        ),
    ]))
}

fn badge_style(badge: ThreadBadge) -> Style {
    let theme = active();
    match badge {
        ThreadBadge::Queued => theme.style(Role::Muted),
        ThreadBadge::Confirming => theme.style(Role::Signal).add_modifier(Modifier::BOLD),
        ThreadBadge::Running | ThreadBadge::ChangeFork => theme.style(Role::Working),
        ThreadBadge::QaFork => theme.style(Role::Info),
        ThreadBadge::MergeReady => theme.style(Role::Signal).add_modifier(Modifier::BOLD),
        ThreadBadge::Conflict | ThreadBadge::Blocked | ThreadBadge::Failed => {
            theme.style(Role::Failed).add_modifier(Modifier::BOLD)
        }
        ThreadBadge::Done => theme.style(Role::Muted),
    }
}

fn render_threads(app: &App, frame: &mut Frame, area: Rect) {
    let theme = active();
    let focused = app.focus == Focus::Threads;
    let title = format!(" Live Threads ({}) ", app.threads.len());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style(focused))
        .title(Span::styled(title, title_style(focused)));

    if app.threads.is_empty() {
        frame.render_widget(
            Paragraph::new("No dispatch threads yet — type below and press Enter.")
                .style(theme.style(Role::Muted))
                .wrap(Wrap { trim: true })
                .block(block),
            area,
        );
        return;
    }

    let inner_width = area.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = app
        .threads
        .iter()
        .map(|thread| thread_row(thread, inner_width))
        .collect();
    let mut state = ListState::default();
    state.select(Some(app.selected_thread));
    let list = List::new(items)
        .block(block)
        .highlight_style(highlight_style(focused))
        .highlight_symbol("▸ ");
    frame.render_stateful_widget(list, area, &mut state);
}

fn thread_row(thread: &Thread, max_width: usize) -> ListItem<'static> {
    let theme = active();
    let badge = ThreadBadge::of(thread);
    let badge_cell = format!("{:<13} ", format!("[{}]", badge.label()));
    let target = thread
        .target
        .as_deref()
        .map(|agent| format!("→ {agent} "))
        .unwrap_or_default();
    let stale = if thread.fork.as_ref().is_some_and(|fork| fork.parent_updated) {
        " [parent updated]"
    } else {
        ""
    };
    let id_text = format!("#{:<3} ", thread.id);
    let used = id_text.chars().count()
        + badge_cell.chars().count()
        + target.chars().count()
        + stale.chars().count();
    let summary = truncate(
        &sanitize_single_line(&thread.text),
        max_width.saturating_sub(used),
    );

    let mut spans = vec![
        Span::styled(id_text, theme.style(Role::Accent)),
        Span::styled(badge_cell, badge_style(badge)),
    ];
    if !target.is_empty() {
        spans.push(Span::styled(
            target,
            theme.style(Role::Text).add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::styled(summary, theme.style(Role::Text)));
    if !stale.is_empty() {
        spans.push(Span::styled(
            stale.to_owned(),
            theme.style(Role::Signal).add_modifier(Modifier::BOLD),
        ));
    }
    ListItem::new(Line::from(spans))
}

fn render_detail(app: &App, frame: &mut Frame, area: Rect) {
    let theme = active();
    let (title, lines) = match app.effective_detail_source() {
        DetailSource::Inbox => match app.selected_inbox_item() {
            Some(item) => (
                format!(" Detail · Inbox · {} ", item.agent),
                inbox_detail_lines(item, app),
            ),
            None => (
                " Detail ".to_owned(),
                vec![Line::styled(
                    "Select an inbox item or dispatch thread to inspect.",
                    theme.style(Role::Muted),
                )],
            ),
        },
        DetailSource::Thread => match app.selected_thread() {
            Some(thread) => (
                format!(" Detail · Thread #{} ", thread.id),
                thread_detail_lines(thread, app),
            ),
            None => (
                " Detail ".to_owned(),
                vec![Line::styled(
                    "Type a line below to queue a dispatch, or press Tab to browse.",
                    theme.style(Role::Muted),
                )],
            ),
        },
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style(false))
        .title(Span::styled(title, title_style(false)));

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((app.detail_scroll, 0))
            .block(block),
        area,
    );
}

fn inbox_detail_lines(item: &InboxItem, app: &App) -> Vec<Line<'static>> {
    let theme = active();
    let bold = theme.style(Role::Text).add_modifier(Modifier::BOLD);
    let muted = theme.style(Role::Muted);
    let mut lines = vec![
        Line::from(vec![
            Span::styled(item.agent.clone(), bold),
            Span::styled(
                format!("  {} · {} · {}", item.kind, item.status, item.priority),
                muted,
            ),
        ]),
        Line::styled(
            format!(
                "updated {} · created {} · id {}",
                reltime(Some(item.updated_at), app.now),
                reltime(Some(item.created_at), app.now),
                truncate(&item.id, 12),
            ),
            muted,
        ),
    ];

    if let Some(until) = item.snooze_until {
        let minutes = ((until - app.now) / 60.0).ceil().max(0.0);
        lines.push(Line::styled(
            format!("snoozed, returns in {minutes}m"),
            theme.style(Role::Signal),
        ));
    }

    lines.push(Line::default());
    for summary_line in item.summary.lines() {
        lines.push(Line::styled(
            sanitize_single_line(summary_line),
            theme.style(Role::Text),
        ));
    }

    if let Some(artifact_id) = &item.artifact {
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled(
                "Artifact ",
                theme.style(Role::Accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(artifact_id.clone(), bold),
        ]));
        if let Some(preview) = app.artifact_previews.get(artifact_id) {
            for preview_line in preview.lines() {
                lines.push(Line::styled(format!("  {preview_line}"), muted));
            }
        } else {
            lines.push(Line::styled("  (preview loading…)", muted));
        }
    }

    if !item.history.is_empty() {
        lines.push(Line::default());
        lines.push(Line::styled(
            "History",
            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
        ));
        for entry in item.history.iter().rev() {
            let mut text = format!(
                "{} {} {}: {}",
                reltime(Some(entry.at), app.now),
                entry.status,
                entry.kind,
                sanitize_single_line(&entry.summary)
            );
            if let Some(note) = &entry.note {
                text.push_str(&format!(" — {}", sanitize_single_line(note)));
            }
            lines.push(Line::styled(text, muted));
        }
    }

    lines
}

fn thread_detail_lines(thread: &Thread, app: &App) -> Vec<Line<'static>> {
    let theme = active();
    let bold = theme.style(Role::Text).add_modifier(Modifier::BOLD);
    let muted = theme.style(Role::Muted);
    let section = theme.style(Role::Accent).add_modifier(Modifier::BOLD);
    let badge = ThreadBadge::of(thread);

    let mut lines = Vec::new();

    if let Some(banner) = confirm_banner(thread) {
        lines.push(Line::styled(
            banner,
            theme
                .style(Role::Signal)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED),
        ));
        lines.push(Line::default());
    }

    let mut header = vec![
        Span::styled(format!("#{} ", thread.id), section),
        Span::styled(format!("[{}] ", badge.label()), badge_style(badge)),
    ];
    if let Some(target) = &thread.target {
        header.push(Span::styled(format!("→ {target}  "), bold));
    }
    header.push(Span::styled(
        format!("status: {}", status_name(thread.status)),
        muted,
    ));
    lines.push(Line::from(header));
    lines.push(Line::styled(
        format!(
            "updated {} · created {}",
            reltime(Some(thread.updated_at), app.now),
            reltime(Some(thread.created_at), app.now),
        ),
        muted,
    ));

    lines.push(Line::default());
    lines.push(Line::styled(
        sanitize_single_line(&thread.text),
        theme.style(Role::Text),
    ));

    if let Some(answer) = &thread.answer {
        lines.push(Line::default());
        lines.push(Line::styled("Answer", section));
        for answer_line in answer.lines() {
            lines.push(Line::styled(
                sanitize_single_line(answer_line),
                theme.style(Role::Text),
            ));
        }
    }

    if let Some(fork) = &thread.fork {
        lines.push(Line::default());
        let kind_label = match fork.kind {
            ForkKind::Qa => "Q&A Fork",
            ForkKind::Change => "Change Fork",
        };
        lines.push(Line::styled(kind_label, section));
        let turn_state = if fork.turn.done_at.is_some() {
            "turn complete"
        } else if fork.turn.seen_working {
            "working"
        } else {
            "starting"
        };
        lines.push(Line::from(vec![
            Span::styled(fork.fork_agent.clone(), bold),
            Span::styled(
                format!(
                    " of {} · base {} · {turn_state}",
                    fork.parent_agent,
                    &fork.base_sha[..fork.base_sha.len().min(10)],
                ),
                muted,
            ),
        ]));
        if fork.promoted {
            lines.push(Line::styled(
                "promoted from Q&A to change fork",
                theme.style(Role::Info),
            ));
        }
        if fork.parent_updated {
            lines.push(Line::styled(
                format!(
                    "⚠ parent {} updated since fork ({} ago)",
                    fork.parent_agent,
                    reltime(Some(fork.created_at), app.now)
                ),
                theme.style(Role::Signal).add_modifier(Modifier::BOLD),
            ));
        }
        if fork.kind == ForkKind::Change && thread.status != ThreadStatus::Merged {
            lines.push(Line::styled(
                "Press [M] to merge commits + summary back into parent.",
                theme.style(Role::Info),
            ));
        }
    }

    if let Some(merge) = &thread.merge {
        lines.push(Line::default());
        lines.push(Line::styled("Merge Status", section));
        if !merge.commits.is_empty() {
            lines.push(Line::styled(
                format!("commits: {}", merge.commits.join(", ")),
                theme.style(Role::Text),
            ));
        }
        if !merge.files.is_empty() {
            lines.push(Line::styled(
                format!("files: {}", merge.files.join(", ")),
                muted,
            ));
        }
        if let Some(note) = &merge.note {
            lines.push(Line::styled(
                sanitize_single_line(note),
                if matches!(
                    thread.status,
                    ThreadStatus::MergeConflict | ThreadStatus::MergeBlocked
                ) {
                    theme.style(Role::Failed)
                } else {
                    theme.style(Role::Text)
                },
            ));
        }
        if let Some(path) = &merge.note_path {
            lines.push(Line::styled(format!("note: {}", path.display()), muted));
        }
    }

    if let Some(job) = &thread.job {
        lines.push(Line::default());
        lines.push(Line::styled("Job Agent", section));
        lines.push(Line::styled(
            format!(
                "{} ({})",
                job.agent,
                if job.done_at.is_some() {
                    "finished"
                } else if job.seen_working {
                    "working"
                } else {
                    "starting"
                }
            ),
            muted,
        ));
    }

    if let Some(error) = &thread.error {
        lines.push(Line::default());
        lines.push(Line::styled(
            format!("Error: {}", sanitize_single_line(error)),
            theme.style(Role::Failed).add_modifier(Modifier::BOLD),
        ));
    }

    lines.push(Line::default());
    lines.push(Line::styled("Routing Explanation", section));
    if !thread.reason.is_empty() {
        lines.push(Line::styled(
            format!("why: {}", sanitize_single_line(&thread.reason)),
            theme.style(Role::Text),
        ));
    }
    if let Some(entries) = app.explanations.get(&thread.id) {
        for entry in entries {
            push_ledger_lines(&mut lines, entry);
        }
    } else if thread.reason.is_empty() {
        lines.push(Line::styled("waiting for decision…", muted));
    }

    lines
}

fn confirm_banner(thread: &Thread) -> Option<String> {
    match thread.status {
        ThreadStatus::Confirming => {
            let target = thread.target.as_deref().unwrap_or("target");
            Some(format!(
                " CONFIRM WRITE → {target}  [Enter] confirm  [R] redirect "
            ))
        }
        ThreadStatus::AwaitingApproval => {
            let spawn_name = match &thread.action {
                Some(Action::Spawn { name, .. }) => name.as_str(),
                _ => thread.target.as_deref().unwrap_or("new agent"),
            };
            Some(format!(
                " APPROVE SPAWN {spawn_name}  [Enter] approve  [R] redirect "
            ))
        }
        ThreadStatus::Asking => {
            let candidates = match &thread.action {
                Some(Action::Ask { candidates, .. }) if !candidates.is_empty() => {
                    let list = candidates
                        .iter()
                        .take(3)
                        .map(|candidate| {
                            format!("{} {:.0}%", candidate.agent, candidate.probability * 100.0)
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(" ({list})")
                }
                _ => String::new(),
            };
            Some(format!(" CHOOSE TARGET{candidates}  [R] redirect "))
        }
        _ => None,
    }
}

fn push_ledger_lines(lines: &mut Vec<Line<'static>>, entry: &LedgerEntry) {
    let theme = active();
    let muted = theme.style(Role::Muted);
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
            lines.push(Line::styled(
                format!(
                    "stage: {stage} · rule: {}",
                    sanitize_single_line(&decision.rule)
                ),
                muted,
            ));
            if *shadowed {
                lines.push(Line::styled(
                    "shadowed: confirm-first held write for confirmation",
                    theme.style(Role::Signal),
                ));
            }
            if let Some(classification) = &decision.classification {
                let kind = match classification.classifier {
                    ClassifierKind::Jev => "jev",
                    ClassifierKind::Fallback => "fallback",
                };
                lines.push(Line::styled(
                    format!(
                        "classifier: {kind} · p(read) {:.2} · action: {} · target: {}",
                        classification.is_read,
                        top_probabilities(&classification.action),
                        top_probabilities(&classification.target),
                    ),
                    muted,
                ));
            }
            if let Some(sticky) = sticky {
                lines.push(Line::styled(format!("sticky: {}", sticky.agent), muted));
            }
        }
        LedgerEntry::Correction { correction, .. } => {
            let text = match correction {
                Correction::Confirm => "correction: confirmed".to_owned(),
                Correction::Redirect { target } => format!("correction: redirected → {target}"),
                Correction::Close => "correction: closed".to_owned(),
            };
            lines.push(Line::styled(text, theme.style(Role::Info)));
        }
    }
}

fn top_probabilities(map: &BTreeMap<String, f64>) -> String {
    let mut pairs: Vec<(&String, &f64)> = map.iter().collect();
    pairs.sort_by(|left, right| {
        right
            .1
            .partial_cmp(left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.0.cmp(right.0))
    });
    pairs
        .into_iter()
        .take(3)
        .map(|(name, probability)| format!("{name} {probability:.2}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn status_name(status: ThreadStatus) -> &'static str {
    match status {
        ThreadStatus::Queued => "queued",
        ThreadStatus::Executing => "executing",
        ThreadStatus::Confirming => "confirming",
        ThreadStatus::AwaitingApproval => "awaiting-approval",
        ThreadStatus::Asking => "asking",
        ThreadStatus::WaitingForAgent => "waiting-for-agent",
        ThreadStatus::Sent => "sent",
        ThreadStatus::QaFork => "qa-fork",
        ThreadStatus::Answered => "answered",
        ThreadStatus::ChangeFork => "change-fork",
        ThreadStatus::MergeQueued => "merge-queued",
        ThreadStatus::Merged => "merged",
        ThreadStatus::MergeConflict => "merge-conflict",
        ThreadStatus::MergeBlocked => "merge-blocked",
        ThreadStatus::Running => "running",
        ThreadStatus::Done => "done",
        ThreadStatus::Closed => "closed",
        ThreadStatus::Failed => "failed",
    }
}

fn render_input(app: &App, frame: &mut Frame, area: Rect) {
    let theme = active();
    let focused = app.focus == Focus::Input;
    let title = match &app.input_mode {
        InputMode::Dispatch => " Dispatch Input (Enter sends · Tab lists) ".to_owned(),
        InputMode::ReplyInbox { agent, .. } => {
            format!(" Reply to {agent} (inbox item · Esc cancels) ")
        }
        InputMode::AskQa { agent } => format!(" Ask Q&A Fork on {agent} (Esc cancels) "),
        InputMode::Redirect {
            thread_id,
            candidates,
        } => {
            if candidates.is_empty() {
                format!(" Redirect #{thread_id} to agent (Esc cancels) ")
            } else {
                format!(" Redirect #{thread_id} ({}) ", candidates.join(" / "))
            }
        }
    };
    let border = if focused && app.input_mode != InputMode::Dispatch {
        theme.style(Role::Signal)
    } else {
        border_style(focused)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border)
        .title(Span::styled(title, title_style(focused)));

    let prompt = match &app.input_mode {
        InputMode::Dispatch => "> ",
        InputMode::ReplyInbox { .. } => "reply> ",
        InputMode::AskQa { .. } => "ask> ",
        InputMode::Redirect { .. } => "agent> ",
    };

    let content = if app.input.is_empty() && !focused {
        Line::from(vec![
            Span::styled(prompt, theme.style(Role::Accent)),
            Span::styled(
                "Type a command or question, Enter to dispatch…",
                theme.style(Role::Muted),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(
                prompt,
                theme.style(Role::Accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(app.input.text.clone(), theme.style(Role::Text)),
        ])
    };

    frame.render_widget(Paragraph::new(content).block(block), area);

    if focused {
        let prompt_len = prompt.chars().count() as u16;
        let max_x = area.x + area.width.saturating_sub(2);
        let cursor_x = (area.x + 1 + prompt_len + app.input.cursor as u16).min(max_x);
        let cursor_y = area.y + 1;
        frame.set_cursor_position(Position::new(cursor_x, cursor_y));
    }
}

fn render_footer(app: &App, frame: &mut Frame, area: Rect) {
    let theme = active();
    let line = if let Some(notice) = &app.notice {
        Line::from(vec![
            Span::styled(
                format!(" ! {notice} "),
                theme.style(Role::Failed).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", theme.style(Role::Rule)),
            Span::styled(KEYS_LIST, theme.style(Role::Muted)),
        ])
    } else if let Some(ack) = &app.last_ack {
        Line::from(vec![
            Span::styled(
                format!(" {ack} "),
                theme.style(Role::Working).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", theme.style(Role::Rule)),
            Span::styled(
                if app.focus == Focus::Input {
                    KEYS_INPUT
                } else {
                    KEYS_LIST
                },
                theme.style(Role::Muted),
            ),
        ])
    } else {
        let keys = if app.focus == Focus::Input {
            KEYS_INPUT
        } else {
            KEYS_LIST
        };
        Line::styled(format!(" {keys}"), theme.style(Role::Muted))
    };
    frame.render_widget(Paragraph::new(line), area);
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
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::types::{AgentTurn, Classification, Decision, ForkThread};

    fn render_snapshot(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
        terminal
            .draw(|frame| render(app, frame))
            .expect("draw frame");
        buffer_text(terminal.backend().buffer())
    }

    #[test]
    fn empty_state_standalone_renders_gracefully() {
        let app = App::new(InboxAvailability::Unavailable, 1_000.0);
        let text = render_snapshot(&app, 110, 30);
        assert!(text.contains("tx dispatch"), "{text}");
        assert!(text.contains("inbox: standalone"), "{text}");
        assert!(text.contains("Inbox plugin not installed"), "{text}");
        assert!(text.contains("No dispatch threads yet"), "{text}");
        assert!(text.contains("Dispatch Input"), "{text}");
    }

    #[test]
    fn populated_inbox_threads_confirm_banner_and_staleness_render() {
        let mut app = App::new(InboxAvailability::Available, 1_000.0);
        app.set_inbox(
            InboxAvailability::Available,
            vec![InboxItem {
                id: "item-1".to_owned(),
                key: "agent:alpha".to_owned(),
                agent: "alpha".to_owned(),
                agent_id: None,
                kind: "waiting".to_owned(),
                summary: "Needs approval on retry backoff".to_owned(),
                artifact: Some("art-42".to_owned()),
                priority: "urgent".to_owned(),
                status: "new".to_owned(),
                snooze_until: None,
                meta: None,
                history: Vec::new(),
                created_at: 900.0,
                updated_at: 960.0,
            }],
        );
        let confirm_thread = Thread {
            id: 42,
            text: "make retry exponential".to_owned(),
            status: ThreadStatus::Confirming,
            action: Some(Action::Forward {
                target: "alpha".to_owned(),
            }),
            target: Some("alpha".to_owned()),
            reason: "classifier p(target)=0.96".to_owned(),
            answer: None,
            fork: None,
            job: None,
            merge: None,
            inbox_item: None,
            focus_envelope: None,
            cwd: None,
            error: None,
            created_at: 950.0,
            updated_at: 980.0,
        };
        let mut stale_fork_thread = Thread {
            id: 41,
            text: "check timeout handling".to_owned(),
            status: ThreadStatus::QaFork,
            action: Some(Action::Read {
                target: Some("beta".to_owned()),
                tier1: true,
            }),
            target: Some("beta".to_owned()),
            reason: "read p=0.92".to_owned(),
            answer: Some("Timeout defaults to 30s.".to_owned()),
            fork: Some(ForkThread {
                dispatch_id: 41,
                kind: ForkKind::Qa,
                fork_agent: "beta-qa-41".to_owned(),
                parent_agent: "beta".to_owned(),
                parent_activity_at: Some(900.0),
                parent_updated: true,
                base_sha: "1234567890abcdef".to_owned(),
                promoted: false,
                turn: AgentTurn {
                    agent: "beta-qa-41".to_owned(),
                    baseline: 900.0,
                    seen_working: true,
                    done_at: Some(950.0),
                },
                created_at: 910.0,
            }),
            job: None,
            merge: None,
            inbox_item: None,
            focus_envelope: None,
            cwd: None,
            error: None,
            created_at: 910.0,
            updated_at: 970.0,
        };
        stale_fork_thread.updated_at = 970.0;
        app.set_threads(vec![confirm_thread, stale_fork_thread]);
        app.push_ledger_entry(LedgerEntry::Decision {
            id: 42,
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
        app.detail_source = DetailSource::Thread;
        app.last_ack = Some("#42 queued".to_owned());

        let text = render_snapshot(&app, 120, 32);
        assert!(text.contains("inbox 1 (1 new)"), "{text}");
        assert!(text.contains("1 awaiting confirm"), "{text}");
        assert!(text.contains("alpha"), "{text}");
        assert!(text.contains("[confirming]"), "{text}");
        assert!(text.contains("[parent updated]"), "{text}");
        assert!(text.contains("CONFIRM WRITE"), "{text}");
        assert!(text.contains("Routing Explanation"), "{text}");
        assert!(text.contains("classifier: jev"), "{text}");
        assert!(text.contains("#42 queued"), "{text}");
    }

    #[test]
    fn inbox_detail_with_artifact_history_and_reply_input_renders() {
        let mut app = App::new(InboxAvailability::Available, 1_000.0);
        app.set_inbox(
            InboxAvailability::Available,
            vec![InboxItem {
                id: "item-9".to_owned(),
                key: "agent:alpha".to_owned(),
                agent: "alpha".to_owned(),
                agent_id: None,
                kind: "decision".to_owned(),
                summary: "Choose exponential or linear retry".to_owned(),
                artifact: Some("art-99".to_owned()),
                priority: "urgent".to_owned(),
                status: "new".to_owned(),
                snooze_until: None,
                meta: None,
                history: vec![crate::tui::client::InboxHistoryEntry {
                    at: 920.0,
                    kind: "done".to_owned(),
                    summary: "Initial tests passed".to_owned(),
                    artifact: None,
                    priority: "normal".to_owned(),
                    status: "seen".to_owned(),
                    note: Some("replied".to_owned()),
                }],
                created_at: 900.0,
                updated_at: 960.0,
            }],
        );
        app.artifact_previews.insert(
            "art-99".to_owned(),
            "# Backoff options\n1. Exponential".to_owned(),
        );
        app.detail_source = DetailSource::Inbox;
        app.input_mode = InputMode::ReplyInbox {
            item_id: "item-9".to_owned(),
            agent: "alpha".to_owned(),
        };
        app.input.set("use exponential");

        let text = render_snapshot(&app, 120, 32);
        assert!(text.contains("Detail · Inbox · alpha"), "{text}");
        assert!(
            text.contains("Choose exponential or linear retry"),
            "{text}"
        );
        assert!(text.contains("Artifact art-99"), "{text}");
        assert!(text.contains("# Backoff options"), "{text}");
        assert!(text.contains("History"), "{text}");
        assert!(text.contains("Initial tests passed"), "{text}");
        assert!(text.contains("Reply to alpha"), "{text}");
        assert!(text.contains("reply> use exponential"), "{text}");
    }
}
