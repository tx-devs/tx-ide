//! The message viewer's state and drawing: the open items on the left (status, priority, kind,
//! agent, summary, artifact badge), the selected one's detail and history on the right, the
//! keys or a reply prompt at the bottom, and a centered keyboard shortcuts overlay (`?`, or F1
//! even while replying). Input becomes an [`Action`] that [`crate::run`] carries
//! out, so drawing and keys are testable without a terminal.

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use tx_client::render::reltime;

use crate::store::{Inbox, Item, Priority, Status};

pub const KEYS_HELP: &str =
    "j/k move  Enter seen  r reply  d dismiss  s snooze  g go to agent  o artifact  q quit  ? help";

/// Every binding, grouped, as shown in the `?` / F1 overlay.
pub const SHORTCUTS: &[(&str, &[(&str, &str)])] = &[
    (
        "Items",
        &[
            ("j/k ↓/↑", "select an item"),
            ("Enter", "mark the item seen"),
            ("r", "reply to the item's agent"),
            ("d", "dismiss the item"),
            ("s", "snooze the item"),
            ("g", "go to the item's agent"),
            ("o", "open the item's artifact"),
            ("?", "toggle this help"),
            ("q / Esc", "detach (resident) or quit"),
        ],
    ),
    (
        "Reply prompt",
        &[("Enter", "send the reply"), ("Esc", "cancel the reply")],
    ),
    (
        "Anywhere",
        &[
            ("F1", "toggle this help"),
            ("Ctrl+C", "detach (resident) or quit"),
        ],
    ),
    ("Help", &[("Esc / ? / q", "close this help")]),
];

/// What a key asked for, by item id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Seen(String),
    Reply { id: String, text: String },
    Dismiss(String),
    Snooze(String),
    Goto(String),
    OpenArtifact(String),
}

#[derive(Clone, Debug, Default)]
pub struct App {
    /// The open items (snoozed last), in reading order.
    pub items: Vec<Item>,
    pub selected: usize,
    pub now: f64,
    /// The reply being typed to the selected item.
    pub input: Option<String>,
    pub notice: Option<String>,
    /// The centered keyboard shortcuts overlay.
    pub show_help: bool,
    pub quit: bool,
    pub action: Option<Action>,
}

impl App {
    pub fn new(inbox: &Inbox, now: f64) -> Self {
        let mut app = Self::default();
        app.refresh(inbox, now);
        app
    }

    /// New items; the selection stays on the same item when it is still there.
    pub fn refresh(&mut self, inbox: &Inbox, now: f64) {
        let selected_id = self.selected_item().map(|item| item.id.clone());
        self.items = inbox.sorted(false).into_iter().cloned().collect();
        self.now = now;
        self.selected = selected_id
            .and_then(|id| self.items.iter().position(|item| item.id == id))
            .unwrap_or(self.selected)
            .min(self.items.len().saturating_sub(1));
    }

    pub fn selected_item(&self) -> Option<&Item> {
        self.items.get(self.selected)
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        if key.code == KeyCode::F(1) {
            self.show_help = !self.show_help;
            return;
        }
        if self.show_help {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')
            ) {
                self.show_help = false;
            }
            return;
        }
        if let Some(input) = &mut self.input {
            match key.code {
                KeyCode::Esc => self.input = None,
                KeyCode::Enter => {
                    let text = input.trim().to_owned();
                    self.input = None;
                    if let (false, Some(item)) = (text.is_empty(), self.selected_item()) {
                        self.action = Some(Action::Reply {
                            id: item.id.clone(),
                            text,
                        });
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(character) => input.push(character),
                _ => {}
            }
            return;
        }
        self.notice = None;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('j') | KeyCode::Down => {
                if self.selected + 1 < self.items.len() {
                    self.selected += 1;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            _ => {
                let Some(item) = self.selected_item() else {
                    return;
                };
                let id = item.id.clone();
                self.action = match key.code {
                    KeyCode::Enter => Some(Action::Seen(id)),
                    KeyCode::Char('r') => {
                        self.input = Some(String::new());
                        None
                    }
                    KeyCode::Char('d') => Some(Action::Dismiss(id)),
                    KeyCode::Char('s') => Some(Action::Snooze(id)),
                    KeyCode::Char('g') => Some(Action::Goto(id)),
                    KeyCode::Char('o') => match &item.artifact {
                        Some(_) => Some(Action::OpenArtifact(id)),
                        None => {
                            self.notice = Some("no artifact on this item".to_owned());
                            None
                        }
                    },
                    _ => None,
                };
            }
        }
    }
}

fn status_glyph(status: Status) -> &'static str {
    match status {
        Status::New => "●",
        Status::Seen => "○",
        Status::Discussing => "◆",
        Status::Snoozed => "z",
        Status::Answered => "✓",
        Status::Dismissed => "×",
    }
}

fn priority_mark(priority: Priority) -> &'static str {
    match priority {
        Priority::Urgent => "!",
        Priority::Normal => " ",
        Priority::Low => "·",
    }
}

fn row(item: &Item) -> ListItem<'static> {
    let style = match item.status {
        Status::New => Style::default().add_modifier(Modifier::BOLD),
        Status::Snoozed => Style::default().add_modifier(Modifier::DIM),
        _ => Style::default(),
    };
    let badge = if item.artifact.is_some() { " ▣" } else { "" };
    ListItem::new(Line::from(vec![
        Span::styled(
            format!(
                "{} {} {:<9} {:<12} ",
                status_glyph(item.status),
                priority_mark(item.priority),
                item.kind.as_str(),
                item.agent
            ),
            style,
        ),
        Span::raw(item.display_summary()),
        Span::styled(
            badge.to_owned(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ]))
}

fn detail(item: &Item, now: f64) -> Vec<Line<'static>> {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut lines = vec![
        Line::from(vec![
            Span::styled(item.agent.clone(), bold),
            Span::raw(format!(
                "  {} · {} · {}",
                item.kind.as_str(),
                item.status.as_str(),
                item.priority.as_str()
            )),
        ]),
        Line::from(format!(
            "updated {} · created {}",
            reltime(Some(item.updated_at), now),
            reltime(Some(item.created_at), now)
        )),
    ];
    if let Some(artifact) = &item.artifact {
        lines.push(Line::from(format!("artifact {artifact}  (o opens)")));
    }
    if let Some(until) = item.snooze_until {
        let minutes = ((until - now) / 60.0).ceil().max(0.0);
        lines.push(Line::from(format!("snoozed, back in {minutes}m")));
    }
    lines.push(Line::default());
    lines.push(Line::from(item.display_summary()));
    if !item.history.is_empty() {
        lines.push(Line::default());
        lines.push(Line::styled("History", bold));
        for entry in item.history.iter().rev() {
            let mut text = format!(
                "{} {} {}: {}",
                reltime(Some(entry.at), now),
                entry.status.as_str(),
                entry.kind.as_str(),
                crate::last_reply::summarize(&entry.summary)
            );
            if let Some(note) = &entry.note {
                text.push_str(&format!(" — {}", crate::last_reply::summarize(note)));
            }
            lines.push(Line::from(text));
        }
    }
    lines
}

pub fn render(app: &App, frame: &mut Frame) {
    let [title, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let unread = app
        .items
        .iter()
        .filter(|item| item.status == Status::New)
        .count();
    let active = app.items.iter().filter(|item| item.is_active()).count();
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" Inbox", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(format!("  {active} open · {unread} new")),
        ])),
        title,
    );
    if app.items.is_empty() {
        frame.render_widget(
            Paragraph::new("Nothing needs you.").block(Block::default().borders(Borders::ALL)),
            body,
        );
    } else {
        let [list_area, detail_area] =
            Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
                .areas(body);
        render_list(app, frame, list_area);
        if let Some(item) = app.selected_item() {
            frame.render_widget(
                Paragraph::new(detail(item, app.now))
                    .wrap(Wrap { trim: false })
                    .block(Block::default().borders(Borders::ALL).title(" Detail ")),
                detail_area,
            );
        }
    }
    let footer_line = match (&app.input, &app.notice) {
        (Some(input), _) => {
            let agent = app.selected_item().map_or("", |item| item.agent.as_str());
            Line::from(format!(
                " reply to {agent}: {input}█   (Enter sends, Esc cancels, F1 help)"
            ))
        }
        (None, Some(notice)) => Line::from(format!(" {notice}")),
        (None, None) => Line::styled(
            format!(" {KEYS_HELP}"),
            Style::default().add_modifier(Modifier::DIM),
        ),
    };
    frame.render_widget(Paragraph::new(footer_line), footer);
    if app.show_help {
        render_help(frame, frame.area());
    }
}

/// The centered keyboard shortcuts overlay.
fn render_help(frame: &mut Frame, area: Rect) {
    let bold = Style::default().add_modifier(Modifier::BOLD);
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
            bold.add_modifier(Modifier::UNDERLINED),
        ));
        for (keys, description) in bindings.iter() {
            lines.push(Line::from(vec![
                Span::styled(format!("  {keys:<key_width$}  "), bold),
                Span::raw(*description),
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
                .title(Span::styled(" Keyboard Shortcuts · Esc closes ", bold)),
        ),
        popup,
    );
}

fn render_list(app: &App, frame: &mut Frame, area: Rect) {
    let list = List::new(app.items.iter().map(row).collect::<Vec<_>>())
        .block(Block::default().borders(Borders::ALL).title(" Items "))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol("▸");
    let mut state = ListState::default().with_selected(Some(app.selected));
    frame.render_stateful_widget(list, area, &mut state);
}
