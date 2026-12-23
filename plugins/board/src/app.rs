//! Board state and input, pure: keys in, state and requests out; [`super::ui`] draws it and
//! [`super::run`] carries the requests out. The modes: the board, the command line (`:`, and `/`
//! for its `query`), the label picker (`L`) and the field list (`F`).

use std::collections::BTreeSet;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tx_client::show::Show;

use super::command::{self, Command, Prompt};
use super::fields::Fields;
use super::github::{Failure, Label};
use super::model::{Board, By, Card, View};

/// What a key asked for; the event loop does it and clears it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// `s`: a developer agent on the issue, tagged `issue-<n>`.
    StartAgent(u64),
    /// Enter / f / a / p: show the agent working on the card.
    ShowAgent(Show, String),
    /// `A`: open the card's agent's artifacts overlay.
    Artifacts { id: String, name: String },
    /// `o`.
    Browser(u64),
    /// `c`: `gh issue comment`, on the terminal.
    Comment(u64),
    /// `n`: `gh issue create`, on the terminal.
    NewIssue,
    /// `x` on an open issue.
    Close(u64),
    /// `x` on a closed issue.
    Reopen(u64),
    /// `m`: assign yourself, or unassign if you are.
    ToggleAssignee(u64),
    /// The label picker, applied.
    SetLabels {
        number: u64,
        add: Vec<String>,
        remove: Vec<String>,
    },
    /// `r`.
    Refresh,
    /// The query changed: GitHub is to answer it.
    Search,
    /// `F`: count the fields.
    CountFields,
}

/// One row of the label picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub label: Label,
    pub checked: bool,
    /// Whether the issue had it when the picker opened.
    pub initial: bool,
}

/// The label picker: the repository's labels, ticked where the issue has them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picker {
    pub number: u64,
    pub choices: Vec<Choice>,
    pub cursor: usize,
    pub scroll: usize,
}

impl Picker {
    pub fn new(card: &Card, labels: &[Label]) -> Self {
        let choices = labels
            .iter()
            .map(|label| {
                let has = card.issue.has_label(&label.name);
                Choice {
                    label: label.clone(),
                    checked: has,
                    initial: has,
                }
            })
            .collect();
        Self {
            number: card.issue.number,
            choices,
            cursor: 0,
            scroll: 0,
        }
    }

    fn toggle(&mut self) {
        if let Some(choice) = self.choices.get_mut(self.cursor) {
            choice.checked = !choice.checked;
        }
    }

    fn step(&mut self, delta: i64) {
        let last = self.choices.len().saturating_sub(1) as i64;
        self.cursor = (self.cursor as i64 + delta).clamp(0, last) as usize;
    }

    /// The request the picker amounts to; `None` when nothing changed.
    pub fn request(&self) -> Option<Request> {
        let names = |wanted: bool| -> Vec<String> {
            self.choices
                .iter()
                .filter(|choice| choice.checked != choice.initial && choice.checked == wanted)
                .map(|choice| choice.label.name.clone())
                .collect()
        };
        let (add, remove) = (names(true), names(false));
        (!add.is_empty() || !remove.is_empty()).then_some(Request::SetLabels {
            number: self.number,
            add,
            remove,
        })
    }

    /// Keeps the cursor inside a window of `visible` rows.
    pub fn keep_cursor_visible(&mut self, visible: usize) {
        let visible = visible.max(1);
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        } else if self.cursor >= self.scroll + visible {
            self.scroll = self.cursor + 1 - visible;
        }
    }
}

pub struct App {
    pub board: Board,
    /// The repository's labels, for the picker; empty until the first fetch.
    pub labels: Vec<Label>,
    /// The login `gh` is signed in as; `m` toggles it.
    pub viewer: Option<String>,
    pub view: View,
    /// The command being typed after `:`.
    pub prompt: Option<Prompt>,
    /// The commands typed, the latest last.
    pub history: Vec<String>,
    pub picker: Option<Picker>,
    /// The field list is shown in place of the board.
    pub listing_fields: bool,
    /// The field list, once counted.
    pub fields: Option<Fields>,
    pub column: usize,
    /// The first column drawn, when they do not all fit.
    pub first_column: usize,
    /// The selected card and the first card drawn, per column.
    pub cursor: Vec<usize>,
    pub scroll: Vec<usize>,
    pub detail_scroll: u16,
    pub help: bool,
    pub quit: bool,
    pub request: Option<Request>,
    /// The columns come from another field: the board wants rebuilding from the issues in hand.
    pub dirty: bool,
    /// A one-shot line for the footer; the next key clears it.
    pub notice: Option<String>,
    /// `gh` cannot be used at all (not installed, not signed in): drawn in place of the
    /// columns until a fetch succeeds.
    pub problem: Option<Failure>,
    /// A fetch is in flight.
    pub refreshing: bool,
    /// Epoch seconds of the last successful fetch.
    pub fetched_at: Option<f64>,
    pub now: f64,
}

impl App {
    pub fn new(board: Board, view: View, now: f64) -> Self {
        let columns = board.columns.len();
        let mut app = Self {
            board,
            labels: Vec::new(),
            viewer: None,
            view,
            prompt: None,
            history: Vec::new(),
            picker: None,
            listing_fields: false,
            fields: None,
            column: 0,
            first_column: 0,
            cursor: vec![0; columns],
            scroll: vec![0; columns],
            detail_scroll: 0,
            help: false,
            quit: false,
            request: None,
            dirty: false,
            notice: None,
            problem: None,
            refreshing: false,
            fetched_at: None,
            now,
        };
        app.select_first();
        app
    }

    fn select_first(&mut self) {
        self.column = self
            .board
            .columns
            .iter()
            .position(|column| !column.cards.is_empty())
            .unwrap_or(0);
    }

    pub fn selected(&self) -> Option<&Card> {
        self.board
            .columns
            .get(self.column)?
            .cards
            .get(self.cursor[self.column])
    }

    /// A new board: each column keeps its place, and the selected issue stays selected wherever
    /// it moved to, in the same column when it is still there.
    pub fn refresh(&mut self, board: Board, now: f64) {
        let selected = self.selected().map(|card| card.issue.number);
        let old = std::mem::replace(&mut self.board, board);
        self.now = now;
        let place = |title: &str| old.columns.iter().position(|column| column.title == title);
        let (mut cursor, mut scroll) = (Vec::new(), Vec::new());
        for column in &self.board.columns {
            let before = place(&column.title);
            let last = column.cards.len().saturating_sub(1);
            cursor.push(before.map_or(0, |index| self.cursor[index]).min(last));
            scroll.push(before.map_or(0, |index| self.scroll[index]).min(last));
        }
        self.cursor = cursor;
        self.scroll = scroll;
        let title = old
            .columns
            .get(self.column)
            .map(|column| column.title.as_str());
        match selected.and_then(|number| self.find(number, title)) {
            Some((column, row)) => {
                self.column = column;
                self.cursor[column] = row;
            }
            None => {
                self.column = self
                    .board
                    .columns
                    .iter()
                    .position(|column| Some(column.title.as_str()) == title)
                    .unwrap_or(0);
                if selected.is_none() && self.selected().is_none() {
                    self.select_first();
                }
            }
        }
    }

    /// The column and row of an issue, in the column titled `preferred` if it is there.
    fn find(&self, number: u64, preferred: Option<&str>) -> Option<(usize, usize)> {
        let mut found = self
            .board
            .columns
            .iter()
            .enumerate()
            .filter_map(|(column, cards)| {
                cards
                    .cards
                    .iter()
                    .position(|card| card.issue.number == number)
                    .map(|row| (column, row))
            });
        let first = found.next()?;
        Some(
            std::iter::once(first)
                .chain(found)
                .find(|(column, _)| Some(self.board.columns[*column].title.as_str()) == preferred)
                .unwrap_or(first),
        )
    }

    fn move_cursor(&mut self, delta: i64) {
        let Some(column) = self.board.columns.get(self.column) else {
            return;
        };
        let last = column.cards.len().saturating_sub(1) as i64;
        let row = (self.cursor[self.column] as i64)
            .saturating_add(delta)
            .clamp(0, last);
        self.cursor[self.column] = row as usize;
        self.detail_scroll = 0;
    }

    fn move_column(&mut self, delta: i64) {
        let last = self.board.columns.len().saturating_sub(1) as i64;
        self.column = (self.column as i64 + delta).clamp(0, last) as usize;
        self.detail_scroll = 0;
    }

    /// Keeps the current column among the `shown` columns that fit.
    pub fn keep_column_visible(&mut self, shown: usize) {
        let last_first = self.board.columns.len().saturating_sub(shown);
        let earliest = (self.column + 1).saturating_sub(shown);
        self.first_column = self
            .first_column
            .max(earliest)
            .min(self.column)
            .min(last_first);
    }

    fn card_request(&self, make: impl FnOnce(&Card) -> Request) -> Option<Request> {
        self.selected().map(make)
    }

    fn search(&mut self, query: &str) {
        self.view.query = query.trim().to_owned();
        self.request = Some(Request::Search);
    }

    /// The columns from the next field, or the one before.
    fn step_field(&mut self, delta: i64) {
        let fields = By::all(&self.labels);
        let index = fields
            .iter()
            .position(|by| *by == self.view.by)
            .unwrap_or(0) as i64;
        let next = (index + delta).rem_euclid(fields.len() as i64);
        self.show_by(fields[next as usize].clone());
    }

    fn show_by(&mut self, by: By) {
        self.view.by = by;
        self.detail_scroll = 0;
        self.dirty = true;
    }

    /// What is wrong with the view, once the labels to check it against are here.
    pub fn warning(&self) -> Option<String> {
        self.fetched_at?;
        self.view.warning(&self.labels)
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.notice = None;
        if self.prompt.is_some() {
            self.handle_prompt_key(key);
        } else if self.picker.is_some() {
            self.handle_picker_key(key);
        } else if self.listing_fields {
            self.handle_fields_key(key);
        } else {
            self.handle_board_key(key);
        }
    }

    fn open_prompt(&mut self, text: String) {
        self.prompt = Some(Prompt::new(text, &self.labels, &self.people()));
    }

    /// Everyone who filed or is assigned an issue on the board.
    fn people(&self) -> Vec<String> {
        let people: BTreeSet<&str> = self
            .board
            .columns
            .iter()
            .flat_map(|column| &column.cards)
            .flat_map(|card| std::iter::once(&card.issue.author).chain(&card.issue.assignees))
            .map(|user| user.login.as_str())
            .filter(|login| !login.is_empty())
            .collect();
        people.into_iter().map(str::to_owned).collect()
    }

    fn handle_prompt_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(prompt) = self.prompt.as_mut() else {
            return;
        };
        let mut text = prompt.text.clone();
        match key.code {
            KeyCode::Char('c') if control => {
                self.prompt = None;
                return;
            }
            KeyCode::Esc => {
                self.prompt = None;
                return;
            }
            KeyCode::Enter => {
                self.prompt = None;
                if !text.trim().is_empty() {
                    self.history.retain(|line| *line != text);
                    self.history.push(text.clone());
                    self.run_line(&text);
                }
                return;
            }
            KeyCode::Tab => return prompt.step(true),
            KeyCode::BackTab => return prompt.step(false),
            KeyCode::Up | KeyCode::Down => {
                let earlier = key.code == KeyCode::Up;
                let Some(line) = prompt.recall(&self.history, earlier) else {
                    return;
                };
                text = line;
            }
            KeyCode::Backspace if text.is_empty() => {
                self.prompt = None;
                return;
            }
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char('u') if control => text.clear(),
            KeyCode::Char('w') if control => {
                let kept = text.trim_end().rfind(' ').map_or(0, |space| space + 1);
                text.truncate(kept);
            }
            KeyCode::Char(character) if !control => text.push(character),
            _ => return,
        }
        let people = self.people();
        if let Some(prompt) = self.prompt.as_mut() {
            prompt.set(text, &self.labels, &people);
        }
    }

    /// Does what a command line says, typed here or sent by `tx board send`.
    pub fn run_line(&mut self, line: &str) {
        match command::parse(line) {
            Ok(Command::View { query, by }) => {
                self.listing_fields = false;
                if let Some(by) = by {
                    self.show_by(by);
                }
                if let Some(query) = query {
                    self.search(&query);
                }
            }
            Ok(Command::Fields) => self.list_fields(),
            Ok(Command::Refresh) => self.request = Some(Request::Refresh),
            Ok(Command::Help) => {
                self.listing_fields = false;
                self.help = true;
            }
            Ok(Command::Quit) => self.quit = true,
            Err(reason) => self.notice = Some(reason),
        }
    }

    fn list_fields(&mut self) {
        self.listing_fields = true;
        self.detail_scroll = 0;
        self.request = Some(Request::CountFields);
    }

    fn query_line(&self) -> String {
        format!("query {}", self.view.query)
    }

    fn handle_fields_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if control => self.quit = true,
            KeyCode::Char('/') => self.open_prompt(self.query_line()),
            KeyCode::Char(':') => self.open_prompt(String::new()),
            KeyCode::Char('F') | KeyCode::Esc => {
                self.listing_fields = false;
                self.detail_scroll = 0;
            }
            KeyCode::Char('j' | 'J') | KeyCode::Down | KeyCode::PageDown => {
                self.detail_scroll = self.detail_scroll.saturating_add(3);
            }
            KeyCode::Char('k' | 'K') | KeyCode::Up | KeyCode::PageUp => {
                self.detail_scroll = self.detail_scroll.saturating_sub(3);
            }
            _ => {}
        }
    }

    fn handle_picker_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Char('c') if control => self.quit = true,
            KeyCode::Char('q') | KeyCode::Esc => self.picker = None,
            KeyCode::Char('j') | KeyCode::Down => picker.step(1),
            KeyCode::Char('k') | KeyCode::Up => picker.step(-1),
            KeyCode::Char(' ') | KeyCode::Char('x') => picker.toggle(),
            KeyCode::Enter => {
                self.request = picker.request();
                if self.request.is_none() {
                    self.notice = Some(format!("#{}: labels unchanged", picker.number));
                }
                self.picker = None;
            }
            _ => {}
        }
    }

    fn handle_board_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if control => self.quit = true,
            KeyCode::Esc => {
                if self.help {
                    self.help = false;
                } else if !self.view.query.is_empty() {
                    self.search("");
                } else if self.view.by != By::Status {
                    self.show_by(By::Status);
                }
            }
            KeyCode::Char('?') => self.help = !self.help,
            KeyCode::Char('/') => self.open_prompt(self.query_line()),
            KeyCode::Char(':') => self.open_prompt(String::new()),
            KeyCode::Char('b') => self.step_field(1),
            KeyCode::Char('B') => self.step_field(-1),
            KeyCode::Char('F') => self.list_fields(),
            KeyCode::Char('L') => self.open_picker(),
            KeyCode::Char('h') | KeyCode::Left => self.move_column(-1),
            KeyCode::Char('l') | KeyCode::Right => self.move_column(1),
            KeyCode::Char('j') | KeyCode::Down => self.move_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_cursor(-1),
            KeyCode::Char('g') => self.move_cursor(i64::MIN),
            KeyCode::Char('G') => self.move_cursor(i64::MAX),
            KeyCode::Char('J') | KeyCode::PageDown => {
                self.detail_scroll = self.detail_scroll.saturating_add(3);
            }
            KeyCode::Char('K') | KeyCode::PageUp => {
                self.detail_scroll = self.detail_scroll.saturating_sub(3);
            }
            KeyCode::Char('r') => self.request = Some(Request::Refresh),
            KeyCode::Char('n') => self.request = Some(Request::NewIssue),
            KeyCode::Char('s') => {
                self.request = self.card_request(|card| Request::StartAgent(card.issue.number));
            }
            KeyCode::Char('o') => {
                self.request = self.card_request(|card| Request::Browser(card.issue.number));
            }
            KeyCode::Char('c') => {
                self.request = self.card_request(|card| Request::Comment(card.issue.number));
            }
            KeyCode::Char('m') => {
                self.request = self.card_request(|card| Request::ToggleAssignee(card.issue.number));
            }
            KeyCode::Char('x') => {
                self.request = self.card_request(|card| {
                    if card.issue.is_open() {
                        Request::Close(card.issue.number)
                    } else {
                        Request::Reopen(card.issue.number)
                    }
                });
            }
            KeyCode::Enter => self.show(Show::Open),
            KeyCode::Char('f') => self.show(Show::Focus),
            KeyCode::Char('a') => self.show(Show::AttachTo),
            KeyCode::Char('p') => self.show(Show::Popup),
            KeyCode::Char('A') => self.artifacts(),
            _ => {}
        }
    }

    fn open_picker(&mut self) {
        let Some(card) = self.selected() else {
            return;
        };
        if self.labels.is_empty() {
            self.notice = Some("the repository's labels are not fetched yet".to_owned());
            return;
        }
        self.picker = Some(Picker::new(card, &self.labels));
    }

    fn show(&mut self, show: Show) {
        let Some(card) = self.selected() else {
            return;
        };
        match card.live_agent() {
            Some(agent) => self.request = Some(Request::ShowAgent(show, agent.name.clone())),
            None => {
                self.notice = Some(format!(
                    "#{}: no agent running on it (s starts one)",
                    card.issue.number
                ));
            }
        }
    }

    fn artifacts(&mut self) {
        let Some(card) = self.selected() else {
            return;
        };
        match card.artifacts_agent() {
            Some(agent) => {
                self.request = Some(Request::Artifacts {
                    id: agent.id.clone(),
                    name: agent.name.clone(),
                });
            }
            None => {
                self.notice = Some(format!(
                    "#{}: no agent on it (s starts one)",
                    card.issue.number
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Issue, Repository};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn board() -> Board {
        let issue = |number: u64, open: bool| Issue {
            number,
            state: if open { "OPEN" } else { "CLOSED" }.to_owned(),
            labels: vec![Label {
                name: "bug".to_owned(),
                color: "d73a4a".to_owned(),
                ..Label::default()
            }],
            ..Issue::default()
        };
        Board::build(
            Repository::parse("o/n").unwrap(),
            vec![issue(1, true), issue(2, true), issue(3, false)],
            &[],
            &View::default(),
            0.0,
        )
    }

    fn app(board: Board) -> App {
        App::new(board, View::default(), 0.0)
    }

    fn typed(app: &mut App, text: &str) {
        for character in text.chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
    }

    fn labels() -> Vec<Label> {
        ["bug", "feature"]
            .into_iter()
            .map(|name| Label {
                name: name.to_owned(),
                color: "a2eeef".to_owned(),
                description: String::new(),
            })
            .collect()
    }

    #[test]
    fn keys_move_and_request() {
        let mut app = app(board());
        assert_eq!(app.selected().unwrap().issue.number, 1);
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected().unwrap().issue.number, 2);
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected().unwrap().issue.number, 2);
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.request, Some(Request::Close(2)));
        app.handle_key(key(KeyCode::Char('l')));
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.column, 2);
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.request, Some(Request::Reopen(3)));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.notice.as_deref().unwrap().starts_with("#3: no agent"));
        app.handle_key(key(KeyCode::Char('f')));
        assert!(app.notice.as_deref().unwrap().starts_with("#3: no agent"));
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.quit);
    }

    #[test]
    fn a_refresh_follows_the_selected_issue() {
        let mut app = app(board());
        app.handle_key(key(KeyCode::Char('j')));
        let mut moved = board();
        let card = moved.columns[0].cards.remove(1);
        moved.columns[1].cards.push(card);
        app.refresh(moved, 1.0);
        assert_eq!((app.column, app.cursor[1]), (1, 0));
        assert_eq!(app.selected().unwrap().issue.number, 2);
    }

    #[test]
    fn the_first_column_with_cards_starts_selected() {
        let mut empty_backlog = board();
        empty_backlog.columns[0].cards.clear();
        assert_eq!(app(empty_backlog).column, 2);
        assert_eq!(
            app(Board::empty(
                Repository::parse("o/n").unwrap(),
                &View::default()
            ))
            .column,
            0
        );
    }

    #[test]
    fn slash_edits_the_query_and_enter_sends_it() {
        let mut app = app(board());
        typed(&mut app, "/is:opem");
        app.handle_key(key(KeyCode::Backspace));
        typed(&mut app, "n q");
        assert_eq!(app.prompt.as_ref().unwrap().text, "query is:open q");
        assert!(!app.quit && app.request.is_none() && app.view.query.is_empty());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.view.query, "is:open q");
        assert_eq!(app.request.take(), Some(Request::Search));
        // Esc while typing keeps the query as it was, on the board it drops it
        typed(&mut app, "/xx");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(
            (app.view.query.as_str(), &app.request),
            ("is:open q", &None)
        );
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.view.query, "");
        assert_eq!(app.request, Some(Request::Search));
    }

    #[test]
    fn a_command_changes_the_view_in_place() {
        let mut app = app(board());
        app.labels = labels();
        typed(&mut app, ":by aut");
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!((&app.view.by, app.dirty), (&By::Author, true));
        assert_eq!(app.request, None);
        typed(&mut app, ":query is:open label:fe");
        app.handle_key(key(KeyCode::Tab));
        typed(&mut app, " | by label");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.view.query, "is:open label:feature");
        assert_eq!(app.view.by, By::Label);
        assert_eq!(app.request.take(), Some(Request::Search));
        typed(&mut app, ":");
        app.handle_key(key(KeyCode::Up));
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.prompt.as_ref().unwrap().text, "by author");
        app.handle_key(key(KeyCode::Char('u')));
        app.handle_key(key(KeyCode::Enter));
        // a field no label group has: the warning says so, once the labels are here
        app.fetched_at = Some(0.0);
        assert!(app.warning().unwrap().contains("authoru"));
        typed(&mut app, ":nonsense");
        app.handle_key(key(KeyCode::Enter));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .contains("not a board command")
        );
        typed(&mut app, ":plain");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.view, View::default());
        typed(&mut app, ":");
        app.handle_key(key(KeyCode::Backspace));
        assert!(app.prompt.is_none());
        typed(&mut app, ":q");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.quit);
    }

    #[test]
    fn b_steps_through_the_fields_and_back() {
        let mut app = app(board());
        app.labels = vec![Label {
            name: "area:core".to_owned(),
            ..Label::default()
        }];
        typed(&mut app, "b");
        assert_eq!(app.view.by, By::Group("area".to_owned()));
        assert!(app.dirty);
        typed(&mut app, "BB");
        assert_eq!(app.view.by, By::Closed);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!((&app.view.by, &app.request), (&By::Status, &None));
    }

    #[test]
    fn f_lists_the_fields_and_goes_back() {
        let mut app = app(board());
        typed(&mut app, "F");
        assert!(app.listing_fields);
        assert_eq!(app.request.take(), Some(Request::CountFields));
        typed(&mut app, "jx");
        assert_eq!((app.detail_scroll, &app.request), (3, &None));
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.listing_fields && app.detail_scroll == 0);
        typed(&mut app, "F/");
        assert!(app.prompt.is_some());
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.listing_fields);
    }

    #[test]
    fn a_board_without_columns_takes_every_key() {
        let view = View {
            query: "is:open".to_owned(),
            by: By::Author,
        };
        let empty = Board::empty(Repository::parse("o/n").unwrap(), &view);
        assert!(empty.columns.is_empty());
        let mut app = App::new(empty, view, 0.0);
        typed(&mut app, "jkhlgGJKsocmxfapA");
        app.keep_column_visible(0);
        assert_eq!(app.first_column, 0);
        assert_eq!((app.selected(), &app.request), (None, &None));
        app.refresh(board(), 1.0);
        assert_eq!(app.selected().unwrap().issue.number, 1);
    }

    #[test]
    fn columns_scroll_sideways_with_the_selected_one() {
        let mut app = app(board());
        app.column = 2;
        app.keep_column_visible(2);
        assert_eq!(app.first_column, 1);
        app.column = 0;
        app.keep_column_visible(2);
        assert_eq!(app.first_column, 0);
    }

    #[test]
    fn the_picker_asks_for_what_changed() {
        let mut app = app(board());
        app.handle_key(key(KeyCode::Char('L')));
        assert!(app.picker.is_none());
        assert!(app.notice.is_some());
        app.labels = labels();
        app.handle_key(key(KeyCode::Char('L')));
        let picker = app.picker.as_ref().unwrap();
        assert_eq!((picker.number, picker.choices[0].checked), (1, true));
        assert!(!picker.choices[1].checked);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.request, None);
        assert!(app.picker.is_none());
        app.handle_key(key(KeyCode::Char('L')));
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.request,
            Some(Request::SetLabels {
                number: 1,
                add: vec!["feature".to_owned()],
                remove: vec!["bug".to_owned()],
            })
        );
        app.handle_key(key(KeyCode::Char('L')));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.picker.is_none());
    }

    #[test]
    fn shift_a_requests_artifacts_for_live_or_ended_card_agent() {
        use crate::model::CardAgent;
        use tx_core::LlmEngineState;

        let mut app = app(board());
        app.handle_key(key(KeyCode::Char('A')));
        assert_eq!(app.request, None);
        assert!(app.notice.as_deref().unwrap().starts_with("#1: no agent"));

        app.board.columns[0].cards[0].agents.push(CardAgent {
            id: "agent-ended".to_owned(),
            name: "issue-1".to_owned(),
            state: LlmEngineState::Ended,
            waiting: false,
        });
        app.handle_key(key(KeyCode::Char('A')));
        assert_eq!(
            app.request.take(),
            Some(Request::Artifacts {
                id: "agent-ended".to_owned(),
                name: "issue-1".to_owned(),
            })
        );
    }
}
