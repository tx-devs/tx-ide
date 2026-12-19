//! Live Agent Cards: one compact card per routable agent, from the running records
//! (`tx ls`), the open inbox items (`tx inbox ls`, none when the inbox is not there), the
//! spawns waiting for approval (`pending` cards, so a follow-up to them routes right away) and
//! the recent dispatches to each agent. No transcripts, no index.

use std::path::{Path, PathBuf};

use crate::tx::{ASK_TAG, AgentInfo, InboxItem, JOB_TAG};
use crate::types::{Action, AgentCard, ForkKind, ThreadStatus, Threads};

/// Agents never offered as targets: the dispatcher's own forks, jobs and answering agents, and
/// tx's system agents (the tx-assistant).
pub const UNROUTABLE_TAGS: [&str; 5] = [
    ForkKind::Qa.tag(),
    ForkKind::Change.tag(),
    JOB_TAG,
    ASK_TAG,
    "tx-system",
];
/// Recent dispatches shown per card.
const RECENT: usize = 3;

/// The checkout and branch of a worktree, as [`crate::git`] reads them.
pub fn git_info(directory: &Path) -> (Option<PathBuf>, Option<String>) {
    (
        crate::git::checkout_of(directory),
        crate::git::branch(directory),
    )
}

/// The cards, in record order then pending spawns. `git` names a worktree's checkout and branch
/// (a parameter so tests need no repositories).
pub fn build(
    agents: &[AgentInfo],
    inbox: &[InboxItem],
    threads: &Threads,
    git: impl Fn(&Path) -> (Option<PathBuf>, Option<String>),
) -> Vec<AgentCard> {
    let recent = |name: &str| -> Vec<String> {
        let mut texts: Vec<String> = threads
            .values()
            .rev()
            .filter(|thread| thread.target.as_deref() == Some(name))
            .take(RECENT)
            .map(|thread| thread.text.clone())
            .collect();
        texts.reverse();
        texts
    };
    let summary = |name: &str| -> Option<String> {
        inbox
            .iter()
            .filter(|item| item.agent == name && !item.kind.starts_with("dispatch"))
            .map(|item| item.summary.clone())
            .find(|summary| !summary.is_empty())
    };
    let mut cards: Vec<AgentCard> = agents
        .iter()
        .filter(|agent| {
            !agent
                .tags
                .iter()
                .any(|tag| UNROUTABLE_TAGS.contains(&tag.as_str()))
        })
        .map(|agent| {
            let (checkout, branch) = git(&agent.working_directory);
            let project = checkout
                .as_deref()
                .unwrap_or(&agent.working_directory)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            AgentCard {
                name: agent.name.clone(),
                project,
                branch,
                tags: agent.tags.clone(),
                state: agent.state_label().to_owned(),
                latest_summary: summary(&agent.name),
                recent_dispatches: recent(&agent.name),
                checkout,
            }
        })
        .collect();
    for thread in threads.values() {
        let Some(Action::Spawn { name, project, cwd }) = &thread.action else {
            continue;
        };
        if thread.status != ThreadStatus::AwaitingApproval
            || cards.iter().any(|card| &card.name == name)
        {
            continue;
        }
        cards.push(AgentCard {
            name: name.clone(),
            project: project.clone().unwrap_or_default(),
            branch: None,
            tags: Vec::new(),
            state: "pending".to_owned(),
            latest_summary: Some(format!("pending spawn (#{}): {}", thread.id, thread.text)),
            recent_dispatches: recent(name),
            checkout: cwd.clone(),
        });
    }
    cards
}

/// The distinct projects of `cards`, sorted.
pub fn projects(cards: &[AgentCard]) -> Vec<String> {
    let mut projects: Vec<String> = cards
        .iter()
        .map(|card| card.project.clone())
        .filter(|project| !project.is_empty())
        .collect();
    projects.sort();
    projects.dedup();
    projects
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{QueueItem, Thread};
    use tx_core::state::{IdleReason, LlmEngineState};

    fn agent(
        name: &str,
        tags: &[&str],
        state: LlmEngineState,
        idle: Option<IdleReason>,
    ) -> AgentInfo {
        AgentInfo {
            id: format!("{name}-id"),
            name: name.to_owned(),
            state,
            idle_reason: idle,
            working_directory: PathBuf::from(format!("/wt/backend--{name}")),
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            parent_id: None,
            created_at: 1.0,
            last_activity_at: None,
            engine: "claude".to_owned(),
            model: None,
        }
    }

    fn thread(
        id: u64,
        text: &str,
        status: ThreadStatus,
        action: Option<Action>,
        target: Option<&str>,
    ) -> Thread {
        let mut thread = Thread::queued(&QueueItem {
            id,
            text: text.to_owned(),
            inbox_item: None,
            pane: None,
            focus_envelope: None,
            cwd: None,
            mock: false,
            created_at: 1.0,
        });
        thread.status = status;
        thread.action = action;
        thread.target = target.map(str::to_owned);
        thread
    }

    #[test]
    fn cards_carry_state_summary_dispatches_and_pending_spawns() {
        let agents = [
            agent(
                "alpha",
                &[],
                LlmEngineState::Idle,
                Some(IdleReason::Waiting),
            ),
            agent(
                "alpha-qa-3",
                &["dispatch-qa"],
                LlmEngineState::Working,
                None,
            ),
            agent("tx-assistant", &["tx-system"], LlmEngineState::Idle, None),
            agent(
                "dispatch-ask-9",
                &["dispatch-ask"],
                LlmEngineState::Working,
                None,
            ),
        ];
        let inbox = [
            InboxItem {
                id: "1".into(),
                key: "dispatch:2".into(),
                agent: "alpha".into(),
                kind: "dispatch-ack".into(),
                summary: "#2 → alpha".into(),
            },
            InboxItem {
                id: "2".into(),
                key: "agent:alpha".into(),
                agent: "alpha".into(),
                kind: "waiting".into(),
                summary: "needs retry decision".into(),
            },
        ];
        let mut threads = Threads::new();
        threads.insert(
            1,
            thread(1, "add jitter", ThreadStatus::Sent, None, Some("alpha")),
        );
        threads.insert(
            2,
            thread(
                2,
                "start an agent for flaky login",
                ThreadStatus::AwaitingApproval,
                Some(Action::Spawn {
                    name: "flaky-login".into(),
                    project: Some("backend".into()),
                    cwd: None,
                }),
                None,
            ),
        );
        let cards = build(&agents, &inbox, &threads, |_| {
            (Some(PathBuf::from("/repos/backend")), Some("fix/x".into()))
        });
        assert_eq!(
            cards.len(),
            2,
            "dispatch forks and system agents are not routable"
        );
        assert_eq!(cards[0].name, "alpha");
        assert_eq!(cards[0].state, "waiting");
        assert_eq!(cards[0].project, "backend");
        assert_eq!(cards[0].branch.as_deref(), Some("fix/x"));
        assert_eq!(
            cards[0].latest_summary.as_deref(),
            Some("needs retry decision")
        );
        assert_eq!(cards[0].recent_dispatches, ["add jitter"]);
        assert_eq!(cards[1].name, "flaky-login");
        assert_eq!(cards[1].state, "pending");
        assert_eq!(projects(&cards), ["backend"]);
    }
}
