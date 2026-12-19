//! Ratatui 0.30 rendering for the dispatch front-door chat, honoring tx's active theme palette.
//!
//! Layout, top to bottom:
//! - Header (1 row): title, live and pending counts, a hint when the transcript is scrolled up.
//! - Transcript (the rest): every thread oldest first — `> <line>`, then its outcome in a line or
//!   two (`#N · Sent to alpha.`), then its routing note when `/explain N` asked for it. Follows
//!   the newest thread unless scrolled up.
//! - Confirmation banner (1–2 rows, only while a thread waits for the operator): the latest one.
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
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use tx_client::theme::{Role, active};

use crate::types::{ClassifierKind, Correction, LedgerEntry, Stage, Thread, ThreadStatus};

use super::app::{App, confirmation_prompt, is_pending, outcome};
use super::client::sanitize_single_line;

/// Rows of text inside the input box.
pub const INPUT_ROWS: u16 = 5;
const PROMPT: &str = "> ";
const CONTINUATION: &str = "  ";
const NOTE_INDENT: &str = "    ";

const KEYS: &str =
    "Enter send · Alt+Enter newline · PgUp/PgDn scroll · /explain N · /merge N · Esc quit · ? help";

/// Every binding, grouped, as shown in the `?` / F1 overlay.
pub const SHORTCUTS: &[(&str, &[(&str, &str)])] = &[
    (
        "Input",
        &[
            (
                "Enter",
                "send the line (or approve the pending confirmation)",
            ),
            ("Shift/Alt+Enter, Ctrl+J", "new line"),
            ("←/→ Home/End", "move the cursor (also Ctrl+A / Ctrl+E)"),
            ("Ctrl+W", "delete a word"),
            (
                "Esc",
                "clear the input; on empty input detach (resident) or quit",
            ),
        ],
    ),
    (
        "Confirmation (banner shown)",
        &[
            ("Enter / y / yes", "approve"),
            ("n / no / cancel", "cancel the thread"),
            (
                "no, <agent>",
                "redirect it to <agent> (or type a listed agent)",
            ),
        ],
    ),
    (
        "Commands",
        &[
            (
                "/explain [N]",
                "show / hide thread N's routing note (latest without N)",
            ),
            ("/merge N", "merge thread N's change fork back"),
            ("/help", "toggle this help"),
        ],
    ),
    (
        "Transcript",
        &[
            ("PgUp/PgDn", "scroll a page"),
            ("Ctrl+U / Ctrl+D", "scroll half a page"),
            ("↑/↓, mouse wheel", "scroll"),
        ],
    ),
    (
        "Anywhere",
        &[
            ("? (empty input), F1", "toggle this help"),
            ("Esc / ? / q", "close this help"),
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

fn outcome_style(thread: &Thread) -> Style {
    let theme = active();
    match thread.status {
        _ if is_pending(thread) => theme.style(Role::Signal).add_modifier(Modifier::BOLD),
        ThreadStatus::Failed | ThreadStatus::MergeConflict | ThreadStatus::MergeBlocked => {
            theme.style(Role::Failed).add_modifier(Modifier::BOLD)
        }
        ThreadStatus::Closed => theme.style(Role::Muted),
        _ if thread.status.is_active() => theme.style(Role::Working),
        _ => theme.style(Role::Info),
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

/// Every transcript row at `width` columns, oldest thread first.
pub fn transcript_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let theme = active();
    let mut lines = Vec::new();
    if app.threads.is_empty() {
        let muted = theme.style(Role::Muted);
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
    let user = theme.style(Role::Text).add_modifier(Modifier::BOLD);
    let note = theme.style(Role::Muted);
    for (index, thread) in app.threads.iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        for (row, text) in thread.text.lines().enumerate() {
            let prefix = if row == 0 { PROMPT } else { CONTINUATION };
            push_wrapped(&mut lines, prefix, &sanitize_single_line(text), width, user);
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
            Paragraph::new("tx dispatch: terminal too small").style(active().style(Role::Muted)),
            area,
        );
        return;
    }
    let banner = app
        .pending()
        .map(|thread| wrap(" ", &confirmation_prompt(thread), usize::from(area.width)));
    let banner_rows = banner.as_ref().map_or(0, |rows| rows.len().min(2) as u16);
    let [
        header_area,
        transcript_area,
        banner_area,
        input_area,
        footer_area,
    ] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(banner_rows),
        Constraint::Length(INPUT_ROWS + 2),
        Constraint::Length(1),
    ])
    .areas(area);

    render_transcript(app, frame, transcript_area);
    render_header(app, frame, header_area);
    if let Some(rows) = banner {
        let style = active()
            .style(Role::Signal)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED);
        let lines: Vec<Line> = rows
            .into_iter()
            .take(2)
            .map(|row| {
                let padded = format!("{row:<width$}", width = usize::from(area.width));
                Line::styled(padded, style)
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), banner_area);
    }
    render_input(app, frame, input_area);
    render_footer(app, frame, footer_area);
    if app.show_help {
        render_help(frame, area);
    }
}

fn render_header(app: &App, frame: &mut Frame, area: Rect) {
    let theme = active();
    let live = app.active_threads_count();
    let pending = app.pending_count();
    let mut spans = vec![
        Span::styled(
            " tx dispatch",
            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  │  ", theme.style(Role::Rule)),
        Span::styled(
            format!("{live} live"),
            if live > 0 {
                theme.style(Role::Working)
            } else {
                theme.style(Role::Muted)
            },
        ),
    ];
    if pending > 0 {
        spans.push(Span::styled("  ·  ", theme.style(Role::Rule)));
        spans.push(Span::styled(
            format!("{pending} awaiting you"),
            theme.style(Role::Signal).add_modifier(Modifier::BOLD),
        ));
    }
    if app.scroll_from_bottom > 0 {
        spans.push(Span::styled("  ·  ", theme.style(Role::Rule)));
        spans.push(Span::styled(
            "↑ scrolled — PgDn for newest",
            theme.style(Role::Info),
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

fn render_input(app: &App, frame: &mut Frame, area: Rect) {
    let theme = active();
    let title = match app.pending() {
        Some(thread) if app.input.is_empty() && thread.status != ThreadStatus::Asking => {
            format!(" Enter approves #{} · y / n / no, <agent> ", thread.id)
        }
        _ => " Dispatch · Enter sends · Alt+Enter new line · ? help ".to_owned(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme.style(Role::RuleActive))
        .title(Span::styled(
            title,
            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
        ));
    let inner_width = usize::from(area.width.saturating_sub(2));
    let (rows, (cursor_row, cursor_column)) =
        input_layout(&app.input.text, app.input.cursor, inner_width);
    let first_shown = (cursor_row + 1).saturating_sub(usize::from(INPUT_ROWS));
    let prompt_style = theme.style(Role::Accent).add_modifier(Modifier::BOLD);
    let lines: Vec<Line> = if app.input.is_empty() {
        vec![Line::from(vec![
            Span::styled(PROMPT, prompt_style),
            Span::styled("Type what you want done…", theme.style(Role::Muted)),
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
                        Span::styled(row[PROMPT.len()..].to_owned(), theme.style(Role::Text)),
                    ])
                } else {
                    Line::styled(row, theme.style(Role::Text))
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
    let theme = active();
    let keys = Span::styled(KEYS, theme.style(Role::Muted));
    let line = match (&app.notice, &app.last_ack) {
        (Some(notice), _) => Line::from(vec![
            Span::styled(
                format!(" ! {notice} "),
                theme.style(Role::Failed).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", theme.style(Role::Rule)),
            keys,
        ]),
        (None, Some(ack)) => Line::from(vec![
            Span::styled(
                format!(" {ack} "),
                theme.style(Role::Working).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", theme.style(Role::Rule)),
            keys,
        ]),
        (None, None) => Line::from(vec![Span::raw(" "), keys]),
    };
    frame.render_widget(Paragraph::new(line), area);
}

/// The centered keyboard shortcuts overlay.
fn render_help(frame: &mut Frame, area: Rect) {
    let theme = active();
    let key_width = SHORTCUTS
        .iter()
        .flat_map(|(_, bindings)| bindings.iter())
        .map(|(keys, _)| keys.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for (index, (group, bindings)) in SHORTCUTS.iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::styled(
            *group,
            theme.style(Role::Accent).add_modifier(Modifier::BOLD),
        ));
        for (keys, description) in bindings.iter() {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {keys:<key_width$}  "),
                    theme.style(Role::Text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(*description, theme.style(Role::Muted)),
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
                .border_style(theme.style(Role::RuleActive))
                .title(Span::styled(
                    " Keyboard Shortcuts · Esc closes ",
                    theme.style(Role::Accent).add_modifier(Modifier::BOLD),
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
        assert!(text.contains("? help"), "{text}");
        for gone in [
            "Live Threads",
            "Thread Detail",
            "Routing Explanation",
            "Inbox",
            "Confirm #",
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
    fn the_transcript_reads_oldest_first_with_the_banner_over_the_input() {
        let app = conversation();
        let text = render_snapshot(&app, 100, 24);
        check_snapshot("chat-100x24.txt", &text);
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
        let banner = text
            .lines()
            .find(|line| line.contains("Confirm #2"))
            .unwrap();
        assert!(
            banner.contains(
                "Confirm #2: start agent add-rate-limiting in /src/backend? [Enter/y] approve · [n] cancel"
            ),
            "{text}"
        );
        let banner_row = text
            .lines()
            .position(|line| line.contains("Confirm #2"))
            .unwrap();
        let input_top = text
            .lines()
            .position(|line| line.contains("Enter approves #2"))
            .unwrap();
        assert_eq!(
            banner_row + 2,
            input_top,
            "the banner (two rows at this width) sits right above the input"
        );

        // No pending thread: no banner.
        let mut settled = conversation();
        settled.upsert_thread(sample_thread(2, ThreadStatus::Closed, None));
        let text = render_snapshot(&settled, 100, 24);
        assert!(!text.contains("Confirm #"), "{text}");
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
        let text = render_snapshot(&app, 110, 30);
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
        let text = render_snapshot(&app, 110, 30);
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
}
