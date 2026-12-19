//! State machine for the dispatch front-door TUI: inbox list, live threads list, detail pane
//! selection, always-open input bar, and key handling. Pure state transitions with no terminal or
//! process I/O so every interaction is testable directly.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::types::{Action, DispatchId, LedgerEntry, Thread, ThreadStatus, WatchEvent};

use super::client::{BackendMessage, InboxAvailability, InboxItem, InboxWatchEvent};

/// Which pane currently owns keyboard input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Input,
    Inbox,
    Threads,
}

impl Focus {
    pub fn next(self) -> Self {
        match self {
            Focus::Input => Focus::Inbox,
            Focus::Inbox => Focus::Threads,
            Focus::Threads => Focus::Input,
        }
    }

    pub fn previous(self) -> Self {
        match self {
            Focus::Input => Focus::Threads,
            Focus::Inbox => Focus::Input,
            Focus::Threads => Focus::Inbox,
        }
    }
}

/// Which list drives the right-hand detail pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailSource {
    Inbox,
    Thread,
}

/// What pressing Enter in the always-open input bar will execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputMode {
    /// Normal dispatch line: `tx dispatch -- <line>`.
    Dispatch,
    /// Reply targeted at a specific inbox item: `tx dispatch --inbox-item <id> -- <line>`.
    ReplyInbox { item_id: String, agent: String },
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
    SubmitLine {
        text: String,
        inbox_item: Option<String>,
    },
    ConfirmThread(DispatchId),
    RedirectThread {
        id: DispatchId,
        agent: String,
    },
    MergeFork(DispatchId),
    DismissInbox(String),
    SnoozeInbox(String),
    MarkInboxSeen(String),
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
    pub detail_source: DetailSource,
    pub inbox_availability: InboxAvailability,
    pub inbox: Vec<InboxItem>,
    pub selected_inbox: usize,
    pub threads: Vec<Thread>,
    pub selected_thread: usize,
    pub explanations: BTreeMap<DispatchId, Vec<LedgerEntry>>,
    pub requested_explanations: BTreeSet<DispatchId>,
    pub artifact_previews: BTreeMap<String, String>,
    pub requested_artifacts: BTreeSet<String>,
    pub input: TextInput,
    pub input_mode: InputMode,
    pub detail_scroll: u16,
    pub last_ack: Option<String>,
    pub notice: Option<String>,
    pub pending_commands: Vec<UiCommand>,
    pub quit: bool,
    pub now: f64,
}

impl App {
    pub fn new(inbox_availability: InboxAvailability, now: f64) -> Self {
        Self {
            focus: Focus::Input,
            detail_source: DetailSource::Thread,
            inbox_availability,
            inbox: Vec::new(),
            selected_inbox: 0,
            threads: Vec::new(),
            selected_thread: 0,
            explanations: BTreeMap::new(),
            requested_explanations: BTreeSet::new(),
            artifact_previews: BTreeMap::new(),
            requested_artifacts: BTreeSet::new(),
            input: TextInput::default(),
            input_mode: InputMode::Dispatch,
            detail_scroll: 0,
            last_ack: None,
            notice: None,
            pending_commands: Vec::new(),
            quit: false,
            now,
        }
    }

    pub fn set_inbox(&mut self, availability: InboxAvailability, items: Vec<InboxItem>) {
        let previous_id = self.selected_inbox_item().map(|item| item.id.clone());
        self.inbox_availability = availability;
        self.inbox = items.into_iter().filter(InboxItem::is_open).collect();
        sort_inbox(&mut self.inbox);
        self.selected_inbox = previous_id
            .and_then(|id| self.inbox.iter().position(|item| item.id == id))
            .unwrap_or(self.selected_inbox)
            .min(self.inbox.len().saturating_sub(1));
        if self.threads.is_empty() && !self.inbox.is_empty() {
            self.detail_source = DetailSource::Inbox;
        }
    }

    pub fn upsert_inbox_item(&mut self, item: InboxItem) {
        let previous_id = self
            .selected_inbox_item()
            .map(|existing| existing.id.clone());
        self.inbox_availability = InboxAvailability::Available;
        if let Some(index) = self
            .inbox
            .iter()
            .position(|existing| existing.id == item.id)
        {
            if item.is_open() {
                self.inbox[index] = item;
            } else {
                self.inbox.remove(index);
            }
        } else if item.is_open() {
            self.inbox.push(item);
        }
        sort_inbox(&mut self.inbox);
        self.selected_inbox = previous_id
            .and_then(|id| self.inbox.iter().position(|existing| existing.id == id))
            .unwrap_or(self.selected_inbox)
            .min(self.inbox.len().saturating_sub(1));
    }

    pub fn remove_inbox_item(&mut self, id: &str) {
        let previous_id = self
            .selected_inbox_item()
            .map(|existing| existing.id.clone());
        self.inbox.retain(|existing| existing.id != id);
        self.selected_inbox = previous_id
            .and_then(|previous| {
                self.inbox
                    .iter()
                    .position(|existing| existing.id == previous)
            })
            .unwrap_or(self.selected_inbox)
            .min(self.inbox.len().saturating_sub(1));
    }

    pub fn set_threads(&mut self, threads: Vec<Thread>) {
        let previous_id = self.selected_thread().map(|thread| thread.id);
        self.threads = threads;
        sort_threads(&mut self.threads);
        self.selected_thread = previous_id
            .and_then(|id| self.threads.iter().position(|thread| thread.id == id))
            .unwrap_or(self.selected_thread)
            .min(self.threads.len().saturating_sub(1));
    }

    pub fn upsert_thread(&mut self, thread: Thread) {
        let previous_id = self.selected_thread().map(|existing| existing.id);
        let thread_id = thread.id;
        if let Some(existing) = self
            .threads
            .iter_mut()
            .find(|existing| existing.id == thread_id)
        {
            *existing = thread;
        } else {
            self.threads.push(thread);
        }
        sort_threads(&mut self.threads);
        self.selected_thread = previous_id
            .and_then(|id| self.threads.iter().position(|existing| existing.id == id))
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
            BackendMessage::InboxSnapshot {
                availability,
                items,
            } => self.set_inbox(availability, items),
            BackendMessage::InboxWatch(InboxWatchEvent::Upsert(item)) => {
                self.upsert_inbox_item(*item);
            }
            BackendMessage::InboxWatch(InboxWatchEvent::Removed(id)) => {
                self.remove_inbox_item(&id);
            }
            BackendMessage::Explanation { id, entries } => {
                self.explanations.insert(id, entries);
            }
            BackendMessage::ArtifactPreview {
                artifact_id,
                preview,
            } => {
                self.artifact_previews.insert(artifact_id, preview);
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

    pub fn selected_inbox_item(&self) -> Option<&InboxItem> {
        self.inbox.get(self.selected_inbox)
    }

    pub fn selected_thread(&self) -> Option<&Thread> {
        self.threads.get(self.selected_thread)
    }

    pub fn unread_inbox_count(&self) -> usize {
        self.inbox.iter().filter(|item| item.is_unread()).count()
    }

    pub fn active_threads_count(&self) -> usize {
        self.threads
            .iter()
            .filter(|thread| thread.status.is_active())
            .count()
    }

    pub fn pending_confirm_count(&self) -> usize {
        self.threads
            .iter()
            .filter(|thread| ThreadBadge::of(thread) == ThreadBadge::Confirming)
            .count()
    }

    /// Which detail pane content should be rendered right now.
    pub fn effective_detail_source(&self) -> DetailSource {
        match self.detail_source {
            DetailSource::Inbox if !self.inbox.is_empty() => DetailSource::Inbox,
            DetailSource::Thread if !self.threads.is_empty() => DetailSource::Thread,
            _ if !self.threads.is_empty() => DetailSource::Thread,
            _ if !self.inbox.is_empty() => DetailSource::Inbox,
            other => other,
        }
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

    /// Artifact id needing a one-time read-only preview fetch, if any.
    pub fn next_artifact_to_fetch(&mut self) -> Option<String> {
        let artifact = self.selected_inbox_item()?.artifact.clone()?;
        if self.artifact_previews.contains_key(&artifact)
            || !self.requested_artifacts.insert(artifact.clone())
        {
            return None;
        }
        Some(artifact)
    }

    pub fn drain_commands(&mut self) -> Vec<UiCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        match key.code {
            KeyCode::Tab => {
                self.set_focus(self.focus.next());
                return;
            }
            KeyCode::BackTab => {
                self.set_focus(self.focus.previous());
                return;
            }
            _ => {}
        }
        match self.focus {
            Focus::Input => self.handle_input_key(key),
            Focus::Inbox | Focus::Threads => self.handle_list_key(key),
        }
    }

    fn set_focus(&mut self, focus: Focus) {
        self.focus = focus;
        match focus {
            Focus::Inbox => {
                self.detail_source = DetailSource::Inbox;
                self.detail_scroll = 0;
            }
            Focus::Threads => {
                self.detail_source = DetailSource::Thread;
                self.detail_scroll = 0;
            }
            Focus::Input => {}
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
                    let target = if !self.inbox.is_empty() {
                        Focus::Inbox
                    } else {
                        Focus::Threads
                    };
                    self.set_focus(target);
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
                self.pending_commands.push(UiCommand::SubmitLine {
                    text,
                    inbox_item: None,
                });
            }
            InputMode::ReplyInbox { item_id, agent } => {
                self.last_ack = Some(format!("sending reply to {agent}…"));
                self.pending_commands.push(UiCommand::SubmitLine {
                    text,
                    inbox_item: Some(item_id),
                });
            }
            InputMode::AskQa { agent } => {
                self.last_ack = Some(format!("opening Q&A on {agent}…"));
                self.pending_commands.push(UiCommand::SubmitLine {
                    text,
                    inbox_item: None,
                });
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
            KeyCode::Char('q') | KeyCode::Esc => {
                self.quit = true;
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
            KeyCode::Char('r') => self.start_reply_inbox(),
            KeyCode::Char('a') => self.start_ask_qa(),
            KeyCode::Char('M') => self.trigger_merge_fork(),
            KeyCode::Char('R') => self.start_redirect_thread(),
            KeyCode::Char('d') => self.trigger_dismiss_inbox(),
            KeyCode::Char('s') => self.trigger_snooze_inbox(),
            KeyCode::Char('g') => self.trigger_goto_agent(),
            _ => {}
        }
    }

    fn move_selection(&mut self, delta: isize) {
        self.detail_scroll = 0;
        match self.focus {
            Focus::Inbox => {
                if self.inbox.is_empty() {
                    return;
                }
                let next = (self.selected_inbox as isize + delta)
                    .clamp(0, (self.inbox.len() - 1) as isize) as usize;
                self.selected_inbox = next;
                self.detail_source = DetailSource::Inbox;
            }
            Focus::Threads => {
                if self.threads.is_empty() {
                    return;
                }
                let next = (self.selected_thread as isize + delta)
                    .clamp(0, (self.threads.len() - 1) as isize)
                    as usize;
                self.selected_thread = next;
                self.detail_source = DetailSource::Thread;
            }
            Focus::Input => {}
        }
    }

    fn handle_list_enter(&mut self) {
        match self.focus {
            Focus::Threads => {
                let Some(thread) = self.selected_thread() else {
                    return;
                };
                match thread.status {
                    ThreadStatus::Confirming | ThreadStatus::AwaitingApproval => {
                        let id = thread.id;
                        self.last_ack = Some(format!("confirming #{id}…"));
                        self.pending_commands.push(UiCommand::ConfirmThread(id));
                    }
                    ThreadStatus::Asking => {
                        self.start_redirect_thread();
                    }
                    _ => {}
                }
            }
            Focus::Inbox => {
                if let Some(item) = self.selected_inbox_item()
                    && item.is_unread()
                {
                    let id = item.id.clone();
                    self.pending_commands.push(UiCommand::MarkInboxSeen(id));
                }
            }
            Focus::Input => {}
        }
    }

    fn start_reply_inbox(&mut self) {
        let Some(item) = self.selected_inbox_item() else {
            self.notice = Some("no inbox item selected".to_owned());
            return;
        };
        self.input_mode = InputMode::ReplyInbox {
            item_id: item.id.clone(),
            agent: item.agent.clone(),
        };
        self.input.clear();
        self.focus = Focus::Input;
    }

    fn start_ask_qa(&mut self) {
        let agent = self.context_agent();
        let Some(agent) = agent else {
            self.notice = Some("no agent selected for Q&A".to_owned());
            return;
        };
        self.input.set(format!("? @{agent} "));
        self.input_mode = InputMode::AskQa { agent };
        self.focus = Focus::Input;
    }

    fn trigger_merge_fork(&mut self) {
        let thread = self.target_thread_for_action();
        let Some(thread) = thread else {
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
        let Some(thread) = self.target_thread_for_action().cloned() else {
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
        self.input.clear();
        self.input_mode = InputMode::Redirect {
            thread_id: thread.id,
            candidates,
        };
        self.focus = Focus::Input;
    }

    fn trigger_dismiss_inbox(&mut self) {
        if self.focus != Focus::Inbox {
            self.notice = Some("focus Inbox (Tab) to dismiss an item".to_owned());
            return;
        }
        let Some(item) = self.selected_inbox_item() else {
            self.notice = Some("no inbox item selected".to_owned());
            return;
        };
        let id = item.id.clone();
        self.last_ack = Some(format!("dismissing {}…", item.agent));
        self.pending_commands.push(UiCommand::DismissInbox(id));
    }

    fn trigger_snooze_inbox(&mut self) {
        if self.focus != Focus::Inbox {
            self.notice = Some("focus Inbox (Tab) to snooze an item".to_owned());
            return;
        }
        let Some(item) = self.selected_inbox_item() else {
            self.notice = Some("no inbox item selected".to_owned());
            return;
        };
        let id = item.id.clone();
        self.last_ack = Some(format!("snoozing {}…", item.agent));
        self.pending_commands.push(UiCommand::SnoozeInbox(id));
    }

    fn trigger_goto_agent(&mut self) {
        let Some(agent) = self.goto_agent_name() else {
            self.notice = Some("no agent to jump to".to_owned());
            return;
        };
        self.pending_commands.push(UiCommand::GotoAgent(agent));
    }

    fn target_thread_for_action(&self) -> Option<&Thread> {
        if self.focus == Focus::Inbox
            && let Some(dispatch_id) = self.selected_inbox_item().and_then(InboxItem::dispatch_id)
            && let Some(thread) = self.threads.iter().find(|thread| thread.id == dispatch_id)
        {
            return Some(thread);
        }
        self.selected_thread()
    }

    /// Agent name to ask Q&A about (prefers parent/target agent over a fork).
    fn context_agent(&self) -> Option<String> {
        let from_inbox = || {
            self.selected_inbox_item()
                .map(|item| item.agent.clone())
                .filter(|agent| !agent.is_empty() && agent != "dispatch")
        };
        let from_thread = || {
            self.selected_thread().and_then(|thread| {
                thread
                    .fork
                    .as_ref()
                    .map(|fork| fork.parent_agent.clone())
                    .or_else(|| thread.target.clone())
                    .or_else(|| thread.job.as_ref().map(|job| job.agent.clone()))
            })
        };
        match self.focus {
            Focus::Inbox => from_inbox().or_else(from_thread),
            Focus::Threads | Focus::Input => from_thread().or_else(from_inbox),
        }
    }

    /// Agent session name to jump to (`g`): prefers live fork agent on a thread, else target.
    fn goto_agent_name(&self) -> Option<String> {
        let from_inbox = || {
            self.selected_inbox_item()
                .map(|item| item.agent.clone())
                .filter(|agent| !agent.is_empty() && agent != "dispatch")
        };
        let from_thread = || {
            self.selected_thread().and_then(|thread| {
                thread
                    .fork
                    .as_ref()
                    .map(|fork| fork.fork_agent.clone())
                    .or_else(|| thread.target.clone())
                    .or_else(|| thread.job.as_ref().map(|job| job.agent.clone()))
            })
        };
        match self.focus {
            Focus::Inbox => from_inbox().or_else(from_thread),
            Focus::Threads | Focus::Input => from_thread().or_else(from_inbox),
        }
    }
}

/// Waiting/question above done, priority urgent > normal > low, active above snoozed, newest first.
pub fn sort_inbox(items: &mut [InboxItem]) {
    items.sort_by(|left, right| {
        let left_snoozed = u8::from(!left.is_active());
        let right_snoozed = u8::from(!right.is_active());
        left_snoozed
            .cmp(&right_snoozed)
            .then_with(|| left.kind_rank().cmp(&right.kind_rank()))
            .then_with(|| left.priority_rank().cmp(&right.priority_rank()))
            .then_with(|| {
                right
                    .updated_at
                    .partial_cmp(&left.updated_at)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| left.id.cmp(&right.id))
    });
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

    fn sample_inbox(id: &str, agent: &str, kind: &str, priority: &str, status: &str) -> InboxItem {
        InboxItem {
            id: id.to_owned(),
            key: format!("agent:{agent}"),
            agent: agent.to_owned(),
            agent_id: None,
            kind: kind.to_owned(),
            summary: format!("summary for {agent}"),
            artifact: None,
            priority: priority.to_owned(),
            status: status.to_owned(),
            snooze_until: None,
            meta: None,
            history: Vec::new(),
            created_at: 100.0,
            updated_at: 200.0,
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
    fn inbox_sorts_waiting_and_urgent_above_done_and_snoozed() {
        let mut items = vec![
            sample_inbox("1", "gamma", "done", "urgent", "new"),
            sample_inbox("2", "alpha", "waiting", "normal", "snoozed"),
            sample_inbox("3", "beta", "waiting", "normal", "new"),
            sample_inbox("4", "delta", "dispatch-question", "urgent", "new"),
        ];
        sort_inbox(&mut items);
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, vec!["4", "3", "1", "2"]);
    }

    #[test]
    fn input_submission_clears_immediately_and_emits_command() {
        let mut app = App::new(InboxAvailability::Available, 500.0);
        assert_eq!(app.focus, Focus::Input);
        for character in "fix retry".chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
        assert_eq!(app.input.text, "fix retry");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.input.is_empty());
        assert_eq!(
            app.drain_commands(),
            vec![UiCommand::SubmitLine {
                text: "fix retry".to_owned(),
                inbox_item: None,
            }]
        );
        app.apply_backend_message(BackendMessage::Submitted { result: Ok(42) });
        assert_eq!(app.last_ack.as_deref(), Some("#42 queued"));
    }

    #[test]
    fn tab_cycles_focus_and_q_quits_only_outside_input() {
        let mut app = App::new(InboxAvailability::Available, 500.0);
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.quit);
        assert_eq!(app.input.text, "q");

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Inbox);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Threads);
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.quit);
    }

    #[test]
    fn keybindings_reply_ask_confirm_redirect_merge_dismiss_snooze_goto() {
        let mut app = App::new(InboxAvailability::Available, 500.0);
        app.set_inbox(
            InboxAvailability::Available,
            vec![sample_inbox("in-1", "alpha", "waiting", "urgent", "new")],
        );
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

        // Focus Inbox: r targets selected inbox item
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Inbox);
        app.handle_key(key(KeyCode::Char('r')));
        assert_eq!(app.focus, Focus::Input);
        assert_eq!(
            app.input_mode,
            InputMode::ReplyInbox {
                item_id: "in-1".to_owned(),
                agent: "alpha".to_owned(),
            }
        );
        for character in "yes proceed".chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.drain_commands(),
            vec![UiCommand::SubmitLine {
                text: "yes proceed".to_owned(),
                inbox_item: Some("in-1".to_owned()),
            }]
        );

        // Focus Inbox: a prefills Q&A fork on alpha
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(app.focus, Focus::Input);
        assert_eq!(app.input.text, "? @alpha ");
        for character in "why redis?".chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.drain_commands(),
            vec![UiCommand::SubmitLine {
                text: "? @alpha why redis?".to_owned(),
                inbox_item: None,
            }]
        );

        // Focus Inbox: d dismisses, s snoozes, g jumps to alpha
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('s')));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(
            app.drain_commands(),
            vec![
                UiCommand::DismissInbox("in-1".to_owned()),
                UiCommand::SnoozeInbox("in-1".to_owned()),
                UiCommand::GotoAgent("alpha".to_owned()),
            ]
        );

        // Focus Threads: #6 is first (newest active), Enter confirms, R redirects
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Threads);
        assert_eq!(app.selected_thread().unwrap().id, 6);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.drain_commands(), vec![UiCommand::ConfirmThread(6)]);

        app.handle_key(key(KeyCode::Char('R')));
        assert_eq!(app.focus, Focus::Input);
        for character in "gamma".chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.drain_commands(),
            vec![UiCommand::RedirectThread {
                id: 6,
                agent: "gamma".to_owned(),
            }]
        );

        // Move to #5 (merge-ready change fork): M merges, g jumps to fork agent
        app.handle_key(key(KeyCode::Tab)); // Inbox
        app.handle_key(key(KeyCode::Tab)); // Threads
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
    }
}
