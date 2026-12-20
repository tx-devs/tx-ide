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
//! The [`Dispatcher::tick`] follows those turns: answering agents, Q&A answers, finished change
//! forks, queued merges, finished jobs, parked writes, the Q&A idle TTL. A turn's answer is the
//! agent's real last reply, read from its transcript ([`Tx::last_reply`]); the transcript is
//! flushed just after the state moves, so a finished turn waits up to [`REPLY_WAIT`] for it.
//!
//! Execution, by action:
//! - `forward` to an `idle` agent: typed in as `[via dispatch #id] <verbatim line>` (D6). To a
//!   `working` one: a `dispatch-change` fork (D1). To a `starting` or pending-spawn one, or behind
//!   an earlier parked write to it: parked until it is idle (per-agent order).
//! - `read`: with no target, a temporary `dispatch-ask` agent answers (`reading`) and is stopped
//!   once its reply is read; about a named agent, a Tier 1 Q&A fork when the router asked for one,
//!   else a Tier 0 line from its card.
//! - `spawn`: an approval item; on `confirm` (D5), a TX-ASSISTANT job `dispatch-spawn-<id>`
//!   starts the session (clean name, asked engine, cwd, tag, group) and reports it; the session
//!   it names takes the writes parked for the proposal.
//! - `ide-chore`: a fresh TX-ASSISTANT job with the focus envelope (D7).
//! - `ask`: an inbox question; `redirect <id> <agent>` answers it.
//! - Confirm-first holds every `forward` and `ide-chore` as `confirming` — an explicit `@agent`
//!   write and a busy agent's fork too — recording whether the target is working, so the operator
//!   knows whether confirming types it in or forks.
//! - Spawns always wait for approval (D5), confirm-first or not.

pub mod daemon;

use std::path::PathBuf;

use tx_core::state::LlmEngineState;

use crate::forking::{self, EARLY_IDLE_GRACE, Progress};
use crate::route::classifier::{Classifier, HeuristicFallbackClassifier};
use crate::route::{self, RouteInput, cards};
use crate::store::{Store, THREADS_FILE};
use crate::tx::{AgentInfo, InboxItem, InboxPost, Tx};
use crate::types::{
    Action, AgentCard, AgentTurn, Correction, Cursor, Decision, DispatchId, ForkKind, LedgerEntry,
    QueueItem, Stage, Sticky, Thread, ThreadStatus,
};
use crate::{Error, Result};
use crate::{Settings, ask, fork_merge};
use tx_inbox::last_reply::summarize_line;

/// A finished job agent is stopped this long after its turn, so the inbox has read its reply.
pub const JOB_STOP_GRACE: f64 = 60.0;
/// How long a finished turn waits for its reply to reach the transcript before a fallback.
pub const REPLY_WAIT: f64 = 5.0;

/// How a followed agent turn came out.
enum TurnOutcome {
    /// Its real reply, or the fallback line when none reached the transcript in time.
    Replied(String),
    /// The agent ended (or vanished) before its turn was over.
    Ended,
}

/// A spawn job's answer from tx's own record of what it started:
/// `Spawned <name> [tags: …] (<engine>/<model>, <cwd>)`, then the job's reply in brief.
pub fn spawn_report(spawned: Option<&AgentInfo>, reply: &str) -> String {
    let Some(agent) = spawned else {
        return format!(
            "No new session could be verified. The assistant said: {}",
            summarize_line(reply)
        );
    };
    let tags = if agent.tags.is_empty() {
        "none".to_owned()
    } else {
        agent.tags.join(", ")
    };
    format!(
        "Spawned {} [tags: {tags}] ({}/{}, {})\n{}",
        agent.name,
        agent.engine,
        agent.model.as_deref().unwrap_or("default model"),
        agent.working_directory.display(),
        summarize_line(reply)
    )
}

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
        if let Err(error) = self.execute(item.id, &decision, shadowed, &cards, &inbox, now) {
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
        inbox: &[InboxItem],
        now: f64,
    ) -> Result<()> {
        let thread = self.store.thread(id)?;
        match &decision.action {
            Action::Read { target, tier1 } => {
                self.read(&thread, target.as_deref(), *tier1, cards, inbox, now)
            }
            Action::Forward { target } if shadowed => {
                let probability = decision
                    .classification
                    .as_ref()
                    .and_then(|classification| classification.target.get(target).copied())
                    .unwrap_or(0.0);
                let working = self
                    .running(target)?
                    .is_some_and(|agent| agent.state == LlmEngineState::Working);
                self.update(id, now, |thread| {
                    thread.status = ThreadStatus::Confirming;
                    thread.target = Some(target.clone());
                    thread.target_working = Some(working);
                })?;
                let how = if working {
                    format!("fork {target} (it is working)")
                } else {
                    format!("send to {target}")
                };
                let certainty = match decision.stage {
                    Stage::Prerouter => "addressed".to_owned(),
                    Stage::Classifier => format!("{:.0}%", probability * 100.0),
                };
                self.post(
                    id,
                    Some(target),
                    "dispatch-question",
                    format!(
                        "#{id} → {how} ({certainty})? confirm: tx dispatch confirm {id} · redirect: tx dispatch redirect {id} <agent>"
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
        inbox: &[InboxItem],
        now: f64,
    ) -> Result<()> {
        let id = thread.id;
        let Some(target) = target else {
            return self.ask(thread, None, cards, inbox, now);
        };
        let parent = if tier1 { self.running(target)? } else { None };
        let Some(parent) = parent else {
            let answer = ask::tier0_answer(target, cards);
            self.update(id, now, |thread| {
                thread.status = ThreadStatus::Answered;
                thread.target = Some(target.to_owned());
                thread.answer = Some(answer.clone());
            })?;
            return Ok(());
        };
        let fork = match ask::start_qa(self.tx, id, &parent, &thread.text, now) {
            Ok(fork) => fork,
            // A fork can fail (a fresh agent with no conversation recorded yet): the answering
            // agent takes the question instead of the thread failing.
            Err(error) => {
                let note = format!(
                    "{target} could not be forked yet (most likely it has no conversation \
                     recorded): {error}. Answer from what tx knows about it."
                );
                self.ask(thread, Some(&note), cards, inbox, now)?;
                self.update(id, now, |thread| thread.target = Some(target.to_owned()))?;
                return Ok(());
            }
        };
        self.update(id, now, |thread| {
            thread.status = ThreadStatus::QaFork;
            thread.target = Some(parent.name.clone());
            thread.answer = None;
            thread.fork = Some(fork);
        })?;
        Ok(())
    }

    /// A global question: a temporary `dispatch-ask-<id>` agent answers it from the cards.
    fn ask(
        &self,
        thread: &Thread,
        note: Option<&str>,
        cards: &[AgentCard],
        inbox: &[InboxItem],
        now: f64,
    ) -> Result<()> {
        let id = thread.id;
        let recent: Vec<Thread> = self
            .store
            .threads()?
            .into_values()
            .filter(|earlier| earlier.id < id)
            .collect();
        let context = ask::ask_context(id, &thread.text, note, cards, inbox, &recent);
        let context_path = self.store.write_ask_context(id, &context)?;
        let prompt = ask::ask_prompt(id, &context_path, &self.store.path(THREADS_FILE));
        let agent = self.tx.ask(
            &format!("dispatch-ask-{id}"),
            &prompt,
            self.settings.ask_launch(),
        )?;
        self.update(id, now, |thread| {
            thread.status = ThreadStatus::Reading;
            thread.answer = None;
            thread.job = Some(AgentTurn {
                agent: agent.name,
                baseline: agent.created_at.max(now) + EARLY_IDLE_GRACE,
                seen_working: false,
                done_at: None,
            });
        })?;
        Ok(())
    }

    /// The answer of `agent`'s turn that ended at `done_at`: its real reply from the transcript,
    /// waited for up to [`REPLY_WAIT`], then a fallback line. `None`: look again next tick.
    fn settled_reply(&self, agent: &str, done_at: f64, now: f64) -> Option<String> {
        match self.tx.last_reply(agent) {
            Some(reply) => Some(reply),
            None if now - done_at < REPLY_WAIT => None,
            None => Some(format!(
                "{agent} finished, but its reply could not be read from its transcript."
            )),
        }
    }

    /// A pending spawn named `name`: a confirmed-or-awaiting spawn with no agent yet.
    fn pending_spawn(&self, name: &str) -> Result<bool> {
        Ok(self.store.threads()?.values().any(|thread| {
            matches!(
                thread.status,
                ThreadStatus::AwaitingApproval | ThreadStatus::Running
            ) && matches!(&thread.action, Some(Action::Spawn { name: spawn, .. }) if spawn == name)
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
                self.update(id, now, |thread| {
                    thread.status = ThreadStatus::ChangeFork;
                    thread.target = Some(target.to_owned());
                    thread.fork = Some(fork);
                })?;
                self.store.set_sticky(&Sticky {
                    agent: target.to_owned(),
                    at: now,
                })?;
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
        self.update(id, now, |thread| {
            thread.status = ThreadStatus::Running;
            thread.job = Some(AgentTurn {
                agent: agent.name,
                baseline: agent.created_at.max(now) + EARLY_IDLE_GRACE,
                seen_working: false,
                done_at: None,
            });
        })?;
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
            (ThreadStatus::AwaitingApproval, Action::Spawn { cwd: planned, .. }) => {
                self.correct(id, Correction::Confirm, now)?;
                self.spawn_via_assistant(&thread, cwd.or(planned), now)?;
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

    /// A confirmed spawn: a TX-ASSISTANT job `dispatch-spawn-<id>` starts the session from
    /// `asks/ask-<id>.md` (a clean name, the asked engine, a working directory — `cwd` when the
    /// operator gave one —, a tag and a group) and reports what it started.
    fn spawn_via_assistant(&self, thread: &Thread, cwd: Option<PathBuf>, now: f64) -> Result<()> {
        let id = thread.id;
        let threads = self.store.threads()?;
        let agents = self.tx.agents()?;
        let inbox = self.tx.inbox_items();
        let cards = cards::build(&agents, &inbox, &threads, cards::git_info);
        let recent: Vec<Thread> = threads
            .into_values()
            .filter(|earlier| earlier.id < id)
            .collect();
        let context = ask::spawn_context(thread, &cards, &recent, cwd.as_deref());
        let context_path = self.store.write_ask_context(id, &context)?;
        let agent = self.tx.job(
            &format!("dispatch-spawn-{id}"),
            &ask::spawn_prompt(id, &context_path),
        )?;
        self.update(id, now, |thread| {
            thread.status = ThreadStatus::Running;
            thread.job = Some(AgentTurn {
                agent: agent.name,
                baseline: agent.created_at.max(now) + EARLY_IDLE_GRACE,
                seen_working: false,
                done_at: None,
            });
        })?;
        Ok(())
    }

    /// The session a spawn job started is `agent`: the thread and the writes parked for the
    /// proposed name `planned` follow it, and it becomes the sticky target.
    fn adopt_spawned(
        &self,
        id: DispatchId,
        planned: &str,
        agent: &AgentInfo,
        now: f64,
    ) -> Result<()> {
        self.update(id, now, |thread| thread.target = Some(agent.name.clone()))?;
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
        self.store.set_sticky(&Sticky {
            agent: agent.name.clone(),
            at: now,
        })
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
            thread.target_working = None;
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
                ThreadStatus::Reading => self.follow_ask(thread, now)?,
                ThreadStatus::Done => self.stop_finished_job(thread, now)?,
                ThreadStatus::WaitingForAgent => {
                    // Read again: a spawn adopted earlier in this tick may have retargeted it.
                    let thread = self.store.thread(thread.id)?;
                    if thread.status != ThreadStatus::WaitingForAgent {
                        continue;
                    }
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
        fork.parent_updated = parent
            .as_ref()
            .is_some_and(|parent| ask::parent_updated(&fork, parent));
        let agent = self.tx.agent(&fork.fork_agent)?;
        let progress = forking::observe(&mut fork.turn, agent.as_ref(), false, now);
        let kind = fork.kind;
        let fork_agent = fork.fork_agent.clone();
        let id = thread.id;
        let unchanged = Some(&fork) == thread.fork.as_ref();
        // A Q&A turn that is over: its answer is the fork's reply, once the transcript has it.
        if kind == ForkKind::Qa
            && progress != Progress::Ended
            && let Some(done_at) = fork.turn.done_at
        {
            let Some(answer) = self.settled_reply(&fork_agent, done_at, now) else {
                if !unchanged {
                    self.update(id, now, |thread| thread.fork = Some(fork))?;
                }
                return Ok(());
            };
            self.update(id, now, |thread| {
                thread.fork = Some(fork);
                thread.status = ThreadStatus::Answered;
                thread.answer = Some(answer.clone());
            })?;
            return Ok(());
        }
        if progress == Progress::Pending && unchanged {
            return Ok(());
        }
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
            if progress == Progress::Ended {
                thread.status = ThreadStatus::Failed;
                thread.error = Some(ended_error.clone());
            }
        })?;
        Ok(())
    }

    /// Follows a turn on `thread.job` (an IDE job, or a global question's answering agent): how
    /// it came out, or `None` while it is not settled (after saving the turn when it changed).
    fn follow_turn(&self, thread: &Thread, now: f64) -> Result<Option<(AgentTurn, TurnOutcome)>> {
        let mut turn = thread.job.clone().expect("a followed thread has its agent");
        let agent = self.tx.agent(&turn.agent)?;
        let has_reply = agent.as_ref().is_some_and(|agent| {
            agent.state == LlmEngineState::Idle
                && !turn.seen_working
                && turn.done_at.is_none()
                && agent
                    .last_activity_at
                    .is_some_and(|moved| moved > turn.baseline)
                && self
                    .tx
                    .last_reply(&turn.agent)
                    .is_some_and(|reply| !reply.trim().is_empty())
        });
        if forking::observe(&mut turn, agent.as_ref(), has_reply, now) == Progress::Ended {
            return Ok(Some((turn, TurnOutcome::Ended)));
        }
        let settled = turn
            .done_at
            .and_then(|done_at| self.settled_reply(&turn.agent, done_at, now));
        match settled {
            Some(reply) => Ok(Some((turn, TurnOutcome::Replied(reply)))),
            None => {
                if Some(&turn) != thread.job.as_ref() {
                    self.update(thread.id, now, |thread| thread.job = Some(turn))?;
                }
                Ok(None)
            }
        }
    }

    fn follow_job(&self, thread: &Thread, now: f64) -> Result<()> {
        let Some((turn, outcome)) = self.follow_turn(thread, now)? else {
            return Ok(());
        };
        let name = turn.agent.clone();
        let id = thread.id;
        let planned = match &thread.action {
            Some(Action::Spawn { name, .. }) => Some(name.clone()),
            _ => None,
        };
        // A spawn job's answer is what tx says it started, not just what the job says.
        let (answer, spawned) = match (&outcome, &planned) {
            (TurnOutcome::Replied(reply), Some(_)) => {
                let spawned = self.spawned_by(&name, reply)?;
                (Some(spawn_report(spawned.as_ref(), reply)), spawned)
            }
            (TurnOutcome::Replied(reply), None) => (Some(reply.clone()), None),
            (TurnOutcome::Ended, _) => (None, None),
        };
        self.update(id, now, |thread| {
            thread.job = Some(turn);
            match &answer {
                Some(answer) => {
                    thread.status = ThreadStatus::Done;
                    thread.answer = Some(answer.clone());
                }
                None => {
                    thread.status = ThreadStatus::Failed;
                    thread.error = Some(format!("IDE job {name} ended before finishing"));
                }
            }
        })?;
        // A spawn job: the session it started takes the thread and its parked writes; the job is
        // stopped at once, its work done.
        if let Some(planned) = &planned {
            if let Some(agent) = &spawned {
                self.adopt_spawned(id, planned, agent, now)?;
            }
            if self.running(&name)?.is_some() {
                self.tx.stop(&name)?;
            }
        }
        Ok(())
    }

    /// The session spawn job `job` started: the one its reply names when it runs, else the newest
    /// running non-helper agent whose parent is the job.
    fn spawned_by(&self, job: &str, reply: &str) -> Result<Option<AgentInfo>> {
        if let Some(named) = ask::spawned_name(reply)
            && let Some(agent) = self.running(&named)?
        {
            return Ok(Some(agent));
        }
        let Some(job) = self.tx.agent(job)? else {
            return Ok(None);
        };
        Ok(self
            .tx
            .agents()?
            .into_iter()
            .filter(|agent| {
                agent.parent_id.as_deref() == Some(job.id.as_str())
                    && !agent
                        .tags
                        .iter()
                        .any(|tag| cards::UNROUTABLE_TAGS.contains(&tag.as_str()))
            })
            .max_by(|left, right| left.created_at.total_cmp(&right.created_at)))
    }

    /// A global question's answering agent: its reply becomes the answer, then it is stopped.
    fn follow_ask(&self, thread: &Thread, now: f64) -> Result<()> {
        let Some((turn, outcome)) = self.follow_turn(thread, now)? else {
            return Ok(());
        };
        let name = turn.agent.clone();
        let id = thread.id;
        self.update(id, now, |thread| {
            thread.job = Some(turn);
            match &outcome {
                TurnOutcome::Replied(answer) => {
                    thread.status = ThreadStatus::Answered;
                    thread.answer = Some(answer.clone());
                }
                TurnOutcome::Ended => {
                    thread.status = ThreadStatus::Failed;
                    thread.error = Some(format!("answering agent {name} ended before answering"));
                }
            }
        })?;
        if self.running(&name)?.is_some() {
            self.tx.stop(&name)?;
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
                | ThreadStatus::Reading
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
