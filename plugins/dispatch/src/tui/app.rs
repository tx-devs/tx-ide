//! State machine for the dispatch front-door chat: the transcript of threads (oldest first, each
//! the operator's line and a short outcome), the pending Decision Box, a single always-ready
//! multiline input buffer (which switches to `Answering #N` when `Other` is picked), the keyboard
//! shortcuts overlay, and key handling. Pure state transitions with no terminal or process I/O so
//! every interaction is testable directly. The inbox is its own resident session (`tx-inbox`), not
//! part of this view.
//!
//! Input is model-less and always ready for typing or voice dictation:
//! - When a Decision Box is visible, input is empty, and not in `Answering #N` mode: pressing
//!   `1`–`9` (within the card's options) immediately executes that option (`Yes`, `No`, candidate,
//!   or `Other`, which switches the input box to `Answering #N`). `Ctrl+Y`/`Ctrl+N` confirm/cancel.
//! - Typing any non-matching character (or digits mid-sentence / inside `Answering #N`) inserts
//!   normally into the single `input` buffer. Empty `Enter` is always a safe no-op.
//! - `Tab` / `Shift+Tab` cycles between pending decisions (and exits `Answering #N` when switching
//!   to another decision).
//! - In `Answering #N`: `Enter` submits the spoken/typed answer (confirm/cancel phrases, target
//!   agent redirect on `Asking` cards, or `<reply> (re #N: "<original>")`), and `Esc` cancels back
//!   to the normal Message box.
//!
//! Slash commands: `/explain [N]`, `/trace [N|all]`, `/events [on|compact]`, `/merge N`, `/help`,
//! `/quit` (`/q`).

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

const AFFIRMATIVE_PHRASES: &[&str] = &[
    "y",
    "yes",
    "yep",
    "yeah",
    "yup",
    "ok",
    "okay",
    "sure",
    "confirm",
    "approve",
    "approved",
    "go ahead",
    "do it",
    "sounds good",
    "proceed",
];

const NEGATIVE_PHRASES: &[&str] = &[
    "n",
    "no",
    "nope",
    "nah",
    "cancel",
    "abort",
    "skip",
    "never mind",
    "nevermind",
    "close",
    "drop",
    "drop it",
    "stop",
];

/// Normalizes spoken or typed decision replies: trims, lowercases, strips trailing sentence
/// punctuation (`.`, `!`, `?`, `,`), and collapses whitespace.
pub fn normalize_decision_text(text: &str) -> String {
    let lowered = text
        .trim()
        .to_lowercase()
        .trim_end_matches(['.', '!', '?', ','])
        .trim()
        .to_owned();
    lowered.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_affirmative(normalized: &str) -> bool {
    AFFIRMATIVE_PHRASES.contains(&normalized)
}

fn is_negative(normalized: &str) -> bool {
    NEGATIVE_PHRASES.contains(&normalized)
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

    pub fn is_multiline(&self) -> bool {
        self.text.contains('\n')
    }

    pub fn move_up(&mut self) {
        let characters: Vec<char> = self.text.chars().collect();
        let cursor = self.cursor.min(characters.len());
        let mut current_start = cursor;
        while current_start > 0 && characters[current_start - 1] != '\n' {
            current_start -= 1;
        }
        if current_start == 0 {
            return;
        }
        let column = cursor - current_start;
        let previous_end = current_start - 1;
        let mut previous_start = previous_end;
        while previous_start > 0 && characters[previous_start - 1] != '\n' {
            previous_start -= 1;
        }
        let previous_length = previous_end - previous_start;
        self.cursor = previous_start + column.min(previous_length);
    }

    pub fn move_down(&mut self) {
        let characters: Vec<char> = self.text.chars().collect();
        let cursor = self.cursor.min(characters.len());
        let mut current_start = cursor;
        while current_start > 0 && characters[current_start - 1] != '\n' {
            current_start -= 1;
        }
        let column = cursor - current_start;
        let mut current_end = cursor;
        while current_end < characters.len() && characters[current_end] != '\n' {
            current_end += 1;
        }
        if current_end >= characters.len() {
            return;
        }
        let next_start = current_end + 1;
        let mut next_end = next_start;
        while next_end < characters.len() && characters[next_end] != '\n' {
            next_end += 1;
        }
        let next_length = next_end - next_start;
        self.cursor = next_start + column.min(next_length);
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
        options.push(other("Other — type target agent in input box"));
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
        other("Other — answer in input box"),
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
    /// Threads whose event step timeline is expanded (`/trace N`).
    pub traced: BTreeSet<DispatchId>,
    /// Expand the event step timeline on every thread (`/trace all`).
    pub trace_all: bool,
    /// Single always-ready input buffer (chat message, or custom answer while `answering` is set).
    pub input: TextInput,
    /// Transcript lines scrolled up from the bottom; 0 follows the newest.
    pub scroll_from_bottom: u16,
    /// The furthest the transcript can scroll, as of the last frame drawn.
    pub max_scroll: Cell<u16>,
    /// The centered keyboard shortcuts overlay.
    pub show_help: bool,
    /// Pending thread currently being answered via the input box (entered via `Other`).
    pub answering: Option<DispatchId>,
    /// The decision the card shows, cycled with `Tab` / `Shift+Tab`; `None` (or no longer
    /// pending): the newest.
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
            answering: None,
            decision: None,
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
        self.reconcile_answering();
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
        self.reconcile_answering();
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

    /// Moves the card `step` decisions on, wrapping. Clears `answering` if switching away from
    /// the decision currently being answered.
    fn cycle_decision(&mut self, step: isize) {
        let identifiers: Vec<DispatchId> =
            self.decisions().iter().map(|thread| thread.id).collect();
        let Some((position, count)) = self.decision_position() else {
            return;
        };
        let current = identifiers[position - 1];
        let next = (position as isize - 1 + step).rem_euclid(count as isize) as usize;
        let next_id = identifiers[next];
        self.decision = Some(next_id);
        if self.answering.is_some() && next_id != current {
            self.answering = None;
        }
    }

    /// Clears `answering` automatically if that thread is no longer pending.
    fn reconcile_answering(&mut self) {
        if let Some(id) = self.answering
            && !self
                .threads
                .iter()
                .any(|thread| thread.id == id && is_pending(thread))
        {
            self.answering = None;
        }
    }

    /// The pending thread currently being answered via `Answering #N`, if still pending.
    pub fn answering_thread(&self) -> Option<&Thread> {
        let id = self.answering?;
        self.threads
            .iter()
            .find(|thread| thread.id == id && is_pending(thread))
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

    /// Header for the input box while in `Answering #N` mode: `Answering #id: "<40 chars>"`.
    pub fn answering_header(&self) -> Option<String> {
        let thread = self.answering_thread()?;
        let line = sanitize_single_line(&thread.text);
        let mut quoted: String = line.chars().take(REPLY_QUOTE_CHARACTERS).collect();
        if line.chars().count() > REPLY_QUOTE_CHARACTERS {
            quoted.push('…');
        }
        Some(format!("Answering #{}: \"{quoted}\"", thread.id))
    }

    /// After resolving `resolved_id`, exits `Answering #N` and advances to another pending
    /// decision if one exists.
    fn after_resolve(&mut self, resolved_id: DispatchId) {
        self.answering = None;
        let identifiers: Vec<DispatchId> =
            self.decisions().iter().map(|thread| thread.id).collect();
        if let Some(position) = identifiers.iter().position(|&id| id == resolved_id)
            && identifiers.len() > 1
        {
            let next = identifiers[(position + 1) % identifiers.len()];
            self.decision = Some(next);
        }
    }

    fn execute_choice(&mut self, thread: &Thread, action: ChoiceAction) {
        let id = thread.id;
        self.notice = None;
        self.scroll_from_bottom = 0;
        match action {
            ChoiceAction::Confirm => {
                self.confirm(id);
                self.after_resolve(id);
            }
            ChoiceAction::Cancel => {
                self.cancel(id);
                self.after_resolve(id);
            }
            ChoiceAction::Redirect(agent) => {
                self.redirect(id, agent);
                self.after_resolve(id);
            }
            ChoiceAction::Other => {
                self.decision = Some(id);
                self.answering = Some(id);
            }
        }
    }

    fn confirm(&mut self, id: DispatchId) {
        self.last_ack = Some(format!("confirming #{id}…"));
        self.pending_commands.push(UiCommand::ConfirmThread(id));
    }

    fn cancel(&mut self, id: DispatchId) {
        self.last_ack = Some(format!("cancelling #{id}…"));
        self.pending_commands.push(UiCommand::CloseThread(id));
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
        let alt = key.modifiers.contains(KeyModifiers::ALT);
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
        self.reconcile_answering();
        match key.code {
            KeyCode::PageUp => self.scroll(i32::from(PAGE)),
            KeyCode::PageDown => self.scroll(-i32::from(PAGE)),
            KeyCode::Char('u') if control => self.scroll(i32::from(PAGE / 2)),
            KeyCode::Char('d') if control => self.scroll(-i32::from(PAGE / 2)),
            KeyCode::Tab => self.cycle_decision(1),
            KeyCode::BackTab => self.cycle_decision(-1),
            KeyCode::Esc => {
                if self.answering.is_some() {
                    self.answering = None;
                    self.input.clear();
                    self.notice = None;
                }
            }
            KeyCode::Char('y') if control => {
                if self.answering.is_none()
                    && self.input.is_empty()
                    && let Some(thread) = self.pending().cloned()
                    && thread.status != ThreadStatus::Asking
                {
                    self.execute_choice(&thread, ChoiceAction::Confirm);
                }
            }
            KeyCode::Char('n') if control => {
                if self.answering.is_none()
                    && self.input.is_empty()
                    && let Some(thread) = self.pending().cloned()
                {
                    self.execute_choice(&thread, ChoiceAction::Cancel);
                }
            }
            KeyCode::Char(digit @ '1'..='9')
                if !control && !alt && self.answering.is_none() && self.input.is_empty() =>
            {
                if let Some(thread) = self.pending().cloned() {
                    let options = choices(&thread);
                    let index = digit as usize - '1' as usize;
                    if let Some(option) = options.get(index) {
                        self.execute_choice(&thread, option.action.clone());
                        return;
                    }
                }
                self.input.insert(digit);
            }
            KeyCode::Enter
                if !key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                if let Some(thread) = self.answering_thread().cloned() {
                    self.submit_answering_input(&thread);
                } else {
                    self.submit_chat_input();
                }
            }
            KeyCode::Up => {
                if self.input.is_multiline() {
                    self.input.move_up();
                } else {
                    self.scroll(1);
                }
            }
            KeyCode::Down => {
                if self.input.is_multiline() {
                    self.input.move_down();
                } else {
                    self.scroll(-1);
                }
            }
            _ => {
                Self::edit_buffer_key(&mut self.input, key);
            }
        }
    }

    /// Standard always-ready text editing keys applied to `buffer`. Returns `true` if handled.
    fn edit_buffer_key(buffer: &mut TextInput, key: KeyEvent) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                buffer.insert('\n');
                true
            }
            KeyCode::Char('j') if control => {
                buffer.insert('\n');
                true
            }
            KeyCode::Backspace => {
                buffer.backspace();
                true
            }
            KeyCode::Delete => {
                buffer.delete();
                true
            }
            KeyCode::Left => {
                buffer.move_left();
                true
            }
            KeyCode::Right => {
                buffer.move_right();
                true
            }
            KeyCode::Home => {
                buffer.move_home();
                true
            }
            KeyCode::End => {
                buffer.move_end();
                true
            }
            KeyCode::Char('a') if control => {
                buffer.move_home();
                true
            }
            KeyCode::Char('e') if control => {
                buffer.move_end();
                true
            }
            KeyCode::Char('w') if control => {
                buffer.delete_word_backward();
                true
            }
            KeyCode::Char(character) if !control && !alt => {
                buffer.insert(character);
                true
            }
            _ => false,
        }
    }

    fn submit_chat_input(&mut self) {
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
        self.dispatch(text);
    }

    fn submit_answering_input(&mut self, thread: &Thread) {
        let raw = self.input.text.trim().to_owned();
        if raw.is_empty() {
            return;
        }
        self.input.clear();
        self.notice = None;
        self.scroll_from_bottom = 0;
        if let Some(command) = raw.strip_prefix('/') {
            self.slash_command(command);
            return;
        }
        let normalized = normalize_decision_text(&raw);
        let id = thread.id;

        if thread.status != ThreadStatus::Asking && is_affirmative(&normalized) {
            self.confirm(id);
            self.after_resolve(id);
            return;
        }
        if is_negative(&normalized) {
            self.cancel(id);
            self.after_resolve(id);
            return;
        }
        if thread.status == ThreadStatus::Asking {
            if let Some(Action::Ask { candidates, .. }) = &thread.action
                && let Some(candidate) = candidates
                    .iter()
                    .find(|candidate| candidate.agent.eq_ignore_ascii_case(&normalized))
            {
                self.redirect(id, candidate.agent.clone());
                self.after_resolve(id);
                return;
            }
            if normalized.split_whitespace().count() == 1
                && !is_affirmative(&normalized)
                && !is_negative(&normalized)
            {
                self.redirect(id, normalized);
                self.after_resolve(id);
                return;
            }
        }
        self.pending_commands.push(UiCommand::CloseThread(id));
        // The reply leads, so a spawn named after the line is named after what the operator wants.
        self.dispatch(format!(
            "{raw} (re #{id}: \"{}\")",
            sanitize_single_line(&thread.text)
        ));
        self.last_ack = Some(format!("#{id} closed · sending your reply…"));
        self.after_resolve(id);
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

    /// `/explain [N]`, `/trace [N|all]`, `/events [on|compact]`, `/merge N`, `/help`, `/quit`.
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
            "quit" | "q" => self.quit = true,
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
                    "unknown command /{other} (try /explain N, /trace [N|all], /events, /merge N, /help, /quit)"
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
                "Other — answer in input box"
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
                "Other — type target agent in input box"
            ]
        );
        assert_eq!(
            card_question(&asking(4)),
            "#4 · Which agent should get this?"
        );
    }

    #[test]
    fn instant_number_keys_on_empty_input_execute_options_without_enter() {
        // Confirm card: 1 confirms, 2 cancels, 3 switches input box to Answering #N.
        let mut app = App::new(500.0);
        app.set_threads(vec![sample_thread(
            3,
            ThreadStatus::Confirming,
            Some("gamma"),
        )]);
        assert!(
            press(&mut app, KeyCode::Enter).is_empty(),
            "empty Enter must never accidentally confirm a card"
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('1')),
            [UiCommand::ConfirmThread(3)],
            "single keypress 1 confirms immediately"
        );
        assert!(app.input.is_empty());
        assert_eq!(app.answering, None);

        assert_eq!(
            press(&mut app, KeyCode::Char('2')),
            [UiCommand::CloseThread(3)],
            "single keypress 2 cancels immediately"
        );
        assert!(app.input.is_empty());

        assert!(
            press(&mut app, KeyCode::Char('3')).is_empty(),
            "single keypress 3 enters Answering #3 without emitting a command"
        );
        assert_eq!(app.answering, Some(3));
        assert!(app.input.is_empty());

        // Asking card: 1 and 2 redirect immediately, 3 cancels, 4 enters Answering #N.
        let mut app = App::new(500.0);
        app.set_threads(vec![asking(13)]);
        assert_eq!(
            press(&mut app, KeyCode::Char('1')),
            [UiCommand::RedirectThread {
                id: 13,
                agent: "auth-refactor".to_owned()
            }]
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('2')),
            [UiCommand::RedirectThread {
                id: 13,
                agent: "login-tests".to_owned()
            }]
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('3')),
            [UiCommand::CloseThread(13)]
        );
        assert!(press(&mut app, KeyCode::Char('4')).is_empty());
        assert_eq!(app.answering, Some(13));
    }

    #[test]
    fn digits_type_normally_when_mid_sentence_out_of_range_answering_or_no_card() {
        // No pending card: digits insert normally.
        let mut app = App::new(500.0);
        type_text(&mut app, "123");
        assert_eq!(app.input.text, "123");
        assert!(app.drain_commands().is_empty());

        // Pending 3-option card: out-of-range digit '4' inserts as text; mid-sentence digits insert.
        app.input.clear();
        app.set_threads(vec![sample_thread(
            3,
            ThreadStatus::Confirming,
            Some("gamma"),
        )]);
        type_text(&mut app, "4");
        assert_eq!(app.input.text, "4", "out-of-range digit inserts normally");
        assert!(app.drain_commands().is_empty());
        type_text(&mut app, "123");
        assert_eq!(app.input.text, "4123", "digits mid-sentence insert normally");
        assert!(app.drain_commands().is_empty());
        app.input.clear();

        // Typing normal chat messages (even starting with yes/no/y/n) dispatches normally.
        for typed in [
            "yes",
            "Yes",
            "You should add 1 or 2 retries",
            "cancel",
            "No, delta",
            "99 bottles",
        ] {
            assert_eq!(
                send(&mut app, typed),
                [UiCommand::SubmitLine(typed.to_owned())]
            );
            assert_eq!(app.answering, None);
        }

        // Inside Answering #3: digits 1..9 insert normally instead of firing card options.
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(app.answering, Some(3));
        type_text(&mut app, "123 retry attempts");
        assert_eq!(app.input.text, "123 retry attempts");
        assert!(app.drain_commands().is_empty());
        assert_eq!(app.answering, Some(3));

        // Esc in normal mode does not quit or enter any Vim mode.
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.answering, None);
        assert!(app.input.is_empty());
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.quit);
    }

    #[test]
    fn tab_and_shift_tab_cycle_pending_questions_and_clear_answering() {
        let mut app = App::new(500.0);
        // Tab / Shift+Tab with no pending decisions are harmless no-ops.
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert!(app.pending().is_none());

        app.set_threads(vec![
            sample_thread(1, ThreadStatus::Confirming, Some("alpha")),
            sample_thread(2, ThreadStatus::Sent, Some("beta")),
            asking(3),
            sample_thread(4, ThreadStatus::Confirming, Some("gamma")),
        ]);
        assert_eq!(app.pending().unwrap().id, 4, "newest pending first");
        assert_eq!(app.decision_position(), Some((3, 3)));

        // Tab cycles forward (wrapping), Shift+Tab cycles backward.
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.pending().unwrap().id, 1, "Tab wraps to first");
        assert_eq!(app.decision_position(), Some((1, 3)));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.pending().unwrap().id, 3, "Tab moves to second");
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.pending().unwrap().id, 1, "Shift+Tab moves backward");

        // Entering Answering #1 then pressing Tab switches to #3 and clears answering.
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(app.answering, Some(1));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.pending().unwrap().id, 3);
        assert_eq!(
            app.answering, None,
            "switching questions clears Answering mode"
        );

        // Ctrl+Y is a no-op on Asking card (#3); Ctrl+N cancels #3 and advances to #4.
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert!(app.drain_commands().is_empty(), "no Ctrl+Y on Asking card");
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.drain_commands(), [UiCommand::CloseThread(3)]);
        assert_eq!(app.pending().unwrap().id, 4);

        // Ctrl+Y confirms #4 on empty input.
        app.upsert_thread(sample_thread(3, ThreadStatus::Closed, None));
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(app.drain_commands(), [UiCommand::ConfirmThread(4)]);
    }

    #[test]
    fn answering_mode_handles_replies_redirects_voice_phrases_and_esc() {
        // 1. Affirmative phrases on confirm / spawn / ide cards.
        for phrase in [
            "Yes.",
            "go ahead!",
            "yep",
            "yeah",
            "yup",
            "ok.",
            "okay!",
            "sure",
            "confirm",
            "approve",
            "approved",
            "do it!",
            "sounds good.",
            "proceed",
            "y",
        ] {
            let mut app = App::new(500.0);
            app.set_threads(vec![sample_thread(
                10,
                ThreadStatus::Confirming,
                Some("alpha"),
            )]);
            app.handle_key(key(KeyCode::Char('3')));
            assert_eq!(app.answering, Some(10));
            // Empty Enter inside Answering #10 is a safe no-op.
            assert!(press(&mut app, KeyCode::Enter).is_empty());
            assert_eq!(app.answering, Some(10));
            assert_eq!(
                send(&mut app, phrase),
                [UiCommand::ConfirmThread(10)],
                "phrase={phrase:?}"
            );
            assert!(app.input.is_empty());
            assert_eq!(app.answering, None);
        }

        // 2. Negative phrases on any card (confirm and asking).
        for phrase in [
            "No.",
            "never mind",
            "nevermind!",
            "nope",
            "nah",
            "cancel.",
            "abort",
            "skip",
            "close",
            "drop",
            "drop it!",
            "stop.",
            "n",
        ] {
            let mut app = App::new(500.0);
            app.set_threads(vec![asking(11)]);
            app.handle_key(key(KeyCode::Char('4')));
            assert_eq!(app.answering, Some(11));
            assert_eq!(
                send(&mut app, phrase),
                [UiCommand::CloseThread(11)],
                "phrase={phrase:?}"
            );
            assert_eq!(app.answering, None);
        }

        // 3. Candidate match and single-word agent redirect on Asking cards.
        let mut app = App::new(500.0);
        app.set_threads(vec![asking(13)]);
        app.handle_key(key(KeyCode::Char('4')));
        assert_eq!(
            send(&mut app, "Auth-Refactor."),
            [UiCommand::RedirectThread {
                id: 13,
                agent: "auth-refactor".to_owned()
            }]
        );
        assert_eq!(app.answering, None);

        app.handle_key(key(KeyCode::Char('4')));
        assert_eq!(
            send(&mut app, "readme-audit!"),
            [UiCommand::RedirectThread {
                id: 13,
                agent: "readme-audit".to_owned()
            }]
        );
        // "yes" on Asking card is NOT redirected to an agent named "yes".
        app.handle_key(key(KeyCode::Char('4')));
        assert_eq!(
            send(&mut app, "Yes."),
            [
                UiCommand::CloseThread(13),
                UiCommand::SubmitLine("Yes. (re #13: \"task 13\")".to_owned())
            ]
        );

        // 4. Full natural counter-proposal sentences close #id and dispatch contextual reply.
        let mut app = App::new(500.0);
        let mut thread = sample_thread(14, ThreadStatus::AwaitingApproval, None);
        thread.text = "start a worker for readme".to_owned();
        app.set_threads(vec![thread]);
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(
            send(&mut app, "Actually use Opus instead"),
            [
                UiCommand::CloseThread(14),
                UiCommand::SubmitLine(
                    "Actually use Opus instead (re #14: \"start a worker for readme\")".to_owned()
                )
            ]
        );
        assert_eq!(app.answering, None);

        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(
            send(&mut app, "No, send it to readme-audit"),
            [
                UiCommand::CloseThread(14),
                UiCommand::SubmitLine(
                    "No, send it to readme-audit (re #14: \"start a worker for readme\")"
                        .to_owned()
                )
            ]
        );

        // 5. Esc cancels Answering #14 and clears the reply draft.
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(app.answering, Some(14));
        type_text(&mut app, "half typed reply");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.answering, None);
        assert!(app.input.is_empty());
        assert!(app.drain_commands().is_empty());
    }

    #[test]
    fn answering_clears_automatically_when_backend_resolves_thread() {
        let mut app = App::new(500.0);
        app.set_threads(vec![sample_thread(
            7,
            ThreadStatus::Confirming,
            Some("alpha"),
        )]);
        app.handle_key(key(KeyCode::Char('3')));
        type_text(&mut app, "partial reply");
        assert_eq!(app.answering, Some(7));

        app.apply_backend_message(BackendMessage::DispatchWatch(Box::new(
            WatchEvent::Thread {
                thread: sample_thread(7, ThreadStatus::Sent, Some("alpha")),
            },
        )));
        assert_eq!(app.answering, None);
    }

    #[test]
    fn standard_editing_and_multiline_arrows_work_without_vim_modes() {
        let mut app = App::new(500.0);
        app.max_scroll.set(20);
        // Single-line input: Up/Down scroll the transcript.
        type_text(&mut app, "hello world");
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.scroll_from_bottom, 1);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.scroll_from_bottom, 0);

        // Ctrl+W deletes word backward, Ctrl+A/E move to start/end, Delete removes forward.
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.input.text, "hello ");
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.input.cursor, 0);
        app.handle_key(key(KeyCode::Delete));
        assert_eq!(app.input.text, "ello ");
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert_eq!(app.input.cursor, 5);

        // Multiline input: Up/Down move between lines rather than scrolling.
        app.input.set("first line\nsecond");
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.input.cursor, 6);
        assert_eq!(app.scroll_from_bottom, 0);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.input.cursor, 17);
    }

    #[test]
    fn slash_commands_explain_trace_events_merge_help_and_quit() {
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

        // /trace [N|all] toggles thread event traces.
        assert!(send(&mut app, "/trace 5").is_empty());
        assert!(app.is_traced(5) && !app.is_traced(6));
        assert!(send(&mut app, "/trace #5").is_empty());
        assert!(!app.is_traced(5));
        assert!(send(&mut app, "/trace").is_empty());
        assert!(app.is_traced(6), "defaults to latest thread");
        assert!(send(&mut app, "/trace all").is_empty());
        assert!(app.trace_all && app.is_traced(5) && app.is_traced(6));
        assert!(send(&mut app, "/trace 5").is_empty());
        assert!(!app.trace_all && !app.is_traced(5) && app.is_traced(6));
        assert!(send(&mut app, "/trace all").is_empty());
        assert!(app.trace_all);
        assert!(send(&mut app, "/trace all").is_empty());
        assert!(!app.trace_all && !app.is_traced(5) && !app.is_traced(6));
        assert!(send(&mut app, "/trace nope").is_empty());
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .contains("not a thread number or all")
        );

        // /help and F1 toggle the shortcuts overlay; Esc closes it without quitting.
        send(&mut app, "/help");
        assert!(app.show_help);
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.show_help && !app.quit);
        assert!(app.input.is_empty());
        app.handle_key(key(KeyCode::F(1)));
        assert!(app.show_help);
        app.handle_key(key(KeyCode::F(1)));
        assert!(!app.show_help);

        // Slash commands also work while in Answering #N mode.
        app.upsert_thread(sample_thread(7, ThreadStatus::Confirming, Some("alpha")));
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(app.answering, Some(7));
        assert!(send(&mut app, "/events compact").is_empty());
        assert!(!app.show_events);
        assert_eq!(app.answering, Some(7));

        // /quit and /q quit/detach.
        assert!(send(&mut app, "/quit").is_empty());
        assert!(app.quit);
        app.quit = false;
        assert!(send(&mut app, "/q").is_empty());
        assert!(app.quit);
    }

    #[test]
    fn scrolling_stays_within_the_transcript_and_sending_returns_to_the_bottom() {
        let mut app = App::new(500.0);
        app.max_scroll.set(12);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll_from_bottom, 10);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll_from_bottom, 12);
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.scroll_from_bottom, 7);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.scroll_from_bottom, 12);
        app.scroll(-i32::from(WHEEL));
        assert_eq!(app.scroll_from_bottom, 9);
        app.handle_key(key(KeyCode::PageDown));
        assert_eq!(app.scroll_from_bottom, 0);
        app.scroll(5);
        send(&mut app, "next");
        assert_eq!(app.scroll_from_bottom, 0);
    }

    #[test]
    fn ctrl_c_quits_from_normal_and_answering_states() {
        let mut app = App::new(500.0);
        type_text(&mut app, "draft");
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);

        let mut app = App::new(500.0);
        app.set_threads(vec![sample_thread(
            1,
            ThreadStatus::Confirming,
            Some("alpha"),
        )]);
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(app.answering, Some(1));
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
    fn events_toggle_via_slash_events_and_session_events_deduplicate() {
        let mut app = App::new(500.0);
        assert!(app.show_events, "events feed is enabled by default");

        // `/events` toggles; `/events compact` and `/events on` set explicitly.
        assert!(send(&mut app, "/events").is_empty());
        assert!(!app.show_events);
        assert_eq!(app.last_ack.as_deref(), Some("events: compact"));
        assert!(send(&mut app, "/events on").is_empty());
        assert!(app.show_events);
        assert_eq!(app.last_ack.as_deref(), Some("events: on"));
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
