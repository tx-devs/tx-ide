//! Offline replay of `decisions.jsonl` (`tx dispatch eval <file>`): every classifier decision is
//! decided again with today's [`policy`] table, and scored against what the operator did.
//!
//! Labels come from corrections. `confirm`: the logged proposal was right. `redirect <agent>`:
//! the right target was that agent. `close`: nothing should have happened. A decision with no
//! correction counts as right when it was carried out unshadowed (nobody objected). A shadowed
//! one is unlabelled: it was neither confirmed nor corrected.
//!
//! - auto-route precision: the replayed auto-writes (`forward`, `ide-chore`) that match their
//!   label, over the labelled ones;
//! - ask rate: replayed asks (including the duplicate guard) over all classifier decisions;
//! - confusion: `<replayed outcome> → <label>` counts.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::route::policy::{self, Outcome};
use crate::types::{Action, Correction, DispatchId, LedgerEntry, Stage};

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Report {
    /// Every decision in the ledger.
    pub decisions: usize,
    /// Settled by the pre-router; not replayed.
    pub deterministic: usize,
    pub replayed: usize,
    pub auto_routes: usize,
    pub labelled_auto_routes: usize,
    pub correct_auto_routes: usize,
    /// `correct / labelled` auto-routes; `None` with none labelled.
    pub precision: Option<f64>,
    pub asks: usize,
    pub ask_rate: Option<f64>,
    pub reads: usize,
    pub spawns: usize,
    pub confusion: BTreeMap<String, usize>,
}

/// What the operator wanted, for one decision.
#[derive(Clone, Debug, PartialEq)]
enum Label {
    Target(String),
    /// The logged action was right (an IDE chore, a read…), whatever its target.
    Accepted,
    Nothing,
}

fn logged_target(action: &Action) -> Option<&str> {
    match action {
        Action::Forward { target } => Some(target),
        Action::Read { target, .. } => target.as_deref(),
        _ => None,
    }
}

fn outcome_name(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Read { .. } => "read",
        Outcome::IdeChore => "ide-chore",
        Outcome::Forward { .. } => "forward",
        Outcome::Ask { .. } => "ask",
        Outcome::AskDuplicate { .. } => "ask-duplicate",
        Outcome::Spawn { .. } => "spawn",
    }
}

pub fn replay(entries: &[LedgerEntry]) -> Report {
    let mut corrections: BTreeMap<DispatchId, Correction> = BTreeMap::new();
    for entry in entries {
        if let LedgerEntry::Correction { id, correction, .. } = entry {
            corrections.insert(*id, correction.clone());
        }
    }
    let mut report = Report::default();
    for entry in entries {
        let LedgerEntry::Decision {
            id,
            decision,
            shadowed,
            ..
        } = entry
        else {
            continue;
        };
        report.decisions += 1;
        let Some(classification) = &decision.classification else {
            report.deterministic += 1;
            continue;
        };
        if decision.stage == Stage::Prerouter {
            report.deterministic += 1;
            continue;
        }
        report.replayed += 1;
        let label = match corrections.get(id) {
            Some(Correction::Confirm) => Some(match logged_target(&decision.action) {
                Some(target) => Label::Target(target.to_owned()),
                None => Label::Accepted,
            }),
            Some(Correction::Redirect { target }) => Some(Label::Target(target.clone())),
            Some(Correction::Close) => Some(Label::Nothing),
            None if !shadowed => Some(match logged_target(&decision.action) {
                Some(target) => Label::Target(target.to_owned()),
                None => Label::Accepted,
            }),
            None => None,
        };
        let outcome =
            policy::decide(classification, decision.rule.starts_with("! shortcut")).outcome;
        let label_name = match &label {
            Some(Label::Target(target)) => format!("target {target}"),
            Some(Label::Accepted) => "accepted".to_owned(),
            Some(Label::Nothing) => "nothing".to_owned(),
            None => "unlabelled".to_owned(),
        };
        *report
            .confusion
            .entry(format!("{} → {label_name}", outcome_name(&outcome)))
            .or_default() += 1;
        match &outcome {
            Outcome::Forward { target } => {
                report.auto_routes += 1;
                match &label {
                    Some(Label::Target(wanted)) => {
                        report.labelled_auto_routes += 1;
                        report.correct_auto_routes += usize::from(wanted == target);
                    }
                    Some(Label::Nothing) => report.labelled_auto_routes += 1,
                    Some(Label::Accepted) | None => {}
                }
            }
            Outcome::IdeChore => {
                report.auto_routes += 1;
                match &label {
                    Some(Label::Accepted) => {
                        report.labelled_auto_routes += 1;
                        report.correct_auto_routes += 1;
                    }
                    Some(_) => report.labelled_auto_routes += 1,
                    None => {}
                }
            }
            Outcome::Ask { .. } | Outcome::AskDuplicate { .. } => report.asks += 1,
            Outcome::Read { .. } => report.reads += 1,
            Outcome::Spawn { .. } => report.spawns += 1,
        }
    }
    report.precision = (report.labelled_auto_routes > 0)
        .then(|| report.correct_auto_routes as f64 / report.labelled_auto_routes as f64);
    report.ask_rate = (report.replayed > 0).then(|| report.asks as f64 / report.replayed as f64);
    report
}

/// The report for people.
pub fn render(report: &Report) -> String {
    let percent =
        |value: Option<f64>| value.map_or("-".to_owned(), |value| format!("{:.1}%", value * 100.0));
    let mut text = format!(
        "decisions {}  (deterministic {}, replayed {})\n\
         auto-routes {}  labelled {}  correct {}  precision {}\n\
         asks {}  ask rate {}  reads {}  spawns {}\n",
        report.decisions,
        report.deterministic,
        report.replayed,
        report.auto_routes,
        report.labelled_auto_routes,
        report.correct_auto_routes,
        percent(report.precision),
        report.asks,
        percent(report.ask_rate),
        report.reads,
        report.spawns,
    );
    if !report.confusion.is_empty() {
        text.push_str("confusion:\n");
        for (pair, count) in &report.confusion {
            text.push_str(&format!("  {count:>4}  {pair}\n"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Classification, ClassifierKind, Decision};

    fn classification(is_read: f64, action: &str, targets: &[(&str, f64)]) -> Classification {
        let mut actions: BTreeMap<String, f64> = crate::route::jev::ACTIONS
            .iter()
            .map(|action| ((*action).to_owned(), 0.01))
            .collect();
        actions.insert(action.to_owned(), 0.97);
        Classification {
            classifier: ClassifierKind::Jev,
            is_read,
            action: actions,
            target: targets
                .iter()
                .map(|(key, value)| ((*key).to_owned(), *value))
                .collect(),
            spawn_project: [("UNKNOWN".to_owned(), 1.0)].into(),
            spawn_effort: 1.0,
        }
    }

    fn decision(
        id: DispatchId,
        action: Action,
        classification: Option<Classification>,
        shadowed: bool,
    ) -> LedgerEntry {
        LedgerEntry::Decision {
            id,
            at: id as f64,
            line: format!("line {id}"),
            cards: vec![],
            sticky: None,
            decision: Decision {
                stage: if classification.is_some() {
                    Stage::Classifier
                } else {
                    Stage::Prerouter
                },
                action,
                rule: String::new(),
                classification,
            },
            shadowed,
        }
    }

    fn correction(id: DispatchId, correction: Correction) -> LedgerEntry {
        LedgerEntry::Correction {
            id,
            at: 100.0,
            correction,
        }
    }

    #[test]
    fn replay_scores_precision_ask_rate_and_confusion() {
        let alpha = || Action::Forward {
            target: "alpha".to_owned(),
        };
        let sure_alpha =
            || classification(0.02, "existing_agent", &[("alpha", 0.96), ("NONE", 0.04)]);
        let entries = vec![
            // 1: confirmed auto-route → correct.
            decision(1, alpha(), Some(sure_alpha()), true),
            correction(1, Correction::Confirm),
            // 2: redirected to beta → wrong.
            decision(2, alpha(), Some(sure_alpha()), true),
            correction(
                2,
                Correction::Redirect {
                    target: "beta".to_owned(),
                },
            ),
            // 3: shadowed, never answered → unlabelled.
            decision(3, alpha(), Some(sure_alpha()), true),
            // 4: an ask.
            decision(
                4,
                Action::Ask {
                    question: String::new(),
                    candidates: vec![],
                },
                Some(classification(
                    0.02,
                    "existing_agent",
                    &[("alpha", 0.6), ("beta", 0.4)],
                )),
                false,
            ),
            // 5: deterministic (@alpha), not replayed.
            decision(5, alpha(), None, false),
            // 6: unshadowed and uncorrected → assumed right.
            decision(6, alpha(), Some(sure_alpha()), false),
        ];
        let report = replay(&entries);
        assert_eq!(report.decisions, 6);
        assert_eq!(report.deterministic, 1);
        assert_eq!(report.replayed, 5);
        assert_eq!(report.auto_routes, 4, "1, 2, 3 and 6 forward; 4 asks");
        assert_eq!(report.labelled_auto_routes, 3);
        assert_eq!(report.correct_auto_routes, 2);
        assert_eq!(report.precision, Some(2.0 / 3.0));
        assert_eq!(report.asks, 1);
        assert_eq!(report.ask_rate, Some(0.2));
        assert_eq!(report.confusion["forward → target beta"], 1);
        assert_eq!(report.confusion["forward → unlabelled"], 1);
        assert!(render(&report).contains("precision 66.7%"));
    }

    #[test]
    fn replay_uses_todays_thresholds() {
        // Logged as a forward when the gate was looser; today's table asks.
        let entries = vec![decision(
            1,
            Action::Forward {
                target: "alpha".to_owned(),
            },
            Some(classification(
                0.02,
                "existing_agent",
                &[("alpha", 0.85), ("NONE", 0.15)],
            )),
            false,
        )];
        let report = replay(&entries);
        assert_eq!(report.auto_routes, 0);
        assert_eq!(report.asks, 1);
        assert_eq!(report.precision, None);
    }
}
