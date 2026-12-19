//! The pure, stateless decision engine: one line, the live Agent Cards and a classifier in, a
//! [`Decision`] out. Nothing here touches agents; [`crate::worker`] carries decisions out.
//!
//! The pre-router settles structurally certain lines without the network. The rest go through
//! the classifier and the calibrated [`policy`] table. A line with a locked target still asks
//! the classifier one thing, read or write (`p(is_read) >= 0.30` → read). A classifier failure
//! asks the operator rather than guessing.

pub mod cards;
pub mod classifier;
pub mod eval;
pub mod jev;
pub mod policy;
pub mod prerouter;

use std::path::PathBuf;

use crate::route::classifier::{Classifier, ClassifierInput};
use crate::route::jev::StickyHint;
use crate::route::policy::{Outcome, READ_GATE};
use crate::route::prerouter::{Mode, PreRoute};
use crate::tx::InboxItem;
use crate::types::{
    Action, AgentCard, Candidate, Classification, Decision, DispatchId, Stage, Sticky,
};

/// A sticky target this fresh is `just now`; older, up to the TTL, `recent`.
const JUST_NOW_SECS: f64 = 15.0;

/// Words of a plain status question: Tier 0 answers it without forking.
const STATUS_WORDS: [&str; 12] = [
    "doing",
    "status",
    "progress",
    "waiting",
    "overview",
    "up to",
    "working on",
    "state",
    "which agents",
    "who is",
    "busy",
    "idle",
];

pub struct RouteInput<'a> {
    pub id: DispatchId,
    pub text: &'a str,
    pub inbox_item: Option<&'a str>,
    pub focus_envelope: Option<&'a str>,
    pub cwd: Option<&'a std::path::Path>,
    pub cards: &'a [AgentCard],
    pub inbox: &'a [InboxItem],
    /// The dispatch a `no, beta` redirects: the latest before this one.
    pub previous: Option<DispatchId>,
    pub sticky: Option<&'a Sticky>,
    pub sticky_ttl_secs: u64,
    pub now: f64,
}

/// The sticky target as the classifier may see it: dropped past the TTL (Jev does not compare
/// ages), else labelled by freshness.
pub fn sticky_hint(sticky: Option<&Sticky>, ttl_secs: u64, now: f64) -> Option<StickyHint> {
    let sticky = sticky?;
    let age = now - sticky.at;
    if age > ttl_secs as f64 {
        return None;
    }
    Some(StickyHint {
        agent: sticky.agent.clone(),
        freshness: if age <= JUST_NOW_SECS {
            "just now"
        } else {
            "recent"
        },
    })
}

/// A plain status question ("what's alpha doing?"), answered from what tx knows.
pub fn is_status_question(text: &str) -> bool {
    let lower = text.to_lowercase();
    STATUS_WORDS.iter().any(|word| lower.contains(word))
}

/// A name for a new agent from its task: up to three meaningful words, kebab-case.
pub fn spawn_name(text: &str, id: DispatchId) -> String {
    const FILLER: [&str; 14] = [
        "start", "new", "agent", "spin", "up", "create", "spawn", "another", "an", "a", "to",
        "for", "in", "that",
    ];
    let words: Vec<String> = classifier::tokens(text)
        .into_iter()
        .filter(|word| !FILLER.contains(&word.as_str()))
        .take(3)
        .collect();
    if words.is_empty() {
        return format!("dispatch-{id}");
    }
    let name: String = words.join("-").chars().take(32).collect();
    name.trim_end_matches('-').to_owned()
}

fn read_action(target: Option<String>, text: &str) -> Action {
    let tier1 = target.is_some() && !is_status_question(text);
    Action::Read { target, tier1 }
}

fn spawn_action(input: &RouteInput<'_>, text: &str, project: Option<String>) -> Action {
    let checkout = project.as_ref().and_then(|project| {
        input
            .cards
            .iter()
            .find(|card| &card.project == project)
            .and_then(|card| card.checkout.clone())
    });
    let cwd: Option<PathBuf> = checkout.or_else(|| input.cwd.map(PathBuf::from));
    Action::Spawn {
        name: spawn_name(text, input.id),
        project,
        cwd,
    }
}

fn ask(question: String, candidates: Vec<Candidate>, stage: Stage, rule: String) -> Decision {
    Decision {
        action: Action::Ask {
            question,
            candidates,
        },
        stage,
        rule,
        classification: None,
    }
}

/// The policy's outcome as an action.
fn outcome_action(input: &RouteInput<'_>, text: &str, outcome: Outcome) -> Action {
    match outcome {
        Outcome::Read { target } => read_action(target, text),
        Outcome::IdeChore => Action::IdeChore,
        Outcome::Forward { target } => Action::Forward { target },
        Outcome::Ask { candidates } => {
            let question = match candidates.as_slice() {
                [first, second, ..] => format!(
                    "#{}: send to {} ({:.0}%) or {} ({:.0}%)?",
                    input.id,
                    first.agent,
                    first.probability * 100.0,
                    second.agent,
                    second.probability * 100.0
                ),
                [only] => format!(
                    "#{}: send to {} ({:.0}%)?",
                    input.id,
                    only.agent,
                    only.probability * 100.0
                ),
                [] => format!("#{}: which agent should get this?", input.id),
            };
            Action::Ask {
                question,
                candidates,
            }
        }
        Outcome::AskDuplicate { existing } => Action::Ask {
            question: format!(
                "#{}: {} already works on this ({:.0}%) — send it there, or start a new agent?",
                input.id,
                existing.agent,
                existing.probability * 100.0
            ),
            candidates: vec![existing],
        },
        Outcome::Spawn { project } => spawn_action(input, text, project),
    }
}

/// The decision for one line.
pub fn route(input: &RouteInput<'_>, classifier: &dyn Classifier) -> Decision {
    let classify = |text: &str| -> Result<Classification, String> {
        let projects = cards::projects(input.cards);
        classifier.classify(&ClassifierInput {
            line: text,
            focus_envelope: input.focus_envelope,
            sticky: sticky_hint(input.sticky, input.sticky_ttl_secs, input.now),
            cards: input.cards,
            projects: &projects,
        })
    };
    match prerouter::preroute(input.text, input.inbox_item, input.cards, input.inbox) {
        PreRoute::Redirect { target } => match input.previous {
            Some(of) => Decision {
                action: Action::Redirect {
                    of,
                    target: target.clone(),
                },
                stage: Stage::Prerouter,
                rule: format!("redirect: #{of} → {target}"),
                classification: None,
            },
            None => ask(
                format!("#{}: nothing to redirect to {target}", input.id),
                vec![],
                Stage::Prerouter,
                "redirect with no earlier dispatch".to_owned(),
            ),
        },
        PreRoute::Locked {
            target,
            mode,
            text,
            rule,
        } => match mode {
            Some(Mode::Read) => Decision {
                action: read_action(Some(target), &text),
                stage: Stage::Prerouter,
                rule: format!("{rule}: read"),
                classification: None,
            },
            Some(Mode::Write) => Decision {
                action: Action::Forward { target },
                stage: Stage::Prerouter,
                rule: format!("{rule}: write"),
                classification: None,
            },
            Some(Mode::Spawn) => Decision {
                action: spawn_action(input, &text, None),
                stage: Stage::Prerouter,
                rule: format!("{rule}: /new"),
                classification: None,
            },
            None => match classify(&text) {
                Ok(classification) => {
                    let read = classification.is_read >= READ_GATE;
                    Decision {
                        action: if read {
                            read_action(Some(target), &text)
                        } else {
                            Action::Forward { target }
                        },
                        stage: Stage::Prerouter,
                        rule: format!(
                            "{rule}: p(is_read) {:.2} {} {READ_GATE}",
                            classification.is_read,
                            if read { ">=" } else { "<" }
                        ),
                        classification: Some(classification),
                    }
                }
                Err(error) => ask(
                    format!(
                        "#{}: read or change for {target}? (classifier failed: {error})",
                        input.id
                    ),
                    vec![Candidate {
                        agent: target,
                        probability: 1.0,
                    }],
                    Stage::Prerouter,
                    format!("{rule}: classifier failed"),
                ),
            },
        },
        PreRoute::Shortcut { mode, text } => match (mode, classify(&text)) {
            (Mode::Spawn, classified) => {
                let classification = classified.ok();
                let project = classification.as_ref().and_then(|classification| {
                    policy::ranked(&classification.spawn_project)
                        .into_iter()
                        .next()
                        .filter(|(project, _)| project != jev::UNKNOWN)
                        .map(|(project, _)| project)
                });
                Decision {
                    action: spawn_action(input, &text, project),
                    stage: Stage::Prerouter,
                    rule: "/new: spawn, approval required".to_owned(),
                    classification,
                }
            }
            (Mode::Read, Ok(classification)) => {
                let mut forced = classification.clone();
                forced.is_read = 1.0;
                let verdict = policy::decide(&forced, false);
                Decision {
                    action: outcome_action(input, &text, verdict.outcome),
                    stage: Stage::Prerouter,
                    rule: format!("? shortcut, {}", verdict.rule),
                    classification: Some(classification),
                }
            }
            (Mode::Read, Err(error)) => Decision {
                action: read_action(None, &text),
                stage: Stage::Prerouter,
                rule: format!("? shortcut; classifier failed: {error}"),
                classification: None,
            },
            (Mode::Write, Ok(classification)) => {
                let verdict = policy::decide(&classification, true);
                Decision {
                    action: outcome_action(input, &text, verdict.outcome),
                    stage: Stage::Classifier,
                    rule: format!("! shortcut, {}", verdict.rule),
                    classification: Some(classification),
                }
            }
            (Mode::Write, Err(error)) => ask(
                format!("#{}: which agent? (classifier failed: {error})", input.id),
                vec![],
                Stage::Classifier,
                "! shortcut; classifier failed".to_owned(),
            ),
        },
        PreRoute::Open => match classify(input.text) {
            Ok(classification) => {
                let verdict = policy::decide(&classification, false);
                Decision {
                    action: outcome_action(input, input.text, verdict.outcome),
                    stage: Stage::Classifier,
                    rule: verdict.rule,
                    classification: Some(classification),
                }
            }
            Err(error) => ask(
                format!(
                    "#{}: where should this go? (classifier failed: {error})",
                    input.id
                ),
                vec![],
                Stage::Classifier,
                format!("classifier failed: {error}"),
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ClassifierKind;
    use std::collections::BTreeMap;

    /// Answers with fixed probabilities, or fails.
    struct Fixed(Result<Classification, String>);

    impl Classifier for Fixed {
        fn kind(&self) -> ClassifierKind {
            ClassifierKind::Jev
        }
        fn classify(&self, _: &ClassifierInput<'_>) -> Result<Classification, String> {
            self.0.clone()
        }
    }

    fn classification(is_read: f64, action: &str, targets: &[(&str, f64)]) -> Classification {
        let mut actions: BTreeMap<String, f64> = jev::ACTIONS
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
            spawn_project: [("backend".to_owned(), 0.95), ("UNKNOWN".to_owned(), 0.05)].into(),
            spawn_effort: 2.0,
        }
    }

    fn cards() -> Vec<AgentCard> {
        vec![AgentCard {
            name: "alpha".to_owned(),
            project: "backend".to_owned(),
            branch: None,
            tags: vec![],
            state: "idle".to_owned(),
            latest_summary: None,
            recent_dispatches: vec![],
            checkout: Some(PathBuf::from("/repos/backend")),
        }]
    }

    fn input<'a>(text: &'a str, cards: &'a [AgentCard]) -> RouteInput<'a> {
        RouteInput {
            id: 7,
            text,
            inbox_item: None,
            focus_envelope: None,
            cwd: None,
            cards,
            inbox: &[],
            previous: Some(6),
            sticky: None,
            sticky_ttl_secs: 60,
            now: 1000.0,
        }
    }

    #[test]
    fn the_sticky_target_is_stripped_past_the_ttl() {
        let sticky = Sticky {
            agent: "alpha".to_owned(),
            at: 1000.0,
        };
        assert_eq!(
            sticky_hint(Some(&sticky), 60, 1004.0).unwrap().freshness,
            "just now"
        );
        assert_eq!(
            sticky_hint(Some(&sticky), 60, 1060.0).unwrap().freshness,
            "recent"
        );
        assert!(sticky_hint(Some(&sticky), 60, 1061.0).is_none());
    }

    #[test]
    fn locked_targets_still_split_read_and_write() {
        let cards = cards();
        let write = route(
            &input("@alpha add jitter", &cards),
            &Fixed(Ok(classification(0.05, "existing_agent", &[]))),
        );
        assert_eq!(
            write.action,
            Action::Forward {
                target: "alpha".to_owned()
            }
        );
        assert_eq!(write.stage, Stage::Prerouter);
        let read = route(
            &input("@alpha why linear backoff", &cards),
            &Fixed(Ok(classification(0.8, "existing_agent", &[]))),
        );
        assert_eq!(
            read.action,
            Action::Read {
                target: Some("alpha".to_owned()),
                tier1: true
            }
        );
        let status = route(
            &input("@alpha what are you doing", &cards),
            &Fixed(Ok(classification(0.8, "existing_agent", &[]))),
        );
        assert_eq!(
            status.action,
            Action::Read {
                target: Some("alpha".to_owned()),
                tier1: false
            }
        );
        let failed = route(
            &input("@alpha hmm", &cards),
            &Fixed(Err("HTTP 529".to_owned())),
        );
        assert!(matches!(failed.action, Action::Ask { .. }));
    }

    #[test]
    fn redirects_and_spawns() {
        let cards = cards();
        let unused = Fixed(Err("not called".to_owned()));
        assert_eq!(
            route(&input("no, alpha", &cards), &unused).action,
            Action::Redirect {
                of: 6,
                target: "alpha".to_owned()
            }
        );
        let spawn = route(
            &input("/new fix flaky login tests", &cards),
            &Fixed(Ok(classification(0.0, "new_agent", &[("NONE", 1.0)]))),
        );
        assert_eq!(
            spawn.action,
            Action::Spawn {
                name: "fix-flaky-login".to_owned(),
                project: Some("backend".to_owned()),
                cwd: Some(PathBuf::from("/repos/backend"))
            }
        );
    }

    #[test]
    fn open_lines_go_through_the_policy_and_failures_ask() {
        let cards = cards();
        let forward = route(
            &input("add jitter", &cards),
            &Fixed(Ok(classification(
                0.02,
                "existing_agent",
                &[("alpha", 0.96), ("NONE", 0.04)],
            ))),
        );
        assert_eq!(
            forward.action,
            Action::Forward {
                target: "alpha".to_owned()
            }
        );
        assert_eq!(forward.stage, Stage::Classifier);
        assert!(forward.classification.is_some());
        let failed = route(
            &input("add jitter", &cards),
            &Fixed(Err("HTTP 529".to_owned())),
        );
        assert!(matches!(failed.action, Action::Ask { .. }));
        assert!(failed.rule.contains("529"));
    }

    #[test]
    fn spawn_names_keep_the_task_words() {
        assert_eq!(
            spawn_name("start an agent to fix flaky login in backend", 3),
            "fix-flaky-login"
        );
        assert_eq!(spawn_name("/// !!!", 3), "dispatch-3");
    }
}
