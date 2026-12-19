//! The deterministic pre-router: no network, well under 1 ms. It handles only structurally
//! certain lines, in order:
//!
//! 1. A power-user shortcut prefix is taken off first and kept: `? …` read, `! …` write,
//!    `/new …` spawn.
//! 2. Redirect: `no, beta` / `no beta` / `redirect beta` / `redirect to beta` (beta a live agent),
//!    with no shortcut.
//! 3. Open inbox item (`--inbox-item`): locked to the item's agent.
//! 4. Explicit address: `@alpha …` or `alpha: …` (alpha a live agent).
//!
//! Anything else is [`PreRoute::Open`], for the classifier.

use crate::tx::InboxItem;
use crate::types::AgentCard;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Read,
    Write,
    Spawn,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PreRoute {
    /// Dispatch the previous line again, to `target`.
    Redirect {
        target: String,
    },
    /// The target is certain; `mode` when a shortcut said, else read-vs-write is still open.
    Locked {
        target: String,
        mode: Option<Mode>,
        /// The line without the shortcut and the address.
        text: String,
        rule: &'static str,
    },
    /// Only a shortcut: the mode is certain, the target is not.
    Shortcut {
        mode: Mode,
        text: String,
    },
    Open,
}

fn shortcut(line: &str) -> (Option<Mode>, &str) {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("/new")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return (Some(Mode::Spawn), rest.trim_start());
    }
    if let Some(rest) = trimmed.strip_prefix('?') {
        return (Some(Mode::Read), rest.trim_start());
    }
    if let Some(rest) = trimmed.strip_prefix('!') {
        return (Some(Mode::Write), rest.trim_start());
    }
    (None, trimmed)
}

fn live<'a>(cards: &'a [AgentCard], name: &str) -> Option<&'a AgentCard> {
    cards.iter().find(|card| card.name == name)
}

/// `no, beta` and its spellings: the agent named, when it is live.
fn redirect_target(text: &str, cards: &[AgentCard]) -> Option<String> {
    let lowered = text.trim().to_lowercase();
    let lower = lowered.trim_end_matches(['.', '!']);
    let rest = lower
        .strip_prefix("no,")
        .or_else(|| lower.strip_prefix("no "))
        .or_else(|| lower.strip_prefix("redirect "))?
        .trim();
    let rest = rest.strip_prefix("to ").unwrap_or(rest).trim();
    let rest = rest.strip_prefix("send it to ").unwrap_or(rest).trim();
    let name = rest.strip_prefix('@').unwrap_or(rest);
    live(cards, name).map(|card| card.name.clone())
}

/// `@alpha rest` / `alpha: rest`, alpha live: (alpha, rest).
fn address(text: &str, cards: &[AgentCard]) -> Option<(String, String)> {
    if let Some(rest) = text.strip_prefix('@') {
        let (name, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let name = name.trim_end_matches([':', ',']);
        return live(cards, name).map(|card| (card.name.clone(), rest.trim().to_owned()));
    }
    let (name, rest) = text.split_once(':')?;
    if name.contains(char::is_whitespace) {
        return None;
    }
    live(cards, name).map(|card| (card.name.clone(), rest.trim().to_owned()))
}

pub fn preroute(
    line: &str,
    inbox_item: Option<&str>,
    cards: &[AgentCard],
    inbox: &[InboxItem],
) -> PreRoute {
    let (mode, text) = shortcut(line);
    if mode.is_none()
        && let Some(target) = redirect_target(text, cards)
    {
        return PreRoute::Redirect { target };
    }
    if let Some((target, rest)) = address(text, cards) {
        return PreRoute::Locked {
            target,
            mode,
            text: rest,
            rule: "explicit @agent",
        };
    }
    if let Some(item) = inbox_item.and_then(|id| inbox.iter().find(|item| item.id == id)) {
        return PreRoute::Locked {
            target: item.agent.clone(),
            mode: Some(mode.unwrap_or(Mode::Write)),
            text: text.to_owned(),
            rule: "open inbox item",
        };
    }
    match mode {
        Some(mode) => PreRoute::Shortcut {
            mode,
            text: text.to_owned(),
        },
        None => PreRoute::Open,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cards() -> Vec<AgentCard> {
        ["alpha", "beta", "login-tests"]
            .iter()
            .map(|name| AgentCard {
                name: (*name).to_owned(),
                project: "backend".to_owned(),
                branch: None,
                tags: vec![],
                state: "idle".to_owned(),
                latest_summary: None,
                recent_dispatches: vec![],
                checkout: None,
            })
            .collect()
    }

    fn inbox() -> Vec<InboxItem> {
        vec![InboxItem {
            id: "item-17".to_owned(),
            key: "agent:beta".to_owned(),
            agent: "beta".to_owned(),
            kind: "waiting".to_owned(),
            summary: "retry policy?".to_owned(),
        }]
    }

    fn route(line: &str) -> PreRoute {
        preroute(line, None, &cards(), &inbox())
    }

    #[test]
    fn redirects_name_a_live_agent() {
        for line in [
            "no, beta",
            "no beta",
            "No, beta.",
            "redirect to beta",
            "no, @beta",
        ] {
            assert_eq!(
                route(line),
                PreRoute::Redirect {
                    target: "beta".to_owned()
                },
                "{line}"
            );
        }
        assert_eq!(route("no, gamma"), PreRoute::Open, "not an agent");
        assert_eq!(route("no worries, fix the tests"), PreRoute::Open);
    }

    #[test]
    fn explicit_addresses_lock_the_target() {
        assert_eq!(
            route("@alpha add jitter"),
            PreRoute::Locked {
                target: "alpha".to_owned(),
                mode: None,
                text: "add jitter".to_owned(),
                rule: "explicit @agent"
            }
        );
        assert_eq!(
            route("login-tests: rerun the suite"),
            PreRoute::Locked {
                target: "login-tests".to_owned(),
                mode: None,
                text: "rerun the suite".to_owned(),
                rule: "explicit @agent"
            }
        );
        assert_eq!(
            route("? @beta why redis"),
            PreRoute::Locked {
                target: "beta".to_owned(),
                mode: Some(Mode::Read),
                text: "why redis".to_owned(),
                rule: "explicit @agent"
            }
        );
        assert_eq!(route("@gamma hi"), PreRoute::Open);
        assert_eq!(route("note: something"), PreRoute::Open);
    }

    #[test]
    fn an_open_inbox_item_routes_to_its_agent_as_a_reply() {
        assert_eq!(
            preroute(
                "use exponential backoff",
                Some("item-17"),
                &cards(),
                &inbox()
            ),
            PreRoute::Locked {
                target: "beta".to_owned(),
                mode: Some(Mode::Write),
                text: "use exponential backoff".to_owned(),
                rule: "open inbox item"
            }
        );
        assert!(matches!(
            preroute("? why", Some("item-17"), &cards(), &inbox()),
            PreRoute::Locked {
                mode: Some(Mode::Read),
                ..
            }
        ));
        assert!(
            matches!(
                preroute("@alpha do it", Some("item-17"), &cards(), &inbox()),
                PreRoute::Locked { ref target, .. } if target == "alpha"
            ),
            "an explicit address overrides the item"
        );
        assert_eq!(
            preroute("x", Some("gone"), &cards(), &inbox()),
            PreRoute::Open
        );
    }

    #[test]
    fn shortcuts_fix_the_mode() {
        assert_eq!(
            route("? what is failing"),
            PreRoute::Shortcut {
                mode: Mode::Read,
                text: "what is failing".to_owned()
            }
        );
        assert_eq!(
            route("! bump the version"),
            PreRoute::Shortcut {
                mode: Mode::Write,
                text: "bump the version".to_owned()
            }
        );
        assert_eq!(
            route("/new fix flaky login in backend"),
            PreRoute::Shortcut {
                mode: Mode::Spawn,
                text: "fix flaky login in backend".to_owned()
            }
        );
        assert_eq!(route("/newsletter"), PreRoute::Open);
        assert_eq!(route("make it faster"), PreRoute::Open);
    }
}
