//! What Q&A forks (`ask`) and change forks (`fork_merge`) share: starting a `tx fork` with its
//! `base_sha`, and telling when an agent's turn is over.

use crate::Result;
use crate::git;
use crate::tx::{AgentInfo, Tx};
use crate::types::{AgentTurn, DispatchId, ForkKind, ForkThread};
use tx_core::state::LlmEngineState;

/// A fresh fork or agent goes `idle` about 0.25 s after it starts, before its turn: a state move
/// later than this after the baseline is the real turn.
pub const EARLY_IDLE_GRACE: f64 = 1.0;

/// `<parent>-qa-<id>` / `<parent>-change-<id>`.
pub fn fork_name(parent: &str, kind: ForkKind, id: DispatchId) -> String {
    let word = match kind {
        ForkKind::Qa => "qa",
        ForkKind::Change => "change",
    };
    format!("{parent}-{word}-{id}")
}

/// `tx fork <parent> --tag <kind's tag> --prompt <prompt>`, recording the parent worktree's
/// `HEAD` (the fork starts at the parent's committed `HEAD`) and its last activity.
pub fn start_fork(
    tx: &dyn Tx,
    kind: ForkKind,
    id: DispatchId,
    parent: &AgentInfo,
    prompt: &str,
    now: f64,
) -> Result<ForkThread> {
    let base_sha = git::head(&parent.working_directory)?;
    let fork = tx.fork(
        &parent.name,
        &fork_name(&parent.name, kind, id),
        kind.tag(),
        prompt,
    )?;
    Ok(ForkThread {
        dispatch_id: id,
        kind,
        fork_agent: fork.name.clone(),
        parent_agent: parent.name.clone(),
        parent_activity_at: parent.last_activity_at,
        parent_updated: false,
        base_sha,
        promoted: false,
        turn: AgentTurn {
            agent: fork.name,
            baseline: fork.created_at.max(now) + EARLY_IDLE_GRACE,
            seen_working: false,
            done_at: None,
        },
        created_at: now,
    })
}

/// A turn of `turn.agent` that starts now: a follow-up sent to it.
pub fn new_turn(agent: &str, now: f64) -> AgentTurn {
    AgentTurn {
        agent: agent.to_owned(),
        baseline: now,
        seen_working: false,
        done_at: None,
    }
}

/// Where an awaited turn stands after one look at its agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// Not over yet, or already reported.
    Pending,
    /// Over: the agent is idle after its turn.
    Finished,
    /// The agent ended (or its record is gone) before the turn was seen over.
    Ended,
}

/// Folds what `agent` shows now into `turn`. Finished: idle, and seen working or its state last
/// moved after the baseline. Ended: the agent ended or vanished first. Either is reported once
/// (`done_at` is set).
pub fn observe(turn: &mut AgentTurn, agent: Option<&AgentInfo>, now: f64) -> Progress {
    if turn.done_at.is_some() {
        return Progress::Pending;
    }
    let progress = match agent {
        None => Progress::Ended,
        Some(agent) => match agent.state {
            LlmEngineState::Working => {
                turn.seen_working = true;
                Progress::Pending
            }
            LlmEngineState::Starting => Progress::Pending,
            LlmEngineState::Ended => Progress::Ended,
            LlmEngineState::Idle
                if turn.seen_working
                    || agent
                        .last_activity_at
                        .is_some_and(|moved| moved > turn.baseline) =>
            {
                Progress::Finished
            }
            LlmEngineState::Idle => Progress::Pending,
        },
    };
    if progress != Progress::Pending {
        turn.done_at = Some(now);
    }
    progress
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn agent(state: LlmEngineState, last_activity_at: Option<f64>) -> AgentInfo {
        AgentInfo {
            id: "id".to_owned(),
            name: "alpha-qa-1".to_owned(),
            state,
            idle_reason: None,
            working_directory: PathBuf::from("/tmp"),
            tags: vec![],
            parent_id: None,
            created_at: 100.0,
            last_activity_at,
            engine: "claude".to_owned(),
            model: None,
        }
    }

    #[test]
    fn the_early_idle_is_not_the_end_of_the_turn() {
        let mut turn = new_turn("alpha-qa-1", 100.0 + EARLY_IDLE_GRACE);
        let idle_early = agent(LlmEngineState::Idle, Some(100.25));
        assert_eq!(
            observe(&mut turn, Some(&idle_early), 100.3),
            Progress::Pending
        );
        let working = agent(LlmEngineState::Working, Some(100.5));
        assert_eq!(observe(&mut turn, Some(&working), 100.6), Progress::Pending);
        let idle = agent(LlmEngineState::Idle, Some(101.7));
        assert_eq!(observe(&mut turn, Some(&idle), 101.8), Progress::Finished);
        assert_eq!(turn.done_at, Some(101.8));
        assert_eq!(
            observe(&mut turn, Some(&idle), 102.0),
            Progress::Pending,
            "reported once"
        );
    }

    #[test]
    fn a_working_phase_missed_between_polls_is_read_from_the_activity_stamp() {
        let mut turn = new_turn("alpha-qa-1", 101.0);
        let idle = agent(LlmEngineState::Idle, Some(104.0));
        assert_eq!(observe(&mut turn, Some(&idle), 105.0), Progress::Finished);
    }

    #[test]
    fn an_agent_that_ends_or_vanishes_first_is_ended_not_finished() {
        let mut turn = new_turn("alpha-qa-1", 101.0);
        let ended = agent(LlmEngineState::Ended, None);
        assert_eq!(observe(&mut turn, Some(&ended), 105.0), Progress::Ended);
        assert_eq!(
            observe(&mut turn, Some(&ended), 106.0),
            Progress::Pending,
            "reported once"
        );
        let mut gone = new_turn("alpha-qa-1", 101.0);
        assert_eq!(observe(&mut gone, None, 105.0), Progress::Ended);
    }
}
