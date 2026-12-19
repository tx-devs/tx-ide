//! State machine for the dispatch front-door chat: the transcript of threads (oldest first, each
//! the operator's line and a short outcome), the latest pending confirmation, the always-focused
//! multiline input, the keyboard shortcuts overlay, and key handling. Pure state transitions with
//! no terminal or process I/O so every interaction is testable directly. The inbox is its own
//! resident session (`tx-inbox`), not part of this view.
//!
//! While threads wait for the operator, a numbered choice card ([`choices`]) for one of them —
//! "Decision K/N" — sits over the input; Tab / Shift+Tab (and ←/→ on empty input) move between
//! the decisions, the newest first shown. With the input empty: ↑/↓ move its `▸`, Enter picks the
//! `▸` option, `1`–`9` pick that option, `y` approves (confirm and spawn cards), `n` cancels.
//! `Other` turns the input into a reply to that thread (Esc cancels): one word redirects it to
//! that agent; anything longer closes it and dispatches the reply with the original as context
//! (`Regarding "<line>": <reply>`).
//!
//! What Enter does with typed input — never blocked by a card:
//! - `/explain [N]`: toggles thread N's routing note (the latest thread without N); `/merge N`:
//!   merges its change fork back; `/help`: the shortcuts overlay;
//! - anything else: `tx dispatch -- <text>`.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::types::{Action, DispatchId, ForkKind, LedgerEntry, Thread, ThreadStatus, WatchEvent};

use super::client::{BackendMessage, sanitize_single_line};

/// Transcript lines one PgUp / PgDn moves; Ctrl+U / Ctrl+D move half that, the wheel 3.
pub const PAGE: u16 = 10;
pub const WHEEL: u16 = 3;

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
        Some(Action::Spawn { name, cwd, project }) => {
            let place = cwd
                .as_ref()
                .map(|directory| directory.display().to_string())
                .or_else(|| project.clone());
            match place {
                Some(place) => format!("start agent {name} in {place}"),
                None => format!("start agent {name} (no project known)"),
            }
        }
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
        ThreadStatus::Answered | ThreadStatus::Done => match (&thread.answer, &thread.action) {
            (Some(answer), Some(Action::Spawn { cwd: Some(cwd), .. }))
                if answer.starts_with("started ") =>
            {
                one(format!(
                    "#{id} · Started agent {} in {}.",
                    answer.trim_start_matches("started "),
                    cwd.display()
                ))
            }
            (Some(answer), _) => {
                let mut lines = first_lines(answer, 2);
                match lines.first_mut() {
                    Some(first) => *first = format!("#{id} · {first}"),
                    None => lines.push(format!("#{id} · Done.")),
                }
                lines
            }
            (None, _) => one(format!("#{id} · Done.")),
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
        Some(Action::Spawn { name, cwd, project }) => {
            match cwd
                .as_ref()
                .map(|directory| directory.display().to_string())
                .or_else(|| project.clone())
            {
                Some(place) => format!("Yes — spawn {name} in {place}"),
                None => format!("Yes — spawn {name} (no project known)"),
            }
        }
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
    pub explanations: BTreeMap<DispatchId, Vec<LedgerEntry>>,
    pub requested_explanations: BTreeSet<DispatchId>,
    /// Threads whose routing note is shown in the transcript (`/explain N`).
    pub explained: BTreeSet<DispatchId>,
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
            explanations: BTreeMap::new(),
            requested_explanations: BTreeSet::new(),
            explained: BTreeSet::new(),
            input: TextInput::default(),
            scroll_from_bottom: 0,
            max_scroll: Cell::new(0),
            show_help: false,
            choice_cursor: 0,
            choice_thread: None,
            other_for: None,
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

    /// Thread id needing a one-time `tx dispatch explain <id> --json` fetch, if any: an
    /// explained thread whose ledger entries are not loaded yet.
    pub fn next_explanation_to_fetch(&mut self) -> Option<DispatchId> {
        let id = self.explained.iter().copied().find(|id| {
            !self.explanations.contains_key(id) && !self.requested_explanations.contains(id)
        })?;
        self.requested_explanations.insert(id);
        Some(id)
    }

    /// Where the choice card's `▸` is for the pending thread.
    pub fn cursor(&self) -> usize {
        match self.pending() {
            Some(thread) if self.choice_thread == Some(thread.id) => self.choice_cursor,
            _ => 0,
        }
    }

    /// The pending thread and its card, while the card takes keys: the input is empty.
    fn active_card(&self) -> Option<(Thread, Vec<Choice>)> {
        if !self.input.is_empty() {
            return None;
        }
        let thread = self.pending()?.clone();
        let options = choices(&thread);
        Some((thread, options))
    }

    /// A key for the choice card; whether it took it.
    fn handle_card_key(&mut self, key: KeyEvent) -> bool {
        let Some((thread, options)) = self.active_card() else {
            return false;
        };
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        let last = options.len() - 1;
        let pick = match key.code {
            KeyCode::Left => {
                self.cycle_decision(-1);
                return true;
            }
            KeyCode::Right => {
                self.cycle_decision(1);
                return true;
            }
            KeyCode::Up => {
                self.choice_cursor = self.cursor().saturating_sub(1);
                self.choice_thread = Some(thread.id);
                return true;
            }
            KeyCode::Down => {
                self.choice_cursor = (self.cursor() + 1).min(last);
                self.choice_thread = Some(thread.id);
                return true;
            }
            KeyCode::Enter if plain => self.cursor(),
            KeyCode::Char('y') if plain && thread.status != ThreadStatus::Asking => 0,
            KeyCode::Char('n') if plain => options
                .iter()
                .position(|option| option.action == ChoiceAction::Cancel)
                .expect("every card can cancel"),
            KeyCode::Char(digit @ '1'..='9') if plain => {
                let index = digit as usize - '1' as usize;
                if index > last {
                    return false;
                }
                index
            }
            _ => return false,
        };
        self.pick(&thread, options[pick].action.clone());
        true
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
        match key.code {
            KeyCode::Tab => {
                self.cycle_decision(1);
                return;
            }
            KeyCode::BackTab => {
                self.cycle_decision(-1);
                return;
            }
            KeyCode::Esc if self.other_for.is_some() => {
                self.other_for = None;
                self.input.clear();
                self.last_ack = None;
                return;
            }
            _ => {}
        }
        if self.other_for.is_none() && self.handle_card_key(key) {
            return;
        }
        match key.code {
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.input.insert('\n');
            }
            KeyCode::Char('j') if control => self.input.insert('\n'),
            KeyCode::Enter => self.submit_input(),
            KeyCode::Esc if self.input.is_empty() => self.quit = true,
            KeyCode::Esc => {
                self.input.clear();
                self.notice = None;
            }
            KeyCode::Char('?') if self.input.is_empty() => self.show_help = true,
            KeyCode::PageUp => self.scroll(i32::from(PAGE)),
            KeyCode::PageDown => self.scroll(-i32::from(PAGE)),
            KeyCode::Char('u') if control => self.scroll(i32::from(PAGE / 2)),
            KeyCode::Char('d') if control => self.scroll(-i32::from(PAGE / 2)),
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
        self.dispatch(format!(
            "Regarding \"{}\": {text}",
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

    /// `/explain [N]`, `/merge N`, `/help`.
    fn slash_command(&mut self, command: &str) {
        let mut words = command.split_whitespace();
        let name = words.next().unwrap_or_default();
        let thread_id = match words.next().map(|word| word.trim_start_matches('#')) {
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
                    "unknown command /{other} (try /explain N, /merge N, /help)"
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
        assert_eq!(
            labels(&spawn)[0],
            "Yes — spawn add-rate-limiting in /src/backend"
        );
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

    #[test]
    fn on_empty_input_the_card_takes_arrows_enter_digits_y_and_n() {
        let mut app = App::new(500.0);
        app.set_threads(vec![
            sample_thread(1, ThreadStatus::Confirming, Some("alpha")),
            sample_thread(2, ThreadStatus::Sent, Some("beta")),
            sample_thread(3, ThreadStatus::Confirming, Some("gamma")),
        ]);
        assert_eq!(app.pending().unwrap().id, 3, "the latest pending");
        assert_eq!(app.cursor(), 0);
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
        assert_eq!(app.input.text, "9", "no such option: typed");
        app.input.clear();
        // ↓ moves ▸, clamped; Enter picks it.
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.cursor(), 1);
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.cursor(), 2);
        app.handle_key(key(KeyCode::Up));
        assert_eq!(press(&mut app, KeyCode::Enter), [UiCommand::CloseThread(3)]);
        assert_eq!(
            app.scroll_from_bottom, 0,
            "↑/↓ moved the card, not the transcript"
        );
        // A newer pending thread starts at its first option.
        app.upsert_thread(sample_thread(4, ThreadStatus::Confirming, Some("delta")));
        assert_eq!(app.cursor(), 0);
        // Other: the next line is a target (one word) or a message.
        assert!(press(&mut app, KeyCode::Char('3')).is_empty());
        assert_eq!(app.other_for, Some(4));
        assert_eq!(
            send(&mut app, "epsilon"),
            [UiCommand::RedirectThread {
                id: 4,
                agent: "epsilon".to_owned()
            }]
        );
        // Anything longer replaces the proposition: #4 closes, the reply goes out with context.
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(
            send(&mut app, "also add retries please"),
            [
                UiCommand::CloseThread(4),
                UiCommand::SubmitLine("Regarding \"task 4\": also add retries please".to_owned())
            ]
        );
        assert_eq!(app.other_for, None);
        // Esc stops replying without quitting.
        press(&mut app, KeyCode::Char('3'));
        type_text(&mut app, "draft");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(
            (app.other_for, app.quit, app.input.is_empty()),
            (None, false, true)
        );
    }

    #[test]
    fn typing_never_waits_on_the_card() {
        let mut app = App::new(500.0);
        app.set_threads(vec![sample_thread(
            3,
            ThreadStatus::Confirming,
            Some("gamma"),
        )]);
        // Any other key types; with text in the input the card steps aside.
        assert_eq!(
            send(&mut app, "also add tests"),
            [UiCommand::SubmitLine("also add tests".to_owned())]
        );
        type_text(&mut app, "x");
        assert!(press(&mut app, KeyCode::Up).is_empty());
        assert_eq!(app.scroll_from_bottom, 0);
        assert_eq!(app.cursor(), 0, "with text typed, ↑/↓ scroll instead");
        app.input.clear();
        // Typed words are new lines, even ones that look like answers.
        for typed in ["Yes", "cancel", "No, delta"] {
            assert_eq!(
                send(&mut app, typed),
                [UiCommand::SubmitLine(typed.to_owned())]
            );
        }
        // `?` on empty input is the help, not text.
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.show_help);
        assert!(app.input.is_empty());
    }

    #[test]
    fn tab_and_arrows_cycle_through_every_pending_decision() {
        let mut app = App::new(500.0);
        app.set_threads(vec![
            sample_thread(1, ThreadStatus::Confirming, Some("alpha")),
            sample_thread(2, ThreadStatus::Sent, Some("beta")),
            asking(3),
            sample_thread(4, ThreadStatus::Confirming, Some("gamma")),
        ]);
        assert_eq!(app.decision_position(), Some((3, 3)), "the newest first");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(
            (app.pending().unwrap().id, app.decision_position()),
            (1, Some((1, 3)))
        );
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.pending().unwrap().id, 3);
        app.handle_key(key(KeyCode::Left));
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.pending().unwrap().id, 4, "wraps");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(
            press(&mut app, KeyCode::Char('n')),
            [UiCommand::CloseThread(1)]
        );
        // The picked decision is settled: the card falls back to the newest.
        app.upsert_thread(sample_thread(1, ThreadStatus::Closed, Some("alpha")));
        assert_eq!(app.decision_position(), Some((2, 2)));
        assert_eq!(app.pending().unwrap().id, 4);
        // With text typed, ←/→ move the cursor, not the card.
        type_text(&mut app, "ab");
        app.handle_key(key(KeyCode::Left));
        assert_eq!((app.input.cursor, app.pending().unwrap().id), (1, 4));
    }

    #[test]
    fn an_asking_card_picks_candidates_and_y_types() {
        let mut app = App::new(500.0);
        app.set_threads(vec![asking(4)]);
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
        assert_eq!(app.input.text, "y");
        app.input.clear();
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
    fn esc_clears_then_quits_and_ctrl_c_quits() {
        let mut app = App::new(500.0);
        type_text(&mut app, "draft");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.input.is_empty() && !app.quit);
        app.handle_key(key(KeyCode::Esc));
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
        spawn.answer = Some("started rate-limits".to_owned());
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
                vec!["#2 · Started agent rate-limits in /src/backend."],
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
                vec!["#5 · Waiting for confirmation: start agent rate-limits in /src/backend"],
            ),
        ];
        for (thread, expected) in cases {
            assert_eq!(outcome(&thread), expected, "{:?}", thread.status);
        }
        assert_eq!(
            choices(&approval)[0].label,
            "Yes — spawn rate-limits in /src/backend"
        );
    }
}
