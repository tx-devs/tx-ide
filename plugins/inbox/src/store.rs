//! The items and the file that keeps them: `<data>/plugins/inbox/items.json`, one JSON
//! document, rewritten whole (a temporary file renamed over it) under an exclusive lock on
//! `store.lock`, so a reader never sees half a write and two writers never lose one another's.
//!
//! **One open item per key (D2).** An item's `key` is `agent:<agent>`, except for the dispatch
//! kinds (`dispatch-ack`, `dispatch-question`, `answer`) posted with a `dispatch_id` in their
//! `meta` (a number or a string; `tx inbox post --dispatch-id N` writes it there), whose key is
//! `dispatch:<dispatch_id>`: a dispatch thread's acknowledgement, question and answer update
//! one item of their own, and never the state item of the agent they concern. A post or a state
//! change for a key with an open item updates that item in place: what it said before goes onto
//! its `history`, and it is `new` again. An item is open while its status is `new`, `seen`,
//! `discussing` or `snoozed`; `answered` and `dismissed` close it, and a later post for its key
//! starts a new item.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const ITEMS_FILE: &str = "items.json";
const LOCK_FILE: &str = "store.lock";
/// Closed items kept for `ls --all` and history; the oldest beyond this are dropped.
pub const CLOSED_KEPT: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Waiting,
    Done,
    Decision,
    Blocked,
    Fyi,
    DispatchAck,
    DispatchQuestion,
    Answer,
}

impl Kind {
    pub const ALL: [Kind; 8] = [
        Kind::Waiting,
        Kind::Done,
        Kind::Decision,
        Kind::Blocked,
        Kind::Fyi,
        Kind::DispatchAck,
        Kind::DispatchQuestion,
        Kind::Answer,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Waiting => "waiting",
            Kind::Done => "done",
            Kind::Decision => "decision",
            Kind::Blocked => "blocked",
            Kind::Fyi => "fyi",
            Kind::DispatchAck => "dispatch-ack",
            Kind::DispatchQuestion => "dispatch-question",
            Kind::Answer => "answer",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Kind::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    /// What the inbox shows by default: what asks for a reply, and finished work. The rest
    /// (fyi, answers, dispatch acks) waits behind `f`.
    pub fn needs_you(self) -> bool {
        self.needs_reply() || self == Kind::Done
    }

    /// The kinds that ask the operator for a reply.
    pub fn needs_reply(self) -> bool {
        matches!(
            self,
            Kind::Waiting | Kind::Decision | Kind::Blocked | Kind::DispatchQuestion
        )
    }

    /// The kinds that belong to a dispatch thread when they carry its id.
    pub fn is_dispatch(self) -> bool {
        matches!(
            self,
            Kind::DispatchAck | Kind::DispatchQuestion | Kind::Answer
        )
    }

    /// The kinds that wait on the operator, listed above the rest: 0 first.
    fn rank(self) -> u8 {
        match self {
            Kind::Waiting | Kind::DispatchQuestion | Kind::Blocked | Kind::Decision => 0,
            Kind::Done | Kind::Fyi | Kind::DispatchAck | Kind::Answer => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Urgent,
    #[default]
    Normal,
    Low,
}

impl Priority {
    pub fn as_str(self) -> &'static str {
        match self {
            Priority::Urgent => "urgent",
            Priority::Normal => "normal",
            Priority::Low => "low",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Priority::Urgent, Priority::Normal, Priority::Low]
            .into_iter()
            .find(|priority| priority.as_str() == text)
    }

    fn rank(self) -> u8 {
        match self {
            Priority::Urgent => 0,
            Priority::Normal => 1,
            Priority::Low => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    New,
    Seen,
    Discussing,
    Answered,
    Dismissed,
    Snoozed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::New => "new",
            Status::Seen => "seen",
            Status::Discussing => "discussing",
            Status::Answered => "answered",
            Status::Dismissed => "dismissed",
            Status::Snoozed => "snoozed",
        }
    }

    pub fn is_open(self) -> bool {
        !matches!(self, Status::Answered | Status::Dismissed)
    }
}

/// Where an item came from: the agent's state ([`crate::sink`]) or a post. A state change never
/// replaces a finished turn's post, and an agent working again resolves only state items.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    State,
    Post,
}

/// What an item said before an update, or a status change and why.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub at: f64,
    pub kind: Kind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    pub priority: Priority,
    pub status: Status,
    /// A reply's text, or why the status changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    /// The dedup key: `agent:<agent>` or `dispatch:<dispatch_id>` (module docs).
    pub key: String,
    /// The agent's name, or whoever posted (`dispatch`, `operator`).
    pub agent: String,
    /// The agent's record id, when the item is about a tx agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub kind: Kind,
    /// The crisp headline the list shows; none: derived from the summary ([`derive_title`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The full message.
    pub summary: String,
    /// The operator's original prompt for this turn, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// The first attachment, kept for readers of the single-artifact field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// Every attachment, in the order given (`--artifact`, repeated).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub priority: Priority,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze_until: Option<f64>,
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
    pub created_at: f64,
    pub updated_at: f64,
}

impl Item {
    fn remember(&mut self, at: f64, note: Option<String>) {
        self.history.push(HistoryEntry {
            at,
            kind: self.kind,
            summary: self.summary.clone(),
            prompt: self.prompt.clone(),
            artifact: self.artifact.clone(),
            priority: self.priority,
            status: self.status,
            note,
        });
    }

    /// The headline: the given title, else one derived from the summary.
    pub fn display_title(&self) -> String {
        match self.title.as_deref().map(normalize_title) {
            Some(title) if !title.is_empty() => title,
            _ => derive_title(&self.summary),
        }
    }

    /// Every attachment once: `artifact`, then `artifacts`.
    pub fn attachments(&self) -> Vec<&str> {
        let mut attached: Vec<&str> = Vec::new();
        for id in self.artifact.iter().chain(&self.artifacts) {
            if !attached.contains(&id.as_str()) {
                attached.push(id);
            }
        }
        attached
    }

    /// The item is open and not snoozed: what the operator has in front of them.
    pub fn is_active(&self) -> bool {
        self.status.is_open() && self.status != Status::Snoozed
    }

    /// The summary as shown: whitespace collapsed and terminal control characters dropped
    /// (a post or a transcript may carry escapes).
    pub fn display_summary(&self) -> String {
        crate::last_reply::summarize_line(&self.summary)
    }
}

/// What a post or a state change says about one key.
#[derive(Clone, Debug, PartialEq)]
pub struct Post {
    pub agent: String,
    pub agent_id: Option<String>,
    pub kind: Kind,
    pub title: Option<String>,
    pub summary: String,
    pub prompt: Option<String>,
    /// The attachments; the first is also the item's `artifact`.
    pub artifacts: Vec<String>,
    pub priority: Priority,
    pub meta: Option<Value>,
    pub source: Source,
}

/// The maximum length of an explicit or auto-derived title, in characters.
pub const TITLE_CHARACTERS: usize = 80;

/// Whitespace collapsed and control characters dropped, on one line.
pub fn normalize_title(text: &str) -> String {
    text.split_whitespace()
        .map(|word| {
            word.chars()
                .filter(|character| !character.is_control())
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Breaks `text` cleanly at a word boundary within [`TITLE_CHARACTERS`] characters, never adding
/// an ellipsis.
fn word_bounded_title(text: &str) -> String {
    let collapsed = normalize_title(text);
    if collapsed.chars().count() <= TITLE_CHARACTERS {
        return collapsed;
    }
    let mut kept = String::new();
    let mut used = 0;
    for word in collapsed.split_whitespace() {
        let length = word.chars().count();
        let added = if kept.is_empty() { length } else { length + 1 };
        if used + added > TITLE_CHARACTERS {
            break;
        }
        if !kept.is_empty() {
            kept.push(' ');
        }
        kept.push_str(word);
        used += added;
    }
    if kept.is_empty() {
        collapsed.chars().take(TITLE_CHARACTERS).collect()
    } else {
        kept
    }
}

/// A headline from a summary: its first heading, else its first sentence, markdown markers
/// (`#`, `*`, `>`, `-`) stripped, whitespace collapsed, broken cleanly at a word boundary within
/// [`TITLE_CHARACTERS`] characters (no ellipsis).
pub fn derive_title(summary: &str) -> String {
    let strip = |line: &str| -> String {
        let plain = line.replace("**", "").replace("__", "").replace('`', "");
        plain
            .trim_start_matches(|character: char| {
                matches!(character, '#' | '*' | '>' | '-' | '_') || character.is_whitespace()
            })
            .to_owned()
    };
    fn first_sentence(text: &str) -> &str {
        let end = text
            .char_indices()
            .find(|(index, character)| {
                matches!(character, '.' | '?' | '!')
                    && text[index + character.len_utf8()..]
                        .chars()
                        .next()
                        .is_none_or(char::is_whitespace)
            })
            .map(|(index, character)| index + character.len_utf8());
        &text[..end.unwrap_or(text.len())]
    }
    let lines: Vec<&str> = summary
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if let Some(heading) = lines.iter().find(|line| line.starts_with('#')) {
        let stripped = strip(heading);
        if stripped.chars().count() > TITLE_CHARACTERS {
            return word_bounded_title(first_sentence(&stripped));
        }
        return word_bounded_title(&stripped);
    }
    let first = lines.first().map(|line| strip(line)).unwrap_or_default();
    word_bounded_title(first_sentence(&first))
}

/// `meta.dispatch_id` as text: a number or a string.
pub fn dispatch_id(meta: Option<&Value>) -> Option<String> {
    match meta?.get("dispatch_id")? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

impl Post {
    pub fn key(&self) -> String {
        match dispatch_id(self.meta.as_ref()) {
            Some(dispatch_id) if self.kind.is_dispatch() => format!("dispatch:{dispatch_id}"),
            _ => format!("agent:{}", self.agent),
        }
    }
}

/// Every item, open and closed, in the order they were created.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Inbox {
    pub items: Vec<Item>,
}

/// Why a query names no single item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindError {
    NotFound(String),
    Ambiguous(String),
}

impl std::fmt::Display for FindError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FindError::NotFound(query) => write!(formatter, "no inbox item {query:?}"),
            FindError::Ambiguous(query) => {
                write!(formatter, "{query:?} names more than one inbox item")
            }
        }
    }
}

/// Open items above closed ones; then waiting kinds above the rest, priority, newest first.
fn order(left: &Item, right: &Item) -> std::cmp::Ordering {
    (
        !left.status.is_open(),
        left.status == Status::Snoozed,
        left.kind.rank(),
        left.priority.rank(),
    )
        .cmp(&(
            !right.status.is_open(),
            right.status == Status::Snoozed,
            right.kind.rank(),
            right.priority.rank(),
        ))
        .then(right.updated_at.total_cmp(&left.updated_at))
}

impl Inbox {
    pub fn open_index(&self, key: &str) -> Option<usize> {
        self.items
            .iter()
            .position(|item| item.key == key && item.status.is_open())
    }

    /// Updates the open item of the post's key in place, else adds one: its id.
    pub fn upsert(&mut self, post: Post, now: f64) -> String {
        let key = post.key();
        match self.open_index(&key) {
            Some(index) => {
                let item = &mut self.items[index];
                item.remember(now, None);
                item.agent = post.agent;
                item.agent_id = post.agent_id.or(item.agent_id.take());
                item.kind = post.kind;
                item.title = post.title;
                item.summary = post.summary;
                item.prompt = post.prompt;
                item.artifact = post.artifacts.first().cloned();
                item.artifacts = post.artifacts;
                item.priority = post.priority;
                item.status = Status::New;
                item.snooze_until = None;
                item.source = post.source;
                item.meta = post.meta;
                item.updated_at = now;
                item.id.clone()
            }
            None => {
                let id = uuid::Uuid::new_v4().simple().to_string();
                self.items.push(Item {
                    id: id.clone(),
                    key,
                    agent: post.agent,
                    agent_id: post.agent_id,
                    kind: post.kind,
                    title: post.title,
                    summary: post.summary,
                    prompt: post.prompt,
                    artifact: post.artifacts.first().cloned(),
                    artifacts: post.artifacts,
                    priority: post.priority,
                    status: Status::New,
                    snooze_until: None,
                    source: post.source,
                    meta: post.meta,
                    history: Vec::new(),
                    created_at: now,
                    updated_at: now,
                });
                self.prune();
                id
            }
        }
    }

    /// The item `query` names: its id, a unique id prefix of 4 characters or more, or the agent
    /// whose open item it is.
    pub fn find(&self, query: &str) -> Result<usize, FindError> {
        if let Some(index) = self.items.iter().position(|item| item.id == query) {
            return Ok(index);
        }
        let mut matches: Vec<usize> = if query.len() >= 4 {
            (0..self.items.len())
                .filter(|index| self.items[*index].id.starts_with(query))
                .collect()
        } else {
            Vec::new()
        };
        if matches.is_empty() {
            matches = (0..self.items.len())
                .filter(|index| {
                    let item = &self.items[*index];
                    item.agent == query && item.status.is_open()
                })
                .collect();
        }
        match matches.as_slice() {
            [index] => Ok(*index),
            [] => Err(FindError::NotFound(query.to_owned())),
            _ => Err(FindError::Ambiguous(query.to_owned())),
        }
    }

    /// Moves item `index` to `status`, keeping what it was in its history. The same status
    /// again changes nothing.
    pub fn set_status(&mut self, index: usize, status: Status, now: f64, note: Option<String>) {
        let item = &mut self.items[index];
        if item.status == status && note.is_none() {
            return;
        }
        item.remember(now, note);
        item.status = status;
        if status != Status::Snoozed {
            item.snooze_until = None;
        }
        item.updated_at = now;
    }

    pub fn snooze(&mut self, index: usize, until: f64, now: f64) {
        self.set_status(index, Status::Snoozed, now, None);
        self.items[index].snooze_until = Some(until);
    }

    /// Snoozed items whose time has come are new again: whether any did.
    pub fn wake(&mut self, now: f64) -> bool {
        let due: Vec<usize> = (0..self.items.len())
            .filter(|index| {
                let item = &self.items[*index];
                item.status == Status::Snoozed
                    && item.snooze_until.is_some_and(|until| until <= now)
            })
            .collect();
        for index in &due {
            self.set_status(*index, Status::New, now, Some("snooze ended".to_owned()));
        }
        !due.is_empty()
    }

    /// Closes the open state item of `agent` (its agent works again, or has ended), as
    /// `status`: whether there was one.
    pub fn resolve_state_item(
        &mut self,
        agent: &str,
        status: Status,
        now: f64,
        note: &str,
    ) -> bool {
        let key = format!("agent:{agent}");
        match self.open_index(&key) {
            Some(index) if self.items[index].source == Source::State => {
                self.set_status(index, status, now, Some(note.to_owned()));
                true
            }
            _ => false,
        }
    }

    /// Items in the order the operator reads them; closed ones only with `all`.
    pub fn sorted(&self, all: bool) -> Vec<&Item> {
        let mut items: Vec<&Item> = self
            .items
            .iter()
            .filter(|item| all || item.status.is_open())
            .collect();
        items.sort_by(|left, right| order(left, right));
        items
    }

    /// Drops the oldest closed items beyond [`CLOSED_KEPT`].
    fn prune(&mut self) {
        let closed = self
            .items
            .iter()
            .filter(|item| !item.status.is_open())
            .count();
        let excess = closed.saturating_sub(CLOSED_KEPT);
        if excess == 0 {
            return;
        }
        let mut by_age: Vec<(f64, String)> = self
            .items
            .iter()
            .filter(|item| !item.status.is_open())
            .map(|item| (item.updated_at, item.id.clone()))
            .collect();
        by_age.sort_by(|left, right| left.0.total_cmp(&right.0));
        by_age.truncate(excess);
        let dropped: Vec<String> = by_age.into_iter().map(|(_, id)| id).collect();
        self.items.retain(|item| !dropped.contains(&item.id));
    }
}

/// The inbox's directory, `<data>/plugins/inbox`.
#[derive(Clone, Debug)]
pub struct Store {
    directory: PathBuf,
}

impl Store {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn items_path(&self) -> PathBuf {
        self.directory.join(ITEMS_FILE)
    }

    /// The items as last written; none before the first write.
    pub fn read(&self) -> io::Result<Inbox> {
        match fs::read(self.items_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                io::Error::other(format!("{}: {error}", self.items_path().display()))
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Inbox::default()),
            Err(error) => Err(error),
        }
    }

    fn lock(&self) -> io::Result<File> {
        fs::create_dir_all(&self.directory)?;
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.directory.join(LOCK_FILE))?;
        lock.lock()?;
        Ok(lock)
    }

    /// Runs `change` on the items under the lock and writes them back when it changed them:
    /// what `change` returned.
    pub fn update<T>(&self, change: impl FnOnce(&mut Inbox) -> T) -> io::Result<T> {
        let _lock = self.lock()?;
        let before = self.read()?;
        let mut inbox = before.clone();
        let result = change(&mut inbox);
        if inbox != before {
            let text = serde_json::to_vec_pretty(&inbox).map_err(io::Error::other)?;
            let temporary = self.directory.join(format!("{ITEMS_FILE}.tmp"));
            fs::write(&temporary, text)?;
            fs::rename(&temporary, self.items_path())?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_come_from_the_first_heading_else_the_first_sentence() {
        assert_eq!(
            derive_title("## Retry policy decided\n\nExponential with jitter; tests pass."),
            "Retry policy decided"
        );
        assert_eq!(
            derive_title("Exponential with jitter.  All 42 tests pass. Merged."),
            "Exponential with jitter."
        );
        assert_eq!(
            derive_title("> **Approve the prod migration?** It drops a column."),
            "Approve the prod migration?"
        );
        assert_eq!(
            derive_title("Use v1.2.3 for the client"),
            "Use v1.2.3 for the client"
        );
        let long = derive_title(&"word ".repeat(40));
        assert!(
            long.chars().count() <= TITLE_CHARACTERS && !long.contains('…'),
            "{long}"
        );
        assert!(long.ends_with("word"), "clean word boundary: {long}");
        let sentence_without_period = derive_title(
            "Implemented a comprehensive token-bucket rate limiting system for the public REST API endpoints with per-key burst quotas",
        );
        assert!(
            sentence_without_period.chars().count() <= TITLE_CHARACTERS
                && !sentence_without_period.contains('…'),
            "{sentence_without_period}"
        );
        assert_eq!(
            sentence_without_period,
            "Implemented a comprehensive token-bucket rate limiting system for the public"
        );
        let unbroken = derive_title(&"a".repeat(100));
        assert_eq!(unbroken.chars().count(), TITLE_CHARACTERS);
        assert!(!unbroken.contains('…'));
        assert_eq!(derive_title(""), "");
    }

    fn post(agent: &str, kind: Kind, summary: &str) -> Post {
        Post {
            agent: agent.to_owned(),
            agent_id: None,
            kind,
            summary: summary.to_owned(),
            title: None,
            prompt: None,

            artifacts: Vec::new(),
            priority: Priority::Normal,
            meta: None,
            source: Source::Post,
        }
    }

    #[test]
    fn one_open_item_per_agent_keeps_history() {
        let mut inbox = Inbox::default();
        let mut first_post = post("alpha", Kind::Waiting, "which db?");
        first_post.prompt = Some("Migrate the database.".to_owned());
        let first = inbox.upsert(first_post, 10.0);
        let index = inbox.find(&first).unwrap();
        inbox.set_status(index, Status::Seen, 11.0, None);
        let mut second_post = post("alpha", Kind::Done, "migrated");
        second_post.prompt = Some("Use postgres.".to_owned());
        let second = inbox.upsert(second_post, 12.0);
        assert_eq!(first, second);
        assert_eq!(inbox.items.len(), 1);
        let item = &inbox.items[0];
        assert_eq!((item.kind, item.status), (Kind::Done, Status::New));
        assert_eq!(item.summary, "migrated");
        assert_eq!(item.prompt.as_deref(), Some("Use postgres."));
        assert_eq!(item.created_at, 10.0);
        assert_eq!(item.updated_at, 12.0);
        let said: Vec<(&str, Option<&str>, Status)> = item
            .history
            .iter()
            .map(|entry| {
                (
                    entry.summary.as_str(),
                    entry.prompt.as_deref(),
                    entry.status,
                )
            })
            .collect();
        assert_eq!(
            said,
            [
                ("which db?", Some("Migrate the database."), Status::New),
                ("which db?", Some("Migrate the database."), Status::Seen),
            ]
        );
    }

    #[test]
    fn a_closed_item_is_not_reopened() {
        let mut inbox = Inbox::default();
        let first = inbox.upsert(post("alpha", Kind::Done, "one"), 1.0);
        let index = inbox.find(&first).unwrap();
        inbox.set_status(index, Status::Dismissed, 2.0, None);
        let second = inbox.upsert(post("alpha", Kind::Done, "two"), 3.0);
        assert_ne!(first, second);
        assert_eq!(inbox.sorted(false).len(), 1);
        assert_eq!(inbox.sorted(true).len(), 2);
    }

    #[test]
    fn dispatch_items_have_their_own_key() {
        let mut inbox = Inbox::default();
        let state = inbox.upsert(post("alpha", Kind::Waiting, "which db?"), 1.0);
        let mut ack = post("alpha", Kind::DispatchAck, "#42 → alpha");
        ack.meta = Some(serde_json::json!({"dispatch_id": 42}));
        let ack_id = inbox.upsert(ack.clone(), 2.0);
        assert_ne!(state, ack_id);
        let mut answer = ack.clone();
        answer.kind = Kind::Answer;
        answer.summary = "alpha uses retries".to_owned();
        assert_eq!(inbox.upsert(answer, 3.0), ack_id);
        let mut by_string = post("alpha", Kind::Answer, "same thread, id as text");
        by_string.meta = Some(serde_json::json!({"dispatch_id": "42"}));
        assert_eq!(inbox.upsert(by_string, 3.5), ack_id);
        // a non-dispatch kind ignores the dispatch id: the agent's key
        let mut fyi = ack;
        fyi.kind = Kind::Fyi;
        assert_eq!(inbox.upsert(fyi, 4.0), state);
        assert_eq!(inbox.items.len(), 2);
    }

    #[test]
    fn sorting_waiting_priority_then_newest() {
        let mut inbox = Inbox::default();
        inbox.upsert(post("done-old", Kind::Done, ""), 1.0);
        inbox.upsert(post("done-new", Kind::Done, ""), 5.0);
        let mut urgent = post("done-urgent", Kind::Done, "");
        urgent.priority = Priority::Urgent;
        inbox.upsert(urgent, 2.0);
        let mut low = post("waiting-low", Kind::Waiting, "");
        low.priority = Priority::Low;
        inbox.upsert(low, 6.0);
        inbox.upsert(post("question", Kind::DispatchQuestion, ""), 3.0);
        let snoozed = inbox.upsert(post("snoozed", Kind::Waiting, ""), 7.0);
        let index = inbox.find(&snoozed).unwrap();
        inbox.snooze(index, 100.0, 7.0);
        let order: Vec<&str> = inbox
            .sorted(false)
            .iter()
            .map(|item| item.agent.as_str())
            .collect();
        assert_eq!(
            order,
            [
                "question",
                "waiting-low",
                "done-urgent",
                "done-new",
                "done-old",
                "snoozed"
            ]
        );
    }

    #[test]
    fn snooze_wakes_when_due() {
        let mut inbox = Inbox::default();
        let id = inbox.upsert(post("alpha", Kind::Waiting, "q"), 1.0);
        let index = inbox.find(&id).unwrap();
        inbox.snooze(index, 50.0, 2.0);
        assert!(!inbox.items[0].is_active());
        assert!(!inbox.wake(49.0));
        assert!(inbox.wake(50.0));
        let item = &inbox.items[0];
        assert_eq!((item.status, item.snooze_until), (Status::New, None));
        assert_eq!(
            item.history.last().unwrap().note.as_deref(),
            Some("snooze ended")
        );
    }

    #[test]
    fn working_again_resolves_only_state_items() {
        let mut inbox = Inbox::default();
        let mut state = post("alpha", Kind::Waiting, "q");
        state.source = Source::State;
        inbox.upsert(state, 1.0);
        assert!(inbox.resolve_state_item("alpha", Status::Answered, 2.0, "working"));
        assert!(!inbox.items[0].status.is_open());
        inbox.upsert(post("beta", Kind::Blocked, "no creds"), 3.0);
        assert!(!inbox.resolve_state_item("beta", Status::Answered, 4.0, "working"));
        assert!(inbox.items[1].status.is_open());
    }

    #[test]
    fn find_by_id_prefix_and_agent() {
        let mut inbox = Inbox::default();
        let id = inbox.upsert(post("alpha", Kind::Done, ""), 1.0);
        inbox.upsert(post("beta", Kind::Done, ""), 1.0);
        assert_eq!(inbox.find(&id), Ok(0));
        assert_eq!(inbox.find(&id[..6]), Ok(0));
        assert_eq!(inbox.find("beta"), Ok(1));
        assert_eq!(
            inbox.find("gamma"),
            Err(FindError::NotFound("gamma".to_owned()))
        );
    }

    #[test]
    fn closed_items_are_capped() {
        let mut inbox = Inbox::default();
        for number in 0..(CLOSED_KEPT + 5) {
            let id = inbox.upsert(post(&format!("a{number}"), Kind::Done, ""), number as f64);
            let index = inbox.find(&id).unwrap();
            inbox.set_status(index, Status::Dismissed, number as f64, None);
        }
        inbox.upsert(post("last", Kind::Done, ""), 9999.0);
        assert_eq!(inbox.items.len(), CLOSED_KEPT + 1);
        assert!(inbox.items.iter().all(|item| item.agent != "a0"));
    }

    #[test]
    fn the_store_round_trips_and_skips_unchanged_writes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path().join("inbox"));
        assert_eq!(store.read().unwrap(), Inbox::default());
        let id = store
            .update(|inbox| inbox.upsert(post("alpha", Kind::Done, "ok"), 1.0))
            .unwrap();
        let written = fs::metadata(store.items_path())
            .unwrap()
            .modified()
            .unwrap();
        store.update(|_| ()).unwrap();
        assert_eq!(
            fs::metadata(store.items_path())
                .unwrap()
                .modified()
                .unwrap(),
            written
        );
        let inbox = store.read().unwrap();
        assert_eq!(inbox.items[0].id, id);
        let text = fs::read_to_string(store.items_path()).unwrap();
        assert!(text.contains("\"kind\": \"done\""), "{text}");
        assert!(text.contains("\"priority\": \"normal\""), "{text}");
    }
}
