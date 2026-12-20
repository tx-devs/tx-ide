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
//! - `ask`: held as `asking` in the dispatch thread; `redirect <id> <agent>` answers it.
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
use crate::tx::{AgentInfo, InboxItem, Tx};
use crate::types::{
    Action, AgentCard, AgentTurn, ClassifierKind, Correction, Cursor, Decision, DispatchId,
    ForkKind, LedgerEntry, QueueItem, Stage, Sticky, Thread, ThreadEventKind, ThreadStatus,
};
use crate::{Error, Result};
use crate::{Settings, ask, fork_merge};
use tx_inbox::last_reply::summarize_line;

/// A finished job agent is stopped this long after its turn, so the inbox has read its reply.
pub const JOB_STOP_GRACE: f64 = 60.0;
/// How long a finished turn waits for its reply to reach the transcript before a fallback.
pub const REPLY_WAIT: f64 = 5.0;

/// Builds the `Routed` lifecycle event from a router [`Decision`].
fn routed_event(decision: &Decision) -> ThreadEventKind {
    let classifier = match (&decision.classification, decision.stage) {
        (Some(classification), _) => match classification.classifier {
            ClassifierKind::Jev => "jev",
            ClassifierKind::Fallback => "fallback",
        },
        (None, Stage::Prerouter) => "prerouter",
        (None, Stage::Classifier) => "classifier",
    }
    .to_owned();
    let classification = decision.classification.as_ref();
    let (intent, target, confidence) = match &decision.action {
        Action::Read { target, .. } => {
            let confidence = classification.and_then(|classification| {
                target
                    .as_ref()
                    .and_then(|agent| classification.target.get(agent).copied())
                    .or(Some(classification.is_read))
            });
            ("read", target.clone(), confidence)
        }
        Action::Forward { target } => {
            let confidence = classification.and_then(|classification| {
                classification
                    .target
                    .get(target)
                    .copied()
                    .or_else(|| classification.action.get("existing_agent").copied())
            });
            ("forward", Some(target.clone()), confidence)
        }
        Action::Spawn { .. } => {
            let confidence = classification
                .and_then(|classification| classification.action.get("new_agent").copied());
            ("spawn", None, confidence)
        }
        Action::IdeChore => {
            let confidence = classification
                .and_then(|classification| classification.action.get("ide_chore").copied());
            ("ide-chore", None, confidence)
        }
        Action::Ask { candidates, .. } => {
            let first = candidates.first();
            (
                "ask",
                first.map(|candidate| candidate.agent.clone()),
                first.map(|candidate| candidate.probability),
            )
        }
        Action::Redirect { target, .. } => ("redirect", Some(target.clone()), None),
    };
    ThreadEventKind::Routed {
        classifier,
        intent: intent.to_owned(),
        target,
        confidence,
    }
}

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
            let reason =
                "the worker stopped while carrying this out; check the target before retrying"
                    .to_owned();
            self.update(id, now, |thread| {
                thread.status = ThreadStatus::Failed;
                thread.error = Some(reason.clone());
                thread.push_event(now, ThreadEventKind::Failed { reason });
            })?;
        }
        Ok(())
    }

    /// Decides and executes every queued line after the cursor, in order; how many.
    pub fn drain(&self, now: &dyn Fn() -> f64) -> Result<usize> {
        let cursor = self.store.cursor()?;
        let items = self.store.queue_after(cursor.decided)?;
        for item in &items {
            self.process(item, now)?;
        }
        Ok(items.len())
    }

    fn process(&self, item: &QueueItem, now: &dyn Fn() -> f64) -> Result<()> {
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
                now: now(),
            },
            self.classifier_for(item),
        );
        let routed_at = now();
        let shadowed = self.settings.confirm_first
            && matches!(decision.action, Action::Forward { .. } | Action::IdeChore);
        {
            let _lock = self.store.lock()?;
            self.store.append_ledger(&LedgerEntry::Decision {
                id: item.id,
                at: routed_at,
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
            thread.push_event(routed_at, routed_event(&decision));
            thread.updated_at = routed_at;
            self.store.write_threads(&threads)?;
            self.store.set_cursor(Cursor { decided: item.id })?;
        }
        if let Err(error) = self.execute(item.id, &decision, shadowed, &cards, &inbox, now) {
            let reason = error.to_string();
            let failed_at = now();
            self.update(item.id, failed_at, |thread| {
                thread.status = ThreadStatus::Failed;
                thread.error = Some(reason.clone());
                thread.push_event(failed_at, ThreadEventKind::Failed { reason });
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
        now: &dyn Fn() -> f64,
    ) -> Result<()> {
        let thread = self.store.thread(id)?;
        match &decision.action {
            Action::Read { target, tier1 } => {
                self.read(&thread, target.as_deref(), *tier1, cards, inbox, now)
            }
            Action::Forward { target } if shadowed => {
                let working = self
                    .running(target)?
                    .is_some_and(|agent| agent.state == LlmEngineState::Working);
                let at = now();
                self.update(id, at, |thread| {
                    thread.status = ThreadStatus::Confirming;
                    thread.target = Some(target.clone());
                    thread.target_working = Some(working);
                    thread.push_event(
                        at,
                        ThreadEventKind::AwaitingDecision {
                            kind: "confirm".to_owned(),
                        },
                    );
                })?;
                Ok(())
            }
            Action::Forward { target } => self.forward(id, target, now),
            Action::IdeChore if shadowed => {
                let at = now();
                self.update(id, at, |thread| {
                    thread.status = ThreadStatus::Confirming;
                    thread.push_event(
                        at,
                        ThreadEventKind::AwaitingDecision {
                            kind: "confirm".to_owned(),
                        },
                    );
                })?;
                Ok(())
            }
            Action::IdeChore => self.job(&thread, now),
            Action::Spawn { name, .. } => {
                let at = now();
                self.update(id, at, |thread| {
                    thread.status = ThreadStatus::AwaitingApproval;
                    thread.push_event(
                        at,
                        ThreadEventKind::AwaitingDecision {
                            kind: "spawn".to_owned(),
                        },
                    );
                })?;
                self.store.set_sticky(&Sticky {
                    agent: name.clone(),
                    at,
                })?;
                Ok(())
            }
            Action::Ask { .. } => {
                let at = now();
                self.update(id, at, |thread| {
                    thread.status = ThreadStatus::Asking;
                    thread.push_event(
                        at,
                        ThreadEventKind::AwaitingDecision {
                            kind: "ask".to_owned(),
                        },
                    );
                })?;
                Ok(())
            }
            Action::Redirect { of, target } => {
                self.redirect_with(*of, target, now)?;
                let at = now();
                self.update(id, at, |thread| {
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
        now: &dyn Fn() -> f64,
    ) -> Result<()> {
        let id = thread.id;
        let Some(target) = target else {
            return self.ask(thread, None, None, None, cards, inbox, now);
        };
        let parent = if tier1 { self.running(target)? } else { None };
        let Some(parent) = parent else {
            let answer = ask::tier0_answer(target, cards);
            let answered_at = now();
            self.update(id, answered_at, |thread| {
                thread.status = ThreadStatus::Answered;
                thread.target = Some(target.to_owned());
                thread.answer = Some(answer.clone());
                thread.push_event(
                    answered_at,
                    ThreadEventKind::Answered {
                        agent: target.to_owned(),
                        model: None,
                    },
                );
            })?;
            return Ok(());
        };
        let fork = match ask::start_qa(self.tx, id, &parent, &thread.text, now()) {
            Ok(fork) => fork,
            // A fork can fail (a fresh agent with no conversation recorded yet): the answering
            // agent takes the question instead of the thread failing.
            Err(error) => {
                let note = format!(
                    "{target} could not be forked yet (most likely it has no conversation \
                     recorded): {error}. Answer from what tx knows about it."
                );
                let fallback = format!(
                    "fork {target} failed: {}",
                    summarize_line(&error.to_string())
                );
                self.ask(
                    thread,
                    Some(&note),
                    Some(target),
                    Some(fallback),
                    cards,
                    inbox,
                    now,
                )?;
                self.update(id, now(), |thread| thread.target = Some(target.to_owned()))?;
                return Ok(());
            }
        };
        let model = self
            .tx
            .agent(&fork.fork_agent)?
            .and_then(|agent| agent.model)
            .or_else(|| parent.model.clone());
        let fork_agent = fork.fork_agent.clone();
        let started_at = now();
        self.update(id, started_at, |thread| {
            thread.status = ThreadStatus::QaFork;
            thread.target = Some(parent.name.clone());
            thread.answer = None;
            thread.fork = Some(fork);
            thread.push_event(
                started_at,
                ThreadEventKind::Started {
                    kind: "qa-fork".to_owned(),
                    agent: fork_agent,
                    parent: Some(parent.name.clone()),
                    model,
                    fallback: None,
                },
            );
        })?;
        Ok(())
    }

    /// A global question: a temporary `dispatch-ask-<id>` agent answers it from the cards.
    #[allow(clippy::too_many_arguments)]
    fn ask(
        &self,
        thread: &Thread,
        note: Option<&str>,
        parent: Option<&str>,
        fallback: Option<String>,
        cards: &[AgentCard],
        inbox: &[InboxItem],
        now: &dyn Fn() -> f64,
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
        let started_at = now();
        self.update(id, started_at, |thread| {
            thread.status = ThreadStatus::Reading;
            thread.answer = None;
            thread.push_event(
                started_at,
                ThreadEventKind::Started {
                    kind: "ask".to_owned(),
                    agent: agent.name.clone(),
                    parent: parent.map(str::to_owned),
                    model: agent.model.clone(),
                    fallback,
                },
            );
            thread.job = Some(AgentTurn {
                agent: agent.name,
                baseline: agent.created_at.max(started_at) + EARLY_IDLE_GRACE,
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
    fn forward(&self, id: DispatchId, target: &str, now: &dyn Fn() -> f64) -> Result<()> {
        let agent = self.running(target)?;
        let park = |reason: &str| -> Result<()> {
            let at = now();
            self.update(id, at, |thread| {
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
                    now(),
                )?;
                let model = self
                    .tx
                    .agent(&fork.fork_agent)?
                    .and_then(|info| info.model)
                    .or_else(|| agent.model.clone());
                let fork_agent = fork.fork_agent.clone();
                let started_at = now();
                self.update(id, started_at, |thread| {
                    thread.status = ThreadStatus::ChangeFork;
                    thread.target = Some(target.to_owned());
                    thread.fork = Some(fork);
                    thread.push_event(
                        started_at,
                        ThreadEventKind::Started {
                            kind: "change-fork".to_owned(),
                            agent: fork_agent,
                            parent: Some(agent.name.clone()),
                            model,
                            fallback: None,
                        },
                    );
                })?;
                self.store.set_sticky(&Sticky {
                    agent: target.to_owned(),
                    at: started_at,
                })?;
                Ok(())
            }
            LlmEngineState::Idle => self.send(id, &agent.name, agent.model.clone(), now),
            LlmEngineState::Ended => Err(Error::failed(format!("{target} has ended"))),
        }
    }

    /// Types the thread's line into `target` (D6) and marks it sent.
    fn send(
        &self,
        id: DispatchId,
        target: &str,
        model: Option<String>,
        now: &dyn Fn() -> f64,
    ) -> Result<()> {
        let text = self.store.thread(id)?.text;
        self.tx
            .send(target, &format!("[via dispatch #{id}] {text}"))?;
        let sent_at = now();
        self.update(id, sent_at, |thread| {
            thread.status = ThreadStatus::Sent;
            thread.target = Some(target.to_owned());
            thread.answer = None;
            thread.push_event(
                sent_at,
                ThreadEventKind::Started {
                    kind: "send".to_owned(),
                    agent: target.to_owned(),
                    parent: None,
                    model,
                    fallback: None,
                },
            );
        })?;
        self.store.set_sticky(&Sticky {
            agent: target.to_owned(),
            at: sent_at,
        })?;
        Ok(())
    }

    /// A fresh headless TX-ASSISTANT job for the thread's line, behind its focus envelope.
    fn job(&self, thread: &Thread, now: &dyn Fn() -> f64) -> Result<()> {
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
        let started_at = now();
        self.update(id, started_at, |thread| {
            thread.status = ThreadStatus::Running;
            thread.push_event(
                started_at,
                ThreadEventKind::Started {
                    kind: "ide-job".to_owned(),
                    agent: agent.name.clone(),
                    parent: None,
                    model: agent.model.clone(),
                    fallback: None,
                },
            );
            thread.job = Some(AgentTurn {
                agent: agent.name,
                baseline: agent.created_at.max(started_at) + EARLY_IDLE_GRACE,
                seen_working: false,
                done_at: None,
            });
        })?;
        Ok(())
    }

    /// `tx dispatch confirm <id> [--cwd DIR]`: carries out a proposal held for the operator.
    pub fn confirm(&self, id: DispatchId, cwd: Option<PathBuf>, now: f64) -> Result<Thread> {
        self.confirm_with(id, cwd, &|| now)
    }

    /// Like [`Self::confirm`], sampling `now` fresh after each side effect.
    pub fn confirm_with(
        &self,
        id: DispatchId,
        cwd: Option<PathBuf>,
        now: &dyn Fn() -> f64,
    ) -> Result<Thread> {
        let thread = self.store.thread(id)?;
        let action = thread
            .action
            .clone()
            .ok_or_else(|| Error::failed(format!("#{id} is not decided yet")))?;
        match (thread.status, action) {
            (ThreadStatus::Confirming, Action::Forward { target }) => {
                let confirmed_at = now();
                self.correct(id, Correction::Confirm, confirmed_at)?;
                self.update(id, confirmed_at, |thread| {
                    thread.push_event(
                        confirmed_at,
                        ThreadEventKind::DecisionResolved {
                            choice: "confirmed".to_owned(),
                            target: Some(target.clone()),
                        },
                    );
                })?;
                self.forward(id, &target, now)?;
            }
            (ThreadStatus::Confirming, Action::IdeChore) => {
                let confirmed_at = now();
                self.correct(id, Correction::Confirm, confirmed_at)?;
                self.update(id, confirmed_at, |thread| {
                    thread.push_event(
                        confirmed_at,
                        ThreadEventKind::DecisionResolved {
                            choice: "confirmed".to_owned(),
                            target: None,
                        },
                    );
                })?;
                self.job(&thread, now)?;
            }
            (ThreadStatus::AwaitingApproval, Action::Spawn { cwd: planned, .. }) => {
                let confirmed_at = now();
                self.correct(id, Correction::Confirm, confirmed_at)?;
                self.update(id, confirmed_at, |thread| {
                    thread.push_event(
                        confirmed_at,
                        ThreadEventKind::DecisionResolved {
                            choice: "confirmed".to_owned(),
                            target: None,
                        },
                    );
                })?;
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
    fn spawn_via_assistant(
        &self,
        thread: &Thread,
        cwd: Option<PathBuf>,
        now: &dyn Fn() -> f64,
    ) -> Result<()> {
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
        let started_at = now();
        self.update(id, started_at, |thread| {
            thread.status = ThreadStatus::Running;
            thread.push_event(
                started_at,
                ThreadEventKind::Started {
                    kind: "spawn-job".to_owned(),
                    agent: agent.name.clone(),
                    parent: None,
                    model: agent.model.clone(),
                    fallback: None,
                },
            );
            thread.job = Some(AgentTurn {
                agent: agent.name,
                baseline: agent.created_at.max(started_at) + EARLY_IDLE_GRACE,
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
        self.redirect_with(id, target, &|| now)
    }

    /// Like [`Self::redirect`], sampling `now` fresh after each side effect.
    pub fn redirect_with(
        &self,
        id: DispatchId,
        target: &str,
        now: &dyn Fn() -> f64,
    ) -> Result<Thread> {
        let thread = self.store.thread(id)?;
        let redirected_at = now();
        self.correct(
            id,
            Correction::Redirect {
                target: target.to_owned(),
            },
            redirected_at,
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
        self.update(id, redirected_at, |thread| {
            thread.action = Some(Action::Forward {
                target: target.to_owned(),
            });
            thread.target = Some(target.to_owned());
            thread.target_working = None;
            thread.reason = format!("redirected by the operator to {target}");
            thread.status = ThreadStatus::Executing;
            thread.push_event(
                redirected_at,
                ThreadEventKind::DecisionResolved {
                    choice: "redirected".to_owned(),
                    target: Some(target.to_owned()),
                },
            );
        })?;
        if let Err(error) = self.forward(id, target, now) {
            let reason = error.to_string();
            let failed_at = now();
            self.update(id, failed_at, |thread| {
                thread.status = ThreadStatus::Failed;
                thread.error = Some(reason.clone());
                thread.push_event(failed_at, ThreadEventKind::Failed { reason });
            })?;
        }
        self.tx.inbox_resolve(id);
        self.store.thread(id)
    }

    /// Follows the agents' turns; see the module docs.
    pub fn tick(&self, now: f64) -> Result<()> {
        self.tick_with(&|| now)
    }

    /// Like [`Self::tick`], sampling `now` fresh after each side effect.
    pub fn tick_with(&self, now: &dyn Fn() -> f64) -> Result<()> {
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
                        fork_merge::merge_fork(self.store, self.tx, thread.id, now())?;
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
                            self.send(thread.id, &target, agent.model.clone(), now)?;
                        }
                        Some(_) => {}
                        None if self.pending_spawn(&target)? => {}
                        None => {
                            let reason = format!("{target} ended before this was delivered");
                            let failed_at = now();
                            self.update(thread.id, failed_at, |thread| {
                                thread.status = ThreadStatus::Failed;
                                thread.error = Some(reason.clone());
                                thread.push_event(failed_at, ThreadEventKind::Failed { reason });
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
        ask::reap_idle(self.store, self.tx, self.settings.qa_idle_ttl_mins, now())?;
        Ok(())
    }

    fn follow_fork(&self, thread: &Thread, now: &dyn Fn() -> f64) -> Result<()> {
        let mut fork = thread.fork.clone().expect("a fork thread has a fork");
        let parent = self.tx.agent(&fork.parent_agent)?;
        fork.parent_updated = parent
            .as_ref()
            .is_some_and(|parent| ask::parent_updated(&fork, parent));
        let agent = self.tx.agent(&fork.fork_agent)?;
        let model = agent.as_ref().and_then(|agent| agent.model.clone());
        let observed_at = now();
        let progress = forking::observe(&mut fork.turn, agent.as_ref(), false, observed_at);
        let kind = fork.kind;
        let fork_agent = fork.fork_agent.clone();
        let id = thread.id;
        let unchanged = Some(&fork) == thread.fork.as_ref();
        // A Q&A turn that is over: its answer is the fork's reply, once the transcript has it.
        if kind == ForkKind::Qa
            && progress != Progress::Ended
            && let Some(done_at) = fork.turn.done_at
        {
            let Some(answer) = self.settled_reply(&fork_agent, done_at, observed_at) else {
                if !unchanged {
                    self.update(id, now(), |thread| thread.fork = Some(fork))?;
                }
                return Ok(());
            };
            let answered_at = now();
            self.update(id, answered_at, |thread| {
                thread.fork = Some(fork);
                thread.status = ThreadStatus::Answered;
                thread.answer = Some(answer.clone());
                thread.push_event(
                    answered_at,
                    ThreadEventKind::Answered {
                        agent: fork_agent,
                        model,
                    },
                );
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
        let settled_at = now();
        self.update(id, settled_at, |thread| {
            thread.fork = Some(fork);
            if progress == Progress::Finished && kind == ForkKind::Change {
                thread.push_event(
                    settled_at,
                    ThreadEventKind::Answered {
                        agent: fork_agent,
                        model,
                    },
                );
            } else if progress == Progress::Ended {
                thread.status = ThreadStatus::Failed;
                thread.error = Some(ended_error.clone());
                thread.push_event(
                    settled_at,
                    ThreadEventKind::Failed {
                        reason: ended_error,
                    },
                );
            }
        })?;
        Ok(())
    }

    /// Follows a turn on `thread.job` (an IDE job, or a global question's answering agent): how
    /// it came out, or `None` while it is not settled (after saving the turn when it changed).
    fn follow_turn(
        &self,
        thread: &Thread,
        now: &dyn Fn() -> f64,
    ) -> Result<Option<(AgentTurn, Option<String>, TurnOutcome)>> {
        let mut turn = thread.job.clone().expect("a followed thread has its agent");
        let agent = self.tx.agent(&turn.agent)?;
        let model = agent.as_ref().and_then(|agent| agent.model.clone());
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
        let observed_at = now();
        if forking::observe(&mut turn, agent.as_ref(), has_reply, observed_at) == Progress::Ended {
            return Ok(Some((turn, model, TurnOutcome::Ended)));
        }
        let settled = turn
            .done_at
            .and_then(|done_at| self.settled_reply(&turn.agent, done_at, observed_at));
        match settled {
            Some(reply) => Ok(Some((turn, model, TurnOutcome::Replied(reply)))),
            None => {
                if Some(&turn) != thread.job.as_ref() {
                    self.update(thread.id, now(), |thread| thread.job = Some(turn))?;
                }
                Ok(None)
            }
        }
    }

    fn follow_job(&self, thread: &Thread, now: &dyn Fn() -> f64) -> Result<()> {
        let Some((turn, model, outcome)) = self.follow_turn(thread, now)? else {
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
        let answered_at = now();
        self.update(id, answered_at, |thread| {
            thread.job = Some(turn);
            match &answer {
                Some(answer) => {
                    thread.status = ThreadStatus::Done;
                    thread.answer = Some(answer.clone());
                    if let Some(agent) = &spawned {
                        thread.push_event(
                            answered_at,
                            ThreadEventKind::Spawned {
                                agent: agent.name.clone(),
                                model: agent.model.clone(),
                                tags: agent.tags.clone(),
                            },
                        );
                    } else {
                        thread.push_event(
                            answered_at,
                            ThreadEventKind::Answered {
                                agent: name.clone(),
                                model,
                            },
                        );
                    }
                }
                None => {
                    let reason = format!("IDE job {name} ended before finishing");
                    thread.status = ThreadStatus::Failed;
                    thread.error = Some(reason.clone());
                    thread.push_event(answered_at, ThreadEventKind::Failed { reason });
                }
            }
        })?;
        // A spawn job: the session it started takes the thread and its parked writes; the job is
        // stopped at once, its work done.
        if let Some(planned) = &planned {
            if let Some(agent) = &spawned {
                self.adopt_spawned(id, planned, agent, answered_at)?;
            }
            if self.running(&name)?.is_some() {
                self.tx.stop(&name)?;
                let worktree_removed = self.tx.remove_worktree(&name);
                let stopped_at = now();
                self.update(id, stopped_at, |thread| {
                    thread.push_event(
                        stopped_at,
                        ThreadEventKind::Stopped {
                            agent: name.clone(),
                            worktree_removed,
                        },
                    );
                })?;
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
    fn follow_ask(&self, thread: &Thread, now: &dyn Fn() -> f64) -> Result<()> {
        let Some((turn, model, outcome)) = self.follow_turn(thread, now)? else {
            return Ok(());
        };
        let name = turn.agent.clone();
        let id = thread.id;
        let answered_at = now();
        self.update(id, answered_at, |thread| {
            thread.job = Some(turn);
            match &outcome {
                TurnOutcome::Replied(answer) => {
                    thread.status = ThreadStatus::Answered;
                    thread.answer = Some(answer.clone());
                    thread.push_event(
                        answered_at,
                        ThreadEventKind::Answered {
                            agent: name.clone(),
                            model,
                        },
                    );
                }
                TurnOutcome::Ended => {
                    let reason = format!("answering agent {name} ended before answering");
                    thread.status = ThreadStatus::Failed;
                    thread.error = Some(reason.clone());
                    thread.push_event(answered_at, ThreadEventKind::Failed { reason });
                }
            }
        })?;
        if self.running(&name)?.is_some() {
            self.tx.stop(&name)?;
            let worktree_removed = self.tx.remove_worktree(&name);
            let stopped_at = now();
            self.update(id, stopped_at, |thread| {
                thread.push_event(
                    stopped_at,
                    ThreadEventKind::Stopped {
                        agent: name.clone(),
                        worktree_removed,
                    },
                );
            })?;
        }
        Ok(())
    }

    /// Stops a job agent `JOB_STOP_GRACE` after its turn ended.
    fn stop_finished_job(&self, thread: &Thread, now: &dyn Fn() -> f64) -> Result<()> {
        let Some(turn) = &thread.job else {
            return Ok(());
        };
        let Some(done_at) = turn.done_at else {
            return Ok(());
        };
        if !matches!(thread.action, Some(Action::IdeChore)) || now() - done_at < JOB_STOP_GRACE {
            return Ok(());
        }
        if self.running(&turn.agent)?.is_some() {
            self.tx.stop(&turn.agent)?;
            let worktree_removed = self.tx.remove_worktree(&turn.agent);
            let stopped_at = now();
            self.update(thread.id, stopped_at, |thread| {
                thread.push_event(
                    stopped_at,
                    ThreadEventKind::Stopped {
                        agent: turn.agent.clone(),
                        worktree_removed,
                    },
                );
            })?;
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
