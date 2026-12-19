//! The durable queue, the single serial decision loop, and execution.
//!
//! `tx dispatch "<line>"` appends to `queue.jsonl` (creating the thread `queued`) and returns.
//! The worker drains the queue in order from `cursor.json`. For each line it builds the cards,
//! routes (`route`), and then, in one locked write, logs the decision, moves the thread to
//! `executing` and advances the cursor. Then it carries the action out. So a line is decided once
//! and acted on at most once. A worker that dies mid-action leaves the thread `executing`, and
//! the next start marks it `failed` rather than risk a second send.
//!
//! Every `tx` action here returns in well under a second (a fork in about 0.2 s), so execution
//! runs in the loop; the slow part, the agents' turns, runs in their own sessions in parallel.
//! The [`Dispatcher::tick`] follows those turns: Q&A answers, finished change forks, queued
//! merges, finished jobs, parked writes, the Q&A idle TTL.
//!
//! Execution, by action:
//! - `forward` to an `idle` agent: typed in as `[via dispatch #id] <verbatim line>` (D6). To a
//!   `working` one: a `dispatch-change` fork (D1). To a `starting` or pending-spawn one, or behind
//!   an earlier parked write to it: parked until it is idle (per-agent order).
//! - `read`: a Tier 0 answer, then a Tier 1 Q&A fork when the router asked for one.
//! - `spawn`: an approval item; `tx create` on `confirm` (D5).
//! - `ide-chore`: a fresh TX-ASSISTANT job with the focus envelope (D7).
//! - `ask`: an inbox question; `redirect <id> <agent>` answers it.
//! - Confirm-first shadow mode holds a classifier's `forward` or `ide-chore` as `confirming`.

pub mod daemon;

use std::path::PathBuf;

use tx_core::state::LlmEngineState;

use crate::forking::{self, EARLY_IDLE_GRACE, Progress};
use crate::route::classifier::{Classifier, HeuristicFallbackClassifier};
use crate::route::{self, RouteInput, cards};
use crate::store::Store;
use crate::tx::{AgentInfo, InboxPost, Tx};
use crate::types::{
    Action, AgentCard, AgentTurn, Correction, Cursor, Decision, DispatchId, ForkKind, LedgerEntry,
    QueueItem, Stage, Sticky, Thread, ThreadStatus,
};
use crate::{Error, Result};
use crate::{Settings, ask, fork_merge};

/// A finished job agent is stopped this long after its turn, so the inbox has read its reply.
pub const JOB_STOP_GRACE: f64 = 60.0;

pub struct Dispatcher<'a> {
    pub store: &'a Store,
    pub tx: &'a dyn Tx,
    pub settings: &'a Settings,
    /// Jev when a key is set; `None` routes every line with the fallback.
    pub classifier: Option<&'a dyn Classifier>,
}

/// What `tx dispatch "<line>"` was given.
#[derive(Clone, Debug, Default)]
pub struct Line {
    pub text: String,
    pub inbox_item: Option<String>,
    pub pane: Option<String>,
    pub focus_envelope: Option<String>,
    pub cwd: Option<PathBuf>,
    pub mock: bool,
}

/// Appends `line` to the queue; its id.
pub fn enqueue(store: &Store, line: Line, now: f64) -> Result<QueueItem> {
    store.enqueue(QueueItem {
        id: 0,
        text: line.text,
        inbox_item: line.inbox_item,
        pane: line.pane,
        focus_envelope: line.focus_envelope,
        cwd: line.cwd,
        mock: line.mock,
        created_at: now,
    })
}

impl Dispatcher<'_> {
    fn classifier_for(&self, item: &QueueItem) -> &dyn Classifier {
        match self.classifier {
            Some(classifier) if !item.mock => classifier,
            _ => &HeuristicFallbackClassifier,
        }
    }

    fn post(
        &self,
        dispatch_id: DispatchId,
        agent: Option<&str>,
        kind: &'static str,
        summary: String,
    ) {
        self.tx.inbox_post(&InboxPost {
            dispatch_id,
            agent: agent.unwrap_or("dispatch").to_owned(),
            kind,
            summary,
        });
    }

    fn update(&self, id: DispatchId, now: f64, change: impl FnOnce(&mut Thread)) -> Result<Thread> {
        self.store.update_thread(id, now, change)
    }

    fn running(&self, name: &str) -> Result<Option<AgentInfo>> {
        Ok(self
            .tx
            .agent(name)?
            .filter(|agent| agent.state != LlmEngineState::Ended))
    }

    /// Threads a dead worker left `executing` become `failed`: their action may have happened.
    pub fn recover(&self, now: f64) -> Result<()> {
        let stuck: Vec<DispatchId> = self
            .store
            .threads()?
            .values()
            .filter(|thread| thread.status == ThreadStatus::Executing)
            .map(|thread| thread.id)
            .collect();
        for id in stuck {
            self.update(id, now, |thread| {
                thread.status = ThreadStatus::Failed;
                thread.error = Some(
                    "the worker stopped while carrying this out; check the target before retrying"
                        .to_owned(),
                );
            })?;
        }
        Ok(())
    }

    /// Decides and executes every queued line after the cursor, in order; how many.
    pub fn drain(&self, now: &dyn Fn() -> f64) -> Result<usize> {
        let cursor = self.store.cursor()?;
        let items = self.store.queue_after(cursor.decided)?;
        for item in &items {
            self.process(item, now())?;
        }
        Ok(items.len())
    }

    fn process(&self, item: &QueueItem, now: f64) -> Result<()> {
        let thread = self.store.thread(item.id)?;
        if thread.status != ThreadStatus::Queued {
            // Decided before a crash, the cursor not yet moved: never twice.
            let _lock = self.store.lock()?;
            return self.store.set_cursor(Cursor { decided: item.id });
        }
        let threads = self.store.threads()?;
        let agents = self.tx.agents()?;
        let inbox = self.tx.inbox_items();
        let cards = cards::build(&agents, &inbox, &threads, cards::git_info);
        let sticky = self.store.sticky()?;
        let previous = threads
            .values()
            .rev()
            .filter(|thread| thread.id < item.id)
            .find(|thread| {
                thread
                    .action
                    .as_ref()
                    .is_some_and(|action| !matches!(action, Action::Redirect { .. }))
            })
            .map(|thread| thread.id);
        let decision = route::route(
            &RouteInput {
                id: item.id,
                text: &item.text,
                inbox_item: item.inbox_item.as_deref(),
                focus_envelope: item.focus_envelope.as_deref(),
                cwd: item.cwd.as_deref(),
                cards: &cards,
                inbox: &inbox,
                previous,
                sticky: sticky.as_ref(),
                sticky_ttl_secs: self.settings.sticky_ttl_secs,
                now,
            },
            self.classifier_for(item),
        );
        let shadowed = self.settings.confirm_first
            && decision.stage == Stage::Classifier
            && matches!(decision.action, Action::Forward { .. } | Action::IdeChore);
        {
            let _lock = self.store.lock()?;
            self.store.append_ledger(&LedgerEntry::Decision {
                id: item.id,
                at: now,
                line: item.text.clone(),
                cards: cards.clone(),
                sticky: sticky.clone(),
                decision: decision.clone(),
                shadowed,
            })?;
            let mut threads = self.store.threads()?;
            let thread = threads
                .get_mut(&item.id)
                .ok_or_else(|| Error::failed(format!("no dispatch #{}", item.id)))?;
            thread.status = ThreadStatus::Executing;
            thread.action = Some(decision.action.clone());
            thread.reason = decision.rule.clone();
            thread.updated_at = now;
            self.store.write_threads(&threads)?;
            self.store.set_cursor(Cursor { decided: item.id })?;
        }
        if let Err(error) = self.execute(item.id, &decision, shadowed, &cards, now) {
            self.update(item.id, now, |thread| {
                thread.status = ThreadStatus::Failed;
                thread.error = Some(error.to_string());
            })?;
        }
        Ok(())
    }

    fn execute(
        &self,
        id: DispatchId,
        decision: &Decision,
        shadowed: bool,
        cards: &[AgentCard],
        now: f64,
    ) -> Result<()> {
        let thread = self.store.thread(id)?;
        match &decision.action {
            Action::Read { target, tier1 } => {
                self.read(&thread, target.as_deref(), *tier1, cards, now)
            }
            Action::Forward { target } if shadowed => {
                let probability = decision
                    .classification
                    .as_ref()
                    .and_then(|classification| classification.target.get(target).copied())
                    .unwrap_or(0.0);
                self.update(id, now, |thread| {
                    thread.status = ThreadStatus::Confirming;
                    thread.target = Some(target.clone());
                })?;
                self.post(
                    id,
                    Some(target),
                    "dispatch-question",
                    format!(
                        "#{id} → {target} ({:.0}%)? confirm: tx dispatch confirm {id} · redirect: tx dispatch redirect {id} <agent>",
                        probability * 100.0
                    ),
                );
                Ok(())
            }
            Action::Forward { target } => self.forward(id, target, now),
            Action::IdeChore if shadowed => {
                self.update(id, now, |thread| thread.status = ThreadStatus::Confirming)?;
                self.post(
                    id,
                    None,
                    "dispatch-question",
                    format!(
                        "#{id} run as an IDE job: \"{}\"? confirm: tx dispatch confirm {id}",
                        thread.text
                    ),
                );
                Ok(())
            }
            Action::IdeChore => self.job(&thread, now),
            Action::Spawn { name, project, cwd } => {
                self.update(id, now, |thread| {
                    thread.status = ThreadStatus::AwaitingApproval
                })?;
                self.store.set_sticky(&Sticky {
                    agent: name.clone(),
                    at: now,
                })?;
                let place = match (project, cwd) {
                    (Some(project), _) => format!("in {project}"),
                    (None, Some(cwd)) => format!("in {}", cwd.display()),
                    (None, None) => "(project unknown: add --cwd DIR)".to_owned(),
                };
                self.post(
                    id,
                    None,
                    "dispatch-question",
                    format!(
                        "#{id}: start new agent {name} {place}? confirm: tx dispatch confirm {id}"
                    ),
                );
                Ok(())
            }
            Action::Ask { question, .. } => {
                self.update(id, now, |thread| thread.status = ThreadStatus::Asking)?;
                self.post(
                    id,
                    None,
                    "dispatch-question",
                    format!("{question} answer: tx dispatch redirect {id} <agent>"),
                );
                Ok(())
            }
            Action::Redirect { of, target } => {
                self.redirect(*of, target, now)?;
                self.update(id, now, |thread| {
                    thread.status = ThreadStatus::Done;
                    thread.target = Some(target.clone());
                    thread.answer = Some(format!("redirected #{of} → {target}"));
                })?;
                Ok(())
            }
        }
    }

    fn read(
        &self,
        thread: &Thread,
        target: Option<&str>,
        tier1: bool,
        cards: &[AgentCard],
        now: f64,
    ) -> Result<()> {
        let id = thread.id;
        let answer = ask::tier0_answer(&thread.text, target, cards);
        let parent = match (tier1, target) {
            (true, Some(target)) => self.running(target)?,
            _ => None,
        };
        let Some(parent) = parent else {
            self.update(id, now, |thread| {
                thread.status = ThreadStatus::Answered;
                thread.target = target.map(str::to_owned);
                thread.answer = Some(answer.clone());
            })?;
            self.post(id, target, "answer", format!("#{id}: {answer}"));
            return Ok(());
        };
        let fork = ask::start_qa(self.tx, id, &parent, &thread.text, now)?;
        let fork_agent = fork.fork_agent.clone();
        self.update(id, now, |thread| {
            thread.status = ThreadStatus::QaFork;
            thread.target = Some(parent.name.clone());
            thread.answer = Some(answer);
            thread.fork = Some(fork);
        })?;
        self.post(
            id,
            Some(&parent.name),
            "dispatch-ack",
            format!("#{id} → Q&A fork {fork_agent} of {}", parent.name),
        );
        Ok(())
    }

    /// A pending spawn named `name`: a confirmed-or-awaiting spawn with no agent yet.
    fn pending_spawn(&self, name: &str) -> Result<bool> {
        Ok(self.store.threads()?.values().any(|thread| {
            thread.status == ThreadStatus::AwaitingApproval
                && matches!(&thread.action, Some(Action::Spawn { name: spawn, .. }) if spawn == name)
        }))
    }

    /// An earlier write to `target` is still parked.
    fn parked_before(&self, id: DispatchId, target: &str) -> Result<bool> {
        Ok(self.store.threads()?.values().any(|thread| {
            thread.id < id
                && thread.status == ThreadStatus::WaitingForAgent
                && thread.target.as_deref() == Some(target)
        }))
    }

    /// Carries a write to `target` out, by its state.
    fn forward(&self, id: DispatchId, target: &str, now: f64) -> Result<()> {
        let agent = self.running(target)?;
        let park = |reason: &str| -> Result<()> {
            self.update(id, now, |thread| {
                thread.status = ThreadStatus::WaitingForAgent;
                thread.target = Some(target.to_owned());
                thread.answer = Some(reason.to_owned());
            })?;
            Ok(())
        };
        let Some(agent) = agent else {
            if self.pending_spawn(target)? {
                return park("waiting for the new agent to start");
            }
            return Err(Error::failed(format!("{target} is not running")));
        };
        if self.parked_before(id, target)? {
            return park("queued behind an earlier write to this agent");
        }
        match agent.state {
            LlmEngineState::Starting => park("waiting for the agent to start"),
            LlmEngineState::Working => {
                let fork = fork_merge::start_change(
                    self.tx,
                    id,
                    &agent,
                    &self.store.thread(id)?.text,
                    now,
                )?;
                let fork_agent = fork.fork_agent.clone();
                self.update(id, now, |thread| {
                    thread.status = ThreadStatus::ChangeFork;
                    thread.target = Some(target.to_owned());
                    thread.fork = Some(fork);
                })?;
                self.store.set_sticky(&Sticky {
                    agent: target.to_owned(),
                    at: now,
                })?;
                self.post(
                    id,
                    Some(target),
                    "dispatch-ack",
                    format!("#{id} → change fork {fork_agent} ({target} is busy)"),
                );
                Ok(())
            }
            LlmEngineState::Idle => self.send(id, &agent.name, now),
            LlmEngineState::Ended => Err(Error::failed(format!("{target} has ended"))),
        }
    }

    /// Types the thread's line into `target` (D6) and marks it sent.
    fn send(&self, id: DispatchId, target: &str, now: f64) -> Result<()> {
        let text = self.store.thread(id)?.text;
        self.tx
            .send(target, &format!("[via dispatch #{id}] {text}"))?;
        self.update(id, now, |thread| {
            thread.status = ThreadStatus::Sent;
            thread.target = Some(target.to_owned());
            thread.answer = None;
        })?;
        self.store.set_sticky(&Sticky {
            agent: target.to_owned(),
            at: now,
        })?;
        self.post(
            id,
            Some(target),
            "dispatch-ack",
            format!("#{id} → {target}"),
        );
        Ok(())
    }

    /// A fresh headless TX-ASSISTANT job for the thread's line, behind its focus envelope.
    fn job(&self, thread: &Thread, now: f64) -> Result<()> {
        let id = thread.id;
        let envelope = thread
            .focus_envelope
            .as_deref()
            .map(|envelope| format!("{envelope} "))
            .unwrap_or_default();
        let prompt = format!(
            "{envelope}[dispatch job #{id}] One IDE operation from the operator: do it, then reply with one line saying what you did.\n\n{}",
            thread.text
        );
        let agent = self.tx.job(&format!("dispatch-job-{id}"), &prompt)?;
        let name = agent.name.clone();
        self.update(id, now, |thread| {
            thread.status = ThreadStatus::Running;
            thread.job = Some(AgentTurn {
                agent: agent.name,
                baseline: agent.created_at.max(now) + EARLY_IDLE_GRACE,
                seen_working: false,
                done_at: None,
            });
        })?;
        self.post(id, None, "dispatch-ack", format!("#{id} → IDE job {name}"));
        Ok(())
    }

    /// `tx dispatch confirm <id> [--cwd DIR]`: carries out a proposal held for the operator.
    pub fn confirm(&self, id: DispatchId, cwd: Option<PathBuf>, now: f64) -> Result<Thread> {
        let thread = self.store.thread(id)?;
        let action = thread
            .action
            .clone()
            .ok_or_else(|| Error::failed(format!("#{id} is not decided yet")))?;
        match (thread.status, action) {
            (ThreadStatus::Confirming, Action::Forward { target }) => {
                self.correct(id, Correction::Confirm, now)?;
                self.forward(id, &target, now)?;
            }
            (ThreadStatus::Confirming, Action::IdeChore) => {
                self.correct(id, Correction::Confirm, now)?;
                self.job(&thread, now)?;
            }
            (
                ThreadStatus::AwaitingApproval,
                Action::Spawn {
                    name, cwd: planned, ..
                },
            ) => {
                let directory = cwd.or(planned).ok_or_else(|| {
                    Error::failed(format!(
                        "#{id}: no project known; confirm with: tx dispatch confirm {id} --cwd DIR"
                    ))
                })?;
                self.correct(id, Correction::Confirm, now)?;
                let agent = self.tx.spawn(&name, &directory, &thread.text)?;
                self.started(id, &name, &agent, now)?;
            }
            (status, _) => {
                return Err(Error::failed(format!(
                    "#{id} is {}: nothing to confirm",
                    serde_json::to_value(status).expect("a status serializes")
                )));
            }
        }
        self.tx.inbox_resolve(id);
        self.store.thread(id)
    }

    /// A confirmed spawn started as `agent` (maybe `<name>-2`): parked writes follow it.
    fn started(&self, id: DispatchId, planned: &str, agent: &AgentInfo, now: f64) -> Result<()> {
        self.update(id, now, |thread| {
            thread.status = ThreadStatus::Done;
            thread.target = Some(agent.name.clone());
            thread.answer = Some(format!("started {}", agent.name));
            thread.job = Some(AgentTurn {
                agent: agent.name.clone(),
                baseline: agent.created_at + EARLY_IDLE_GRACE,
                seen_working: false,
                done_at: None,
            });
        })?;
        if agent.name != planned {
            let parked: Vec<DispatchId> = self
                .store
                .threads()?
                .values()
                .filter(|thread| {
                    thread.status == ThreadStatus::WaitingForAgent
                        && thread.target.as_deref() == Some(planned)
                })
                .map(|thread| thread.id)
                .collect();
            for parked_id in parked {
                self.update(parked_id, now, |thread| {
                    thread.target = Some(agent.name.clone())
                })?;
            }
        }
        self.store.set_sticky(&Sticky {
            agent: agent.name.clone(),
            at: now,
        })?;
        self.post(
            id,
            Some(&agent.name),
            "dispatch-ack",
            format!("#{id} → started {}", agent.name),
        );
        Ok(())
    }

    fn correct(&self, id: DispatchId, correction: Correction, now: f64) -> Result<()> {
        self.store.append_ledger(&LedgerEntry::Correction {
            id,
            at: now,
            correction,
        })
    }

    /// `tx dispatch redirect <id> <agent>` (or `no, <agent>`): the line goes to `target` instead.
    /// When it was already typed into another agent, that agent is told to ignore it.
    pub fn redirect(&self, id: DispatchId, target: &str, now: f64) -> Result<Thread> {
        let thread = self.store.thread(id)?;
        self.correct(
            id,
            Correction::Redirect {
                target: target.to_owned(),
            },
            now,
        )?;
        if thread.status == ThreadStatus::Sent
            && let Some(previous) = thread.target.as_deref()
            && previous != target
            && self.running(previous)?.is_some()
        {
            self.tx.send(
                previous,
                &format!("[via dispatch #{id}] ignore #{id}: it was meant for {target}"),
            )?;
        }
        self.update(id, now, |thread| {
            thread.action = Some(Action::Forward {
                target: target.to_owned(),
            });
            thread.target = Some(target.to_owned());
            thread.reason = format!("redirected by the operator to {target}");
            thread.status = ThreadStatus::Executing;
        })?;
        if let Err(error) = self.forward(id, target, now) {
            self.update(id, now, |thread| {
                thread.status = ThreadStatus::Failed;
                thread.error = Some(error.to_string());
            })?;
        }
        self.tx.inbox_resolve(id);
        self.store.thread(id)
    }

    /// Follows the agents' turns; see the module docs.
    pub fn tick(&self, now: f64) -> Result<()> {
        let threads = self.store.threads()?;
        let mut delivered: Vec<String> = Vec::new();
        for thread in threads.values() {
            match thread.status {
                ThreadStatus::QaFork | ThreadStatus::ChangeFork => self.follow_fork(thread, now)?,
                ThreadStatus::MergeQueued => {
                    let fork = thread.fork.as_ref().expect("a queued merge has a fork");
                    // Idle: merge. Gone: `merge_fork` settles it as blocked.
                    if self
                        .running(&fork.parent_agent)?
                        .is_none_or(|parent| parent.state == LlmEngineState::Idle)
                    {
                        fork_merge::merge_fork(self.store, self.tx, thread.id, now)?;
                    }
                }
                ThreadStatus::Running => self.follow_job(thread, now)?,
                ThreadStatus::Done => self.stop_finished_job(thread, now)?,
                ThreadStatus::WaitingForAgent => {
                    let target = thread.target.clone().expect("a parked write has a target");
                    if delivered.contains(&target) {
                        continue;
                    }
                    match self.running(&target)? {
                        Some(agent)
                            if agent.state == LlmEngineState::Idle
                                && agent.last_activity_at.is_some_and(|moved| {
                                    moved > agent.created_at + EARLY_IDLE_GRACE
                                }) =>
                        {
                            self.send(thread.id, &target, now)?;
                        }
                        Some(_) => {}
                        None if self.pending_spawn(&target)? => {}
                        None => {
                            self.update(thread.id, now, |thread| {
                                thread.status = ThreadStatus::Failed;
                                thread.error =
                                    Some(format!("{target} ended before this was delivered"));
                            })?;
                            continue;
                        }
                    }
                    // Later parked writes to it wait for the next tick: one per agent per tick.
                    delivered.push(target);
                }
                _ => {}
            }
        }
        ask::reap_idle(self.store, self.tx, self.settings.qa_idle_ttl_mins, now)?;
        Ok(())
    }

    fn follow_fork(&self, thread: &Thread, now: f64) -> Result<()> {
        let mut fork = thread.fork.clone().expect("a fork thread has a fork");
        let parent = self.tx.agent(&fork.parent_agent)?;
        let parent_updated = parent
            .as_ref()
            .is_some_and(|parent| ask::parent_updated(&fork, parent));
        let agent = self.tx.agent(&fork.fork_agent)?;
        let progress = forking::observe(&mut fork.turn, agent.as_ref(), now);
        if progress == Progress::Pending
            && parent_updated == fork.parent_updated
            && fork.turn == thread.fork.as_ref().expect("checked").turn
        {
            return Ok(());
        }
        fork.parent_updated = parent_updated;
        let kind = fork.kind;
        let fork_agent = fork.fork_agent.clone();
        let id = thread.id;
        let ended_error = match kind {
            ForkKind::Qa => {
                format!("Q&A fork {fork_agent} ended before answering; ask again to open a new one")
            }
            ForkKind::Change => format!(
                "change fork {fork_agent} ended before finishing its turn; whatever it committed \
                 can still be merged: tx dispatch merge-fork {id}"
            ),
        };
        self.update(id, now, |thread| {
            thread.fork = Some(fork);
            match (progress, kind) {
                (Progress::Finished, ForkKind::Qa) => thread.status = ThreadStatus::Answered,
                (Progress::Ended, _) => {
                    thread.status = ThreadStatus::Failed;
                    thread.error = Some(ended_error.clone());
                }
                _ => {}
            }
        })?;
        let summary = match (progress, kind) {
            (Progress::Finished, ForkKind::Qa) => format!(
                "#{id}: {fork_agent} answered; follow up: tx dispatch followup {id} -- <text>"
            ),
            (Progress::Finished, ForkKind::Change) => format!(
                "#{id}: change fork {fork_agent} finished its turn; merge: tx dispatch merge-fork {id}"
            ),
            (Progress::Ended, _) => format!("#{id}: {ended_error}"),
            (Progress::Pending, _) => return Ok(()),
        };
        self.post(id, Some(&fork_agent), "answer", summary);
        Ok(())
    }

    fn follow_job(&self, thread: &Thread, now: f64) -> Result<()> {
        let mut turn = thread.job.clone().expect("a running thread has a job");
        let agent = self.tx.agent(&turn.agent)?;
        let progress = forking::observe(&mut turn, agent.as_ref(), now);
        if progress == Progress::Pending && Some(&turn) == thread.job.as_ref() {
            return Ok(());
        }
        let name = turn.agent.clone();
        let id = thread.id;
        self.update(id, now, |thread| {
            thread.job = Some(turn);
            match progress {
                Progress::Finished => {
                    thread.status = ThreadStatus::Done;
                    thread.answer = Some(format!("job {name} finished"));
                }
                Progress::Ended => {
                    thread.status = ThreadStatus::Failed;
                    thread.error = Some(format!("IDE job {name} ended before finishing"));
                }
                Progress::Pending => {}
            }
        })?;
        match progress {
            Progress::Finished => self.post(
                id,
                Some(&name),
                "answer",
                format!("#{id}: IDE job {name} finished"),
            ),
            Progress::Ended => self.post(
                id,
                Some(&name),
                "answer",
                format!("#{id}: IDE job {name} ended before finishing"),
            ),
            Progress::Pending => {}
        }
        Ok(())
    }

    /// Stops a job agent `JOB_STOP_GRACE` after its turn ended.
    fn stop_finished_job(&self, thread: &Thread, now: f64) -> Result<()> {
        let Some(turn) = &thread.job else {
            return Ok(());
        };
        let Some(done_at) = turn.done_at else {
            return Ok(());
        };
        if !matches!(thread.action, Some(Action::IdeChore)) || now - done_at < JOB_STOP_GRACE {
            return Ok(());
        }
        if self.running(&turn.agent)?.is_some() {
            self.tx.stop(&turn.agent)?;
        }
        Ok(())
    }

    /// Something the tick must follow: an agent turn, a queued merge, a parked write, a job
    /// to stop.
    pub fn has_followups(&self, now: f64) -> Result<bool> {
        Ok(self
            .store
            .threads()?
            .values()
            .any(|thread| match thread.status {
                ThreadStatus::QaFork
                | ThreadStatus::MergeQueued
                | ThreadStatus::Running
                | ThreadStatus::WaitingForAgent => true,
                ThreadStatus::ChangeFork => thread
                    .fork
                    .as_ref()
                    .is_some_and(|fork| fork.turn.done_at.is_none()),
                ThreadStatus::Done => {
                    matches!(thread.action, Some(Action::IdeChore))
                        && thread
                            .job
                            .as_ref()
                            .and_then(|job| job.done_at)
                            .is_some_and(|done_at| now - done_at <= 2.0 * JOB_STOP_GRACE)
                }
                _ => false,
            }))
    }
}
