//! The calibrated policy table (217813c2 §7.3, ac2d3efe §5C.1): plain gates on the classifier's
//! probabilities, checked in order, first match wins.
//!
//! 1. Read first: `p(is_read) >= 0.30` → read; on `target` when it is not `NONE` and
//!    `p(target) >= 0.70`, else across all agents.
//! 2. IDE chore: top action `ide_chore` with `p >= 0.85`.
//! 3. Forward: top action `existing_agent` and top target not `NONE`; auto only when
//!    `p(action) >= 0.85`, `p(target) >= 0.90` and `p(target) - p(second) >= 0.50`; else ask with
//!    the top two.
//! 4. Spawn: top action `new_agent`. Any existing agent at `p >= 0.25` blocks it (duplicate guard,
//!    ask); otherwise a spawn proposal, which always waits for approval (D5).
//! 5. Anything else: ask. Never guess.
//!
//! Confirm-first is not here: the worker holds every `forward` (typed in, or a fork of a busy
//! agent) and `ide-chore`, whichever stage picked it, while `confirm_first` is on.

use std::collections::BTreeMap;

use crate::route::jev::{NONE, UNKNOWN};
use crate::types::{Candidate, Classification};

pub const READ_GATE: f64 = 0.30;
pub const READ_TARGET_GATE: f64 = 0.70;
pub const IDE_CHORE_GATE: f64 = 0.85;
pub const ACTION_GATE: f64 = 0.85;
pub const TARGET_GATE: f64 = 0.90;
pub const MARGIN_GATE: f64 = 0.50;
pub const DUPLICATE_GUARD: f64 = 0.25;
/// A margin is a difference of two probabilities: `0.90 - 0.40` must meet a `0.50` gate.
const MARGIN_TOLERANCE: f64 = 1e-9;

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Read { target: Option<String> },
    IdeChore,
    Forward { target: String },
    Ask { candidates: Vec<Candidate> },
    AskDuplicate { existing: Candidate },
    Spawn { project: Option<String> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub outcome: Outcome,
    /// The gate that decided, with its numbers.
    pub rule: String,
}

/// Options best first; ties by name, so the order is stable.
pub fn ranked(probabilities: &BTreeMap<String, f64>) -> Vec<(String, f64)> {
    let mut ranked: Vec<(String, f64)> = probabilities
        .iter()
        .map(|(option, probability)| (option.clone(), *probability))
        .collect();
    ranked.sort_by(|left, right| right.1.total_cmp(&left.1));
    ranked
}

/// The best agents (never `NONE`), at most two.
fn top_agents(classification: &Classification) -> Vec<Candidate> {
    ranked(&classification.target)
        .into_iter()
        .filter(|(agent, _)| agent != NONE)
        .take(2)
        .map(|(agent, probability)| Candidate { agent, probability })
        .collect()
}

fn ask(classification: &Classification, rule: String) -> Verdict {
    Verdict {
        outcome: Outcome::Ask {
            candidates: top_agents(classification),
        },
        rule,
    }
}

/// The table over one classification. `force_write` (the `!` shortcut) skips the read gate.
pub fn decide(classification: &Classification, force_write: bool) -> Verdict {
    let targets = ranked(&classification.target);
    let (top_target, p_target) = targets
        .first()
        .cloned()
        .unwrap_or_else(|| (NONE.to_owned(), 1.0));
    let p_second = targets.get(1).map_or(0.0, |(_, probability)| *probability);

    if !force_write && classification.is_read >= READ_GATE {
        let target = (top_target != NONE && p_target >= READ_TARGET_GATE).then_some(top_target);
        let rule = match &target {
            Some(agent) => format!(
                "read: p(is_read) {:.2} >= {READ_GATE}; target {agent} p {p_target:.2} >= {READ_TARGET_GATE}",
                classification.is_read
            ),
            None => format!(
                "read: p(is_read) {:.2} >= {READ_GATE}; no target >= {READ_TARGET_GATE}",
                classification.is_read
            ),
        };
        return Verdict {
            outcome: Outcome::Read { target },
            rule,
        };
    }

    let actions = ranked(&classification.action);
    let (action, p_action) = actions
        .first()
        .cloned()
        .unwrap_or_else(|| ("unclear".to_owned(), 1.0));

    if action == "ide_chore" && p_action >= IDE_CHORE_GATE {
        return Verdict {
            outcome: Outcome::IdeChore,
            rule: format!("ide chore: p {p_action:.2} >= {IDE_CHORE_GATE}"),
        };
    }

    if action == "existing_agent" && top_target != NONE {
        let margin = p_target - p_second;
        if p_action >= ACTION_GATE
            && p_target >= TARGET_GATE
            && margin + MARGIN_TOLERANCE >= MARGIN_GATE
        {
            return Verdict {
                outcome: Outcome::Forward {
                    target: top_target.clone(),
                },
                rule: format!(
                    "forward: p(action) {p_action:.2} >= {ACTION_GATE}, p({top_target}) {p_target:.2} >= {TARGET_GATE}, margin {margin:.2} >= {MARGIN_GATE}"
                ),
            };
        }
        return ask(
            classification,
            format!(
                "ask: forward gates not met (p(action) {p_action:.2}, p({top_target}) {p_target:.2}, margin {margin:.2})"
            ),
        );
    }

    if action == "new_agent" {
        if let Some((agent, probability)) = targets
            .iter()
            .find(|(agent, probability)| agent != NONE && *probability >= DUPLICATE_GUARD)
        {
            return Verdict {
                outcome: Outcome::AskDuplicate {
                    existing: Candidate {
                        agent: agent.clone(),
                        probability: *probability,
                    },
                },
                rule: format!(
                    "duplicate guard: {agent} p {probability:.2} >= {DUPLICATE_GUARD}; ask before spawning"
                ),
            };
        }
        let projects = ranked(&classification.spawn_project);
        let project = projects
            .first()
            .filter(|(project, _)| project != UNKNOWN)
            .map(|(project, _)| project.clone());
        return Verdict {
            outcome: Outcome::Spawn { project },
            rule: format!(
                "spawn: p(new_agent) {p_action:.2}; no existing agent >= {DUPLICATE_GUARD}; approval required"
            ),
        };
    }

    ask(
        classification,
        format!("ask: action {action} p {p_action:.2}, target {top_target} p {p_target:.2}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ClassifierKind;

    fn map(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), *value))
            .collect()
    }

    fn classification(
        is_read: f64,
        action: (&str, f64),
        targets: &[(&str, f64)],
    ) -> Classification {
        let rest = (1.0 - action.1) / 3.0;
        let mut actions = map(&[
            ("existing_agent", rest),
            ("new_agent", rest),
            ("ide_chore", rest),
            ("unclear", rest),
        ]);
        actions.insert(action.0.to_owned(), action.1);
        Classification {
            classifier: ClassifierKind::Jev,
            is_read,
            action: actions,
            target: map(targets),
            spawn_project: map(&[("backend", 0.95), ("UNKNOWN", 0.05)]),
            spawn_effort: 2.0,
        }
    }

    #[test]
    fn the_read_gate_is_at_030() {
        let targets = [("alpha", 0.96), ("NONE", 0.04)];
        let at = decide(
            &classification(0.30, ("existing_agent", 0.97), &targets),
            false,
        );
        assert_eq!(
            at.outcome,
            Outcome::Read {
                target: Some("alpha".to_owned())
            }
        );
        let below = decide(
            &classification(0.29, ("existing_agent", 0.97), &targets),
            false,
        );
        assert_eq!(
            below.outcome,
            Outcome::Forward {
                target: "alpha".to_owned()
            }
        );
        let forced = decide(
            &classification(0.95, ("existing_agent", 0.97), &targets),
            true,
        );
        assert_eq!(
            forced.outcome,
            Outcome::Forward {
                target: "alpha".to_owned()
            },
            "! skips the read gate"
        );
    }

    #[test]
    fn a_read_targets_an_agent_only_at_070() {
        let weak = decide(
            &classification(
                0.9,
                ("existing_agent", 0.9),
                &[("alpha", 0.69), ("NONE", 0.31)],
            ),
            false,
        );
        assert_eq!(weak.outcome, Outcome::Read { target: None });
        let strong = decide(
            &classification(
                0.9,
                ("existing_agent", 0.9),
                &[("alpha", 0.70), ("NONE", 0.30)],
            ),
            false,
        );
        assert_eq!(
            strong.outcome,
            Outcome::Read {
                target: Some("alpha".to_owned())
            }
        );
        let none = decide(
            &classification(0.9, ("unclear", 0.9), &[("alpha", 0.1), ("NONE", 0.9)]),
            false,
        );
        assert_eq!(none.outcome, Outcome::Read { target: None });
    }

    #[test]
    fn the_ide_chore_gate_is_at_085() {
        let targets = [("alpha", 0.1), ("NONE", 0.9)];
        assert_eq!(
            decide(&classification(0.05, ("ide_chore", 0.85), &targets), false).outcome,
            Outcome::IdeChore
        );
        assert!(matches!(
            decide(&classification(0.05, ("ide_chore", 0.84), &targets), false).outcome,
            Outcome::Ask { .. }
        ));
    }

    #[test]
    fn a_forward_needs_all_three_gates() {
        let pass = classification(
            0.03,
            ("existing_agent", 0.85),
            &[("alpha", 0.90), ("beta", 0.40), ("NONE", 0.0)],
        );
        // margin 0.50 exactly
        assert_eq!(
            decide(&pass, false).outcome,
            Outcome::Forward {
                target: "alpha".to_owned()
            }
        );
        for failing in [
            classification(
                0.03,
                ("existing_agent", 0.84),
                &[("alpha", 0.95), ("NONE", 0.05)],
            ),
            classification(
                0.03,
                ("existing_agent", 0.97),
                &[("alpha", 0.89), ("NONE", 0.11)],
            ),
            classification(
                0.03,
                ("existing_agent", 0.97),
                &[("alpha", 0.90), ("beta", 0.41), ("NONE", 0.0)],
            ),
        ] {
            let verdict = decide(&failing, false);
            let Outcome::Ask { candidates } = verdict.outcome else {
                panic!("{failing:?} should ask, got {verdict:?}");
            };
            assert_eq!(candidates[0].agent, "alpha");
        }
    }

    #[test]
    fn an_ambiguous_write_asks_with_the_top_two() {
        let verdict = decide(
            &classification(
                0.04,
                ("existing_agent", 0.93),
                &[
                    ("auth-refactor", 0.62),
                    ("login-tests", 0.31),
                    ("NONE", 0.07),
                ],
            ),
            false,
        );
        assert_eq!(
            verdict.outcome,
            Outcome::Ask {
                candidates: vec![
                    Candidate {
                        agent: "auth-refactor".to_owned(),
                        probability: 0.62
                    },
                    Candidate {
                        agent: "login-tests".to_owned(),
                        probability: 0.31
                    },
                ]
            }
        );
        assert!(verdict.rule.starts_with("ask:"));
        // existing_agent but NONE on top: ask too.
        let unmatched = decide(
            &classification(
                0.04,
                ("existing_agent", 0.93),
                &[("alpha", 0.2), ("NONE", 0.8)],
            ),
            false,
        );
        assert!(matches!(unmatched.outcome, Outcome::Ask { .. }));
    }

    #[test]
    fn the_duplicate_guard_is_at_025() {
        let blocked = decide(
            &classification(
                0.02,
                ("new_agent", 0.95),
                &[("search-perf", 0.25), ("NONE", 0.75)],
            ),
            false,
        );
        assert!(
            matches!(blocked.outcome, Outcome::AskDuplicate { ref existing } if existing.agent == "search-perf")
        );
        let clean = decide(
            &classification(
                0.02,
                ("new_agent", 0.95),
                &[("search-perf", 0.24), ("NONE", 0.76)],
            ),
            false,
        );
        assert_eq!(
            clean.outcome,
            Outcome::Spawn {
                project: Some("backend".to_owned())
            }
        );
        let mut unknown = classification(0.02, ("new_agent", 0.95), &[("NONE", 1.0)]);
        unknown.spawn_project = map(&[("backend", 0.1), ("UNKNOWN", 0.9)]);
        assert_eq!(
            decide(&unknown, false).outcome,
            Outcome::Spawn { project: None }
        );
    }

    #[test]
    fn anything_else_asks() {
        let verdict = decide(
            &classification(0.1, ("unclear", 0.8), &[("alpha", 0.5), ("NONE", 0.5)]),
            false,
        );
        assert!(matches!(verdict.outcome, Outcome::Ask { .. }));
    }
}
