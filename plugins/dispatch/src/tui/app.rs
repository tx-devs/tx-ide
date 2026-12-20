//! State machine for the dispatch front-door chat: the transcript of threads (oldest first, each
//! the operator's line and a short outcome), the latest pending confirmation, the always-focused
//! multiline input, the keyboard shortcuts overlay, and key handling. Pure state transitions with
//! no terminal or process I/O so every interaction is testable directly. The inbox is its own
//! resident session (`tx-inbox`), not part of this view.
//!
//! Input is Vim-modal ([`InputMode`]). INSERT (the default) is typing: Enter sends, Alt+Enter or
//! Ctrl+J starts a new line, Esc goes to NORMAL. NORMAL keys are commands: the choice card, chat
//! scrolling (j/k without a card, Ctrl-u/Ctrl-d, gg/G), input edits (i a o I A, w b 0 $, x, dd),
//! `?` for the shortcuts and `q` to detach or quit.
//!
//! While threads wait for the operator, a numbered choice card ([`choices`]) for one of them —
//! "Decision K/N" — sits over the input. In NORMAL: h/l (or Tab / Shift+Tab, in either mode) move
//! between the decisions, j/k move its `▸`, Enter picks the `▸` option, `1`–`9` pick that option,
//! `y` approves (confirm and spawn cards), `n` cancels. `Other` switches to INSERT replying to that
//! thread (Esc cancels): one word redirects it to that agent; anything longer closes it and
//! dispatches the reply with the original as context (`<reply> (re #N: "<line>")`).
//!
//! What Enter does with typed input — never blocked by a card:
//! - `/explain [N]`: toggles thread N's routing note (the latest thread without N); `/trace [N|all]`:
//!   toggles the step timeline (`t` in NORMAL toggles the latest); `/merge N`: merges its change
//!   fork back; `/help`: the shortcuts overlay;
//! - anything else: `tx dispatch -- <text>`.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::types::{
    Action, DispatchId, ForkKind, LedgerEntry, SessionLifecycleEvent, Thread, ThreadStatus,
    WatchEvent,
};

use super::client::{BackendMessage, sanitize_single_line};

/// Transcript lines one PgUp / PgDn moves; Ctrl+U / Ctrl+D move half that, the wheel 3.
pub const PAGE: u16 = 10;
pub const WHEEL: u16 = 3;

/// Vim-style input modes: typing, or keys as commands (the choice card, scrolling, edits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputMode {
    #[default]
    Insert,
    Normal,
}

impl InputMode {
    pub fn name(self) -> &'static str {
        match self {
            InputMode::Insert => "INSERT",
            InputMode::Normal => "NORMAL",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            InputMode::Insert => "[INSERT]",
            InputMode::Normal => "[NORMAL]",
        }
    }
}

/// How much of the original line the reply badge quotes, in characters.
const REPLY_QUOTE_CHARACTERS: usize = 40;

/// Side-effecting CLI action emitted by [`App::handle_key`], executed asynchronously by the runner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiCommand {
    SubmitLine(String),
    ConfirmThread(DispatchId),
    CloseThread(DispatchId),
    RedirectThread { id: DispatchId, agent: String },
    MergeFork(DispatchId),
}

/// Editable multiline UTF-8 text buffer with a character cursor.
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
        if self.cursor >= self.text.chars().count() {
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
        if self.cursor < self.text.chars().count() {
            self.cursor += 1;
        }
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.text.chars().count();
    }

    /// Where the cursor's line starts (just after the previous newline).
    fn line_start_index(&self) -> usize {
        let characters: Vec<char> = self.text.chars().collect();
        let mut index = self.cursor.min(characters.len());
        while index > 0 && characters[index - 1] != '\n' {
            index -= 1;
        }
        index
    }

    /// Where the cursor's line ends (at the next newline, or the end).
    fn line_end_index(&self) -> usize {
        let characters: Vec<char> = self.text.chars().collect();
        let mut index = self.cursor;
        while index < characters.len() && characters[index] != '\n' {
            index += 1;
        }
        index
    }

    /// Vim `0`.
    pub fn move_line_start(&mut self) {
        self.cursor = self.line_start_index();
    }

    /// Vim `$` (and `A`'s target).
    pub fn move_line_end(&mut self) {
        self.cursor = self.line_end_index();
    }

    /// Vim `w`: to the start of the next word.
    pub fn move_word_forward(&mut self) {
        let characters: Vec<char> = self.text.chars().collect();
        let mut index = self.cursor;
        while index < characters.len() && !characters[index].is_whitespace() {
            index += 1;
        }
        while index < characters.len() && characters[index].is_whitespace() {
            index += 1;
        }
        self.cursor = index;
    }

    /// Vim `b`: to the start of this or the previous word.
    pub fn move_word_backward(&mut self) {
        let characters: Vec<char> = self.text.chars().collect();
        let mut index = self.cursor;
        while index > 0 && characters[index - 1].is_whitespace() {
            index -= 1;
        }
        while index > 0 && !characters[index - 1].is_whitespace() {
            index -= 1;
        }
        self.cursor = index;
    }

    /// Vim `dd`: removes the cursor's line (and its newline).
    pub fn delete_line(&mut self) {
        let start = self.line_start_index();
        let end = self.line_end_index();
        let characters: Vec<char> = self.text.chars().collect();
        let (from, to) = if end < characters.len() {
            (start, end + 1)
        } else if start > 0 {
            (start - 1, end)
        } else {
            (start, end)
        };
        let (from_byte, to_byte) = (self.byte_index(from), self.byte_index(to));
        self.text.replace_range(from_byte..to_byte, "");
        self.cursor = from.min(self.text.chars().count());
        self.cursor = self.line_start_index();
    }

    pub fn delete_word_backward(&mut self) {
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

/// Whether a thread waits for the operator: confirm a write, approve a spawn, or pick a target.
pub fn is_pending(thread: &Thread) -> bool {
    matches!(
        thread.status,
        ThreadStatus::Confirming | ThreadStatus::AwaitingApproval | ThreadStatus::Asking
    )
}

fn first_lines(text: &str, count: usize) -> Vec<String> {
    let lines: Vec<String> = text
        .lines()
        .map(sanitize_single_line)
        .filter(|line| !line.is_empty())
        .collect();
    let mut kept: Vec<String> = lines.iter().take(count).cloned().collect();
    if lines.len() > count
        && let Some(last) = kept.last_mut()
    {
        last.push_str(" …");
    }
    kept
}

/// What the thread is waiting for, as a short proposal (`start agent x in y`).
pub fn proposal(thread: &Thread) -> String {
    match &thread.action {
        Some(Action::Forward { target }) => format!("send to {target}"),
        Some(Action::IdeChore) => "run an IDE job".to_owned(),
        // The assistant names and places the session; the router's guessed name is not shown.
        Some(Action::Spawn { .. }) => "start a new session via the assistant".to_owned(),
        Some(Action::Ask { candidates, .. }) => {
            let list = candidates
                .iter()
                .take(3)
                .map(|candidate| {
                    format!("{} {:.0}%", candidate.agent, candidate.probability * 100.0)
                })
                .collect::<Vec<_>>()
                .join(", ");
            if list.is_empty() {
                "pick a target agent".to_owned()
            } else {
                format!("pick a target agent ({list})")
            }
        }
        Some(Action::Read { target, .. }) => match target {
            Some(target) => format!("ask {target}"),
            None => "answer it".to_owned(),
        },
        Some(Action::Redirect { target, of }) => format!("redirect #{of} to {target}"),
        None => "decide it".to_owned(),
    }
}

/// The thread's outcome as one or two lines, `#N · …`, for the transcript.
pub fn outcome(thread: &Thread) -> Vec<String> {
    let id = thread.id;
    let target = thread.target.as_deref().unwrap_or("its target");
    let fork = thread.fork.as_ref();
    let one = |text: String| vec![text];
    match thread.status {
        ThreadStatus::Queued => one(format!("… routing (#{id})")),
        ThreadStatus::Executing => one(format!("… #{id} · on its way to {target}")),
        ThreadStatus::Confirming | ThreadStatus::AwaitingApproval => one(format!(
            "#{id} · Waiting for confirmation: {}",
            proposal(thread)
        )),
        ThreadStatus::Asking => one(format!("#{id} · Waiting for you: {}", proposal(thread))),
        ThreadStatus::WaitingForAgent => one(format!("#{id} · Waiting for {target} to start.")),
        ThreadStatus::Sent => one(format!("#{id} · Sent to {target}.")),
        ThreadStatus::Reading => one(format!("… thinking (#{id})")),
        ThreadStatus::QaFork => one(format!(
            "… asking {} (#{id})",
            fork.map_or(target, |fork| fork.parent_agent.as_str())
        )),
        ThreadStatus::ChangeFork => match fork {
            Some(fork) if fork.turn.done_at.is_some() => one(format!(
                "#{id} · Forked {} → {} (busy); ready to merge: /merge {id}",
                fork.parent_agent, fork.fork_agent
            )),
            Some(fork) => one(format!(
                "#{id} · Forked {} → {} (busy).",
                fork.parent_agent, fork.fork_agent
            )),
            None => one(format!("#{id} · Forked {target} (busy).")),
        },
        ThreadStatus::MergeQueued => one(format!(
            "… #{id} · Merge queued into {}.",
            fork.map_or(target, |fork| fork.parent_agent.as_str())
        )),
        ThreadStatus::Merged => {
            let commits = thread.merge.as_ref().map_or(0, |merge| merge.commits.len());
            one(format!(
                "#{id} · Merged {commits} commit(s) into {}.",
                fork.map_or(target, |fork| fork.parent_agent.as_str())
            ))
        }
        ThreadStatus::MergeConflict | ThreadStatus::MergeBlocked => {
            let what = if thread.status == ThreadStatus::MergeConflict {
                "Merge conflict"
            } else {
                "Merge blocked"
            };
            match thread
                .merge
                .as_ref()
                .and_then(|merge| merge.note.as_deref())
            {
                Some(note) => one(format!("#{id} · {what}: {}", sanitize_single_line(note))),
                None => one(format!("#{id} · {what}.")),
            }
        }
        ThreadStatus::Running => one(format!(
            "… #{id} · IDE job {} running.",
            thread.job.as_ref().map_or(target, |job| job.agent.as_str())
        )),
        ThreadStatus::Answered | ThreadStatus::Done => match &thread.answer {
            Some(answer) => {
                let mut lines = first_lines(answer, 2);
                match lines.first_mut() {
                    Some(first) => *first = format!("#{id} · {first}"),
                    None => lines.push(format!("#{id} · Done.")),
                }
                lines
            }
            None => one(format!("#{id} · Done.")),
        },
        ThreadStatus::Closed => one(format!("#{id} · Closed.")),
        ThreadStatus::Failed => one(format!(
            "#{id} · Failed: {}",
            thread
                .error
                .as_deref()
                .map(sanitize_single_line)
                .unwrap_or_else(|| "no reason recorded".to_owned())
        )),
    }
}

/// What picking a choice-card option does to the pending thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChoiceAction {
    Confirm,
    Cancel,
    Redirect(String),
    /// The next line is a target agent (one word) or a new message.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub label: String,
    pub action: ChoiceAction,
}

fn choice(label: String, action: ChoiceAction) -> Choice {
    Choice { label, action }
}

/// The choice card's question for a pending thread.
pub fn card_question(thread: &Thread) -> String {
    let id = thread.id;
    match (&thread.status, &thread.action) {
        (ThreadStatus::Asking, _) => format!("#{id} · Which agent should get this?"),
        (ThreadStatus::AwaitingApproval, _) => format!("#{id} · Start a new agent?"),
        (_, Some(Action::IdeChore)) => format!("#{id} · Run this as an IDE job?"),
        _ => format!("#{id} · Confirm this write?"),
    }
}

/// The numbered options of a pending thread's choice card: approve (saying exactly what happens:
/// typed in, or a fork of a busy agent), cancel, other; or, while it asks, each candidate.
pub fn choices(thread: &Thread) -> Vec<Choice> {
    let other = |label: &str| choice(label.to_owned(), ChoiceAction::Other);
    if let Some(Action::Ask { candidates, .. }) = &thread.action {
        let mut options: Vec<Choice> = candidates
            .iter()
            .map(|candidate| {
                choice(
                    format!(
                        "Send to {} ({:.0}%)",
                        candidate.agent,
                        candidate.probability * 100.0
                    ),
                    ChoiceAction::Redirect(candidate.agent.clone()),
                )
            })
            .collect();
        options.push(choice("Cancel / ignore".to_owned(), ChoiceAction::Cancel));
        options.push(other("Other — type a target agent below"));
        return options;
    }
    let approve = match &thread.action {
        Some(Action::Spawn { .. }) => "Yes — spawn new session (via assistant)".to_owned(),
        Some(Action::Forward { target }) if thread.target_working == Some(true) => {
            format!("Yes — fork {target} (currently working)")
        }
        Some(Action::Forward { target }) => format!("Yes — send to {target}"),
        Some(Action::IdeChore) => "Yes — run IDE chore".to_owned(),
        _ => format!("Yes — {}", proposal(thread)),
    };
    vec![
        choice(approve, ChoiceAction::Confirm),
        choice("No — cancel".to_owned(), ChoiceAction::Cancel),
        other("Other — type a target agent or a message below"),
    ]
}

#[derive(Clone, Debug)]
pub struct App {
    /// Every thread, oldest first.
    pub threads: Vec<Thread>,
    /// Global tx-core session lifecycle events from `<data>/log.jsonl`, oldest first.
    pub session_events: Vec<SessionLifecycleEvent>,
    /// Default `true`: render inline lifecycle milestones and interleaved global session events.
    /// When `false` (`events: compact`), show only the 1-line breadcrumb per turn.
    pub show_events: bool,
    pub explanations: BTreeMap<DispatchId, Vec<LedgerEntry>>,
    pub requested_explanations: BTreeSet<DispatchId>,
    /// Threads whose routing note is shown in the transcript (`/explain N`).
    pub explained: BTreeSet<DispatchId>,
    /// Threads whose event step timeline is expanded (`/trace N`, `t`).
    pub traced: BTreeSet<DispatchId>,
    /// Expand the event step timeline on every thread (`/trace all`).
    pub trace_all: bool,
    pub input: TextInput,
    /// Transcript lines scrolled up from the bottom; 0 follows the newest.
    pub scroll_from_bottom: u16,
    /// The furthest the transcript can scroll, as of the last frame drawn.
    pub max_scroll: Cell<u16>,
    /// The centered keyboard shortcuts overlay.
    pub show_help: bool,
    /// The choice card's `▸`, and the pending thread it belongs to: a newer pending thread
    /// starts back at the first option.
    pub choice_cursor: usize,
    pub choice_thread: Option<DispatchId>,
    /// `Other` was picked for this pending thread: the next line is a target or a message.
    pub other_for: Option<DispatchId>,
    pub mode: InputMode,
    /// A NORMAL-mode key waiting for its second (`g` of `gg`, `d` of `dd`).
    pub operator: Option<char>,
    /// The decision the card shows, picked with Tab / ←/→; `None` (or no longer pending): the
    /// newest.
    pub decision: Option<DispatchId>,
    pub last_ack: Option<String>,
    pub notice: Option<String>,
    pub pending_commands: Vec<UiCommand>,
    pub quit: bool,
    pub now: f64,
}

impl App {
    pub fn new(now: f64) -> Self {
        Self {
            threads: Vec::new(),
            session_events: Vec::new(),
            show_events: true,
            explanations: BTreeMap::new(),
            requested_explanations: BTreeSet::new(),
            explained: BTreeSet::new(),
            traced: BTreeSet::new(),
            trace_all: false,
            input: TextInput::default(),
            scroll_from_bottom: 0,
            max_scroll: Cell::new(0),
            show_help: false,
            choice_cursor: 0,
            choice_thread: None,
            other_for: None,
            decision: None,
            mode: InputMode::Insert,
            operator: None,
            last_ack: None,
            notice: None,
            pending_commands: Vec::new(),
            quit: false,
            now,
        }
    }

    pub fn set_threads(&mut self, threads: Vec<Thread>) {
        self.threads = threads;
        self.threads.sort_by_key(|thread| thread.id);
    }

    pub fn set_session_events(&mut self, events: Vec<SessionLifecycleEvent>) {
        for event in events {
            self.push_session_event(event);
        }
    }

    pub fn push_session_event(&mut self, event: SessionLifecycleEvent) {
        if !self.session_events.contains(&event) {
            self.session_events.push(event);
            self.session_events
                .sort_by(|left, right| left.at.total_cmp(&right.at));
        }
    }

    pub fn toggle_events(&mut self) {
        self.set_show_events(!self.show_events);
    }

    pub fn set_show_events(&mut self, enabled: bool) {
        self.show_events = enabled;
        self.last_ack = Some(if enabled {
            "events: on".to_owned()
        } else {
            "events: compact".to_owned()
        });
    }

    pub fn upsert_thread(&mut self, thread: Thread) {
        match self
            .threads
            .iter_mut()
            .find(|existing| existing.id == thread.id)
        {
            Some(existing) => *existing = thread,
            None => self.threads.push(thread),
        }
        self.threads.sort_by_key(|thread| thread.id);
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
            BackendMessage::SessionEventsSnapshot(events) => self.set_session_events(events),
            BackendMessage::DispatchWatch(event) => match *event {
                WatchEvent::Thread { thread } => self.upsert_thread(thread),
                WatchEvent::Ledger { entry } => self.push_ledger_entry(entry),
                WatchEvent::Session(session_event) => self.push_session_event(session_event),
            },
            BackendMessage::Explanation { id, entries } => {
                self.explanations.insert(id, entries);
            }
            BackendMessage::Submitted { result } => match result {
                Ok(id) => {
                    self.last_ack = Some(format!("#{id} queued"));
                    self.notice = None;
                }
                Err(error) => self.notice = Some(format!("dispatch failed: {error}")),
            },
            BackendMessage::ActionOutcome {
                description,
                result,
            } => match result {
                // The transcript shows what happened; the footer only acknowledges.
                Ok(_) => {
                    self.last_ack = Some(format!("{description} ✓"));
                    self.notice = None;
                }
                Err(error) => self.notice = Some(format!("{description}: {error}")),
            },
        }
    }

    /// The newest thread waiting for the operator.
    /// Every thread waiting for the operator, oldest first.
    pub fn decisions(&self) -> Vec<&Thread> {
        self.threads
            .iter()
            .filter(|thread| is_pending(thread))
            .collect()
    }

    /// The decision the card shows: the one picked with Tab / ←/→, else the newest.
    pub fn pending(&self) -> Option<&Thread> {
        let decisions = self.decisions();
        decisions
            .iter()
            .find(|thread| Some(thread.id) == self.decision)
            .or(decisions.last())
            .copied()
    }

    /// The card's decision's place among them, 1-based, and how many there are.
    pub fn decision_position(&self) -> Option<(usize, usize)> {
        let decisions = self.decisions();
        let current = self.pending()?.id;
        let index = decisions.iter().position(|thread| thread.id == current)?;
        Some((index + 1, decisions.len()))
    }

    /// Moves the card `step` decisions on, wrapping.
    fn cycle_decision(&mut self, step: isize) {
        let identifiers: Vec<DispatchId> =
            self.decisions().iter().map(|thread| thread.id).collect();
        let Some((position, count)) = self.decision_position() else {
            return;
        };
        let next = (position as isize - 1 + step).rem_euclid(count as isize) as usize;
        self.decision = Some(identifiers[next]);
        self.other_for = None;
    }

    pub fn active_threads_count(&self) -> usize {
        self.threads
            .iter()
            .filter(|thread| thread.status.is_active())
            .count()
    }

    pub fn pending_count(&self) -> usize {
        self.threads
            .iter()
            .filter(|thread| is_pending(thread))
            .count()
    }

    pub fn is_traced(&self, id: DispatchId) -> bool {
        self.trace_all || self.traced.contains(&id)
    }

    fn toggle_trace_latest(&mut self) -> bool {
        let Some(id) = self.threads.last().map(|thread| thread.id) else {
            return false;
        };
        if self.trace_all {
            self.trace_all = false;
            self.traced.clear();
        } else if !self.traced.remove(&id) {
            self.traced.insert(id);
        }
        true
    }

    /// Thread id needing a one-time `tx dispatch explain <id> --json` fetch, if any: an
    /// explained thread whose ledger entries are not loaded yet.
    pub fn next_explanation_to_fetch(&mut self) -> Option<DispatchId> {
        let id = self.explained.iter().copied().find(|id| {
            !self.explanations.contains_key(id) && !self.requested_explanations.contains(id)
        })?;
        self.requested_explanations.insert(id);
        Some(id)
    }

    /// The input's badge while replying to a thread: `[INSERT · Replying to #N: "<line>"]`.
    pub fn reply_badge(&self) -> Option<String> {
        let id = self.other_for?;
        let line = self
            .threads
            .iter()
            .find(|thread| thread.id == id)
            .map(|thread| sanitize_single_line(&thread.text))
            .unwrap_or_default();
        let mut quoted: String = line.chars().take(REPLY_QUOTE_CHARACTERS).collect();
        if line.chars().count() > REPLY_QUOTE_CHARACTERS {
            quoted.push('…');
        }
        Some(format!(
            "[{} · Replying to #{id}: \"{quoted}\"]",
            self.mode.name()
        ))
    }

    /// Stops replying to a thread: the draft goes, the card takes keys again.
    fn stop_replying(&mut self) {
        self.other_for = None;
        self.input.clear();
        self.last_ack = None;
    }

    /// Where the choice card's `▸` is for the pending thread.
    pub fn cursor(&self) -> usize {
        match self.pending() {
            Some(thread) if self.choice_thread == Some(thread.id) => self.choice_cursor,
            _ => 0,
        }
    }

    /// The pending thread and its card, while the card takes NORMAL-mode keys: not while
    /// replying to a thread.
    fn active_card(&self) -> Option<(Thread, Vec<Choice>)> {
        if self.other_for.is_some() {
            return None;
        }
        let thread = self.pending()?.clone();
        let options = choices(&thread);
        Some((thread, options))
    }

    /// Moves the card's `▸` by `step`, clamped.
    fn move_choice(&mut self, thread: &Thread, options: &[Choice], step: isize) {
        let next = (self.cursor() as isize + step).clamp(0, options.len() as isize - 1);
        self.choice_cursor = next as usize;
        self.choice_thread = Some(thread.id);
    }

    fn pick(&mut self, thread: &Thread, action: ChoiceAction) {
        let id = thread.id;
        self.notice = None;
        self.scroll_from_bottom = 0;
        match action {
            ChoiceAction::Confirm => {
                self.last_ack = Some(format!("confirming #{id}…"));
                self.pending_commands.push(UiCommand::ConfirmThread(id));
            }
            ChoiceAction::Cancel => {
                self.last_ack = Some(format!("cancelling #{id}…"));
                self.pending_commands.push(UiCommand::CloseThread(id));
            }
            ChoiceAction::Redirect(agent) => self.redirect(id, agent),
            ChoiceAction::Other => {
                self.other_for = Some(id);
                self.mode = InputMode::Insert;
                self.last_ack = Some(format!(
                    "reply to #{id}: an agent name redirects it, anything else replaces it (Esc cancels)"
                ));
            }
        }
    }

    pub fn drain_commands(&mut self) -> Vec<UiCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    /// Scrolls the transcript `lines` up (positive) or down (negative), within what it holds.
    pub fn scroll(&mut self, lines: i32) {
        let next =
            (i32::from(self.scroll_from_bottom) + lines).clamp(0, i32::from(self.max_scroll.get()));
        self.scroll_from_bottom = next as u16;
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Char('c') && control {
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
        match key.code {
            KeyCode::PageUp => self.scroll(i32::from(PAGE)),
            KeyCode::PageDown => self.scroll(-i32::from(PAGE)),
            KeyCode::Tab => self.cycle_decision(1),
            KeyCode::BackTab => self.cycle_decision(-1),
            _ => match self.mode {
                InputMode::Insert => self.insert_key(key),
                InputMode::Normal => self.normal_key(key),
            },
        }
    }

    /// INSERT: typing. Esc leaves for NORMAL (and stops a reply to a thread).
    fn insert_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            // A reply keeps its draft for NORMAL-mode edits; an empty one stops replying.
            KeyCode::Esc => {
                if self.other_for.is_some() && self.input.is_empty() {
                    self.stop_replying();
                }
                self.mode = InputMode::Normal;
            }
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.input.insert('\n');
            }
            KeyCode::Char('j') if control => self.input.insert('\n'),
            KeyCode::Enter => self.submit_input(),
            KeyCode::Up => self.scroll(1),
            KeyCode::Down => self.scroll(-1),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.move_left(),
            KeyCode::Right => self.input.move_right(),
            KeyCode::Home => self.input.move_home(),
            KeyCode::End => self.input.move_end(),
            KeyCode::Char('a') if control => self.input.move_home(),
            KeyCode::Char('e') if control => self.input.move_end(),
            KeyCode::Char('w') if control => self.input.delete_word_backward(),
            KeyCode::Char(character) if !control && !alt => self.input.insert(character),
            _ => {}
        }
    }

    /// NORMAL: the choice card (h/l/Tab decisions, j/k option, Enter, y/n, 1-9), scrolling
    /// (j/k without a card, Ctrl-u/Ctrl-d, gg/G), input edits (i a o I A w b 0 $ x dd), ? and q.
    fn normal_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let operator = self.operator.take();
        let card = self.active_card();
        match (operator, key.code) {
            (Some('g'), KeyCode::Char('g')) => {
                self.scroll_from_bottom = self.max_scroll.get();
                return;
            }
            (Some('d'), KeyCode::Char('d')) => {
                self.input.delete_line();
                return;
            }
            _ => {}
        }
        // i / a / o with the ▸ on Other start the reply, as Enter on it does.
        if let Some((thread, options)) = &card
            && matches!(key.code, KeyCode::Char('i' | 'a' | 'o'))
            && !control
            && options[self.cursor()].action == ChoiceAction::Other
        {
            self.pick(thread, ChoiceAction::Other);
            return;
        }
        match key.code {
            KeyCode::Char('u') if control => self.scroll(i32::from(PAGE / 2)),
            KeyCode::Char('d') if control => self.scroll(-i32::from(PAGE / 2)),
            _ if control => {}
            KeyCode::Esc if self.other_for.is_some() => self.stop_replying(),
            KeyCode::Char('h') => self.cycle_decision(-1),
            KeyCode::Char('l') => self.cycle_decision(1),
            KeyCode::Char('j') | KeyCode::Down => match &card {
                Some((thread, options)) => self.move_choice(thread, options, 1),
                None => self.scroll(-1),
            },
            KeyCode::Char('k') | KeyCode::Up => match &card {
                Some((thread, options)) => self.move_choice(thread, options, -1),
                None => self.scroll(1),
            },
            KeyCode::Enter => match card {
                Some((thread, options)) => {
                    let action = options[self.cursor()].action.clone();
                    self.pick(&thread, action);
                }
                None => self.submit_input(),
            },
            KeyCode::Char('y') => {
                if let Some((thread, options)) = card
                    && thread.status != ThreadStatus::Asking
                {
                    self.pick(&thread, options[0].action.clone());
                }
            }
            KeyCode::Char('n') => {
                if let Some((thread, _)) = card {
                    self.pick(&thread, ChoiceAction::Cancel);
                }
            }
            KeyCode::Char(digit @ '1'..='9') => {
                let index = digit as usize - '1' as usize;
                if let Some((thread, options)) = card
                    && let Some(option) = options.get(index)
                {
                    self.pick(&thread, option.action.clone());
                }
            }
            KeyCode::Char('g') => self.operator = Some('g'),
            KeyCode::Char('G') => self.scroll_from_bottom = 0,
            KeyCode::Char('e') => self.toggle_events(),
            KeyCode::Char('t') => {
                self.toggle_trace_latest();
            }
            KeyCode::Char('d') => self.operator = Some('d'),
            KeyCode::Char('i') => self.mode = InputMode::Insert,
            KeyCode::Char('a') => {
                self.input.move_right();
                self.mode = InputMode::Insert;
            }
            KeyCode::Char('I') => {
                self.input.move_line_start();
                self.mode = InputMode::Insert;
            }
            KeyCode::Char('A') => {
                self.input.move_line_end();
                self.mode = InputMode::Insert;
            }
            KeyCode::Char('o') => {
                self.input.move_line_end();
                if !self.input.is_empty() {
                    self.input.insert('\n');
                }
                self.mode = InputMode::Insert;
            }
            KeyCode::Char('w') => self.input.move_word_forward(),
            KeyCode::Char('b') => self.input.move_word_backward(),
            KeyCode::Char('0') => self.input.move_line_start(),
            KeyCode::Char('$') => self.input.move_line_end(),
            KeyCode::Char('x') => self.input.delete(),
            KeyCode::Left => self.input.move_left(),
            KeyCode::Right => self.input.move_right(),
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('q') => self.quit = true,
            _ => {}
        }
    }

    fn submit_input(&mut self) {
        let text = self.input.text.trim().to_owned();
        self.input.clear();
        self.notice = None;
        self.scroll_from_bottom = 0;
        if let Some(command) = text.strip_prefix('/') {
            self.slash_command(command);
            return;
        }
        if text.is_empty() {
            return;
        }
        let replying_to = self
            .other_for
            .take()
            .and_then(|id| self.threads.iter().find(|thread| thread.id == id).cloned())
            .filter(is_pending);
        let Some(original) = replying_to else {
            self.dispatch(text);
            return;
        };
        let id = original.id;
        if text.split_whitespace().count() == 1 {
            self.redirect(id, text);
            return;
        }
        self.pending_commands.push(UiCommand::CloseThread(id));
        // The reply leads, so a spawn named after the line is named after what the operator wants.
        self.dispatch(format!(
            "{text} (re #{id}: \"{}\")",
            sanitize_single_line(&original.text)
        ));
        self.last_ack = Some(format!("#{id} closed · sending your reply…"));
    }

    fn dispatch(&mut self, text: String) {
        self.last_ack = Some("submitting…".to_owned());
        self.pending_commands.push(UiCommand::SubmitLine(text));
    }

    fn redirect(&mut self, id: DispatchId, agent: String) {
        self.last_ack = Some(format!("redirecting #{id} → {agent}…"));
        self.pending_commands
            .push(UiCommand::RedirectThread { id, agent });
    }

    /// `/explain [N]`, `/trace [N|all]`, `/events [on|compact]`, `/merge N`, `/help`.
    fn slash_command(&mut self, command: &str) {
        let mut words = command.split_whitespace();
        let name = words.next().unwrap_or_default();
        let argument = words.next();
        if name == "events" {
            match argument {
                None => self.toggle_events(),
                Some("on") => self.set_show_events(true),
                Some("compact" | "off") => self.set_show_events(false),
                Some(other) => {
                    self.notice = Some(format!("/events: expected on or compact, got {other:?}"));
                }
            }
            return;
        }
        if name == "trace" {
            match argument {
                Some("all") => {
                    self.trace_all = !self.trace_all;
                    if !self.trace_all {
                        self.traced.clear();
                    }
                }
                Some(text) => {
                    let trimmed = text.trim_start_matches('#');
                    match trimmed.parse::<DispatchId>() {
                        Ok(id) => {
                            if self.trace_all {
                                self.trace_all = false;
                                self.traced = self
                                    .threads
                                    .iter()
                                    .map(|thread| thread.id)
                                    .filter(|thread_id| *thread_id != id)
                                    .collect();
                            } else if !self.traced.remove(&id) {
                                self.traced.insert(id);
                            }
                        }
                        Err(_) => {
                            self.notice =
                                Some(format!("/trace: {trimmed:?} is not a thread number or all"));
                        }
                    }
                }
                None => {
                    if !self.toggle_trace_latest() {
                        self.notice = Some("/trace: no thread yet".to_owned());
                    }
                }
            }
            return;
        }
        let thread_id = match argument.map(|word| word.trim_start_matches('#')) {
            Some(text) => match text.parse::<DispatchId>() {
                Ok(id) => Some(id),
                Err(_) => {
                    self.notice = Some(format!("/{name}: {text:?} is not a thread number"));
                    return;
                }
            },
            None => None,
        };
        match name {
            "help" => self.show_help = !self.show_help,
            "explain" => {
                let Some(id) = thread_id.or_else(|| self.threads.last().map(|thread| thread.id))
                else {
                    self.notice = Some("/explain: no thread yet".to_owned());
                    return;
                };
                if !self.explained.remove(&id) {
                    self.explained.insert(id);
                }
            }
            "merge" => {
                let Some(id) = thread_id else {
                    self.notice = Some("/merge needs a thread number: /merge N".to_owned());
                    return;
                };
                let has_change_fork = |thread: &Thread| {
                    thread
                        .fork
                        .as_ref()
                        .is_some_and(|fork| fork.kind == ForkKind::Change)
                };
                match self.threads.iter().find(|thread| thread.id == id) {
                    Some(thread) if has_change_fork(thread) => {
                        self.last_ack = Some(format!("merging #{id}…"));
                        self.pending_commands.push(UiCommand::MergeFork(id));
                    }
                    Some(_) => self.notice = Some(format!("#{id} has no change fork to merge")),
                    None => self.notice = Some(format!("no thread #{id}")),
                }
            }
            other => {
                self.notice = Some(format!(
                    "unknown command /{other} (try /explain N, /trace [N|all], /events, /merge N, /help)"
                ));
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::types::{AgentTurn, Candidate, ForkThread};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
    }

    fn send(app: &mut App, text: &str) -> Vec<UiCommand> {
        type_text(app, text);
        app.handle_key(key(KeyCode::Enter));
        app.drain_commands()
    }

    pub fn sample_thread(id: DispatchId, status: ThreadStatus, target: Option<&str>) -> Thread {
        Thread {
            id,
            text: format!("task {id}"),
            status,
            action: target.map(|agent| Action::Forward {
                target: agent.to_owned(),
            }),
            target: target.map(str::to_owned),
            target_working: None,
            reason: "rule matched".to_owned(),
            answer: None,
            fork: None,
            job: None,
            merge: None,
            inbox_item: None,
            focus_envelope: None,
            cwd: None,
            error: None,
            events: Vec::new(),
            created_at: 100.0,
            updated_at: 150.0,
        }
    }

    pub fn change_fork(id: DispatchId, done: bool) -> Thread {
        let mut thread = sample_thread(id, ThreadStatus::ChangeFork, Some("alpha"));
        thread.fork = Some(ForkThread {
            dispatch_id: id,
            kind: ForkKind::Change,
            fork_agent: format!("alpha-change-{id}"),
            parent_agent: "alpha".to_owned(),
            parent_activity_at: Some(100.0),
            parent_updated: false,
            base_sha: "abcdef1234".to_owned(),
            promoted: false,
            turn: AgentTurn {
                agent: format!("alpha-change-{id}"),
                baseline: 100.0,
                seen_working: true,
                done_at: done.then_some(140.0),
            },
            created_at: 100.0,
        });
        thread
    }

    #[test]
    fn threads_are_kept_oldest_first() {
        let mut app = App::new(500.0);
        app.set_threads(vec![
            sample_thread(3, ThreadStatus::Sent, Some("a")),
            sample_thread(1, ThreadStatus::Sent, Some("a")),
        ]);
        app.upsert_thread(sample_thread(2, ThreadStatus::Queued, None));
        let ids: Vec<DispatchId> = app.threads.iter().map(|thread| thread.id).collect();
        assert_eq!(ids, [1, 2, 3]);
    }

    #[test]
    fn plain_text_dispatches_and_the_input_clears() {
        let mut app = App::new(500.0);
        assert_eq!(
            send(&mut app, "fix retry"),
            [UiCommand::SubmitLine("fix retry".to_owned())]
        );
        assert!(app.input.is_empty());
        app.apply_backend_message(BackendMessage::Submitted { result: Ok(42) });
        assert_eq!(app.last_ack.as_deref(), Some("#42 queued"));
        app.apply_backend_message(BackendMessage::ActionOutcome {
            description: "cancel #42".to_owned(),
            result: Ok("#42    closed    fix retry\n".to_owned()),
        });
        assert_eq!(app.last_ack.as_deref(), Some("cancel #42 ✓"));
        // Empty input with nothing pending does nothing; q and ? inside text are text.
        assert!(send(&mut app, "").is_empty());
        type_text(&mut app, "q?");
        assert_eq!(app.input.text, "q?");
        assert!(!app.quit && !app.show_help);
    }

    #[test]
    fn shift_or_alt_enter_and_ctrl_j_insert_newlines() {
        let mut app = App::new(500.0);
        type_text(&mut app, "one");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        type_text(&mut app, "two");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        type_text(&mut app, "three");
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert_eq!(app.input.text, "one\ntwo\nthree\n");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.drain_commands(),
            [UiCommand::SubmitLine("one\ntwo\nthree".to_owned())]
        );
    }

    fn press(app: &mut App, code: KeyCode) -> Vec<UiCommand> {
        app.handle_key(key(code));
        app.drain_commands()
    }

    fn asking(id: DispatchId) -> Thread {
        let mut thread = sample_thread(id, ThreadStatus::Asking, None);
        thread.action = Some(Action::Ask {
            question: "which agent?".to_owned(),
            candidates: vec![
                Candidate {
                    agent: "auth-refactor".to_owned(),
                    probability: 0.38,
                },
                Candidate {
                    agent: "login-tests".to_owned(),
                    probability: 0.05,
                },
            ],
        });
        thread
    }

    #[test]
    fn the_card_says_what_approving_does() {
        let labels = |thread: &Thread| -> Vec<String> {
            choices(thread)
                .into_iter()
                .map(|choice| choice.label)
                .collect()
        };
        let mut idle = sample_thread(1, ThreadStatus::Confirming, Some("alpha"));
        idle.target_working = Some(false);
        assert_eq!(
            labels(&idle),
            [
                "Yes — send to alpha",
                "No — cancel",
                "Other — type a target agent or a message below"
            ]
        );
        assert_eq!(card_question(&idle), "#1 · Confirm this write?");
        let mut busy = idle.clone();
        busy.target_working = Some(true);
        assert_eq!(labels(&busy)[0], "Yes — fork alpha (currently working)");
        let mut chore = sample_thread(2, ThreadStatus::Confirming, None);
        chore.action = Some(Action::IdeChore);
        assert_eq!(labels(&chore)[0], "Yes — run IDE chore");
        assert_eq!(card_question(&chore), "#2 · Run this as an IDE job?");
        let mut spawn = sample_thread(3, ThreadStatus::AwaitingApproval, None);
        spawn.action = Some(Action::Spawn {
            name: "add-rate-limiting".to_owned(),
            project: Some("backend".to_owned()),
            cwd: Some("/src/backend".into()),
        });
        assert_eq!(labels(&spawn)[0], "Yes — spawn new session (via assistant)");
        assert_eq!(card_question(&spawn), "#3 · Start a new agent?");
        assert_eq!(
            labels(&asking(4)),
            [
                "Send to auth-refactor (38%)",
                "Send to login-tests (5%)",
                "Cancel / ignore",
                "Other — type a target agent below"
            ]
        );
        assert_eq!(
            card_question(&asking(4)),
            "#4 · Which agent should get this?"
        );
    }

    /// Esc from INSERT: NORMAL.
    fn normal(app: &mut App) {
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, InputMode::Normal);
    }

    #[test]
    fn insert_mode_is_pure_typing_even_with_a_card() {
        let mut app = App::new(500.0);
        app.set_threads(vec![sample_thread(
            3,
            ThreadStatus::Confirming,
            Some("gamma"),
        )]);
        assert_eq!(app.mode, InputMode::Insert);
        assert!(
            press(&mut app, KeyCode::Enter).is_empty(),
            "empty Enter does nothing"
        );
        type_text(&mut app, "yn1?q");
        assert_eq!(app.input.text, "yn1?q");
        assert!(!app.show_help && !app.quit);
        app.input.clear();
        for typed in ["Yes", "cancel", "No, delta", "also add tests"] {
            assert_eq!(
                send(&mut app, typed),
                [UiCommand::SubmitLine(typed.to_owned())]
            );
        }
        normal(&mut app);
        assert!(!app.quit, "Esc only changes the mode");
    }

    #[test]
    fn normal_mode_answers_the_card() {
        let mut app = App::new(500.0);
        app.set_threads(vec![
            sample_thread(1, ThreadStatus::Confirming, Some("alpha")),
            sample_thread(2, ThreadStatus::Sent, Some("beta")),
            sample_thread(3, ThreadStatus::Confirming, Some("gamma")),
        ]);
        normal(&mut app);
        assert_eq!(app.pending().unwrap().id, 3, "the latest pending");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [UiCommand::ConfirmThread(3)]
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            [UiCommand::ConfirmThread(3)]
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('n')),
            [UiCommand::CloseThread(3)]
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('2')),
            [UiCommand::CloseThread(3)]
        );
        assert!(press(&mut app, KeyCode::Char('9')).is_empty());
        assert!(app.input.is_empty(), "NORMAL never types");
        // j/k move ▸, clamped; Enter picks it; the chat does not scroll.
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.cursor(), 1);
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.cursor(), 2);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(press(&mut app, KeyCode::Enter), [UiCommand::CloseThread(3)]);
        assert_eq!(app.scroll_from_bottom, 0);
        // A newer pending thread starts at its first option.
        app.upsert_thread(sample_thread(4, ThreadStatus::Confirming, Some("delta")));
        assert_eq!(app.cursor(), 0);
        // Other: INSERT, replying to #4. One word redirects.
        assert!(press(&mut app, KeyCode::Char('3')).is_empty());
        assert_eq!((app.other_for, app.mode), (Some(4), InputMode::Insert));
        assert_eq!(
            send(&mut app, "epsilon"),
            [UiCommand::RedirectThread {
                id: 4,
                agent: "epsilon".to_owned()
            }]
        );
        // Anything longer replaces it: #4 closes, the reply leads, the original follows.
        normal(&mut app);
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(
            send(&mut app, "also add retries please"),
            [
                UiCommand::CloseThread(4),
                UiCommand::SubmitLine("also add retries please (re #4: \"task 4\")".to_owned())
            ]
        );
        assert_eq!(app.other_for, None);
        // Esc with a draft drops to NORMAL and keeps both the draft and the reply.
        normal(&mut app);
        press(&mut app, KeyCode::Char('3'));
        type_text(&mut app, "draft");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(
            (app.other_for, app.mode, app.quit, app.input.text.as_str()),
            (Some(4), InputMode::Normal, false, "draft")
        );
        assert_eq!(
            app.reply_badge().as_deref(),
            Some("[NORMAL · Replying to #4: \"task 4\"]")
        );
        // i resumes the draft; Esc in NORMAL stops replying and returns to the card.
        app.handle_key(key(KeyCode::Char('i')));
        assert_eq!(
            app.reply_badge().as_deref(),
            Some("[INSERT · Replying to #4: \"task 4\"]")
        );
        assert_eq!(app.input.text, "draft");
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(
            (app.other_for, app.mode, app.quit, app.input.is_empty()),
            (None, InputMode::Normal, false, true)
        );
        assert_eq!(app.reply_badge(), None);
        // Esc in INSERT on an empty reply stops replying at once.
        press(&mut app, KeyCode::Char('3'));
        assert_eq!((app.other_for, app.mode), (Some(4), InputMode::Insert));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!((app.other_for, app.mode), (None, InputMode::Normal));
    }

    #[test]
    fn i_a_o_on_other_start_the_reply_and_elsewhere_just_insert() {
        let mut app = App::new(500.0);
        let mut long = sample_thread(4, ThreadStatus::Confirming, Some("delta"));
        long.text = "please rewrite the whole retry module to use exponential backoff with jitter"
            .to_owned();
        app.set_threads(vec![long]);
        normal(&mut app);
        app.handle_key(key(KeyCode::Char('i')));
        assert_eq!(
            (app.mode, app.other_for),
            (InputMode::Insert, None),
            "▸ on Yes: plain INSERT"
        );
        for code in ['i', 'a', 'o'] {
            normal(&mut app);
            app.other_for = None;
            app.handle_key(key(KeyCode::Char('j')));
            app.handle_key(key(KeyCode::Char('j')));
            assert_eq!(app.cursor(), 2, "▸ on Other");
            app.handle_key(key(KeyCode::Char(code)));
            assert_eq!(
                (app.mode, app.other_for),
                (InputMode::Insert, Some(4)),
                "{code} on Other replies"
            );
        }
        assert_eq!(
            app.reply_badge().as_deref(),
            Some("[INSERT · Replying to #4: \"please rewrite the whole retry module to…\"]")
        );
    }

    #[test]
    fn tab_and_h_l_cycle_through_every_pending_decision() {
        let mut app = App::new(500.0);
        app.set_threads(vec![
            sample_thread(1, ThreadStatus::Confirming, Some("alpha")),
            sample_thread(2, ThreadStatus::Sent, Some("beta")),
            asking(3),
            sample_thread(4, ThreadStatus::Confirming, Some("gamma")),
        ]);
        assert_eq!(app.decision_position(), Some((3, 3)), "the newest first");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.input.text, "", "Tab cycles even in INSERT");
        assert_eq!(
            (app.pending().unwrap().id, app.decision_position()),
            (1, Some((1, 3)))
        );
        normal(&mut app);
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.pending().unwrap().id, 3);
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.pending().unwrap().id, 4, "wraps");
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(
            press(&mut app, KeyCode::Char('n')),
            [UiCommand::CloseThread(1)]
        );
        // The picked decision is settled: the card falls back to the newest.
        app.upsert_thread(sample_thread(1, ThreadStatus::Closed, Some("alpha")));
        assert_eq!(app.decision_position(), Some((2, 2)));
        assert_eq!(app.pending().unwrap().id, 4);
    }

    #[test]
    fn an_asking_card_picks_candidates_and_has_no_yes() {
        let mut app = App::new(500.0);
        app.set_threads(vec![asking(4)]);
        normal(&mut app);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [UiCommand::RedirectThread {
                id: 4,
                agent: "auth-refactor".to_owned()
            }]
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('2')),
            [UiCommand::RedirectThread {
                id: 4,
                agent: "login-tests".to_owned()
            }]
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('3')),
            [UiCommand::CloseThread(4)]
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('n')),
            [UiCommand::CloseThread(4)]
        );
        assert!(
            press(&mut app, KeyCode::Char('y')).is_empty(),
            "no yes to a question"
        );
        // Other, then an agent name: redirected there.
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(
            send(&mut app, "login-tests"),
            [UiCommand::RedirectThread {
                id: 4,
                agent: "login-tests".to_owned()
            }]
        );
    }

    #[test]
    fn normal_mode_edits_the_input_vim_style() {
        let mut app = App::new(500.0);
        app.input.set("one two\nthree four");
        normal(&mut app);
        let at = |app: &App| app.input.cursor;
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(at(&app), 8, "start of the cursor's line");
        app.handle_key(key(KeyCode::Char('$')));
        assert_eq!(at(&app), 18);
        app.handle_key(key(KeyCode::Char('b')));
        assert_eq!(at(&app), 14);
        app.handle_key(key(KeyCode::Char('b')));
        assert_eq!(at(&app), 8);
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(at(&app), 14);
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.input.text, "one two\nthree our");
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.input.text, "one two");
        assert_eq!(at(&app), 0);
        // i a I A o: into INSERT at the right place.
        app.handle_key(key(KeyCode::Char('A')));
        assert_eq!((app.mode, at(&app)), (InputMode::Insert, 7));
        normal(&mut app);
        app.handle_key(key(KeyCode::Char('I')));
        assert_eq!(at(&app), 0);
        normal(&mut app);
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(at(&app), 1);
        normal(&mut app);
        app.handle_key(key(KeyCode::Char('o')));
        assert_eq!((app.input.text.as_str(), at(&app)), ("one two\n", 8));
        type_text(&mut app, "x");
        assert_eq!(app.input.text, "one two\nx");
        normal(&mut app);
        app.handle_key(key(KeyCode::Char('i')));
        assert_eq!(app.mode, InputMode::Insert);
        // Enter in NORMAL with no card sends what was typed.
        normal(&mut app);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            [UiCommand::SubmitLine("one two\nx".to_owned())]
        );
    }

    #[test]
    fn normal_mode_scrolls_the_chat_and_quits_on_q() {
        let mut app = App::new(500.0);
        app.max_scroll.set(30);
        normal(&mut app);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.scroll_from_bottom, 1, "no card: k scrolls up");
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.scroll_from_bottom, 0);
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.scroll_from_bottom, 30, "gg: the oldest");
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.scroll_from_bottom, 25);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.scroll_from_bottom, 30);
        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.scroll_from_bottom, 0, "G: the newest");
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.show_help);
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.show_help && !app.quit, "q first closes the help");
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.quit);
    }

    #[test]
    fn slash_commands_explain_merge_and_help() {
        let mut app = App::new(500.0);
        app.set_threads(vec![
            change_fork(5, true),
            sample_thread(6, ThreadStatus::Sent, Some("beta")),
        ]);
        assert!(send(&mut app, "/explain 5").is_empty());
        assert!(app.explained.contains(&5));
        assert_eq!(app.next_explanation_to_fetch(), Some(5));
        assert_eq!(app.next_explanation_to_fetch(), None, "fetched once");
        send(&mut app, "/explain #5");
        assert!(!app.explained.contains(&5), "toggled off");
        send(&mut app, "/explain");
        assert!(app.explained.contains(&6), "the latest thread");

        assert_eq!(send(&mut app, "/merge 5"), [UiCommand::MergeFork(5)]);
        assert!(send(&mut app, "/merge 6").is_empty());
        assert_eq!(
            app.notice.as_deref(),
            Some("#6 has no change fork to merge")
        );
        assert!(send(&mut app, "/merge").is_empty());
        assert!(send(&mut app, "/merge x").is_empty());
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .contains("not a thread number")
        );
        assert!(send(&mut app, "/nope").is_empty());
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .contains("unknown command /nope")
        );

        // /trace [N|all] and NORMAL t toggle thread event traces.
        assert!(send(&mut app, "/trace 5").is_empty());
        assert!(app.is_traced(5) && !app.is_traced(6));
        assert!(send(&mut app, "/trace #5").is_empty());
        assert!(!app.is_traced(5));
        assert!(send(&mut app, "/trace").is_empty());
        assert!(app.is_traced(6), "defaults to latest thread");
        normal(&mut app);
        app.handle_key(key(KeyCode::Char('t')));
        assert!(!app.is_traced(6), "NORMAL t toggles latest off");
        app.handle_key(key(KeyCode::Char('t')));
        assert!(app.is_traced(6), "NORMAL t toggles latest on");
        app.handle_key(key(KeyCode::Char('i')));
        assert!(send(&mut app, "/trace all").is_empty());
        assert!(app.trace_all && app.is_traced(5) && app.is_traced(6));
        assert!(send(&mut app, "/trace 5").is_empty());
        assert!(!app.trace_all && !app.is_traced(5) && app.is_traced(6));
        assert!(send(&mut app, "/trace all").is_empty());
        assert!(app.trace_all);
        normal(&mut app);
        app.handle_key(key(KeyCode::Char('t')));
        assert!(!app.trace_all && !app.is_traced(5) && !app.is_traced(6));
        app.handle_key(key(KeyCode::Char('i')));
        assert!(send(&mut app, "/trace nope").is_empty());
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .contains("not a thread number or all")
        );

        send(&mut app, "/help");
        assert!(app.show_help);
        // While open, keys are swallowed; q closes it without quitting.
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.show_help && !app.quit);
        assert!(app.input.is_empty());
        app.handle_key(key(KeyCode::F(1)));
        assert!(app.show_help);
        app.handle_key(key(KeyCode::F(1)));
        assert!(!app.show_help);
    }

    #[test]
    fn scrolling_stays_within_the_transcript_and_sending_returns_to_the_bottom() {
        let mut app = App::new(500.0);
        app.max_scroll.set(12);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll_from_bottom, 10);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll_from_bottom, 12);
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.scroll_from_bottom, 7);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.scroll_from_bottom, 12);
        app.scroll(-i32::from(WHEEL));
        assert_eq!(app.scroll_from_bottom, 9);
        app.handle_key(key(KeyCode::PageDown));
        assert_eq!(app.scroll_from_bottom, 0);
        app.scroll(5);
        app.handle_key(key(KeyCode::Char('i')));
        send(&mut app, "next");
        assert_eq!(app.scroll_from_bottom, 0);
    }

    #[test]
    fn esc_goes_to_normal_and_ctrl_c_quits_from_either_mode() {
        let mut app = App::new(500.0);
        type_text(&mut app, "draft");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(
            (app.mode, app.input.text.as_str(), app.quit),
            (InputMode::Normal, "draft", false)
        );
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.quit, "Esc in NORMAL does nothing");
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);
        let mut app = App::new(500.0);
        type_text(&mut app, "draft");
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);
    }

    #[test]
    fn outcomes_read_as_one_or_two_short_lines() {
        let mut spawn = sample_thread(2, ThreadStatus::Done, Some("rate-limits"));
        spawn.action = Some(Action::Spawn {
            name: "rate-limits".to_owned(),
            project: Some("backend".to_owned()),
            cwd: Some("/src/backend".into()),
        });
        spawn.answer = Some(
            "Spawned backend-rate-limits on codex/gpt-5, tag backend, group backend, in /src/backend."
                .to_owned(),
        );
        let mut answered = sample_thread(3, ThreadStatus::Answered, Some("beta"));
        answered.answer = Some("Timeout is 30s.\nSet in config.rs.\nAnd more.".to_owned());
        let mut failed = sample_thread(4, ThreadStatus::Failed, Some("gamma"));
        failed.error = Some("gamma ended\nbefore delivery".to_owned());
        let mut approval = sample_thread(5, ThreadStatus::AwaitingApproval, None);
        approval.action = spawn.action.clone();
        let cases = [
            (
                sample_thread(1, ThreadStatus::Queued, None),
                vec!["… routing (#1)"],
            ),
            (
                sample_thread(8, ThreadStatus::Reading, None),
                vec!["… thinking (#8)"],
            ),
            (
                sample_thread(9, ThreadStatus::QaFork, Some("beta")),
                vec!["… asking beta (#9)"],
            ),
            (
                sample_thread(1, ThreadStatus::Sent, Some("alpha")),
                vec!["#1 · Sent to alpha."],
            ),
            (
                spawn,
                vec![
                    "#2 · Spawned backend-rate-limits on codex/gpt-5, tag backend, group backend, in /src/backend.",
                ],
            ),
            (
                answered,
                vec!["#3 · Timeout is 30s.", "Set in config.rs. …"],
            ),
            (failed, vec!["#4 · Failed: gamma ended before delivery"]),
            (
                change_fork(6, false),
                vec!["#6 · Forked alpha → alpha-change-6 (busy)."],
            ),
            (
                change_fork(7, true),
                vec!["#7 · Forked alpha → alpha-change-7 (busy); ready to merge: /merge 7"],
            ),
            (
                approval.clone(),
                vec!["#5 · Waiting for confirmation: start a new session via the assistant"],
            ),
        ];
        for (thread, expected) in cases {
            assert_eq!(outcome(&thread), expected, "{:?}", thread.status);
        }
        assert_eq!(
            choices(&approval)[0].label,
            "Yes — spawn new session (via assistant)"
        );
    }

    #[test]
    fn events_toggle_via_normal_e_and_slash_events_and_session_events_deduplicate() {
        let mut app = App::new(500.0);
        assert!(app.show_events, "events feed is enabled by default");

        // Pressing `e` in NORMAL mode toggles show_events.
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('e')));
        assert!(!app.show_events);
        assert_eq!(app.last_ack.as_deref(), Some("events: compact"));
        app.handle_key(key(KeyCode::Char('e')));
        assert!(app.show_events);
        assert_eq!(app.last_ack.as_deref(), Some("events: on"));

        // `/events` toggles; `/events compact` and `/events on` set explicitly.
        app.handle_key(key(KeyCode::Char('i')));
        assert!(send(&mut app, "/events").is_empty());
        assert!(!app.show_events);
        assert!(send(&mut app, "/events on").is_empty());
        assert!(app.show_events);
        assert!(send(&mut app, "/events compact").is_empty());
        assert!(!app.show_events);
        assert!(send(&mut app, "/events bogus").is_empty());
        assert!(app.notice.as_deref().unwrap().contains("/events:"));

        // Session events arrive sorted chronologically and deduplicated across snapshot + watch.
        let first = SessionLifecycleEvent {
            at: 200.0,
            kind: "stopped".to_owned(),
            agent: "readme-audit-summary".to_owned(),
            detail: String::new(),
        };
        let earlier = SessionLifecycleEvent {
            at: 150.0,
            kind: "exited".to_owned(),
            agent: "understand-tx-ide".to_owned(),
            detail: String::new(),
        };
        app.apply_backend_message(BackendMessage::SessionEventsSnapshot(vec![
            first.clone(),
            earlier.clone(),
        ]));
        app.apply_backend_message(BackendMessage::DispatchWatch(Box::new(
            WatchEvent::Session(first.clone()),
        )));
        assert_eq!(app.session_events, vec![earlier, first]);
    }
}
