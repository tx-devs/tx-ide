//! What a query and `--by` can name: the field list (`tx board fields`, `F`), counted over the
//! repository's issues, and what GitHub's search silently gets wrong in a query.

use crate::github::{Counted, Issue, Label};
use crate::model::{AGES, age_of, group_of, groups_of};

/// One value of a field and how many issues have it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Count {
    pub name: String,
    pub count: usize,
    /// The label's colour, for a label.
    pub color: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    /// How a query names it, by example.
    pub query: String,
    pub counts: Vec<Count>,
    pub note: String,
    /// Whether any issue has a value; the others are listed all the same, greyed.
    pub used: bool,
}

const UNUSED: &str = "not used yet";
/// The fields only a query can name: name, example, and the query that finds the issues with a
/// value; none where every issue has one.
const QUERY_FIELDS: [(&str, &str, Option<&str>); 10] = [
    ("text", "word  \"exact words\"  in:title", None),
    ("order", "sort:created-asc", None),
    ("people", "involves:NAME  mentions:NAME", None),
    ("reason", "reason:completed", Some("reason:completed")),
    ("", "reason:\"not planned\"", Some("reason:\"not planned\"")),
    (
        "comments",
        "comments:>3  commenter:NAME",
        Some("comments:>0"),
    ),
    ("reactions", "reactions:>5", Some("reactions:>0")),
    ("issue type", "type:NAME  no:type", Some("has:type")),
    ("blocked", "is:blocked  is:blocking", Some("is:blocked")),
    (
        "parent",
        "has:parent-issue  has:sub-issue",
        Some("has:parent-issue"),
    ),
];

/// The queries whose finds [`Fields::count`] wants counted, in order.
pub fn probes() -> Vec<&'static str> {
    QUERY_FIELDS
        .iter()
        .filter_map(|(_, _, probe)| *probe)
        .collect()
}

/// The fields that make columns (`--by`), then those only a query can name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fields {
    pub columns: Vec<Field>,
    pub queries: Vec<Field>,
}

pub const COMBINING: &str = "A space means and, - negates, label:a,b or (label:a OR author:b) means either. Dates are written out: no @today.";

fn count_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<Count> {
    let mut counts: Vec<Count> = Vec::new();
    for name in names {
        match counts.iter_mut().find(|count| count.name == name) {
            Some(count) => count.count += 1,
            None => counts.push(Count {
                name: name.to_owned(),
                count: 1,
                color: None,
            }),
        }
    }
    counts.sort_by_key(|count| std::cmp::Reverse(count.count));
    counts
}

fn named(name: &str, count: usize) -> Count {
    Count {
        name: name.to_owned(),
        count,
        color: None,
    }
}

fn field(name: &str, query: &str, counts: Vec<Count>) -> Field {
    let used = counts.iter().any(|count| count.count > 0);
    Field {
        name: name.to_owned(),
        query: query.to_owned(),
        counts,
        note: if used { "" } else { UNUSED }.to_owned(),
        used,
    }
}

fn with_none(mut field: Field, issues: &[&Issue], has: impl Fn(&Issue) -> bool) -> Field {
    let none = issues.iter().filter(|issue| !has(issue)).count();
    if field.used && none > 0 {
        field.counts.push(named("none", none));
    }
    field
}

fn count_labels(labels: &[&Label], issues: &[&Issue]) -> Vec<Count> {
    let mut counts: Vec<Count> = labels
        .iter()
        .map(|label| Count {
            name: label.name.clone(),
            count: issues
                .iter()
                .filter(|issue| issue.has_label(&label.name))
                .count(),
            color: Some(label.color.clone()),
        })
        .collect();
    counts.sort_by_key(|count| std::cmp::Reverse(count.count));
    counts
}

fn group_field(name: &str, labels: &[&Label], issues: &[&Issue]) -> Field {
    let counts = count_labels(labels, issues);
    let example = counts.first().map_or("NAME", |count| &count.name);
    let query = if example.contains(' ') {
        format!("label:\"{example}\"")
    } else {
        format!("label:{example}")
    };
    with_none(field(name, &query, counts), issues, |issue| {
        labels.iter().any(|label| issue.has_label(&label.name))
    })
}

fn date_field(name: &str, query: &str, stamps: &[&str], now: f64) -> Field {
    let counts = AGES
        .iter()
        .map(|age| {
            let count = stamps
                .iter()
                .filter(|stamp| age_of(stamp, now) == *age)
                .count();
            named(age, count)
        })
        .collect();
    field(name, query, counts)
}

impl Fields {
    /// Counts over the open issues; closing dates over the closed ones, and what only a query can
    /// name over all of them.
    pub fn count(counted: &Counted, now: f64) -> Self {
        let Counted {
            issues,
            labels,
            found,
        } = counted;
        let (open, closed): (Vec<&Issue>, Vec<&Issue>) =
            issues.iter().partition(|issue| issue.is_open());
        let mut columns = vec![field(
            "status",
            "is:open  is:closed",
            vec![named("open", open.len()), named("closed", closed.len())],
        )];
        for group in groups_of(labels) {
            let members: Vec<&Label> = labels
                .iter()
                .filter(|label| group_of(label).as_ref() == Some(&group))
                .collect();
            columns.push(group_field(&group, &members, &open));
        }
        let ungrouped: Vec<&Label> = labels
            .iter()
            .filter(|label| group_of(label).is_none())
            .collect();
        let unlabelled = open.iter().filter(|issue| issue.labels.is_empty()).count();
        let mut counts = count_labels(&ungrouped, &open);
        counts.push(named("any", open.len() - unlabelled));
        counts.push(named("none", unlabelled));
        columns.push(field("label", "label:NAME  has:label  no:label", counts));
        columns.push(field(
            "author",
            "author:NAME  author:@me",
            count_names(open.iter().map(|issue| issue.author.login.as_str())),
        ));
        columns.push(with_none(
            field(
                "assignee",
                "assignee:NAME  no:assignee",
                count_names(
                    open.iter()
                        .flat_map(|issue| issue.assignees.iter().map(|user| user.login.as_str())),
                ),
            ),
            &open,
            |issue| !issue.assignees.is_empty(),
        ));
        columns.push(with_none(
            field(
                "pr",
                "linked:pr  -linked:pr",
                count_names(
                    open.iter()
                        .filter_map(|issue| issue.pull_request.as_ref())
                        .map(|pull_request| pull_request.state()),
                ),
            ),
            &open,
            |issue| issue.pull_request.is_some(),
        ));
        columns.push(Field {
            name: "agent".to_owned(),
            query: "--by only: GitHub has no agents".to_owned(),
            counts: Vec::new(),
            note: "needs you, running, ended".to_owned(),
            used: true,
        });
        columns.push(with_none(
            field(
                "milestone",
                "milestone:NAME  no:milestone",
                count_names(
                    open.iter()
                        .filter_map(|issue| issue.milestone.as_ref())
                        .map(|milestone| milestone.title.as_str()),
                ),
            ),
            &open,
            |issue| issue.milestone.is_some(),
        ));
        let created: Vec<&str> = open.iter().map(|issue| issue.created_at.as_str()).collect();
        let updated: Vec<&str> = open.iter().map(|issue| issue.updated_at.as_str()).collect();
        let ended: Vec<&str> = closed
            .iter()
            .filter_map(|issue| issue.closed_at.as_deref())
            .collect();
        columns.push(date_field("created", "created:>2026-12-20", &created, now));
        columns.push(date_field("updated", "updated:<2026-12-01", &updated, now));
        columns.push(date_field(
            "closed",
            "closed:2026-12-01..2026-12-15",
            &ended,
            now,
        ));
        let mut found = found.iter();
        let queries = QUERY_FIELDS
            .iter()
            .map(|(name, query, probe)| {
                let count = probe.and_then(|_| found.next().copied());
                Field {
                    name: (*name).to_owned(),
                    query: (*query).to_owned(),
                    counts: Vec::new(),
                    note: match count {
                        Some(0) => UNUSED.to_owned(),
                        Some(count) => format!("{count} issues, open and closed"),
                        None => String::new(),
                    },
                    used: count != Some(0),
                }
            })
            .collect();
        Self { columns, queries }
    }
}

/// The qualifiers of GitHub's issue search.
pub const QUALIFIERS: [&str; 34] = [
    "archived",
    "assignee",
    "author",
    "blocked-by",
    "blocking",
    "closed",
    "commenter",
    "comments",
    "created",
    "has",
    "in",
    "interactions",
    "involves",
    "is",
    "label",
    "language",
    "linked",
    "mentions",
    "milestone",
    "no",
    "org",
    "parent-issue",
    "project",
    "reactions",
    "reason",
    "repo",
    "sort",
    "state",
    "sub-issue",
    "team",
    "type",
    "updated",
    "user",
    "app",
];
/// What `has:` and `no:` take.
pub const PRESENCES: [&str; 7] = [
    "assignee",
    "label",
    "milestone",
    "parent-issue",
    "project",
    "sub-issue",
    "type",
];

/// Words of a query, a quoted phrase kept whole with its quotes, parentheses dropped.
fn words(query: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut quoted = false;
    for character in query.chars() {
        if character == '"' {
            quoted = !quoted;
        }
        if !quoted && (character.is_whitespace() || character == '(' || character == ')') {
            words.push(String::new());
        } else if let Some(word) = words.last_mut() {
            word.push(character);
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

/// GitHub answers a query it does not understand with nothing, or with the part ignored, and says
/// neither. The first word of `query` it would do that to, and what is wrong with it.
pub fn query_warning(query: &str) -> Option<String> {
    words(query).iter().find_map(|word| {
        let (negated, bare) = match word.strip_prefix('-') {
            Some(bare) => (true, bare),
            None => (false, word.as_str()),
        };
        if bare.starts_with('"') {
            return None;
        }
        let (qualifier, value) = bare.split_once(':')?;
        if value.is_empty() {
            return None;
        }
        let qualifier = qualifier.to_lowercase();
        if !QUALIFIERS.contains(&qualifier.as_str()) {
            return Some(format!(
                "GitHub search has no {qualifier}: (F lists the fields)"
            ));
        }
        if qualifier == "has" || qualifier == "no" {
            if !PRESENCES.contains(&value) {
                return Some(format!(
                    "GitHub ignores {word}: {qualifier}: takes {}",
                    PRESENCES.join(", ")
                ));
            }
            if negated {
                let other = if qualifier == "no" { "has" } else { "no" };
                return Some(format!("GitHub ignores {word}: write {other}:{value}"));
            }
        }
        if value.contains("@today") {
            return Some(format!(
                "GitHub finds nothing for {word}: write the date out"
            ));
        }
        if qualifier == "label" && value.contains('*') {
            return Some(format!("GitHub finds nothing for {word}: name each label"));
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{PullRequest, epoch_of};

    fn label(name: &str) -> Label {
        Label {
            name: name.to_owned(),
            color: "d73a4a".to_owned(),
            ..Label::default()
        }
    }

    #[test]
    fn what_github_gets_wrong_silently_is_warned_about() {
        for fine in [
            "",
            "is:open label:bug,one-shot -label:wip",
            "(label:bug OR label:\"help wanted\") -linked:pr",
            "updated:>2026-12-01 created:2026-12-01..2026-12-02",
            "timeline: fold \"lable:x y\"",
            "has:assignee no:label",
        ] {
            assert_eq!(query_warning(fine), None, "{fine}");
        }
        for (wrong, says) in [
            ("is:open lable:bug", "no lable:"),
            ("(lable:bug OR label:x)", "no lable:"),
            ("-no:assignee", "write has:assignee"),
            ("no:readiness", "no: takes assignee"),
            ("updated:>@today-7d", "write the date out"),
            ("label:area:*", "name each label"),
        ] {
            let warning = query_warning(wrong).unwrap_or_default();
            assert!(warning.contains(says), "{wrong}: {warning}");
        }
    }

    #[test]
    fn fields_are_counted_and_the_unused_ones_kept() {
        let issue = |number: u64, state: &str, labels: &[&str]| Issue {
            number,
            state: state.to_owned(),
            labels: labels.iter().map(|name| label(name)).collect(),
            created_at: "2026-12-23T10:00:00Z".to_owned(),
            updated_at: "2026-12-23T10:00:00Z".to_owned(),
            ..Issue::default()
        };
        let mut issues = vec![
            issue(1, "OPEN", &["area:core"]),
            issue(2, "OPEN", &[]),
            issue(3, "CLOSED", &["area:core"]),
        ];
        issues[0].pull_request = Some(PullRequest {
            number: 9,
            draft: true,
        });
        issues[2].closed_at = Some("2026-12-01T10:00:00Z".to_owned());
        let mut found = vec![0; probes().len()];
        found[0] = 4;
        let fields = Fields::count(
            &Counted {
                issues,
                labels: vec![label("area:core"), label("priority:high")],
                found,
            },
            epoch_of("2026-12-23T12:00:00Z").unwrap(),
        );
        let said = |name: &str| {
            let field = fields
                .columns
                .iter()
                .chain(&fields.queries)
                .find(|field| field.name == name)
                .unwrap();
            let counts: Vec<String> = field
                .counts
                .iter()
                .map(|count| format!("{} {}", count.name, count.count))
                .collect();
            (field.used, counts.join(", "), field.note.clone())
        };
        let used = |counts: &str| (true, counts.to_owned(), String::new());
        let unused = |counts: &str| (false, counts.to_owned(), UNUSED.to_owned());
        assert_eq!(said("status"), used("open 2, closed 1"));
        assert_eq!(said("area"), used("area:core 1, none 1"));
        assert_eq!(said("priority"), unused("priority:high 0"));
        assert_eq!(said("pr"), used("draft 1, none 1"));
        assert_eq!(said("milestone"), unused(""));
        assert_eq!(
            said("closed"),
            used("last 24 h 0, last 7 days 0, last 30 days 1, older 0")
        );
        assert_eq!(said("reason").2, "4 issues, open and closed");
        assert_eq!(said("parent"), unused(""));
    }
}
