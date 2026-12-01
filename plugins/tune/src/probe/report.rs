//! What a probe found: the requests the engine sent, each as its parts, with their sizes. The
//! [`Report`] is what `--json` prints; [`render`] makes the text from the same value.
//!
//! Characters are counted. Tokens are not: nothing counts them offline, so `tokens_estimate` is
//! the characters divided by [`CHARACTERS_PER_TOKEN`], said to be an estimate wherever shown.

use serde::Serialize;
use serde_json::{Map, Value};

use super::launch::TASK;
use super::recorder::Recorded;
use crate::output::{Align, Table, percent, thousands};

/// What the estimate divides by. The local Qwen3.6 server counted the parts of this same request
/// at 3.7 to 4.1 characters per token (2026-12-01); another tokenizer differs, and Claude's
/// counts more tokens.
pub const CHARACTERS_PER_TOKEN: f64 = 4.0;
const LABEL_CHARACTERS: usize = 60;

pub fn estimate(characters: u64) -> u64 {
    (characters as f64 / CHARACTERS_PER_TOKEN).round() as u64
}

/// Where in a request a part is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    System,
    Tools,
    Messages,
}

/// Whose a part is, said only where it can be shown: `Tx` is the profile text found verbatim,
/// `Probe` the task and the stubbed exchange after it, `Engine` everything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Owner {
    Engine,
    Tx,
    Probe,
}

/// A request that carries the agent's task is `Main`: a step of its work. Any other request to
/// the model is `Side`: something the engine asks on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Main,
    Side,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Size {
    pub characters: u64,
    pub tokens_estimate: u64,
}

impl Size {
    fn of<'a>(parts: impl IntoIterator<Item = &'a Part>) -> Self {
        let characters = parts.into_iter().map(|part| part.characters).sum();
        Self {
            characters,
            tokens_estimate: estimate(characters),
        }
    }
}

/// One piece of a request: a system block, a tool's definition, a block of a message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Part {
    /// Its place in the request: `system[2]`, `tools[Read]`, `messages[0].content[1]`.
    #[serde(rename = "where")]
    pub location: String,
    pub group: Group,
    /// From the part itself: a tool's name, a text's first line.
    pub label: String,
    pub owner: Owner,
    /// The role of the message a part of `Messages` is in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// A tool whose definition the engine marks as loaded on demand.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred: Option<bool>,
    pub characters: u64,
    pub tokens_estimate: u64,
    #[serde(skip)]
    pub text: String,
}

impl Part {
    /// A part of the engine's, labelled by its first line.
    pub fn new(location: impl Into<String>, group: Group, text: impl Into<String>) -> Self {
        let text = text.into();
        let characters = text.chars().count() as u64;
        Self {
            location: location.into(),
            group,
            label: label(&text),
            owner: Owner::Engine,
            role: None,
            deferred: None,
            characters,
            tokens_estimate: estimate(characters),
            text,
        }
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn owner(mut self, owner: Owner) -> Self {
        self.owner = owner;
        self
    }

    pub fn role(mut self, role: impl Into<String>) -> Self {
        self.role = Some(role.into());
        self
    }

    pub fn deferred(mut self, deferred: bool) -> Self {
        self.deferred = Some(deferred);
        self
    }

    /// The agent's first message, as the probe gave it.
    pub fn is_task(&self) -> bool {
        self.group == Group::Messages && self.text.trim() == TASK
    }
}

/// The first line of `text` that says something: not blank, and not a lone tag such as
/// `<system-reminder>`. Cut to [`LABEL_CHARACTERS`].
fn label(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !(line.is_empty() || line.starts_with('<') && line.ends_with('>')))
        .unwrap_or("");
    if line.chars().count() <= LABEL_CHARACTERS {
        return line.to_owned();
    }
    let cut: String = line.chars().take(LABEL_CHARACTERS - 1).collect();
    format!("{}…", cut.trim_end())
}

/// One request to the model, divided by the module that knows its protocol.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Split {
    pub model: Option<String>,
    /// How the engine's client names itself.
    pub client: Option<String>,
    /// What the request sets besides its text: limits, thinking, effort, protocol options.
    pub settings: Map<String, Value>,
    /// In the order the request carries them.
    pub parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Request {
    /// Its position among everything the engine sent, from 1.
    pub index: usize,
    pub kind: Kind,
    /// Which step of the agent's work a main request is, from 1.
    pub step: Option<usize>,
    pub model: Option<String>,
    pub settings: Map<String, Value>,
    #[serde(flatten)]
    pub size: Size,
    /// For a step after the first: where the parts of the step before were that are no longer
    /// there unchanged and in place. Empty is what a prompt cache needs.
    pub changed: Option<Vec<String>>,
    /// For a step after the first: the size of the parts that came after the earlier ones.
    pub added_characters: Option<u64>,
    pub parts: Vec<Part>,
}

/// Something the engine asked the endpoint that is not a request to the model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Other {
    pub index: usize,
    pub method: String,
    pub path: String,
    /// What the stand-in answered.
    pub status: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub definition: String,
    pub engine: String,
    /// As the first main request names it.
    pub model: Option<String>,
    /// As tx asked the engine for it.
    pub effort: Option<String>,
    pub client: Option<String>,
    pub tokens_estimate_method: String,
    /// What every step carries: the first main request without the probe's own parts.
    pub fixed: Size,
    pub requests: Vec<Request>,
    pub other_requests: Vec<Other>,
    pub notes: Vec<String>,
}

/// The report of what the engine sent: each request with the status it was answered with and,
/// for a request to the model, its parts.
pub fn build<'a>(
    definition: &str,
    engine: &str,
    effort: Option<String>,
    served: impl IntoIterator<Item = (&'a Recorded, u16, Option<Split>)>,
    notes: Vec<String>,
) -> Report {
    let mut requests: Vec<Request> = Vec::new();
    let mut other_requests = Vec::new();
    let mut client = None;
    for (position, (recorded, status, split)) in served.into_iter().enumerate() {
        let index = position + 1;
        let Some(mut split) = split else {
            other_requests.push(Other {
                index,
                method: recorded.method.clone(),
                path: recorded.path().to_owned(),
                status,
            });
            continue;
        };
        let mut request = Request {
            index,
            kind: Kind::Side,
            step: None,
            model: split.model,
            settings: split.settings,
            size: Size::default(),
            changed: None,
            added_characters: None,
            parts: Vec::new(),
        };
        if split.parts.iter().any(Part::is_task) {
            // The task and everything after the model's first answer exist only because of
            // the probe.
            let answered = split
                .parts
                .iter()
                .position(|part| part.role.as_deref() == Some("assistant"))
                .unwrap_or(split.parts.len());
            for (place, part) in split.parts.iter_mut().enumerate() {
                if place >= answered || part.is_task() {
                    part.owner = Owner::Probe;
                }
            }
            let earlier: Vec<&Request> = requests
                .iter()
                .filter(|request| request.kind == Kind::Main)
                .collect();
            if let Some(before) = earlier.last() {
                let unchanged = |(place, part): &(usize, &Part)| {
                    split
                        .parts
                        .get(*place)
                        .is_some_and(|now| now.group == part.group && now.text == part.text)
                };
                request.changed = Some(
                    before
                        .parts
                        .iter()
                        .enumerate()
                        .filter(|placed| !unchanged(placed))
                        .map(|(_, part)| part.location.clone())
                        .collect(),
                );
                request.added_characters =
                    Some(Size::of(split.parts.iter().skip(before.parts.len())).characters);
            }
            request.kind = Kind::Main;
            request.step = Some(earlier.len() + 1);
            client = client.or(split.client);
        }
        request.size = Size::of(&split.parts);
        request.parts = split.parts;
        requests.push(request);
    }
    let first = requests.iter().find(|request| request.kind == Kind::Main);
    Report {
        definition: definition.to_owned(),
        engine: engine.to_owned(),
        model: first.and_then(|request| request.model.clone()),
        effort,
        client,
        tokens_estimate_method: format!("characters / {CHARACTERS_PER_TOKEN:.1}"),
        fixed: first.map_or_else(Size::default, |request| {
            Size::of(
                request
                    .parts
                    .iter()
                    .filter(|part| part.owner != Owner::Probe),
            )
        }),
        requests,
        other_requests,
        notes,
    }
}

fn approximately(tokens: u64) -> String {
    format!("~{}", thousands(tokens))
}

fn size_row(table: &mut Table, name: String, size: Size, whole: u64) {
    table.row([
        name,
        thousands(size.characters),
        percent(size.characters, whole),
        approximately(size.tokens_estimate),
    ]);
}

fn count(number: usize, one: &str, many: &str) -> String {
    format!("{number} {}", if number == 1 { one } else { many })
}

/// A setting as one word or two: a scalar as it is, a list as how many, an object as JSON.
fn setting(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.len().to_string(),
        other => other.to_string(),
    }
}

/// The table of what every step carries: the tools, largest first, then every other part of the
/// first main request that is not the probe's own, largest first.
fn fixed_table(request: &Request, fixed: Size) -> String {
    let mut table = Table::new([Align::Left, Align::Right, Align::Right, Align::Right]);
    table.row(["every step carries", "characters", "share", "~tokens"]);
    let whole = fixed.characters;
    let carried = |group: Group| {
        request
            .parts
            .iter()
            .filter(move |part| part.owner != Owner::Probe && (part.group == group))
    };

    let mut tools: Vec<&Part> = carried(Group::Tools).collect();
    if !tools.is_empty() {
        tools.sort_by_key(|part| std::cmp::Reverse(part.characters));
        let name = format!("tools ({})", tools.len());
        size_row(&mut table, name, Size::of(tools.iter().copied()), whole);
        for tool in tools {
            let deferred = if tool.deferred == Some(true) {
                " (deferred)"
            } else {
                ""
            };
            let name = format!("  {}{deferred}", tool.label);
            size_row(&mut table, name, Size::of([tool]), whole);
        }
    }

    let mut rest: Vec<(String, Size)> = Vec::new();
    let system = |owner: Owner| carried(Group::System).filter(move |part| part.owner == owner);
    if system(Owner::Tx).next().is_some() {
        let name = "tx profile (roles and definition)".to_owned();
        rest.push((name, Size::of(system(Owner::Tx))));
    }
    let engine_parts = system(Owner::Engine).count();
    if engine_parts > 0 {
        let name = format!(
            "engine system prompt ({})",
            count(engine_parts, "part", "parts")
        );
        rest.push((name, Size::of(system(Owner::Engine))));
    }
    for part in carried(Group::Messages) {
        let role = part.role.as_deref().unwrap_or("message");
        rest.push((format!("{role} message: {}", part.label), Size::of([part])));
    }
    rest.sort_by_key(|(_, size)| std::cmp::Reverse(size.characters));
    for (name, size) in rest {
        size_row(&mut table, name, size, whole);
    }
    size_row(&mut table, "total".to_owned(), fixed, whole);
    table.render()
}

/// The report as text.
pub fn render(report: &Report) -> String {
    let mut text = String::new();
    let head: Vec<String> = [
        Some(report.definition.clone()),
        Some(report.engine.clone()),
        report.model.clone(),
        report
            .effort
            .as_ref()
            .map(|effort| format!("effort {effort}")),
        report.client.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    text.push_str(&head.join(" · "));
    text.push('\n');

    let of_kind = |kind: Kind| {
        report
            .requests
            .iter()
            .filter(move |request| request.kind == kind)
    };
    let (main, side) = (of_kind(Kind::Main).count(), of_kind(Kind::Side).count());
    let mut counts = vec![
        format!("{main} main ({})", count(main, "step", "steps")),
        format!("{side} side"),
    ];
    if !report.other_requests.is_empty() {
        counts.push(format!("{} other", report.other_requests.len()));
    }
    let total = report.requests.len() + report.other_requests.len();
    text.push_str(&format!(
        "{}: {}\n",
        count(total, "request", "requests"),
        counts.join(", ")
    ));

    if let Some(first) = of_kind(Kind::Main).next() {
        text.push('\n');
        text.push_str(&fixed_table(first, report.fixed));
        for request in of_kind(Kind::Main).skip(1) {
            let changed = request.changed.as_deref().unwrap_or_default();
            let prefix = if changed.is_empty() {
                "everything before it unchanged".to_owned()
            } else {
                format!("changed since the step before: {}", changed.join(", "))
            };
            text.push_str(&format!(
                "step {}: {prefix}; {} characters added\n",
                request.step.unwrap_or_default(),
                thousands(request.added_characters.unwrap_or_default())
            ));
        }
        let settings: Vec<String> = first
            .settings
            .iter()
            .map(|(key, value)| format!("{key} {}", setting(value)))
            .collect();
        if !settings.is_empty() {
            text.push_str(&format!("sent with: {}\n", settings.join(" · ")));
        }
    }

    if side > 0 {
        text.push_str("\nside requests\n");
        let mut table = Table::new([
            Align::Right,
            Align::Left,
            Align::Left,
            Align::Right,
            Align::Right,
        ]);
        for request in of_kind(Kind::Side) {
            let largest = request.parts.iter().max_by_key(|part| part.characters);
            table.row([
                format!("  {}", request.index),
                request.model.clone().unwrap_or_default(),
                largest.map_or_else(String::new, |part| part.label.clone()),
                thousands(request.size.characters),
                approximately(request.size.tokens_estimate),
            ]);
        }
        text.push_str(&table.render());
    }

    if !report.other_requests.is_empty() {
        text.push_str("\nother requests\n");
        for other in &report.other_requests {
            text.push_str(&format!(
                "  {}  {} {} (answered {})\n",
                other.index, other.method, other.path, other.status
            ));
        }
    }

    text.push_str(&format!(
        "\n~tokens are an estimate, characters ÷ {CHARACTERS_PER_TOKEN:.1}: nothing counts tokens offline, and a\n\
         model's own count differs (Claude's is higher). `tx tune diagnose <agent>` reports what a\n\
         real session measured.\n"
    ));
    for note in &report.notes {
        text.push_str(&format!("note: {note}\n"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_is_the_first_line_that_says_something_cut_to_length() {
        assert_eq!(
            label("\n<system-reminder>\nAs you answer\nmore"),
            "As you answer"
        );
        assert_eq!(label("<only-a-tag>"), "");
        let cut = label(&"word ".repeat(30));
        assert_eq!(cut.chars().count(), LABEL_CHARACTERS);
        assert!(cut.ends_with("word…"), "{cut}");
    }

    #[test]
    fn a_part_serialises_its_place_as_where_and_leaves_its_text_out() {
        let part = Part::new("tools[Read]", Group::Tools, "{\"name\":\"Żółw\"}").label("Read");
        assert_eq!(
            serde_json::to_value(&part).unwrap(),
            serde_json::json!({
                "where": "tools[Read]", "group": "tools", "label": "Read", "owner": "engine",
                "characters": 15, "tokens_estimate": 4,
            })
        );
    }
}
