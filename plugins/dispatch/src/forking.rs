//! What Q&A forks (`ask`) and change forks (`fork_merge`) share: starting a `tx fork` with its
//! `base_sha`, and telling when an agent's turn is over.

use crate::Result;
use crate::git;
use crate::tx::{AgentInfo, Tx};
use crate::types::{AgentTurn, DispatchId, ForkKind, ForkThread};
use tx_core::state::LlmEngineState;

/// A fresh fork or agent goes `idle` shortly after it starts, before its turn: activity before
/// `created_at + EARLY_IDLE_GRACE` is always startup noise.
pub const EARLY_IDLE_GRACE: f64 = 1.0;

/// How long past `baseline` an `Idle` agent that was never seen `Working` and has no transcript
/// reply must wait before its turn counts as finished. Covers slow cold-start `starting → idle`
/// transitions (1–10 s) before the agent actually begins working.
pub const FALLBACK_IDLE_GRACE: f64 = 15.0;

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

/// Folds what `agent` shows now into `turn`. Finished: idle after `seen_working`, OR (when a
/// fast `Working` phase was missed between polls) its state moved past `baseline` and either a
/// non-empty reply is already in the transcript (`has_reply`) or it moved past
/// `baseline + FALLBACK_IDLE_GRACE`. Ended: the agent ended or vanished first. Either is reported
/// once (`done_at` is set).
pub fn observe(
    turn: &mut AgentTurn,
    agent: Option<&AgentInfo>,
    has_reply: bool,
    now: f64,
) -> Progress {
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
            LlmEngineState::Idle if turn.seen_working => Progress::Finished,
            LlmEngineState::Idle
                if agent.last_activity_at.is_some_and(|moved| {
                    (has_reply && moved > turn.baseline)
                        || moved > turn.baseline + FALLBACK_IDLE_GRACE
                }) =>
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
            observe(&mut turn, Some(&idle_early), false, 100.3),
            Progress::Pending
        );
        let working = agent(LlmEngineState::Working, Some(100.5));
        assert_eq!(
            observe(&mut turn, Some(&working), false, 100.6),
            Progress::Pending
        );
        let idle = agent(LlmEngineState::Idle, Some(101.7));
        assert_eq!(
            observe(&mut turn, Some(&idle), false, 101.8),
            Progress::Finished
        );
        assert_eq!(turn.done_at, Some(101.8));
        assert_eq!(
            observe(&mut turn, Some(&idle), false, 102.0),
            Progress::Pending,
            "reported once"
        );
    }

    #[test]
    fn startup_idle_at_2_5s_without_seen_working_does_not_finish_early() {
        let mut turn = new_turn("dispatch-ask-1", 100.0 + EARLY_IDLE_GRACE);
        let startup_idle = agent(LlmEngineState::Idle, Some(102.5));
        assert_eq!(
            observe(&mut turn, Some(&startup_idle), false, 102.6),
            Progress::Pending
        );
        assert_eq!(turn.done_at, None);
        // Even several seconds later while still on the startup-idle timestamp, stay pending.
        assert_eq!(
            observe(&mut turn, Some(&startup_idle), false, 108.0),
            Progress::Pending
        );
        assert_eq!(turn.done_at, None);
        // Once the real turn starts working and returns to idle, finish immediately.
        let working = agent(LlmEngineState::Working, Some(109.0));
        assert_eq!(
            observe(&mut turn, Some(&working), false, 109.1),
            Progress::Pending
        );
        assert!(turn.seen_working);
        let finished = agent(LlmEngineState::Idle, Some(111.0));
        assert_eq!(
            observe(&mut turn, Some(&finished), false, 111.1),
            Progress::Finished
        );
        assert_eq!(turn.done_at, Some(111.1));
    }

    #[test]
    fn a_working_phase_missed_between_polls_requires_a_reply_or_the_fallback_grace() {
        let mut turn = new_turn("alpha-qa-1", 101.0);
        let idle = agent(LlmEngineState::Idle, Some(104.0));
        assert_eq!(
            observe(&mut turn, Some(&idle), false, 105.0),
            Progress::Pending,
            "no reply and still within FALLBACK_IDLE_GRACE"
        );
        assert_eq!(
            observe(&mut turn, Some(&idle), true, 105.5),
            Progress::Finished,
            "non-empty transcript reply confirms the fast turn"
        );

        let mut silent = new_turn("alpha-qa-1", 101.0);
        let late_idle = agent(
            LlmEngineState::Idle,
            Some(101.0 + FALLBACK_IDLE_GRACE + 0.5),
        );
        assert_eq!(
            observe(&mut silent, Some(&late_idle), false, 120.0),
            Progress::Finished,
            "generous grace window still settles a silent turn"
        );
    }

    #[test]
    fn an_agent_that_ends_or_vanishes_first_is_ended_not_finished() {
        let mut turn = new_turn("alpha-qa-1", 101.0);
        let ended = agent(LlmEngineState::Ended, None);
        assert_eq!(
            observe(&mut turn, Some(&ended), false, 105.0),
            Progress::Ended
        );
        assert_eq!(
            observe(&mut turn, Some(&ended), false, 106.0),
            Progress::Pending,
            "reported once"
        );
        let mut gone = new_turn("alpha-qa-1", 101.0);
        assert_eq!(observe(&mut gone, None, false, 105.0), Progress::Ended);
    }
}
