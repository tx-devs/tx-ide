//! The message viewer's state and drawing: the open items on the left as cards (sender first, its
//! tags, age, actionable kind badge and `[N artifact(s)]` badge on row 1; wrapped title below),
//! the selected one's detail (artifacts, original `You >` prompt, full reply and history) on the
//! right, the keys or a reply prompt at the bottom, and a centered keyboard shortcuts overlay (`?`,
//! or F1 even while replying). Input becomes an [`Action`] that [`crate::run`] carries out, so
//! drawing and keys are testable without a terminal.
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
use tx_client::show::Show;

use crate::artifacts::ArtifactRef;
use crate::store::{Inbox, Item, Kind, Priority, Status};

pub const KEYS_HELP: &str = "j/k move  Enter seen  r reply  d dismiss  s snooze  f/a/p agent  A/o art  F filter  q quit  ? help";
pub const KEYS_DETAIL: &str =
    "j/k scroll  PgUp/PgDn page  f focus  a attach  p popup  A artifacts  o open  q quit  ? help";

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
            ("F", "filter: needs you (default) / all open"),
            ("?", "toggle this help"),
            ("q / Esc", "detach (resident) or quit"),
        ],
    ),
    (
        "Navigation (list, detail, both)",
        &[
            ("f / g", "focus the item's agent"),
            ("a", "attach the item's agent into a pane"),
            ("p", "open the item's agent in a popup"),
            ("A", "open the item's agent's artifacts menu"),
            ("o", "open the item's first artifact"),
        ],
    ),
    (
        "Split & detail",
        &[
            ("[ / ]", "narrow / widen the list (--pane both)"),
            ("j/k PgUp/PgDn", "scroll the detail (--pane detail)"),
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

/// Which open items the list shows (`F` toggles).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    /// What needs the operator: waiting, decision, blocked and dispatch-question items, and
    /// finished work (`done`); fyi, answers and dispatch acks wait behind `F`.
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
    Reply {
        id: String,
        text: String,
    },
    Dismiss(String),
    Snooze(String),
    /// Show the item's agent (`f`/`g` focus, `a` attach-to, `p` popup).
    ShowAgent {
        id: String,
        show: Show,
    },
    /// Open the item's agent's artifacts menu (`A`).
    Artifacts(String),
    /// By artifact id: the item's own, else the first it mentions (`o`).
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
    /// Agent name → its live tags, shown beside the sender.
    pub agent_tags: BTreeMap<String, Vec<String>>,
    /// Item id → the artifacts it points at (its own, then the ones it mentions).
    pub artifacts: BTreeMap<String, Vec<ArtifactRef>>,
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
        self.first_artifact(self.selected_item()?)
            .filter(|artifact| !self.artifact_previews.contains_key(artifact))
    }

    /// The artifacts `item` points at; none known yet: none.
    pub fn artifacts_of(&self, item: &Item) -> &[ArtifactRef] {
        self.artifacts.get(&item.id).map_or(&[], Vec::as_slice)
    }

    /// Every attachment of `item`, once: the artifacts found in the store (its own, then the ones
    /// it mentions), then any of its own the store does not know (shown by id alone).
    pub fn attachment_list(&self, item: &Item) -> Vec<ArtifactRef> {
        let mut list = self.artifacts_of(item).to_vec();
        for attached in item.attachments() {
            if !list.iter().any(|known| known.id.starts_with(attached)) {
                list.push(ArtifactRef {
                    id: attached.to_owned(),
                    title: None,
                });
            }
        }
        list
    }

    /// What `o` opens: the item's first attachment (its own before the ones it mentions).
    pub fn first_artifact(&self, item: &Item) -> Option<String> {
        self.attachment_list(item)
            .into_iter()
            .next()
            .map(|artifact| artifact.id)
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

    fn handle_navigation(&mut self, code: KeyCode) -> bool {
        let show = match code {
            KeyCode::Char('f') | KeyCode::Char('g') => Some(Show::Focus),
            KeyCode::Char('a') => Some(Show::AttachTo),
            KeyCode::Char('p') => Some(Show::Popup),
            KeyCode::Char('A') | KeyCode::Char('o') => None,
            _ => return false,
        };
        let Some(item) = self.selected_item() else {
            return true;
        };
        let id = item.id.clone();
        self.action = match (code, show) {
            (_, Some(show)) => Some(Action::ShowAgent { id, show }),
            (KeyCode::Char('A'), None) => Some(Action::Artifacts(id)),
            (KeyCode::Char('o'), None) => match self.first_artifact(item) {
                Some(artifact) => Some(Action::OpenArtifact(artifact)),
                None => {
                    self.notice = Some("no artifact on this item".to_owned());
                    None
                }
            },
            _ => unreachable!(),
        };
        true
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
            self.notice = None;
            if self.handle_navigation(key.code) {
                return;
            }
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
        if self.handle_navigation(key.code) {
            return;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('F') => {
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
                    _ => None,
                };
            }
        }
    }
}

fn foreground(color: Color) -> Style {
    Style::default().fg(color)
}

/// Blocked: rose; the rest asking for a reply: amber; anything else: muted.
fn kind_color(item: &Item) -> Color {
    match item.kind {
        Kind::Blocked => calm::ROSE,
        _ if item.kind.needs_reply() => calm::AMBER,
        _ => calm::MUTED,
    }
}

/// `text` word-wrapped to `width` columns: its line breaks kept, a word longer than a row split.
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut row = String::new();
        for word in line.split_whitespace() {
            let mut word: Vec<char> = word.chars().collect();
            let used = row.chars().count();
            if used > 0 && used + 1 + word.len() <= width {
                row.push(' ');
                row.extend(word);
                continue;
            }
            if used > 0 {
                rows.push(std::mem::take(&mut row));
            }
            while word.len() > width {
                rows.push(word.drain(..width).collect());
            }
            row = word.into_iter().collect();
        }
        rows.push(row);
    }
    rows
}

/// How long ago: `just now` under a minute, else `2m`, `1h`, `3d`.
fn age(at: f64, now: f64) -> String {
    if now - at < 60.0 {
        "just now".to_owned()
    } else {
        reltime(Some(at), now)
    }
}

/// Actionable kind badges shown in list rows; finished and informational work stays unmarked.
fn list_kind_badge(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Waiting => Some("waiting"),
        Kind::Blocked => Some("blocked"),
        Kind::Decision => Some("decision"),
        Kind::DispatchQuestion => Some("question"),
        Kind::Done | Kind::Fyi | Kind::DispatchAck | Kind::Answer => None,
    }
}

/// Terminal-safe artifact count badge for list rows.
fn artifact_count_badge(count: usize) -> String {
    if count == 1 {
        "[1 artifact]".to_owned()
    } else {
        format!("[{count} artifacts]")
    }
}

/// One item as a card `width` columns wide: sender first, its live tags, age, actionable kind
/// badge (never `done`), urgent/snoozed and `[N artifact(s)]` on the first row; the full title
/// cleanly word-wrapped below across as many rows as needed (never truncated); a blank row after.
/// The prompt and full message are the detail's.
fn card(item: &Item, app: &App, width: usize) -> ListItem<'static> {
    let snoozed = item.status == Status::Snoozed;
    let new = item.status == Status::New;
    let muted = foreground(calm::MUTED);
    let mut sender = foreground(if snoozed { calm::MUTED } else { calm::SKY });
    if new {
        sender = sender.add_modifier(Modifier::BOLD);
    }
    let mut header = vec![Span::styled(item.agent.clone(), sender)];
    if let Some(tags) = app
        .agent_tags
        .get(&item.agent)
        .filter(|tags| !tags.is_empty())
    {
        header.push(Span::styled(format!(" [{}]", tags.join(", ")), muted));
    }
    header.push(Span::styled(
        format!("  {}", age(item.updated_at, app.now)),
        muted,
    ));
    let mut has_badge = false;
    if let Some(badge) = list_kind_badge(item.kind) {
        header.push(Span::styled(
            format!("  {badge}"),
            foreground(if snoozed {
                calm::MUTED
            } else {
                kind_color(item)
            }),
        ));
        has_badge = true;
    }
    if item.priority == Priority::Urgent {
        let separator = if has_badge { " " } else { "  " };
        header.push(Span::styled(
            format!("{separator}urgent"),
            foreground(calm::ROSE).add_modifier(Modifier::BOLD),
        ));
        has_badge = true;
    }
    if snoozed {
        let separator = if has_badge { " " } else { "  " };
        header.push(Span::styled(format!("{separator}snoozed"), muted));
    }
    let attachments = app.attachment_list(item).len();
    if attachments > 0 {
        header.push(Span::styled(
            format!("  {}", artifact_count_badge(attachments)),
            foreground(if snoozed { calm::MUTED } else { calm::ACCENT }),
        ));
    }
    let body = if snoozed { muted } else { Style::default() };
    let title = wrap_words(&item.display_title(), width);
    let mut lines = vec![Line::from(header)];
    lines.extend(title.into_iter().map(|row| Line::styled(row, body)));
    lines.push(Line::default());
    ListItem::new(lines)
}

/// A bordered box in the calm palette: muted gray rules, a muted title.
fn calm_block(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(foreground(calm::RULE))
        .title(Span::styled(title, foreground(calm::MUTED)))
}

fn detail(item: &Item, app: &App, width: usize) -> Vec<Line<'static>> {
    let now = app.now;
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let muted = foreground(calm::MUTED);
    let mut meta = vec![Span::styled(
        item.agent.clone(),
        foreground(calm::SKY).add_modifier(Modifier::BOLD),
    )];
    if let Some(tags) = app
        .agent_tags
        .get(&item.agent)
        .filter(|tags| !tags.is_empty())
    {
        meta.push(Span::styled(format!(" [{}]", tags.join(", ")), muted));
    }
    meta.push(Span::styled(" · ", muted));
    meta.push(Span::styled(
        item.kind.as_str().to_owned(),
        foreground(kind_color(item)),
    ));
    meta.push(Span::styled(
        format!(
            " · {} · {}",
            age(item.updated_at, now),
            item.status.as_str()
        ),
        muted,
    ));
    if item.priority == Priority::Urgent {
        meta.push(Span::styled(" · urgent", foreground(calm::ROSE)));
    }
    let mut lines: Vec<Line<'static>> = wrap_words(&item.display_title(), width)
        .into_iter()
        .map(|row| Line::styled(row, bold))
        .collect();
    lines.push(Line::from(meta));
    if let Some(until) = item.snooze_until {
        let minutes = ((until - now) / 60.0).ceil().max(0.0);
        lines.push(Line::styled(format!("snoozed, back in {minutes}m"), muted));
    }
    let attachments = app.attachment_list(item);
    if !attachments.is_empty() {
        lines.push(Line::default());
        lines.push(Line::styled(
            format!("Artifacts ({}):", attachments.len()),
            bold,
        ));
        for artifact in &attachments {
            let mut spans = vec![Span::styled(
                format!("  • {}", artifact.short_id()),
                foreground(calm::ACCENT),
            )];
            if let Some(title) = &artifact.title {
                spans.push(Span::raw(format!("  {title}")));
            }
            spans.push(Span::styled("  [o to open]", muted));
            lines.push(Line::from(spans));
        }
    }
    if let Some(prompt) = item
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        const PREFIX: &str = "You > ";
        let indent = " ".repeat(PREFIX.len());
        let wrap_width = width.saturating_sub(PREFIX.len()).max(1);
        let wrapped = wrap_words(prompt, wrap_width);
        lines.push(Line::default());
        for (index, row) in wrapped.into_iter().enumerate() {
            if index == 0 {
                lines.push(Line::from(vec![
                    Span::styled(PREFIX, muted.add_modifier(Modifier::BOLD)),
                    Span::styled(row, muted),
                ]));
            } else if row.is_empty() {
                lines.push(Line::default());
            } else {
                lines.push(Line::styled(format!("{indent}{row}"), muted));
            }
        }
    }
    lines.push(Line::default());
    lines.extend(item.summary.lines().map(|line| Line::from(line.to_owned())));
    if let Some(preview) = app
        .first_artifact(item)
        .and_then(|artifact| app.artifact_previews.get(&artifact))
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
                crate::last_reply::summarize_line(&entry.summary)
            );
            if let Some(note) = &entry.note {
                text.push_str(&format!(" — {}", crate::last_reply::summarize_line(note)));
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
            "  {} · {} of {open} open · {unread} new  (F: {})",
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
        (_, Filter::NeedsYou) if open > 0 => "Nothing needs you. F shows all open items.",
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
    let width = usize::from(area.width.saturating_sub(2));
    frame.render_widget(
        Paragraph::new(detail(item, app, width))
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
    // Inside the border, after the `▸ ` every row is indented by.
    let width = usize::from(area.width.saturating_sub(4));
    let list = List::new(
        app.items
            .iter()
            .map(|item| card(item, app, width))
            .collect::<Vec<_>>(),
    )
    .block(calm_block(" Items "))
    .highlight_style(Style::default().add_modifier(Modifier::BOLD))
    .highlight_symbol(Line::styled("▸ ", foreground(calm::ACCENT)));
    let mut state = ListState::default().with_selected(Some(app.selected));
    frame.render_stateful_widget(list, area, &mut state);
}
