//! The dispatcher's JSON contract: what `tx dispatch ls|show|explain|watch --json` print, and
//! what the files under `<data>/plugins/dispatch/` hold. A front end (the TUI of PR-3, a voice
//! client later) reads only these shapes; it never needs the routing code.
//!
//! - `queue.jsonl`: one [`QueueItem`] per line, appended by `tx dispatch "<line>"`.
//! - `cursor.json`: [`Cursor`], the last queue id the serial decision loop has taken.
//! - `threads.json`: [`Threads`], one [`Thread`] per dispatch id, created `queued` at enqueue.
//! - `decisions.jsonl`: one [`LedgerEntry`] per line: every decision, every correction.
//! - `sticky.json`: [`Sticky`], the agent the last write went to.
//!
//! `tx dispatch watch --json` prints [`WatchEvent`]s, one per line.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// `#42`: the number `tx dispatch` prints, counting from 1.
pub type DispatchId = u64;

/// One line the operator typed, as `tx dispatch` queued it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: DispatchId,
    pub text: String,
    /// `--inbox-item`: the inbox item open when the line was typed; routes to its agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_item: Option<String>,
    /// `--pane`: the pane the line was typed in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    /// The focus envelope of `pane`, captured at enqueue (`<tx-command-prompt …/>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_envelope: Option<String>,
    /// `--cwd`, else the pane's directory: where a spawn with no known project starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// `--mock`: route with the heuristic fallback classifier even when a Jev key is set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mock: bool,
    pub created_at: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// Every queue item with an id up to this one has been decided.
    pub decided: DispatchId,
}

/// `threads.json`: every dispatch by id.
pub type Threads = BTreeMap<DispatchId, Thread>;

/// Where a dispatch stands. The TUI's badges: `queued`, `confirming` (`confirming`,
/// `awaiting-approval`, `asking`), `running` (`executing`, `waiting-for-agent`, `running`),
/// `qa-fork`, `change-fork`, `merge-ready` (`merge-queued`), `done` (the rest).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThreadStatus {
    /// In the queue, not decided yet.
    Queued,
    /// Decided; its action is being carried out. A thread left here by a worker that died is
    /// marked `failed` on the next start: the action may or may not have happened.
    Executing,
    /// Confirm-first: the proposed write (or IDE job) waits for `tx dispatch confirm <id>`.
    Confirming,
    /// A new agent waits for `tx dispatch confirm <id>` (spawns always ask first).
    AwaitingApproval,
    /// The router was not sure: the operator picks with `tx dispatch redirect <id> <agent>`.
    Asking,
    /// A write parked until its agent exists and has finished its turn (per-agent order).
    WaitingForAgent,
    /// Typed into the agent (`tx send`).
    Sent,
    /// A global question: a temporary `dispatch-ask` agent (`thread.job`) is answering it.
    Reading,
    /// A Q&A fork is working on the question (or a follow-up).
    QaFork,
    /// A read answered: the answering agent's or the Q&A fork's real reply, or a Tier 0 line
    /// about a named agent.
    Answered,
    /// A change fork is working (the target was busy, or a Q&A fork was promoted).
    ChangeFork,
    /// `merge-fork` waits for the parent to finish its turn.
    MergeQueued,
    /// The fork's commits are on the parent's branch and the fork is stopped.
    Merged,
    /// The cherry-pick conflicted and was aborted; see `merge.note`.
    MergeConflict,
    /// The merge stopped before touching anything (parent dirty, fork uncommitted, …).
    MergeBlocked,
    /// An IDE-chore job or a confirmed spawn is running.
    Running,
    /// A job finished, a spawn started, a redirect was applied.
    Done,
    /// Closed by the operator (`close-thread`) or reaped after its idle TTL.
    Closed,
    Failed,
}

impl ThreadStatus {
    /// Still going: shown under "live threads".
    pub fn is_active(self) -> bool {
        !matches!(
            self,
            ThreadStatus::Sent
                | ThreadStatus::Answered
                | ThreadStatus::Merged
                | ThreadStatus::Done
                | ThreadStatus::Closed
                | ThreadStatus::Failed
        )
    }
}

/// One dispatch, from the typed line to its outcome.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Thread {
    pub id: DispatchId,
    pub text: String,
    pub status: ThreadStatus,
    /// What the router decided; `None` while queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<Action>,
    /// The agent the dispatch went (or is proposed) to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// A write held for confirmation: whether its target was working when it was held, so
    /// confirming it forks the target instead of typing into it. `None`: not a held write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_working: Option<bool>,
    /// One line on why: the rule that fired, with its probabilities.
    #[serde(default)]
    pub reason: String,
    /// A Tier 0 answer, or a note on the outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<ForkThread>,
    /// The IDE-chore job agent or the agent a confirmed spawn started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<AgentTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<MergeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_envelope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Ordered lifecycle events recorded for this thread; empty on pre-event records.
    #[serde(default)]
    pub events: Vec<ThreadEvent>,
    pub created_at: f64,
    pub updated_at: f64,
}

/// One timestamped step in a dispatch thread's lifecycle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThreadEvent {
    pub at: f64,
    pub kind: ThreadEventKind,
}

/// Compact tagged lifecycle event recorded on [`Thread::events`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ThreadEventKind {
    Queued,
    Routed {
        classifier: String,
        intent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confidence: Option<f64>,
    },
    AwaitingDecision {
        kind: String,
    },
    DecisionResolved {
        choice: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    Started {
        kind: String,
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fallback: Option<String>,
    },
    Spawned {
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default)]
        tags: Vec<String>,
    },
    Answered {
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    MergeQueued {
        fork: String,
        parent: String,
    },
    Merged {
        fork: String,
        parent: String,
    },
    MergeBlocked {
        reason: String,
    },
    Stopped {
        agent: String,
        #[serde(default)]
        worktree_removed: bool,
    },
    Failed {
        reason: String,
    },
}

impl Thread {
    pub fn queued(item: &QueueItem) -> Self {
        Self {
            id: item.id,
            text: item.text.clone(),
            status: ThreadStatus::Queued,
            action: None,
            target: None,
            target_working: None,
            reason: String::new(),
            answer: None,
            fork: None,
            job: None,
            merge: None,
            inbox_item: item.inbox_item.clone(),
            focus_envelope: item.focus_envelope.clone(),
            cwd: item.cwd.clone(),
            error: None,
            events: vec![ThreadEvent {
                at: item.created_at,
                kind: ThreadEventKind::Queued,
            }],
            created_at: item.created_at,
            updated_at: item.created_at,
        }
    }

    pub fn push_event(&mut self, at: f64, kind: ThreadEventKind) {
        self.events.push(ThreadEvent { at, kind });
    }
}

/// What a dispatch does. Writes to an existing agent are one action, `forward`: whether it is
/// typed in (`idle`), parked (`starting`, or behind an earlier parked write) or forked (`working`)
/// is the agent's state at execution time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Action {
    /// A question. `tier1`: also fork `target` to research it.
    Read {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        tier1: bool,
    },
    Forward {
        target: String,
    },
    /// A new agent `name` in `cwd` (the checkout of `project`); always approved first.
    Spawn {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
    },
    /// A fresh headless TX-ASSISTANT job.
    IdeChore,
    /// The operator decides; `candidates` best first, with their probabilities.
    Ask {
        question: String,
        candidates: Vec<Candidate>,
    },
    /// `no, beta`: dispatch `of` again, to `target`.
    Redirect {
        of: DispatchId,
        target: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub agent: String,
    pub probability: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForkKind {
    /// `dispatch-qa`: a research fork; reaped after its idle TTL unless promoted.
    Qa,
    /// `dispatch-change`: edits to merge back with `merge-fork`.
    Change,
}

impl ForkKind {
    pub const fn tag(self) -> &'static str {
        match self {
            ForkKind::Qa => "dispatch-qa",
            ForkKind::Change => "dispatch-change",
        }
    }
}

/// A `tx fork` the dispatch made: Q&A or change.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForkThread {
    pub dispatch_id: DispatchId,
    pub kind: ForkKind,
    pub fork_agent: String,
    pub parent_agent: String,
    /// The parent's `last_activity_at` when forked: staleness is the parent moving past it.
    #[serde(default)]
    pub parent_activity_at: Option<f64>,
    /// The parent has had a turn since the fork (`forked 4m ago · alpha updated since`).
    #[serde(default)]
    pub parent_updated: bool,
    /// The parent worktree's `HEAD` when forked: the fork's commits are `base_sha..fork HEAD`.
    pub base_sha: String,
    /// A Q&A fork re-tagged `dispatch-change`.
    #[serde(default)]
    pub promoted: bool,
    pub turn: AgentTurn,
    pub created_at: f64,
}

/// An agent turn the dispatcher waits on. After a fork or create the state goes `starting` →
/// `idle` (early, before the turn) → `working` → `idle`: the turn is over when the agent is idle
/// after `seen_working`, or (if a fast working phase was missed between polls) its state moved
/// past `baseline` with a non-empty transcript reply or past `baseline + FALLBACK_IDLE_GRACE`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentTurn {
    pub agent: String,
    pub baseline: f64,
    #[serde(default)]
    pub seen_working: bool,
    /// When the turn was seen over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MergeState {
    /// The commits picked (or to pick), oldest first.
    #[serde(default)]
    pub commits: Vec<String>,
    #[serde(default)]
    pub files: Vec<String>,
    /// A conflict note or the reason a merge stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_path: Option<PathBuf>,
    pub at: f64,
}

/// What the router saw about one agent: compact, ~60-100 tokens.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentCard {
    pub name: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// `idle`, `waiting`, `working`, `starting`, or `pending` (a spawn not started yet).
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_dispatches: Vec<String>,
    /// The checkout the agent's worktree branches from; what a spawn in `project` starts in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<PathBuf>,
}

/// Where the last write went, and when.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sticky {
    pub agent: String,
    pub at: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClassifierKind {
    Jev,
    /// The heuristic scorer: no `TYPESAFE_API_KEY`, or `--mock`.
    Fallback,
}

/// The classifier's probabilities for one line (one Jev forward pass).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Classification {
    pub classifier: ClassifierKind,
    /// p(the line is read-only).
    pub is_read: f64,
    /// `existing_agent`, `new_agent`, `ide_chore`, `unclear`.
    pub action: BTreeMap<String, f64>,
    /// Every card's name and `NONE`.
    pub target: BTreeMap<String, f64>,
    /// Known projects and `UNKNOWN`.
    pub spawn_project: BTreeMap<String, f64>,
    /// Expected effort level, 0-4.
    pub spawn_effort: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    /// Deterministic: redirect, inbox item, `@agent`, shortcuts. Its writes are held by
    /// confirm-first like the classifier's.
    Prerouter,
    Classifier,
}

/// The router's output for one line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub action: Action,
    pub stage: Stage,
    /// The rule that fired, with the numbers it compared.
    pub rule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classification: Option<Classification>,
}

/// One line of `decisions.jsonl`. Built once per line and written out: not worth boxing.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum LedgerEntry {
    Decision {
        id: DispatchId,
        at: f64,
        line: String,
        cards: Vec<AgentCard>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sticky: Option<Sticky>,
        decision: Decision,
        /// Confirm-first held this write for `confirm`.
        #[serde(default)]
        shadowed: bool,
    },
    Correction {
        id: DispatchId,
        at: f64,
        correction: Correction,
    },
}

/// What the operator did about a decision: the labels `eval` scores against.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Correction {
    /// The proposed action was right.
    Confirm,
    /// The right agent was `target`.
    Redirect { target: String },
    /// Not wanted at all.
    Close,
}

/// A global tx-core session lifecycle event read from `<data>/log.jsonl` (excluding noisy
/// `state-changed` records and dispatch's own throwaway helpers).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionLifecycleEvent {
    pub at: f64,
    pub kind: String,
    pub agent: String,
    #[serde(default)]
    pub detail: String,
}

/// One line of `tx dispatch watch --json`.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum WatchEvent {
    /// A thread appeared or changed (every thread once at start).
    Thread { thread: Thread },
    /// A line appended to `decisions.jsonl`.
    Ledger { entry: LedgerEntry },
    /// A global tx-core session lifecycle event.
    Session(SessionLifecycleEvent),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_without_events_deserializes_with_empty_events_and_events_round_trip() {
        let legacy = serde_json::json!({
            "id": 7,
            "text": "check status",
            "status": "answered",
            "reason": "read",
            "created_at": 10.0,
            "updated_at": 14.5
        });
        let thread: Thread = serde_json::from_value(legacy).unwrap();
        assert!(thread.events.is_empty());

        let mut thread = Thread::queued(&QueueItem {
            id: 8,
            text: "hi".to_owned(),
            inbox_item: None,
            pane: None,
            focus_envelope: None,
            cwd: None,
            mock: false,
            created_at: 100.0,
        });
        assert_eq!(thread.events.len(), 1);
        assert_eq!(thread.events[0].kind, ThreadEventKind::Queued);
        thread.push_event(
            100.4,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "read".to_owned(),
                target: None,
                confidence: Some(1.0),
            },
        );
        let serialized = serde_json::to_string(&thread).unwrap();
        let restored: Thread = serde_json::from_str(&serialized).unwrap();
        assert_eq!(restored.events, thread.events);

        // Legacy Stopped event without `worktree_removed` defaults to false.
        let legacy_stopped = serde_json::json!({
            "at": 105.0,
            "kind": { "type": "stopped", "agent": "dispatch-ask-8" }
        });
        let event: ThreadEvent = serde_json::from_value(legacy_stopped).unwrap();
        assert_eq!(
            event.kind,
            ThreadEventKind::Stopped {
                agent: "dispatch-ask-8".to_owned(),
                worktree_removed: false,
            }
        );

        // WatchEvent::Session round-trips cleanly.
        let watch = WatchEvent::Session(SessionLifecycleEvent {
            at: 200.0,
            kind: "forked".to_owned(),
            agent: "alpha-fork".to_owned(),
            detail: "alpha".to_owned(),
        });
        let watch_json = serde_json::to_string(&watch).unwrap();
        assert!(watch_json.contains(r#""type":"session""#), "{watch_json}");
        let restored_watch: WatchEvent = serde_json::from_str(&watch_json).unwrap();
        assert_eq!(restored_watch, watch);
    }
}
