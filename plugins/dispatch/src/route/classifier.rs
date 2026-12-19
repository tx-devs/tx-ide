//! The [`Classifier`] seam: one line plus the Agent Cards in, a [`Classification`] out.
//! [`JevClassifier`] is the direct TypeSafe AI Jev call; [`HeuristicFallbackClassifier`] is a
//! deterministic token-overlap scorer, used only when no key is set or `--mock` is given, and
//! logged as `classifier: "fallback"`. A locally fine-tuned Laya (same protocol) would be one more
//! implementation.

use std::collections::{BTreeMap, BTreeSet};

use crate::route::jev::{self, NONE, StickyHint, UNKNOWN};
use crate::types::{AgentCard, Classification, ClassifierKind};

pub struct ClassifierInput<'a> {
    pub line: &'a str,
    pub focus_envelope: Option<&'a str>,
    pub sticky: Option<StickyHint>,
    pub cards: &'a [AgentCard],
    /// Known projects, for `spawn_project`.
    pub projects: &'a [String],
}

pub trait Classifier {
    fn kind(&self) -> ClassifierKind;
    fn classify(&self, input: &ClassifierInput<'_>) -> Result<Classification, String>;
}

pub struct JevClassifier {
    pub url: String,
    pub model: String,
    pub key: String,
}

impl Classifier for JevClassifier {
    fn kind(&self) -> ClassifierKind {
        ClassifierKind::Jev
    }

    fn classify(&self, input: &ClassifierInput<'_>) -> Result<Classification, String> {
        let state = jev::state(
            input.line,
            input.focus_envelope,
            input.sticky.as_ref(),
            input.cards,
        );
        let request = jev::request(&self.model, state, input.cards, input.projects);
        let response = jev::post(&self.url, &self.key, &request)?;
        jev::classification(&response)
    }
}

/// Words that open a question or an inspection.
const READ_OPENERS: [&str; 30] = [
    "what",
    "why",
    "how",
    "does",
    "do",
    "did",
    "is",
    "are",
    "was",
    "were",
    "which",
    "who",
    "where",
    "when",
    "can",
    "could",
    "should",
    "check",
    "show",
    "verify",
    "inspect",
    "list",
    "explain",
    "tell",
    "status",
    "summarize",
    "summarise",
    "describe",
    "review",
    "whats",
];
const WRITE_OPENERS: [&str; 22] = [
    "fix",
    "add",
    "make",
    "change",
    "update",
    "implement",
    "refactor",
    "remove",
    "delete",
    "write",
    "use",
    "switch",
    "bump",
    "revert",
    "commit",
    "also",
    "rewrite",
    "move",
    "drop",
    "set",
    "try",
    "ship",
];
const IDE_OPENERS: [&str; 9] = [
    "open", "rename", "tag", "attach", "close", "split", "focus", "put", "kill",
];
const IDE_WORDS: [&str; 7] = [
    "layout", "pane", "window", "popup", "nvim", "studio", "tmux",
];
const SPAWN_PHRASES: [&str; 6] = [
    "new agent",
    "start an agent",
    "start a agent",
    "spin up",
    "spawn",
    "another agent",
];
const STOPWORDS: [&str; 24] = [
    "the", "a", "an", "to", "of", "in", "on", "for", "and", "or", "it", "is", "be", "with", "this",
    "that", "me", "my", "please", "can", "you", "we", "at", "as",
];

/// Lowercase words, apostrophes dropped, stopwords out.
pub fn tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('\'', "")
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty() && !STOPWORDS.contains(word))
        .map(str::to_owned)
        .collect()
}

fn first_word(text: &str) -> String {
    text.to_lowercase()
        .replace('\'', "")
        .split(|character: char| !character.is_alphanumeric())
        .find(|word| !word.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// `winner` at `probability`, the rest of the mass shared by the other options.
fn spread(options: &[String], winner: &str, probability: f64) -> BTreeMap<String, f64> {
    let others = (options.len().saturating_sub(1)).max(1) as f64;
    options
        .iter()
        .map(|option| {
            let value = if option == winner {
                probability
            } else {
                (1.0 - probability) / others
            };
            (option.clone(), value)
        })
        .collect()
}

pub struct HeuristicFallbackClassifier;

impl HeuristicFallbackClassifier {
    fn is_read(line: &str) -> f64 {
        let first = first_word(line);
        if line.trim_end().ends_with('?') || READ_OPENERS.contains(&first.as_str()) {
            0.9
        } else if WRITE_OPENERS.contains(&first.as_str()) || IDE_OPENERS.contains(&first.as_str()) {
            0.05
        } else {
            0.2
        }
    }

    /// Each card's overlap with the line: shared words, plus 3 when its name is in the line, plus
    /// 1 for the sticky agent.
    fn target_scores(input: &ClassifierInput<'_>) -> Vec<(String, f64)> {
        let lower = input.line.to_lowercase();
        let words: BTreeSet<String> = tokens(input.line).into_iter().collect();
        input
            .cards
            .iter()
            .map(|card| {
                let mut card_words: BTreeSet<String> = BTreeSet::new();
                for text in [
                    card.name.as_str(),
                    card.project.as_str(),
                    card.branch.as_deref().unwrap_or(""),
                    card.latest_summary.as_deref().unwrap_or(""),
                ]
                .into_iter()
                .chain(card.tags.iter().map(String::as_str))
                {
                    card_words.extend(tokens(text));
                }
                let mut score = words.intersection(&card_words).count() as f64;
                if lower.contains(&card.name.to_lowercase()) {
                    score += 3.0;
                }
                if input
                    .sticky
                    .as_ref()
                    .is_some_and(|sticky| sticky.agent == card.name)
                {
                    score += 1.0;
                }
                (card.name.clone(), score)
            })
            .collect()
    }
}

impl Classifier for HeuristicFallbackClassifier {
    fn kind(&self) -> ClassifierKind {
        ClassifierKind::Fallback
    }

    fn classify(&self, input: &ClassifierInput<'_>) -> Result<Classification, String> {
        let lower = input.line.to_lowercase();
        let first = first_word(input.line);
        let scores = Self::target_scores(input);
        let total: f64 = scores.iter().map(|(_, score)| score).sum();
        let mut target: BTreeMap<String, f64> = BTreeMap::new();
        if total == 0.0 {
            target.extend(scores.iter().map(|(name, _)| (name.clone(), 0.0)));
            target.insert(NONE.to_owned(), 1.0);
        } else {
            target.extend(
                scores
                    .iter()
                    .map(|(name, score)| (name.clone(), 0.95 * score / total)),
            );
            target.insert(NONE.to_owned(), 0.05);
        }
        let actions: Vec<String> = jev::ACTIONS
            .iter()
            .map(|action| (*action).to_owned())
            .collect();
        let action = if SPAWN_PHRASES.iter().any(|phrase| lower.contains(phrase)) {
            spread(&actions, "new_agent", 0.9)
        } else if IDE_OPENERS.contains(&first.as_str())
            || IDE_WORDS.iter().any(|word| lower.contains(word))
        {
            spread(&actions, "ide_chore", 0.9)
        } else if total > 0.0 {
            spread(&actions, "existing_agent", 0.9)
        } else {
            spread(&actions, "unclear", 0.7)
        };
        let mut projects: Vec<String> = input.projects.to_vec();
        projects.push(UNKNOWN.to_owned());
        let named = input
            .projects
            .iter()
            .find(|project| lower.contains(&project.to_lowercase()))
            .cloned()
            .unwrap_or_else(|| UNKNOWN.to_owned());
        Ok(Classification {
            classifier: ClassifierKind::Fallback,
            is_read: Self::is_read(input.line),
            action,
            target,
            spawn_project: spread(&projects, &named, 0.9),
            spawn_effort: 2.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(name: &str, summary: &str) -> AgentCard {
        AgentCard {
            name: name.to_owned(),
            project: "backend".to_owned(),
            branch: None,
            tags: vec![],
            state: "idle".to_owned(),
            latest_summary: Some(summary.to_owned()),
            recent_dispatches: vec![],
            checkout: None,
        }
    }

    fn classify(line: &str, cards: &[AgentCard]) -> Classification {
        let projects = ["backend".to_owned(), "web-app".to_owned()];
        HeuristicFallbackClassifier
            .classify(&ClassifierInput {
                line,
                focus_envelope: None,
                sticky: None,
                cards,
                projects: &projects,
            })
            .unwrap()
    }

    #[test]
    fn the_fallback_reads_questions_and_imperative_writes() {
        let cards = [
            card("auth-refactor", "retry backoff for auth middleware"),
            card("checkout-ui", "coupon validation form"),
        ];
        let question = classify("why did auth-refactor pick linear backoff?", &cards);
        assert!(question.is_read >= 0.30);
        assert_eq!(question.classifier, ClassifierKind::Fallback);
        let write = classify("make the auth retry backoff exponential", &cards);
        assert!(write.is_read < 0.30);
        assert_eq!(write.action["existing_agent"], 0.9);
        assert!(write.target["auth-refactor"] > 0.9);
        let spawn = classify("start an agent in web-app for dark mode", &cards);
        assert_eq!(spawn.action["new_agent"], 0.9);
        assert_eq!(spawn.spawn_project["web-app"], 0.9);
        let chore = classify("open my pair layout", &cards);
        assert_eq!(chore.action["ide_chore"], 0.9);
        let nothing = classify("hmm", &cards);
        assert_eq!(nothing.target[NONE], 1.0);
    }
}
