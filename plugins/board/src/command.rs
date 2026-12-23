//! The command line of the board: what `:` takes, and `tx board send` from outside. One line
//! changes the view (`query is:open label:bug | by area`) or does one other thing (`fields`).

use crate::fields::{PRESENCES, QUALIFIERS};
use crate::github::Label;
use crate::model::By;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// What is given changes, the rest of the view stays.
    View {
        query: Option<String>,
        by: Option<By>,
    },
    Fields,
    Refresh,
    Help,
    Quit,
}

pub const NAMES: [&str; 7] = ["query", "by", "plain", "fields", "refresh", "help", "quit"];

/// The command a word names: whole, `q`, or as much of it as names no other.
fn named(word: &str) -> Result<&'static str, String> {
    if word == "q" {
        return Ok("quit");
    }
    let mut matching = NAMES.iter().filter(|name| name.starts_with(word));
    match (matching.next(), matching.next()) {
        (Some(name), None) => Ok(name),
        _ => Err(format!(
            "{word}: not a board command ({})",
            NAMES.join(", ")
        )),
    }
}

/// Where the parts between `|` start and end, a `|` in quotes kept.
fn parts(line: &str) -> Vec<std::ops::Range<usize>> {
    let mut parts = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (index, character) in line.char_indices() {
        match character {
            '"' => quoted = !quoted,
            '|' if !quoted => {
                parts.push(start..index);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(start..line.len());
    parts
}

pub fn parse(line: &str) -> Result<Command, String> {
    let line = line.trim().trim_start_matches(':');
    let ranges = parts(line);
    let alone = ranges.len() == 1;
    let (mut query, mut by) = (None, None);
    for range in ranges {
        let part = line[range].trim();
        let (word, rest) = part.split_once(' ').unwrap_or((part, ""));
        let rest = rest.trim();
        let name = named(word)?;
        let other = match name {
            "query" => {
                query = Some(rest.to_owned());
                continue;
            }
            "by" => {
                by = Some(match rest {
                    "" => By::Status,
                    field => By::parse(field),
                });
                continue;
            }
            "plain" => {
                (query, by) = (Some(String::new()), Some(By::Status));
                continue;
            }
            "fields" => Command::Fields,
            "refresh" => Command::Refresh,
            "help" => Command::Help,
            _ => Command::Quit,
        };
        if !rest.is_empty() {
            return Err(format!("{name} takes nothing after it"));
        }
        if !alone {
            return Err(format!("{name} does not go with other commands"));
        }
        return Ok(other);
    }
    Ok(Command::View { query, by })
}

/// What could stand from byte `start` of the line on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Completion {
    pub start: usize,
    pub words: Vec<String>,
}

fn starting<'a>(words: impl IntoIterator<Item = &'a str>, typed: &str) -> Vec<String> {
    words
        .into_iter()
        .filter(|word| word.starts_with(typed))
        .map(str::to_owned)
        .collect()
}

/// Those that start with `typed`, then those that hold it, quoted where a space needs it.
fn holding<'a>(names: impl IntoIterator<Item = &'a str>, typed: &str) -> Vec<String> {
    let typed = typed.trim_start_matches('"').to_lowercase();
    let mut names: Vec<&str> = names
        .into_iter()
        .filter(|name| name.to_lowercase().contains(&typed))
        .collect();
    names.sort_by_key(|name| !name.to_lowercase().starts_with(&typed));
    names
        .into_iter()
        .map(|name| {
            if name.contains(' ') {
                format!("\"{name}\"")
            } else {
                name.to_owned()
            }
        })
        .collect()
}

/// Completes the end of `line` with the commands, the fields, GitHub's search qualifiers and
/// this repository's labels and people.
pub fn complete(line: &str, labels: &[Label], people: &[String]) -> Completion {
    let part = parts(line).pop().map_or(0, |range| range.start);
    let part = part + (line[part..].len() - line[part..].trim_start().len());
    let Some((word, rest)) = line[part..].split_once(' ') else {
        return Completion {
            start: part,
            words: starting(NAMES, &line[part..]),
        };
    };
    match named(word) {
        Ok("by") => {
            let typed = rest.trim_start();
            let fields = By::all(labels);
            Completion {
                start: line.len() - typed.len(),
                words: starting(fields.iter().map(By::name), typed),
            }
        }
        Ok("query") => complete_query(line, line.len() - rest.len(), labels, people),
        _ => Completion::default(),
    }
}

fn complete_query(line: &str, from: usize, labels: &[Label], people: &[String]) -> Completion {
    let mut quoted = false;
    let mut start = from;
    for (index, character) in line[from..].char_indices() {
        match character {
            '"' => quoted = !quoted,
            ' ' | '(' | ')' if !quoted => start = from + index + 1,
            _ => {}
        }
    }
    if line[start..].starts_with('-') {
        start += 1;
    }
    let Some((qualifier, value)) = line[start..].split_once(':') else {
        let mut words = starting(QUALIFIERS, &line[start..]);
        words.iter_mut().for_each(|word| word.push(':'));
        return Completion { start, words };
    };
    let value = value.rsplit(',').next().unwrap_or(value);
    let words = match qualifier {
        "label" => holding(labels.iter().map(|label| label.name.as_str()), value),
        "author" | "assignee" | "involves" | "mentions" | "commenter" => holding(
            std::iter::once("@me").chain(people.iter().map(String::as_str)),
            value,
        ),
        "is" => starting(["open", "closed", "blocked", "blocking", "locked"], value),
        "has" | "no" => starting(PRESENCES, value),
        "linked" => starting(["pr"], value),
        "reason" => holding(["completed", "not planned"], value),
        "in" => starting(["title", "body", "comments"], value),
        "sort" => starting(
            [
                "created-asc",
                "created-desc",
                "updated-asc",
                "updated-desc",
                "comments-desc",
            ],
            value,
        ),
        _ => Vec::new(),
    };
    Completion {
        start: line.len() - value.len(),
        words,
    }
}

/// The line being typed after `:`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    /// What Tab puts in, and which of it is in `text` now.
    pub completion: Completion,
    pub chosen: Option<usize>,
    /// How far back in the history `text` is from; 0: typed.
    back: usize,
}

impl Prompt {
    pub fn new(text: String, labels: &[Label], people: &[String]) -> Self {
        let completion = complete(&text, labels, people);
        Self {
            text,
            completion,
            chosen: None,
            back: 0,
        }
    }

    /// Puts the next completion in, or the one before.
    pub fn step(&mut self, forward: bool) {
        let count = self.completion.words.len();
        if count == 0 {
            return;
        }
        let next = match (self.chosen, forward) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(chosen), true) => (chosen + 1) % count,
            (Some(chosen), false) => (chosen + count - 1) % count,
        };
        self.chosen = Some(next);
        self.text.truncate(self.completion.start);
        self.text.push_str(&self.completion.words[next]);
    }

    /// An earlier line of `history`, or a later one; past the last, an empty line.
    pub fn recall(&mut self, history: &[String], earlier: bool) -> Option<String> {
        self.back = if earlier {
            (self.back + 1).min(history.len())
        } else {
            self.back.saturating_sub(1)
        };
        history
            .len()
            .checked_sub(self.back)
            .map(|index| history.get(index).cloned().unwrap_or_default())
    }

    /// Another text, as typed or recalled; the place in the history stays.
    pub fn set(&mut self, text: String, labels: &[Label], people: &[String]) {
        *self = Self {
            back: self.back,
            ..Self::new(text, labels, people)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(query: Option<&str>, by: Option<By>) -> Result<Command, String> {
        Ok(Command::View {
            query: query.map(str::to_owned),
            by,
        })
    }

    #[test]
    fn a_line_changes_what_it_names() {
        let area = || Some(By::Group("area".to_owned()));
        assert_eq!(
            parse("query is:open label:bug"),
            view(Some("is:open label:bug"), None)
        );
        assert_eq!(parse(":by area"), view(None, area()));
        assert_eq!(
            parse("query is:open | by area"),
            view(Some("is:open"), area())
        );
        assert_eq!(parse("query \"a | b\""), view(Some("\"a | b\""), None));
        assert_eq!(parse("query"), view(Some(""), None));
        assert_eq!(parse("by"), view(None, Some(By::Status)));
        assert_eq!(parse("plain"), view(Some(""), Some(By::Status)));
        assert_eq!(parse("q"), Ok(Command::Quit));
        assert_eq!(parse("ref"), Ok(Command::Refresh));
    }

    #[test]
    fn a_line_that_means_nothing_says_why() {
        for (line, says) in [
            ("", "not a board command"),
            ("qu", "not a board command"),
            ("lable:bug", "query, by, plain"),
            ("fields now", "takes nothing"),
            ("by area | quit", "does not go with"),
        ] {
            let error = parse(line).unwrap_err();
            assert!(error.contains(says), "{line}: {error}");
        }
    }

    #[test]
    fn the_end_of_a_line_is_completed() {
        let label = |name: &str| Label {
            name: name.to_owned(),
            ..Label::default()
        };
        let labels = [label("area:core"), label("bug"), label("help wanted")];
        let people = ["ada".to_owned()];
        let offered = |line: &str| -> Vec<String> {
            let completion = complete(line, &labels, &people);
            completion
                .words
                .iter()
                .map(|word| format!("{}{word}", &line[..completion.start]))
                .collect()
        };
        assert_eq!(offered("f"), ["fields"]);
        assert_eq!(offered("").len(), NAMES.len());
        assert_eq!(
            offered("by a"),
            ["by area", "by author", "by assignee", "by agent"]
        );
        assert_eq!(offered("query is:open | b"), ["query is:open | by"]);
        assert_eq!(offered("query is:open lab"), ["query is:open label:"]);
        assert_eq!(offered("query -label:b"), ["query -label:bug"]);
        assert_eq!(offered("query label:core"), ["query label:area:core"]);
        assert_eq!(
            offered("query label:bug,he"),
            ["query label:bug,\"help wanted\""]
        );
        assert_eq!(offered("query (author:a"), ["query (author:ada"]);
        assert_eq!(offered("query is:c"), ["query is:closed"]);
        assert!(offered("query timeline").is_empty() && offered("plain x").is_empty());
    }

    #[test]
    fn tab_steps_through_the_completions_and_arrows_through_the_history() {
        let mut prompt = Prompt::new("by a".to_owned(), &[], &[]);
        prompt.step(true);
        assert_eq!(prompt.text, "by author");
        prompt.step(true);
        assert_eq!(prompt.text, "by assignee");
        prompt.step(false);
        prompt.step(false);
        assert_eq!(prompt.text, "by agent");
        let history = ["by area".to_owned(), "plain".to_owned()];
        for (earlier, line) in [
            (true, "plain"),
            (true, "by area"),
            (true, "by area"),
            (false, "plain"),
            (false, ""),
        ] {
            let text = prompt.recall(&history, earlier).unwrap();
            assert_eq!(text, line);
            prompt.set(text, &[], &[]);
        }
    }
}
