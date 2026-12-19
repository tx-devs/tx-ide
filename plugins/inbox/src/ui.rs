//! The message viewer's state and drawing: the open items on the left (status, priority, kind,
//! agent, summary, artifact badge), the selected one's detail and history on the right, the
//! keys or a reply prompt at the bottom, and a centered keyboard shortcuts overlay (`?`, or F1
//! even while replying). Input becomes an [`Action`] that [`crate::run`] carries
//! out, so drawing and keys are testable without a terminal.
//!
//! [`Pane`] picks what one terminal draws: both boxes split by `[` / `]` (the default), the list
//! alone, or the detail alone; a list pane and a detail pane in two tmux panes stay in step
//! through [`crate::focus`].

use std::collections::BTreeMap;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Color;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use tx_client::palette::calm;
use tx_client::render::reltime;

use crate::store::{Inbox, Item, Kind, Priority, Status};

pub const KEYS_HELP: &str = "j/k move  Enter seen  r reply  d dismiss  s snooze  g goto  o artifact  f filter  q quit  ? help";
pub const KEYS_DETAIL: &str = "j/k scroll  PgUp/PgDn page  q quit  ? help";

/// The list's share of the width in the split view, and its bounds and step for `[` / `]`.
pub const SPLIT_DEFAULT: u16 = 55;
pub const SPLIT_MINIMUM: u16 = 20;
pub const SPLIT_MAXIMUM: u16 = 80;
pub const SPLIT_STEP: u16 = 5;
const PAGE: u16 = 10;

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
            ("f", "filter: needs you (default) / all open"),
            ("?", "toggle this help"),
            ("q / Esc", "detach (resident) or quit"),
        ],
    ),
    (
        "Split view (--pane both)",
        &[("[ / ]", "narrow / widen the list (5% steps, 20–80%)")],
    ),
    (
        "Detail pane (--pane detail)",
        &[
            ("j/k ↓/↑", "scroll the detail"),
            ("PgUp/PgDn", "scroll a page"),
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
            ("Esc / ? / q", "close this help"),
            ("Ctrl+C", "detach (resident) or quit"),
        ],
    ),
];

/// What one terminal draws (`tx inbox ui --pane both|list|detail`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pane {
    #[default]
    Both,
    List,
    Detail,
}

impl Pane {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "both" => Some(Pane::Both),
            "list" => Some(Pane::List),
            "detail" => Some(Pane::Detail),
            _ => None,
        }
    }
}

/// Which open items the list shows (`f` toggles).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    /// What needs the operator: waiting, decision, blocked and dispatch-question items, and
    /// finished work (`done`); fyi, answers and dispatch acks wait behind `f`.
    #[default]
    NeedsYou,
    AllOpen,
}

impl Filter {
    pub fn label(self) -> &'static str {
        match self {
            Filter::NeedsYou => "needs you",
            Filter::AllOpen => "all open",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Filter::NeedsYou => Filter::AllOpen,
            Filter::AllOpen => Filter::NeedsYou,
        }
    }

    fn shows(self, item: &Item) -> bool {
        match self {
            Filter::NeedsYou => item.kind.needs_you(),
            Filter::AllOpen => true,
        }
    }
}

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
    /// Every open item (snoozed last), in reading order.
    pub open_items: Vec<Item>,
    /// What the list shows: `open_items` through `filter`; in a detail pane, the followed item.
    pub items: Vec<Item>,
    pub filter: Filter,
    /// The item a detail pane shows: the list pane's focus (`None`: the list shows nothing).
    pub followed: Option<String>,
    pub selected: usize,
    pub now: f64,
    /// The reply being typed to the selected item.
    pub input: Option<String>,
    pub notice: Option<String>,
    /// The centered keyboard shortcuts overlay.
    pub show_help: bool,
    pub quit: bool,
    pub action: Option<Action>,
    pub pane: Pane,
    /// The list's share of the width in [`Pane::Both`], in percent.
    pub split_percent: u16,
    pub detail_scroll: u16,
    /// Artifact id → its first lines, for the detail.
    pub artifact_previews: BTreeMap<String, String>,
}

impl App {
    pub fn new(inbox: &Inbox, now: f64, pane: Pane) -> Self {
        let mut app = Self {
            pane,
            split_percent: SPLIT_DEFAULT,
            ..Self::default()
        };
        app.refresh(inbox, now);
        app
    }

    /// Shows `item_id` (the list pane's focus; `None` when the list shows nothing) in a detail
    /// pane; the detail scrolls back to the top when the item changes.
    pub fn follow(&mut self, item_id: Option<&str>) {
        if self.followed.as_deref() != item_id {
            self.followed = item_id.map(str::to_owned);
            self.detail_scroll = 0;
        }
        self.apply_filter();
    }

    /// The selected item's artifact when its preview is not loaded yet, and a detail shows it.
    pub fn artifact_to_preview(&self) -> Option<String> {
        if self.pane == Pane::List {
            return None;
        }
        self.selected_item()?
            .artifact
            .clone()
            .filter(|artifact| !self.artifact_previews.contains_key(artifact))
    }

    /// New items; the selection stays on the same item when it is still there.
    pub fn refresh(&mut self, inbox: &Inbox, now: f64) {
        self.open_items = inbox.sorted(false).into_iter().cloned().collect();
        self.now = now;
        self.apply_filter();
    }

    /// Rebuilds `items` from `open_items`; the selection stays on the same item when it is
    /// still shown.
    fn apply_filter(&mut self) {
        let selected_id = self.selected_item().map(|item| item.id.clone());
        self.items = self
            .open_items
            .iter()
            .filter(|item| match self.pane {
                Pane::Detail => self.followed.as_deref() == Some(item.id.as_str()),
                Pane::Both | Pane::List => self.filter.shows(item),
            })
            .cloned()
            .collect();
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
        if self.pane == Pane::Detail {
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
                KeyCode::Char('?') => self.show_help = true,
                KeyCode::Char('j') | KeyCode::Down => {
                    self.detail_scroll = self.detail_scroll.saturating_add(1);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.detail_scroll = self.detail_scroll.saturating_sub(1);
                }
                KeyCode::PageDown => self.detail_scroll = self.detail_scroll.saturating_add(PAGE),
                KeyCode::PageUp => self.detail_scroll = self.detail_scroll.saturating_sub(PAGE),
                _ => {}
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
            KeyCode::Char('f') => {
                self.filter = self.filter.toggled();
                self.detail_scroll = 0;
                self.apply_filter();
            }
            KeyCode::Char('[') if self.pane == Pane::Both => {
                self.split_percent = self
                    .split_percent
                    .saturating_sub(SPLIT_STEP)
                    .max(SPLIT_MINIMUM);
            }
            KeyCode::Char(']') if self.pane == Pane::Both => {
                self.split_percent = (self.split_percent + SPLIT_STEP).min(SPLIT_MAXIMUM);
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if self.selected + 1 < self.items.len() {
                    self.selected += 1;
                    self.detail_scroll = 0;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                    self.detail_scroll = 0;
                }
            }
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

fn foreground(color: Color) -> Style {
    Style::default().fg(color)
}

/// Needs a reply: amber; done: sage; the rest: muted.
fn kind_color(item: &Item) -> Color {
    match item.kind {
        _ if item.kind.needs_reply() => calm::AMBER,
        Kind::Done | Kind::Answer => calm::SAGE,
        _ => calm::MUTED,
    }
}

fn row(item: &Item) -> ListItem<'static> {
    let snoozed = item.status == Status::Snoozed;
    let tone = |color: Color| {
        let style = foreground(if snoozed { calm::MUTED } else { color });
        if item.status == Status::New {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        }
    };
    let priority_color = match item.priority {
        Priority::Urgent => calm::ROSE,
        _ => calm::MUTED,
    };
    let badge = if item.artifact.is_some() { " ▣" } else { "" };
    ListItem::new(Line::from(vec![
        Span::styled(
            format!("{} ", status_glyph(item.status)),
            tone(kind_color(item)),
        ),
        Span::styled(
            format!("{} ", priority_mark(item.priority)),
            foreground(priority_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{:<9} ", item.kind.as_str()),
            tone(kind_color(item)),
        ),
        Span::styled(format!("{:<12} ", item.agent), tone(calm::SKY)),
        Span::styled(
            item.display_summary(),
            if snoozed {
                foreground(calm::MUTED)
            } else {
                Style::default()
            },
        ),
        Span::styled(badge.to_owned(), foreground(calm::ACCENT)),
    ]))
}

/// A bordered box in the calm palette: muted gray rules, a muted title.
fn calm_block(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(foreground(calm::RULE))
        .title(Span::styled(title, foreground(calm::MUTED)))
}

fn detail(item: &Item, app: &App) -> Vec<Line<'static>> {
    let now = app.now;
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let muted = foreground(calm::MUTED);
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                item.agent.clone(),
                foreground(calm::SKY).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  {}", item.kind.as_str()),
                foreground(kind_color(item)),
            ),
            Span::styled(
                format!(" · {} · {}", item.status.as_str(), item.priority.as_str()),
                if item.priority == Priority::Urgent {
                    foreground(calm::ROSE)
                } else {
                    muted
                },
            ),
        ]),
        Line::styled(
            format!(
                "updated {} · created {}",
                reltime(Some(item.updated_at), now),
                reltime(Some(item.created_at), now)
            ),
            muted,
        ),
    ];
    if let Some(artifact) = &item.artifact {
        lines.push(Line::styled(
            format!("artifact {artifact}  (o opens)"),
            muted,
        ));
    }
    if let Some(until) = item.snooze_until {
        let minutes = ((until - now) / 60.0).ceil().max(0.0);
        lines.push(Line::styled(format!("snoozed, back in {minutes}m"), muted));
    }
    lines.push(Line::default());
    lines.push(Line::from(item.display_summary()));
    if let Some(preview) = item
        .artifact
        .as_ref()
        .and_then(|artifact| app.artifact_previews.get(artifact))
    {
        lines.push(Line::default());
        lines.push(Line::styled("Artifact", bold));
        lines.extend(
            preview
                .lines()
                .map(|line| Line::styled(format!("  {line}"), muted)),
        );
    }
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
            lines.push(Line::styled(text, muted));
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
        .open_items
        .iter()
        .filter(|item| item.status == Status::New)
        .count();
    let open = app.open_items.len();
    let header = match app.pane {
        Pane::Detail => format!("  detail · {open} open · {unread} new"),
        Pane::Both | Pane::List => format!(
            "  {} · {} of {open} open · {unread} new  (f: {})",
            app.filter.label(),
            app.items.len(),
            app.filter.toggled().label()
        ),
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" Inbox", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(header, foreground(calm::MUTED)),
        ])),
        title,
    );
    let empty = match (app.pane, app.filter) {
        (Pane::Detail, _) => "No item selected in the list pane.",
        (_, Filter::NeedsYou) if open > 0 => "Nothing needs you. f shows all open items.",
        _ => "Nothing open.",
    };
    match app.pane {
        _ if app.items.is_empty() => frame.render_widget(
            Paragraph::new(empty)
                .style(foreground(calm::MUTED))
                .block(calm_block("")),
            body,
        ),
        Pane::Both => {
            let [list_area, detail_area] = Layout::horizontal([
                Constraint::Percentage(app.split_percent),
                Constraint::Percentage(100 - app.split_percent),
            ])
            .areas(body);
            render_list(app, frame, list_area);
            render_detail(app, frame, detail_area);
        }
        Pane::List => render_list(app, frame, body),
        Pane::Detail => render_detail(app, frame, body),
    }
    let footer_line = match (&app.input, &app.notice) {
        (Some(input), _) => {
            let agent = app.selected_item().map_or("", |item| item.agent.as_str());
            Line::from(vec![
                Span::styled(" reply to ", foreground(calm::ACCENT)),
                Span::styled(agent.to_owned(), foreground(calm::SKY)),
                Span::styled(": ", foreground(calm::ACCENT)),
                Span::raw(format!("{input}█")),
                Span::styled(
                    "   (Enter sends, Esc cancels, F1 help)",
                    foreground(calm::MUTED),
                ),
            ])
        }
        (None, Some(notice)) => Line::from(format!(" {notice}")),
        (None, None) => Line::styled(
            format!(
                " {}",
                if app.pane == Pane::Detail {
                    KEYS_DETAIL
                } else {
                    KEYS_HELP
                }
            ),
            foreground(calm::MUTED),
        ),
    };
    frame.render_widget(Paragraph::new(footer_line), footer);
    if app.show_help {
        render_help(frame, frame.area());
    }
}

fn render_detail(app: &App, frame: &mut Frame, area: Rect) {
    let Some(item) = app.selected_item() else {
        return;
    };
    frame.render_widget(
        Paragraph::new(detail(item, app))
            .wrap(Wrap { trim: false })
            .scroll((app.detail_scroll, 0))
            .block(calm_block(" Detail ")),
        area,
    );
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
    // No blank lines between groups: the whole table fits the 27-row popup.
    for (group, bindings) in SHORTCUTS.iter() {
        lines.push(Line::styled(
            *group,
            bold.add_modifier(Modifier::UNDERLINED),
        ));
        for (keys, description) in bindings.iter() {
            lines.push(Line::from(vec![
                Span::styled(format!("  {keys:<key_width$}  "), bold),
                Span::styled(*description, foreground(calm::MUTED)),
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
                .border_style(foreground(calm::RULE))
                .title(Span::styled(" Keyboard Shortcuts · Esc closes ", bold)),
        ),
        popup,
    );
}

fn render_list(app: &App, frame: &mut Frame, area: Rect) {
    let list = List::new(app.items.iter().map(row).collect::<Vec<_>>())
        .block(calm_block(" Items "))
        // Bold, not recoloured: the row keeps its status colours; the ▸ carries the accent.
        .highlight_style(Style::default().add_modifier(Modifier::BOLD))
        .highlight_symbol(Line::styled("▸", foreground(calm::ACCENT)));
    let mut state = ListState::default().with_selected(Some(app.selected));
    frame.render_stateful_widget(list, area, &mut state);
}
