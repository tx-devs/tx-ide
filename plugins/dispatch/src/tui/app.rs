//! State machine for the dispatch front-door TUI: live threads list, detail pane selection,
//! always-open input bar, the keyboard shortcuts overlay, and key handling. Pure state
//! transitions with no terminal or process I/O so every interaction is testable directly. The
//! inbox is its own resident session (`tx-inbox`), not a pane here.

use std::collections::{BTreeMap, BTreeSet};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::types::{Action, DispatchId, LedgerEntry, Thread, ThreadStatus, WatchEvent};

use super::client::BackendMessage;

/// Which pane currently owns keyboard input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Input,
    Threads,
}

impl Focus {
    pub fn toggled(self) -> Self {
        match self {
            Focus::Input => Focus::Threads,
            Focus::Threads => Focus::Input,
        }
    }
}

/// Which threads the Live Threads list shows (`f` toggles).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThreadFilter {
    /// Everything not answered, sent, merged or closed: what may still need the operator.
    #[default]
    Active,
    All,
}

impl ThreadFilter {
    pub fn label(self) -> &'static str {
        match self {
            ThreadFilter::Active => "active",
            ThreadFilter::All => "all",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            ThreadFilter::Active => ThreadFilter::All,
            ThreadFilter::All => ThreadFilter::Active,
        }
    }

    pub fn shows(self, thread: &Thread) -> bool {
        match self {
            ThreadFilter::Active => !matches!(
                thread.status,
                ThreadStatus::Answered
                    | ThreadStatus::Sent
                    | ThreadStatus::Merged
                    | ThreadStatus::Closed
            ),
            ThreadFilter::All => true,
        }
    }
}

/// The threads list's share of the width, and its bounds and step for `[` / `]`.
pub const SPLIT_DEFAULT: u16 = 42;
pub const SPLIT_MINIMUM: u16 = 20;
pub const SPLIT_MAXIMUM: u16 = 80;
pub const SPLIT_STEP: u16 = 5;

/// What pressing Enter in the always-open input bar will execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputMode {
    /// Normal dispatch line: `tx dispatch -- <line>`.
    Dispatch,
    /// Q&A fork question against an agent (input prefilled with `? @<agent> `).
    AskQa { agent: String },
    /// Redirect a dispatch thread to another agent: `tx dispatch redirect <id> <agent>`.
    Redirect {
        thread_id: DispatchId,
        candidates: Vec<String>,
    },
}

/// Side-effecting CLI action emitted by [`App::handle_key`], executed asynchronously by the runner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiCommand {
    SubmitLine(String),
    ConfirmThread(DispatchId),
    RedirectThread { id: DispatchId, agent: String },
    MergeFork(DispatchId),
    GotoAgent(String),
}

/// Normalized status badge for a thread row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadBadge {
    Queued,
    Confirming,
    Running,
    QaFork,
    ChangeFork,
    MergeReady,
    Conflict,
    Blocked,
    Done,
    Failed,
}

impl ThreadBadge {
    pub fn of(thread: &Thread) -> Self {
        match thread.status {
            ThreadStatus::Queued => ThreadBadge::Queued,
            ThreadStatus::Confirming | ThreadStatus::AwaitingApproval | ThreadStatus::Asking => {
                ThreadBadge::Confirming
            }
            ThreadStatus::Executing | ThreadStatus::WaitingForAgent | ThreadStatus::Running => {
                ThreadBadge::Running
            }
            ThreadStatus::QaFork => ThreadBadge::QaFork,
            ThreadStatus::ChangeFork => {
                if thread
                    .fork
                    .as_ref()
                    .is_some_and(|fork| fork.turn.done_at.is_some())
                {
                    ThreadBadge::MergeReady
                } else {
                    ThreadBadge::ChangeFork
                }
            }
            ThreadStatus::MergeQueued => ThreadBadge::MergeReady,
            ThreadStatus::MergeConflict => ThreadBadge::Conflict,
            ThreadStatus::MergeBlocked => ThreadBadge::Blocked,
            ThreadStatus::Failed => ThreadBadge::Failed,
            ThreadStatus::Sent
            | ThreadStatus::Answered
            | ThreadStatus::Merged
            | ThreadStatus::Done
            | ThreadStatus::Closed => ThreadBadge::Done,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ThreadBadge::Queued => "queued",
            ThreadBadge::Confirming => "confirming",
            ThreadBadge::Running => "running",
            ThreadBadge::QaFork => "qa-fork",
            ThreadBadge::ChangeFork => "change-fork",
            ThreadBadge::MergeReady => "merge-ready",
            ThreadBadge::Conflict => "conflict",
            ThreadBadge::Blocked => "blocked",
            ThreadBadge::Done => "done",
            ThreadBadge::Failed => "failed",
        }
    }
}

/// Editable single-line UTF-8 text buffer with character cursor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInput {
    pub text: String,
    /// Cursor position in Unicode scalar values (0..=chars().count()).
    pub cursor: usize,
}

impl TextInput {
    pub fn set(&mut self, value: impl Into<String>) {
        self.text = value.into();
        self.cursor = self.text.chars().count();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn byte_index(&self, char_index: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_index)
            .map_or(self.text.len(), |(index, _)| index)
    }

    pub fn insert(&mut self, character: char) {
        let index = self.byte_index(self.cursor);
        self.text.insert(index, character);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.byte_index(self.cursor);
        let start = self.byte_index(self.cursor - 1);
        self.text.replace_range(start..end, "");
        self.cursor -= 1;
    }

    pub fn delete(&mut self) {
        let count = self.text.chars().count();
        if self.cursor >= count {
            return;
        }
        let start = self.byte_index(self.cursor);
        let end = self.byte_index(self.cursor + 1);
        self.text.replace_range(start..end, "");
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        let count = self.text.chars().count();
        if self.cursor < count {
            self.cursor += 1;
        }
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.text.chars().count();
    }

    pub fn delete_word_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let characters: Vec<char> = self.text.chars().collect();
        let mut target = self.cursor;
        while target > 0 && characters[target - 1].is_whitespace() {
            target -= 1;
        }
        while target > 0 && !characters[target - 1].is_whitespace() {
            target -= 1;
        }
        let start = self.byte_index(target);
        let end = self.byte_index(self.cursor);
        self.text.replace_range(start..end, "");
        self.cursor = target;
    }
}

#[derive(Clone, Debug)]
pub struct App {
    pub focus: Focus,
    /// Every thread, sorted.
    pub all_threads: Vec<Thread>,
    /// What the list shows: `all_threads` through `filter`.
    pub threads: Vec<Thread>,
    pub filter: ThreadFilter,
    /// The threads list's share of the width, in percent.
    pub split_percent: u16,
    pub selected_thread: usize,
    pub explanations: BTreeMap<DispatchId, Vec<LedgerEntry>>,
    pub requested_explanations: BTreeSet<DispatchId>,
    pub input: TextInput,
    pub input_mode: InputMode,
    pub detail_scroll: u16,
    /// The centered keyboard shortcuts overlay (`?` outside the input bar, F1 anywhere).
    pub show_help: bool,
    pub last_ack: Option<String>,
    pub notice: Option<String>,
    pub pending_commands: Vec<UiCommand>,
    pub quit: bool,
    pub now: f64,
}

impl App {
    pub fn new(now: f64) -> Self {
        Self {
            focus: Focus::Input,
            all_threads: Vec::new(),
            threads: Vec::new(),
            filter: ThreadFilter::default(),
            split_percent: SPLIT_DEFAULT,
            selected_thread: 0,
            explanations: BTreeMap::new(),
            requested_explanations: BTreeSet::new(),
            input: TextInput::default(),
            input_mode: InputMode::Dispatch,
            detail_scroll: 0,
            show_help: false,
            last_ack: None,
            notice: None,
            pending_commands: Vec::new(),
            quit: false,
            now,
        }
    }

    pub fn set_threads(&mut self, threads: Vec<Thread>) {
        self.all_threads = threads;
        self.apply_filter();
    }

    pub fn upsert_thread(&mut self, thread: Thread) {
        match self
            .all_threads
            .iter_mut()
            .find(|existing| existing.id == thread.id)
        {
            Some(existing) => *existing = thread,
            None => self.all_threads.push(thread),
        }
        self.apply_filter();
    }

    /// Rebuilds `threads` from `all_threads`; the selection stays on the same thread when it is
    /// still shown, else it is clamped.
    fn apply_filter(&mut self) {
        let previous_id = self.selected_thread().map(|thread| thread.id);
        sort_threads(&mut self.all_threads);
        self.threads = self
            .all_threads
            .iter()
            .filter(|thread| self.filter.shows(thread))
            .cloned()
            .collect();
        self.selected_thread = previous_id
            .and_then(|id| self.threads.iter().position(|thread| thread.id == id))
            .unwrap_or(self.selected_thread)
            .min(self.threads.len().saturating_sub(1));
    }

    pub fn push_ledger_entry(&mut self, entry: LedgerEntry) {
        let id = match &entry {
            LedgerEntry::Decision { id, .. } | LedgerEntry::Correction { id, .. } => *id,
        };
        let entries = self.explanations.entry(id).or_default();
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }

    pub fn apply_backend_message(&mut self, message: BackendMessage) {
        match message {
            BackendMessage::ThreadsSnapshot(threads) => self.set_threads(threads),
            BackendMessage::DispatchWatch(event) => match *event {
                WatchEvent::Thread { thread } => self.upsert_thread(thread),
                WatchEvent::Ledger { entry } => self.push_ledger_entry(entry),
            },
            BackendMessage::Explanation { id, entries } => {
                self.explanations.insert(id, entries);
            }
            BackendMessage::Submitted { result } => match result {
                Ok(id) => {
                    self.last_ack = Some(format!("#{id} queued"));
                    self.notice = None;
                }
                Err(error) => {
                    self.notice = Some(format!("dispatch failed: {error}"));
                }
            },
            BackendMessage::ActionOutcome {
                description,
                result,
            } => match result {
                Ok(output) => {
                    let summary = output
                        .lines()
                        .next()
                        .map(str::trim)
                        .filter(|line| !line.is_empty());
                    self.last_ack = Some(match summary {
                        Some(line) => format!("{description}: {line}"),
                        None => description,
                    });
                    self.notice = None;
                }
                Err(error) => {
                    self.notice = Some(format!("{description}: {error}"));
                }
            },
        }
    }

    pub fn selected_thread(&self) -> Option<&Thread> {
        self.threads.get(self.selected_thread)
    }

    pub fn active_threads_count(&self) -> usize {
        self.all_threads
            .iter()
            .filter(|thread| thread.status.is_active())
            .count()
    }

    pub fn pending_confirm_count(&self) -> usize {
        self.all_threads
            .iter()
            .filter(|thread| ThreadBadge::of(thread) == ThreadBadge::Confirming)
            .count()
    }

    /// Thread id needing a one-time `tx dispatch explain <id> --json` fetch, if any.
    pub fn next_explanation_to_fetch(&mut self) -> Option<DispatchId> {
        let thread = self.selected_thread()?;
        if thread.status == ThreadStatus::Queued {
            return None;
        }
        let id = thread.id;
        if self.explanations.contains_key(&id) || !self.requested_explanations.insert(id) {
            return None;
        }
        Some(id)
    }

    pub fn drain_commands(&mut self) -> Vec<UiCommand> {
        std::mem::take(&mut self.pending_commands)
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
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.focus = self.focus.toggled();
            return;
        }
        match self.focus {
            Focus::Input => self.handle_input_key(key),
            Focus::Threads => self.handle_list_key(key),
        }
    }

    fn handle_input_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => self.submit_input(),
            KeyCode::Esc => {
                if !self.input.is_empty() || self.input_mode != InputMode::Dispatch {
                    self.input.clear();
                    self.input_mode = InputMode::Dispatch;
                    self.notice = None;
                } else {
                    self.focus = Focus::Threads;
                }
            }
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.move_left(),
            KeyCode::Right => self.input.move_right(),
            KeyCode::Home => self.input.move_home(),
            KeyCode::End => self.input.move_end(),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.clear();
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.delete_word_backward();
            }
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.move_home();
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.move_end();
            }
            KeyCode::Char(character)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.input.insert(character);
            }
            _ => {}
        }
    }

    fn submit_input(&mut self) {
        let text = self.input.text.trim().to_owned();
        let mode = std::mem::replace(&mut self.input_mode, InputMode::Dispatch);
        self.input.clear();
        if text.is_empty() {
            return;
        }
        self.notice = None;
        match mode {
            InputMode::Dispatch => {
                self.last_ack = Some("submitting…".to_owned());
                self.pending_commands.push(UiCommand::SubmitLine(text));
            }
            InputMode::AskQa { agent } => {
                self.last_ack = Some(format!("opening Q&A on {agent}…"));
                self.pending_commands.push(UiCommand::SubmitLine(text));
            }
            InputMode::Redirect { thread_id, .. } => {
                self.last_ack = Some(format!("redirecting #{thread_id} → {text}…"));
                self.pending_commands.push(UiCommand::RedirectThread {
                    id: thread_id,
                    agent: text,
                });
            }
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent) {
        self.notice = None;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('f') => {
                self.filter = self.filter.toggled();
                self.detail_scroll = 0;
                self.apply_filter();
            }
            KeyCode::Char('[') => {
                self.split_percent = self
                    .split_percent
                    .saturating_sub(SPLIT_STEP)
                    .max(SPLIT_MINIMUM);
            }
            KeyCode::Char(']') => {
                self.split_percent = (self.split_percent + SPLIT_STEP).min(SPLIT_MAXIMUM);
            }
            KeyCode::Char('i') | KeyCode::Char('/') => {
                self.input_mode = InputMode::Dispatch;
                self.focus = Focus::Input;
            }
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Char('J') | KeyCode::PageDown => {
                self.detail_scroll = self.detail_scroll.saturating_add(4);
            }
            KeyCode::Char('K') | KeyCode::PageUp => {
                self.detail_scroll = self.detail_scroll.saturating_sub(4);
            }
            KeyCode::Enter => self.handle_list_enter(),
            KeyCode::Char('a') => self.start_ask_qa(),
            KeyCode::Char('M') => self.trigger_merge_fork(),
            KeyCode::Char('R') => self.start_redirect_thread(),
            KeyCode::Char('g') => self.trigger_goto_agent(),
            _ => {}
        }
    }

    fn move_selection(&mut self, delta: isize) {
        self.detail_scroll = 0;
        if self.threads.is_empty() {
            return;
        }
        self.selected_thread = (self.selected_thread as isize + delta)
            .clamp(0, (self.threads.len() - 1) as isize) as usize;
    }

    fn handle_list_enter(&mut self) {
        let Some(thread) = self.selected_thread() else {
            return;
        };
        match thread.status {
            ThreadStatus::Confirming | ThreadStatus::AwaitingApproval => {
                let id = thread.id;
                self.last_ack = Some(format!("confirming #{id}…"));
                self.pending_commands.push(UiCommand::ConfirmThread(id));
            }
            ThreadStatus::Asking => self.start_redirect_thread(),
            _ => {}
        }
    }

    fn start_ask_qa(&mut self) {
        let Some(agent) = self.context_agent() else {
            self.notice = Some("no agent selected for Q&A".to_owned());
            return;
        };
        self.input.set(format!("? @{agent} "));
        self.input_mode = InputMode::AskQa { agent };
        self.focus = Focus::Input;
    }

    fn trigger_merge_fork(&mut self) {
        let Some(thread) = self.selected_thread() else {
            self.notice = Some("no thread selected to merge".to_owned());
            return;
        };
        if thread.fork.is_none() {
            self.notice = Some(format!("#{} has no fork to merge", thread.id));
            return;
        }
        let id = thread.id;
        self.last_ack = Some(format!("merging #{id}…"));
        self.pending_commands.push(UiCommand::MergeFork(id));
    }

    fn start_redirect_thread(&mut self) {
        let Some(thread) = self.selected_thread() else {
            self.notice = Some("no thread selected to redirect".to_owned());
            return;
        };
        let candidates = match &thread.action {
            Some(Action::Ask { candidates, .. }) => candidates
                .iter()
                .map(|candidate| candidate.agent.clone())
                .collect(),
            _ => Vec::new(),
        };
        self.input_mode = InputMode::Redirect {
            thread_id: thread.id,
            candidates,
        };
        self.input.clear();
        self.focus = Focus::Input;
    }

    fn trigger_goto_agent(&mut self) {
        let Some(agent) = self.goto_agent_name() else {
            self.notice = Some("no agent to jump to".to_owned());
            return;
        };
        self.pending_commands.push(UiCommand::GotoAgent(agent));
    }

    /// Agent name to ask Q&A about (prefers parent/target agent over a fork).
    fn context_agent(&self) -> Option<String> {
        let thread = self.selected_thread()?;
        thread
            .fork
            .as_ref()
            .map(|fork| fork.parent_agent.clone())
            .or_else(|| thread.target.clone())
            .or_else(|| thread.job.as_ref().map(|job| job.agent.clone()))
    }

    /// Agent session name to jump to (`g`): prefers live fork agent on a thread, else target.
    fn goto_agent_name(&self) -> Option<String> {
        let thread = self.selected_thread()?;
        thread
            .fork
            .as_ref()
            .map(|fork| fork.fork_agent.clone())
            .or_else(|| thread.target.clone())
            .or_else(|| thread.job.as_ref().map(|job| job.agent.clone()))
    }
}

/// Active threads first (newest id first), then recent inactive threads (newest id first).
pub fn sort_threads(threads: &mut [Thread]) {
    threads.sort_by(|left, right| {
        let left_inactive = u8::from(!left.status.is_active());
        let right_inactive = u8::from(!right.status.is_active());
        left_inactive
            .cmp(&right_inactive)
            .then_with(|| right.id.cmp(&left.id))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AgentTurn, ForkKind, ForkThread};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
    }

    fn sample_thread(id: DispatchId, status: ThreadStatus, target: Option<&str>) -> Thread {
        Thread {
            id,
            text: format!("task {id}"),
            status,
            action: target.map(|agent| Action::Forward {
                target: agent.to_owned(),
            }),
            target: target.map(str::to_owned),
            reason: "rule matched".to_owned(),
            answer: None,
            fork: None,
            job: None,
            merge: None,
            inbox_item: None,
            focus_envelope: None,
            cwd: None,
            error: None,
            created_at: 100.0,
            updated_at: 150.0,
        }
    }

    #[test]
    fn input_submission_clears_immediately_and_emits_command() {
        let mut app = App::new(500.0);
        assert_eq!(app.focus, Focus::Input);
        type_text(&mut app, "fix retry");
        assert_eq!(app.input.text, "fix retry");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.input.is_empty());
        assert_eq!(
            app.drain_commands(),
            vec![UiCommand::SubmitLine("fix retry".to_owned())]
        );
        app.apply_backend_message(BackendMessage::Submitted { result: Ok(42) });
        assert_eq!(app.last_ack.as_deref(), Some("#42 queued"));
    }

    #[test]
    fn tab_toggles_input_and_threads_and_q_quits_only_outside_input() {
        let mut app = App::new(500.0);
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.quit);
        assert_eq!(app.input.text, "q");

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Threads);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Input);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.focus, Focus::Threads);
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.quit);
    }

    #[test]
    fn help_opens_with_question_mark_outside_input_and_f1_anywhere() {
        let mut app = App::new(500.0);
        // In the input bar `?` is text; F1 opens the overlay.
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.input.text, "?");
        assert!(!app.show_help);
        app.handle_key(key(KeyCode::F(1)));
        assert!(app.show_help);
        // While open, keys are swallowed and q closes it without quitting.
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.input.text, "?");
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.show_help);
        assert!(!app.quit);

        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.show_help);
        app.handle_key(key(KeyCode::Char('?')));
        assert!(!app.show_help);
        app.handle_key(key(KeyCode::Char('?')));
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.show_help);
        assert!(!app.quit);
        app.handle_key(key(KeyCode::F(1)));
        app.handle_key(key(KeyCode::F(1)));
        assert!(!app.show_help);
    }

    #[test]
    fn threads_default_to_active_and_f_shows_all() {
        let mut app = App::new(500.0);
        app.set_threads(vec![
            sample_thread(1, ThreadStatus::Sent, Some("alpha")),
            sample_thread(2, ThreadStatus::Confirming, Some("beta")),
            sample_thread(3, ThreadStatus::Merged, Some("alpha")),
            sample_thread(4, ThreadStatus::Running, Some("gamma")),
            sample_thread(5, ThreadStatus::Answered, Some("alpha")),
            sample_thread(6, ThreadStatus::Closed, Some("alpha")),
        ]);
        let ids = |app: &App| {
            app.threads
                .iter()
                .map(|thread| thread.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(app.filter, ThreadFilter::Active);
        assert_eq!(ids(&app), [4, 2]);
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_thread().unwrap().id, 2);
        app.handle_key(key(KeyCode::Char('f')));
        assert_eq!(app.filter, ThreadFilter::All);
        assert_eq!(ids(&app).len(), 6);
        assert_eq!(app.selected_thread().unwrap().id, 2, "selection kept");
        // A confirmed thread (now sent) leaves the active list live.
        app.handle_key(key(KeyCode::Char('f')));
        app.upsert_thread(sample_thread(2, ThreadStatus::Sent, Some("beta")));
        assert_eq!(ids(&app), [4]);
        assert_eq!(app.selected_thread().unwrap().id, 4);
        // In the input bar `f` is text.
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('f')));
        assert_eq!(app.filter, ThreadFilter::Active);
        assert_eq!(app.input.text, "f");
    }

    #[test]
    fn brackets_resize_the_split_in_steps_within_bounds_outside_input() {
        let mut app = App::new(500.0);
        app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.split_percent, SPLIT_DEFAULT, "typed into the input bar");
        assert_eq!(app.input.text, "]");
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.split_percent, 47);
        for _ in 0..20 {
            app.handle_key(key(KeyCode::Char(']')));
        }
        assert_eq!(app.split_percent, SPLIT_MAXIMUM);
        for _ in 0..20 {
            app.handle_key(key(KeyCode::Char('[')));
        }
        assert_eq!(app.split_percent, SPLIT_MINIMUM);
    }

    #[test]
    fn keybindings_ask_confirm_redirect_merge_goto() {
        let mut app = App::new(500.0);
        let mut change_thread = sample_thread(5, ThreadStatus::ChangeFork, Some("alpha"));
        change_thread.fork = Some(ForkThread {
            dispatch_id: 5,
            kind: ForkKind::Change,
            fork_agent: "alpha-change-5".to_owned(),
            parent_agent: "alpha".to_owned(),
            parent_activity_at: Some(100.0),
            parent_updated: true,
            base_sha: "abcdef1234".to_owned(),
            promoted: false,
            turn: AgentTurn {
                agent: "alpha-change-5".to_owned(),
                baseline: 100.0,
                seen_working: true,
                done_at: Some(140.0),
            },
            created_at: 100.0,
        });
        let confirm_thread = sample_thread(6, ThreadStatus::Confirming, Some("beta"));
        app.set_threads(vec![change_thread, confirm_thread]);

        // Threads: #6 is first (newest active), Enter confirms, R redirects.
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Threads);
        assert_eq!(app.selected_thread().unwrap().id, 6);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.drain_commands(), vec![UiCommand::ConfirmThread(6)]);

        app.handle_key(key(KeyCode::Char('R')));
        assert_eq!(app.focus, Focus::Input);
        type_text(&mut app, "gamma");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.drain_commands(),
            vec![UiCommand::RedirectThread {
                id: 6,
                agent: "gamma".to_owned(),
            }]
        );

        // a prefills a Q&A fork on the selected thread's target.
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(app.focus, Focus::Input);
        assert_eq!(app.input.text, "? @beta ");
        type_text(&mut app, "why redis?");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.drain_commands(),
            vec![UiCommand::SubmitLine("? @beta why redis?".to_owned())]
        );

        // #5 (merge-ready change fork): M merges, g jumps to the fork agent.
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_thread().unwrap().id, 5);
        assert_eq!(
            ThreadBadge::of(app.selected_thread().unwrap()),
            ThreadBadge::MergeReady
        );
        app.handle_key(key(KeyCode::Char('M')));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(
            app.drain_commands(),
            vec![
                UiCommand::MergeFork(5),
                UiCommand::GotoAgent("alpha-change-5".to_owned()),
            ]
        );

        // Inbox-only keys do nothing here.
        for code in ['d', 's', 'r'] {
            app.handle_key(key(KeyCode::Char(code)));
        }
        assert!(app.drain_commands().is_empty());
        assert_eq!(app.focus, Focus::Threads);
    }
}
