//! Reads. Tier 0 answers at once from what tx already knows (the Agent Cards: records, inbox
//! summaries, recent dispatches). Tier 1 forks the owning agent with `tx fork --tag dispatch-qa`
//! (its model inherited, its own worktree, so it may read files, run tests and spawn
//! subagents without touching the live agent) and keeps the thread: follow-ups go to the fork,
//! staleness compares the parent's activity with what it was at fork time, promotion re-tags the
//! fork `dispatch-change` so it can be merged back, and closing or the idle TTL stops it.

use crate::forking;
use crate::store::Store;
use crate::tx::{AgentInfo, Tx};
use crate::types::{
    AgentCard, Correction, DispatchId, ForkKind, ForkThread, LedgerEntry, Thread, ThreadStatus,
};
use crate::{Error, Result};
use tx_core::state::LlmEngineState;

/// Agents listed in a global Tier 0 answer.
const GLOBAL_LIMIT: usize = 12;

fn card_line(card: &AgentCard) -> String {
    let mut line = format!("{}: {}", card.name, card.state);
    if let Some(branch) = &card.branch {
        line.push_str(&format!(" on {branch}"));
    }
    if !card.project.is_empty() {
        line.push_str(&format!(" ({})", card.project));
    }
    if let Some(summary) = &card.latest_summary {
        line.push_str(&format!(" — {summary}"));
    }
    line
}

/// The Tier 0 answer: about `target` when there is one, else across the agents (only the
/// waiting ones when the question is about waiting).
pub fn tier0_answer(text: &str, target: Option<&str>, cards: &[AgentCard]) -> String {
    if let Some(target) = target {
        let Some(card) = cards.iter().find(|card| card.name == target) else {
            return format!("{target} is not running.");
        };
        let mut answer = card_line(card);
        if card.latest_summary.is_none() {
            answer.push_str(" — no inbox summary yet");
        }
        if !card.recent_dispatches.is_empty() {
            answer.push_str(&format!("; recent: {}", card.recent_dispatches.join(" | ")));
        }
        return answer;
    }
    let waiting_only = text.to_lowercase().contains("waiting");
    let listed: Vec<String> = cards
        .iter()
        .filter(|card| !waiting_only || card.state == "waiting")
        .take(GLOBAL_LIMIT)
        .map(card_line)
        .collect();
    match (listed.len(), waiting_only) {
        (0, true) => "No agent is waiting on you.".to_owned(),
        (0, false) => "No agents are running.".to_owned(),
        _ => listed.join("\n"),
    }
}

/// The Q&A fork's first message: the question, framed as research on the fork's own copy.
pub fn qa_prompt(id: DispatchId, text: &str) -> String {
    format!(
        "[via dispatch #{id}] The operator forked your session to ask a question while you work. \
         Research it here (read files, run tests or subagents as needed) without changing the \
         original task's code unless asked, and answer concisely.\n\n{text}"
    )
}

/// Tier 1: forks `parent` with the question.
pub fn start_qa(
    tx: &dyn Tx,
    id: DispatchId,
    parent: &AgentInfo,
    text: &str,
    now: f64,
) -> Result<ForkThread> {
    forking::start_fork(tx, ForkKind::Qa, id, parent, &qa_prompt(id, text), now)
}

/// The parent has moved since the fork: its activity stamp passed the one recorded.
pub fn parent_updated(fork: &ForkThread, parent: &AgentInfo) -> bool {
    match (parent.last_activity_at, fork.parent_activity_at) {
        (Some(now), Some(then)) => now > then,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

fn fork_of(thread: &Thread) -> Result<&ForkThread> {
    thread
        .fork
        .as_ref()
        .ok_or_else(|| Error::failed(format!("#{} has no fork", thread.id)))
}

/// The thread's fork agent, refused when it has ended or is gone: a follow-up or a promotion
/// needs a live conversation.
fn running_fork(tx: &dyn Tx, thread: &Thread, fork: &ForkThread) -> Result<AgentInfo> {
    match tx.agent(&fork.fork_agent)? {
        Some(agent) if agent.state != LlmEngineState::Ended => Ok(agent),
        _ => Err(Error::failed(format!(
            "#{}: fork {} has ended; ask again to open a new one: tx dispatch '? @{} …'",
            thread.id, fork.fork_agent, fork.parent_agent
        ))),
    }
}

/// `tx dispatch followup <id> -- <text>`: typed into the thread's fork; the thread waits for
/// that turn again.
pub fn followup(
    store: &Store,
    tx: &dyn Tx,
    id: DispatchId,
    text: &str,
    now: f64,
) -> Result<Thread> {
    let thread = store.thread(id)?;
    let fork = fork_of(&thread)?;
    running_fork(tx, &thread, fork)?;
    tx.send(&fork.fork_agent, &format!("[via dispatch #{id}] {text}"))?;
    store.update_thread(id, now, |thread| {
        let fork = thread.fork.as_mut().expect("checked above");
        fork.turn = forking::new_turn(&fork.fork_agent, now);
        thread.status = match fork.kind {
            ForkKind::Qa => ThreadStatus::QaFork,
            ForkKind::Change => ThreadStatus::ChangeFork,
        };
    })
}

/// `tx dispatch promote <id>`: the Q&A fork becomes a change fork (tag `dispatch-change`, no idle
/// reaping), ready for `merge-fork` once it has committed.
pub fn promote(store: &Store, tx: &dyn Tx, id: DispatchId, now: f64) -> Result<Thread> {
    let thread = store.thread(id)?;
    let fork = fork_of(&thread)?;
    if fork.kind == ForkKind::Change {
        return Err(Error::failed(format!("#{id} is already a change fork")));
    }
    let agent = running_fork(tx, &thread, fork)?;
    let tags: Vec<String> = agent
        .tags
        .into_iter()
        .filter(|tag| tag != ForkKind::Qa.tag())
        .chain([ForkKind::Change.tag().to_owned()])
        .collect();
    tx.set_tags(&fork.fork_agent, tags)?;
    store.update_thread(id, now, |thread| {
        let fork = thread.fork.as_mut().expect("checked above");
        fork.kind = ForkKind::Change;
        fork.promoted = true;
        thread.status = ThreadStatus::ChangeFork;
    })
}

/// `tx dispatch close-thread <id>`: stops the thread's fork or job when it still runs, and
/// closes it. Closing a proposal (confirming, approval, asking) is logged as "not wanted".
pub fn close_thread(store: &Store, tx: &dyn Tx, id: DispatchId, now: f64) -> Result<Thread> {
    let thread = store.thread(id)?;
    let agent = match (&thread.fork, &thread.job, thread.status) {
        (Some(fork), _, _) => Some(fork.fork_agent.clone()),
        (None, Some(job), ThreadStatus::Running) => Some(job.agent.clone()),
        _ => None,
    };
    if let Some(agent) = agent
        && let Some(info) = tx.agent(&agent)?
        && info.state != LlmEngineState::Ended
    {
        tx.stop(&agent)?;
    }
    if matches!(
        thread.status,
        ThreadStatus::Confirming | ThreadStatus::AwaitingApproval | ThreadStatus::Asking
    ) {
        store.append_ledger(&LedgerEntry::Correction {
            id,
            at: now,
            correction: Correction::Close,
        })?;
    }
    let closed = store.update_thread(id, now, |thread| thread.status = ThreadStatus::Closed)?;
    tx.inbox_resolve(id);
    Ok(closed)
}

/// Stops unpromoted Q&A forks idle for `ttl_mins` (their answer read or not) and closes their
/// threads; the ids closed.
pub fn reap_idle(store: &Store, tx: &dyn Tx, ttl_mins: u64, now: f64) -> Result<Vec<DispatchId>> {
    let mut reaped = Vec::new();
    for thread in store.threads()?.into_values() {
        let Some(fork) = &thread.fork else { continue };
        if fork.kind != ForkKind::Qa
            || !matches!(thread.status, ThreadStatus::QaFork | ThreadStatus::Answered)
        {
            continue;
        }
        let Some(agent) = tx.agent(&fork.fork_agent)? else {
            continue;
        };
        let idle_since = agent.last_activity_at.unwrap_or(agent.created_at);
        if agent.state == LlmEngineState::Idle && now - idle_since >= (ttl_mins * 60) as f64 {
            tx.stop(&fork.fork_agent)?;
            store.update_thread(thread.id, now, |thread| {
                thread.status = ThreadStatus::Closed;
                thread
                    .answer
                    .get_or_insert_with(|| "closed after its idle TTL".to_owned());
            })?;
            reaped.push(thread.id);
        }
    }
    Ok(reaped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(name: &str, state: &str, summary: Option<&str>) -> AgentCard {
        AgentCard {
            name: name.to_owned(),
            project: "backend".to_owned(),
            branch: Some("fix/rate-limiter".to_owned()),
            tags: vec![],
            state: state.to_owned(),
            latest_summary: summary.map(str::to_owned),
            recent_dispatches: vec!["add jitter".to_owned()],
            checkout: None,
        }
    }

    #[test]
    fn tier0_answers_about_one_agent_or_all() {
        let cards = [
            card("alpha", "idle", Some("6 regression tests passing")),
            card("beta", "waiting", None),
        ];
        assert_eq!(
            tier0_answer("what's alpha doing", Some("alpha"), &cards),
            "alpha: idle on fix/rate-limiter (backend) — 6 regression tests passing; recent: add jitter"
        );
        assert_eq!(
            tier0_answer("?", Some("gamma"), &cards),
            "gamma is not running."
        );
        let waiting = tier0_answer("which agents are waiting on me", None, &cards);
        assert!(waiting.starts_with("beta: waiting"));
        assert!(!waiting.contains("alpha"));
        assert_eq!(tier0_answer("overview", None, &cards).lines().count(), 2);
        assert_eq!(
            tier0_answer("overview", None, &[]),
            "No agents are running."
        );
    }
}
