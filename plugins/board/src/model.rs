//! The board: columns of cards built from the issues GitHub returned and the agent records. A
//! [`View`] is what to show: a query, which GitHub answers, and the field the columns come from.
//! Pure: no `gh`, no tmux. An agent belongs to an issue through the tag `issue-<n>` (what `s` on
//! a card gives the agent it starts).

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;
use tx_core::{Agent, CoreError, ListFilter, LlmEngineState, TxCore};

use crate::github::{Issue, Label, Repository, epoch_of};

pub const TAG_PREFIX: &str = "issue-";
const DAY: f64 = 86_400.0;
pub const AGES: [&str; 4] = ["last 24 h", "last 7 days", "last 30 days", "older"];

pub fn issue_tag(number: u64) -> String {
    format!("{TAG_PREFIX}{number}")
}

/// The field the columns come from: one column per value (`--by`, `b`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum By {
    /// Backlog, In progress, Done: the board without `--by`.
    #[default]
    Status,
    /// A group of labels ([`group_of`]): `area`, `type`, `priority`.
    Group(String),
    Label,
    Author,
    Assignee,
    PullRequest,
    Agent,
    Milestone,
    Created,
    Updated,
    Closed,
}

impl By {
    /// The fields every repository has, after its label groups.
    pub const FIXED: [By; 9] = [
        By::Label,
        By::Author,
        By::Assignee,
        By::PullRequest,
        By::Agent,
        By::Milestone,
        By::Created,
        By::Updated,
        By::Closed,
    ];

    /// Any other word names a label group; whether the repository has it is known once its
    /// labels are ([`View::warning`]).
    pub fn parse(name: &str) -> Self {
        let name = name.to_lowercase();
        std::iter::once(By::Status)
            .chain(By::FIXED)
            .find(|by| by.name() == name)
            .unwrap_or(By::Group(name))
    }

    pub fn name(&self) -> &str {
        match self {
            By::Status => "status",
            By::Group(group) => group,
            By::Label => "label",
            By::Author => "author",
            By::Assignee => "assignee",
            By::PullRequest => "pr",
            By::Agent => "agent",
            By::Milestone => "milestone",
            By::Created => "created",
            By::Updated => "updated",
            By::Closed => "closed",
        }
    }

    /// Everything the columns can come from in a repository with these labels.
    pub fn all(labels: &[Label]) -> Vec<By> {
        std::iter::once(By::Status)
            .chain(groups_of(labels).into_iter().map(By::Group))
            .chain(By::FIXED)
            .collect()
    }

    fn names_labels(&self) -> bool {
        matches!(self, By::Group(_) | By::Label)
    }

    /// The columns `card` belongs in; none puts it in the last one.
    fn values(&self, card: &Card, now: f64) -> Vec<String> {
        let issue = &card.issue;
        match self {
            By::Status => vec![status_of(card).to_owned()],
            By::Group(group) => issue
                .labels
                .iter()
                .filter(|label| group_of(label).as_ref() == Some(group))
                .map(|label| label.name.clone())
                .collect(),
            By::Label => issue
                .labels
                .iter()
                .map(|label| label.name.clone())
                .collect(),
            By::Author => vec![issue.author.login.clone()],
            By::Assignee => issue
                .assignees
                .iter()
                .map(|user| user.login.clone())
                .collect(),
            By::PullRequest => issue
                .pull_request
                .iter()
                .map(|pull_request| pull_request.state().to_owned())
                .collect(),
            By::Agent => agent_state_of(card)
                .map(str::to_owned)
                .into_iter()
                .collect(),
            By::Milestone => issue
                .milestone
                .iter()
                .map(|milestone| milestone.title.clone())
                .collect(),
            By::Created => vec![age_of(&issue.created_at, now).to_owned()],
            By::Updated => vec![age_of(&issue.updated_at, now).to_owned()],
            By::Closed => issue
                .closed_at
                .iter()
                .map(|closed| age_of(closed, now).to_owned())
                .collect(),
        }
    }

    /// The order of values that have one; the others go by how many cards they hold.
    fn order(&self) -> &'static [&'static str] {
        match self {
            By::Status => &STATUSES,
            By::PullRequest => &["ready", "draft"],
            By::Agent => &["needs you", "running", "ended"],
            By::Created | By::Updated | By::Closed => &AGES,
            _ => &[],
        }
    }

    fn title_of_none(&self) -> String {
        match self {
            By::Assignee => "nobody".to_owned(),
            By::PullRequest => "no open PR".to_owned(),
            By::Closed => "still open".to_owned(),
            other => format!("no {}", other.name()),
        }
    }
}

/// The group a label is in: the `[area]` its description starts with, else the `area` of a name
/// like `area:core`.
pub fn group_of(label: &Label) -> Option<String> {
    let described = label
        .description
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .map(|(group, _)| group);
    let named = || label.name.split_once(':').map(|(group, _)| group);
    described
        .or_else(named)
        .map(|group| group.trim().to_lowercase())
        .filter(|group| !group.is_empty())
}

/// The groups of `labels`, each once, in the order of the labels.
pub fn groups_of(labels: &[Label]) -> Vec<String> {
    let mut groups = Vec::new();
    for group in labels.iter().filter_map(group_of) {
        if !groups.contains(&group) {
            groups.push(group);
        }
    }
    groups
}

/// Which of [`AGES`] `stamp` falls in.
pub fn age_of(stamp: &str, now: f64) -> &'static str {
    let days = epoch_of(stamp).map_or(f64::INFINITY, |then| (now - then) / DAY);
    match days {
        days if days < 1.0 => AGES[0],
        days if days < 7.0 => AGES[1],
        days if days < 30.0 => AGES[2],
        _ => AGES[3],
    }
}

/// What the board shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
    /// GitHub's issue search language, handed to GitHub as it is; empty: the open issues and the
    /// recently closed ones.
    pub query: String,
    pub by: By,
}

impl View {
    /// What would otherwise look like an answer: a query GitHub reads differently than it
    /// looks, or a label group the repository does not have.
    pub fn warning(&self, labels: &[Label]) -> Option<String> {
        if let Some(warning) = crate::fields::query_warning(&self.query) {
            return Some(warning);
        }
        match &self.by {
            By::Group(group) if !groups_of(labels).contains(group) => Some(format!(
                "no labels are grouped as {group:?}; --by takes {}",
                By::all(labels)
                    .iter()
                    .map(By::name)
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            _ => None,
        }
    }
}

const STATUSES: [&str; 3] = ["Backlog", "In progress", "Done"];

/// Open and unassigned: Backlog. Open with an assignee or a running agent: In progress.
/// Closed: Done.
fn status_of(card: &Card) -> &'static str {
    if !card.issue.is_open() {
        STATUSES[2]
    } else if !card.issue.assignees.is_empty() || card.live_agent().is_some() {
        STATUSES[1]
    } else {
        STATUSES[0]
    }
}

fn agent_state_of(card: &Card) -> Option<&'static str> {
    if card.agents.iter().any(|agent| agent.waiting) {
        Some("needs you")
    } else if card.live_agent().is_some() {
        Some("running")
    } else {
        card.agents.first().map(|_| "ended")
    }
}

/// An agent on an issue, as the card shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CardAgent {
    #[serde(skip_serializing)]
    pub id: String,
    pub name: String,
    pub state: LlmEngineState,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
}

impl CardAgent {
    pub fn running(&self) -> bool {
        self.state != LlmEngineState::Ended
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Card {
    pub issue: Issue,
    /// Running agents first, then ended ones, each group newest first.
    pub agents: Vec<CardAgent>,
}

impl Card {
    /// The agent Enter / f / a / p show: the first running one.
    pub fn live_agent(&self) -> Option<&CardAgent> {
        self.agents.iter().find(|agent| agent.running())
    }

    /// The agent `A` opens artifacts for: the first running one, else the newest ended one.
    pub fn artifacts_agent(&self) -> Option<&CardAgent> {
        self.agents.first()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Column {
    pub title: String,
    /// The label every card here has, so that the cards need not repeat it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub cards: Vec<Card>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Board {
    pub repository: Repository,
    pub columns: Vec<Column>,
    /// How many issues are on it; one with several values is in several columns.
    pub issues: usize,
}

impl Board {
    pub fn empty(repository: Repository, view: &View) -> Self {
        Self::build(repository, Vec::new(), &[], view, 0.0)
    }

    /// One column per value of `view.by`, an issue in every column it has the value of, and those
    /// with none in a last column. Only the plain board draws columns without cards, its three.
    /// The order of `issues` is kept.
    pub fn build(
        repository: Repository,
        issues: Vec<Issue>,
        agents: &[Agent],
        view: &View,
        now: f64,
    ) -> Self {
        let count = issues.len();
        let mut found: BTreeMap<String, Vec<Card>> = BTreeMap::new();
        if *view == View::default() {
            found.extend(STATUSES.map(|status| (status.to_owned(), Vec::new())));
        }
        let mut without = Vec::new();
        for issue in issues {
            let agents = agents_of(&issue, agents);
            let card = Card { issue, agents };
            let values = view.by.values(&card, now);
            if values.is_empty() {
                without.push(card);
                continue;
            }
            for value in values {
                found.entry(value).or_default().push(card.clone());
            }
        }
        let mut columns: Vec<Column> = found
            .into_iter()
            .map(|(title, cards)| Column {
                label: view.by.names_labels().then(|| title.clone()),
                title,
                cards,
            })
            .collect();
        let order = view.by.order();
        columns.sort_by_key(|column| {
            (
                order.iter().position(|value| *value == column.title),
                std::cmp::Reverse(column.cards.len()),
            )
        });
        if !without.is_empty() {
            columns.push(Column {
                title: view.by.title_of_none(),
                label: None,
                cards: without,
            });
        }
        Self {
            repository,
            columns,
            issues: count,
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("the board serialises")
    }
}

fn agents_of(issue: &Issue, agents: &[Agent]) -> Vec<CardAgent> {
    let tag = issue_tag(issue.number);
    let mut found: Vec<&Agent> = agents
        .iter()
        .filter(|agent| agent.tags.contains(&tag))
        .collect();
    found.sort_by(|left, right| {
        let running = |agent: &Agent| agent.state != LlmEngineState::Ended;
        running(right)
            .cmp(&running(left))
            .then(right.created_at.total_cmp(&left.created_at))
    });
    found
        .into_iter()
        .map(|agent| CardAgent {
            id: agent.id.to_string(),
            name: agent.name.clone(),
            state: agent.state,
            waiting: agent.needs_operator(),
        })
        .collect()
}

/// Every agent record, running or ended.
pub fn load_agents(core: &TxCore) -> Result<Vec<Agent>, CoreError> {
    core.list_agents_full(&ListFilter::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{PullRequest, User};

    fn issue(number: u64, open: bool, assignee: Option<&str>) -> Issue {
        Issue {
            number,
            title: format!("issue {number}"),
            state: if open { "OPEN" } else { "CLOSED" }.to_owned(),
            assignees: assignee
                .map(|login| {
                    vec![User {
                        login: login.to_owned(),
                    }]
                })
                .unwrap_or_default(),
            ..Issue::default()
        }
    }

    fn label(name: &str, description: &str) -> Label {
        Label {
            name: name.to_owned(),
            description: description.to_owned(),
            ..Label::default()
        }
    }

    fn view(query: &str, by: &str) -> View {
        View {
            query: query.to_owned(),
            by: By::parse(by),
        }
    }

    /// `title: numbers` of every column.
    fn drawn(issues: &[Issue], agents: &[Agent], view: &View, now: f64) -> Vec<String> {
        Board::build(
            Repository::parse("o/n").unwrap(),
            issues.to_vec(),
            agents,
            view,
            now,
        )
        .columns
        .iter()
        .map(|column| {
            let numbers: Vec<String> = column
                .cards
                .iter()
                .map(|card| card.issue.number.to_string())
                .collect();
            format!("{}: {}", column.title, numbers.join(" "))
        })
        .collect()
    }

    fn agent(name: &str, tags: &[&str], state: LlmEngineState, created_at: f64) -> Agent {
        let mut agent: Agent = serde_json::from_value(serde_json::json!({
            "id": format!("00000000-0000-0000-0000-{:012}", created_at as u64),
            "name": name,
            "engine": "claude",
            "working_directory": "/tmp",
            "roles": [],
            "state": "idle",
            "created_at": created_at,
            "last_modified_at": created_at,
            "tags": tags,
        }))
        .unwrap();
        agent.state = state;
        agent
    }

    #[test]
    fn the_plain_board_has_its_three_columns() {
        let agents = [
            agent("old", &["issue-3"], LlmEngineState::Ended, 1.0),
            agent("new", &["issue-3"], LlmEngineState::Working, 2.0),
            agent("done", &["issue-4"], LlmEngineState::Ended, 3.0),
        ];
        let issues = [
            issue(1, true, None),
            issue(2, true, Some("me")),
            issue(3, true, None),
            issue(4, true, None),
            issue(5, false, Some("me")),
        ];
        assert_eq!(
            drawn(&issues, &agents, &View::default(), 0.0),
            ["Backlog: 1 4", "In progress: 2 3", "Done: 5"]
        );
        let board = Board::build(
            Repository::parse("o/n").unwrap(),
            issues.to_vec(),
            &agents,
            &View::default(),
            0.0,
        );
        assert_eq!(board.issues, 5);
        let card = &board.columns[1].cards[1];
        assert_eq!(
            card.agents
                .iter()
                .map(|agent| &agent.name)
                .collect::<Vec<_>>(),
            ["new", "old"]
        );
        assert_eq!(card.live_agent().unwrap().name, "new");
        assert!(board.columns[0].cards[1].live_agent().is_none());
        assert_eq!(
            drawn(&issues, &agents, &view("", "agent"), 0.0),
            ["running: 3", "ended: 4", "no agent: 1 2 5"]
        );
    }

    #[test]
    fn only_the_plain_board_draws_empty_columns() {
        assert_eq!(
            drawn(&[], &[], &View::default(), 0.0),
            ["Backlog: ", "In progress: ", "Done: "]
        );
        assert_eq!(
            drawn(
                &[issue(1, true, None)],
                &[],
                &view("is:open", "status"),
                0.0
            ),
            ["Backlog: 1"]
        );
        assert!(drawn(&[], &[], &view("is:open", "area"), 0.0).is_empty());
    }

    #[test]
    fn a_label_group_makes_a_column_per_label() {
        let mut both = issue(1, true, None);
        both.labels = vec![
            label("area:core", "[area] the core"),
            label("area:plugins", "[area] plugins"),
            label("bug", "[type] broken"),
        ];
        let mut one = issue(2, true, None);
        one.labels = vec![label("area:plugins", "[area] plugins")];
        let issues = [both, one, issue(3, true, None)];
        assert_eq!(
            drawn(&issues, &[], &view("", "area"), 0.0),
            ["area:plugins: 1 2", "area:core: 1", "no area: 3"]
        );
        assert_eq!(
            drawn(&issues, &[], &view("", "TYPE"), 0.0),
            ["bug: 1", "no type: 2 3"]
        );
    }

    #[test]
    fn a_label_is_grouped_by_its_description_else_its_name() {
        let group = |name: &str, description: &str| group_of(&label(name, description));
        assert_eq!(group("bug", "[Type] broken").as_deref(), Some("type"));
        assert_eq!(group("area:core", "").as_deref(), Some("area"));
        assert_eq!(group("bug", "broken"), None);
        assert_eq!(group("bug", "[] broken"), None);
    }

    #[test]
    fn dates_and_pull_requests_keep_their_order() {
        let now = epoch_of("2026-12-23T12:00:00Z").unwrap();
        let dated = |number: u64, created: &str| Issue {
            created_at: created.to_owned(),
            ..issue(number, true, None)
        };
        let mut issues = vec![
            dated(1, "2026-10-01T00:00:00Z"),
            dated(2, "2026-10-02T00:00:00Z"),
            dated(3, "2026-12-23T11:00:00Z"),
            dated(4, "2026-12-20T00:00:00Z"),
        ];
        assert_eq!(
            drawn(&issues, &[], &view("", "created"), now),
            ["last 24 h: 3", "last 7 days: 4", "older: 1 2"]
        );
        assert_eq!(
            drawn(&issues, &[], &view("", "closed"), now),
            ["still open: 1 2 3 4"]
        );
        for (index, draft) in [(0, true), (1, true), (2, false)] {
            issues[index].pull_request = Some(PullRequest { number: 9, draft });
        }
        assert_eq!(
            drawn(&issues, &[], &view("", "pr"), now),
            ["ready: 3", "draft: 1 2", "no open PR: 4"]
        );
    }

    #[test]
    fn a_group_the_repository_lacks_is_warned_about() {
        let labels = [label("area:core", "")];
        assert_eq!(view("is:open", "area").warning(&labels), None);
        assert_eq!(View::default().warning(&[]), None);
        let warning = view("", "aera").warning(&labels).unwrap();
        assert!(warning.contains("\"aera\""), "{warning}");
        assert!(warning.contains("status, area, label, author"), "{warning}");
    }

    #[test]
    fn every_field_is_parsed_back_from_its_name() {
        for by in By::all(&[label("area:core", "")]) {
            assert_eq!(By::parse(by.name()), by);
        }
    }
}
