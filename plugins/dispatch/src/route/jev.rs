//! The direct TypeSafe AI Jev API (OpenAPI 3.1.0, verified in W0-C `d6e8c569`):
//! `POST https://api.typesafe.ai/v1/systemone`, `Authorization: Bearer <TYPESAFE_API_KEY>`, model
//! pinned to `jev-1.16.0`. One forward pass answers the routing questions in parallel. The wire
//! structs are W0-C §4's; [`request`] builds the routing request and [`classification`] reads the
//! answers back. [`post`] sends it with `curl` (tx-ide-rs has no HTTP client and no async
//! runtime), the key handed over on stdin so it never shows in the process list.

use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::types::{AgentCard, Classification, ClassifierKind};

pub const DEFAULT_JEV_API_URL: &str = "https://api.typesafe.ai/v1/systemone";
pub const DEFAULT_JEV_MODEL: &str = "jev-1.16.0";
pub const DEFAULT_JEV_API_KEY_ENV: &str = "TYPESAFE_API_KEY";
/// The `target_agent` option meaning "no existing agent".
pub const NONE: &str = "NONE";
/// The `spawn_project` option meaning "no project named or implied".
pub const UNKNOWN: &str = "UNKNOWN";
pub const ACTIONS: [&str; 4] = ["existing_agent", "new_agent", "ide_chore", "unclear"];
const TIMEOUT_SECS: &str = "10";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemOneRequest {
    pub model: String,
    pub state: Value,
    pub questions: BTreeMap<String, Question>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assets: Option<BTreeMap<String, Asset>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Question {
    Noul {
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        criteria: Option<NoulCriteria>,
    },
    Choice {
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<Value>,
        /// Ordered map (`preserve_order`) of choice key -> description or null. 1..=255 entries.
        criteria: Map<String, Value>,
    },
    Score {
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<Value>,
        /// Ordered rubric descriptions starting at level 0. 1..=10 items.
        criteria: Vec<Value>,
    },
    Box {
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<Value>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoulCriteria {
    #[serde(rename = "true", skip_serializing_if = "Option::is_none")]
    pub when_true: Option<Value>,
    #[serde(rename = "false", skip_serializing_if = "Option::is_none")]
    pub when_false: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asset {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemOneResponse {
    pub model: String,
    pub answers: BTreeMap<String, Answer>,
    pub usage: Usage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Answer {
    Noul {
        noul: f64,
    },
    Choice {
        choice: String,
        confidence: f64,
        probabilities: BTreeMap<String, f64>,
    },
    Score {
        score: f64,
        confidence: f64,
        legend: BTreeMap<String, Value>,
        probabilities: BTreeMap<String, f64>,
    },
    Box {
        #[serde(rename = "box")]
        coordinates: BoxCoordinates,
        confidence: Option<f64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoxCoordinates {
    pub top: f64,
    pub bottom: f64,
    pub left: f64,
    pub right: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpBadRequestError {
    pub detail: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpValidationError {
    pub detail: Vec<ValidationError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationError {
    pub loc: Vec<Value>,
    pub msg: String,
    #[serde(rename = "type")]
    pub error_type: String,
    #[serde(default)]
    pub input: Option<String>,
    #[serde(default)]
    pub ctx: Option<Value>,
}

/// The sticky follow-up target as Jev sees it: an agent and a word for how fresh it is. Jev does
/// not compare numbers reliably (Jaggedness #3), so the TTL is applied in Rust and the age is a
/// label.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StickyHint {
    pub agent: String,
    /// `just now` (≤ 15 s) or `recent`.
    pub freshness: &'static str,
}

/// The `state` every question reads.
pub fn state(
    line: &str,
    focus_envelope: Option<&str>,
    sticky: Option<&StickyHint>,
    cards: &[AgentCard],
) -> Value {
    let agents: Vec<Value> = cards
        .iter()
        .map(|card| {
            json!({
                "name": card.name,
                "project": card.project,
                "branch": card.branch,
                "tags": card.tags,
                "state": card.state,
                "latest_summary": card.latest_summary,
                "recent_dispatches": card.recent_dispatches,
            })
        })
        .collect();
    json!({
        "user_line": line,
        "focus_envelope": focus_envelope,
        "sticky_target": sticky,
        "active_agents": agents,
    })
}

/// A card as a one-line `target_agent` option.
fn card_label(card: &AgentCard) -> String {
    let branch = card.branch.as_deref().unwrap_or("-");
    let summary = card.latest_summary.as_deref().unwrap_or("no summary yet");
    format!(
        "[project={}, branch={branch}, state={}] {summary}",
        card.project, card.state
    )
}

/// The routing request: `is_read`, `action`, `target_agent` (the cards, `NONE` last),
/// `spawn_project` (`projects`, `UNKNOWN` last) and `spawn_effort`, over one `state`.
pub fn request(
    model: &str,
    state: Value,
    cards: &[AgentCard],
    projects: &[String],
) -> SystemOneRequest {
    let mut questions = BTreeMap::new();
    questions.insert(
        "is_read".to_owned(),
        Question::Noul {
            instructions: Some(json!(
                "Is `user_line` a read-only question, status check, inspection, diff review, or explanation request that does NOT ask to modify code, run an IDE/tmux action, or spawn a new agent?"
            )),
            criteria: Some(NoulCriteria {
                when_true: Some(json!(
                    "Asking about status, progress, reasons, code behavior, diffs, or imperative read checks like 'check if tests pass', 'show me what X changed', 'verify whether...', 'inspect...', 'list files', or 'explain...'."
                )),
                when_false: Some(json!(
                    "Requesting code changes, bug fixes, new tests to be written, commits/reverts, spawning a new agent, or IDE/tmux actions like opening layouts, renaming/tagging agents, or opening artifacts in nvim."
                )),
            }),
        },
    );
    let mut actions = Map::new();
    for (key, text) in ACTIONS.iter().zip([
        "Directed at one of the currently active agents (either a question about it or a change/follow-up for its work).",
        "Explicitly requests starting, spinning up, or creating a brand-new coding agent for a task.",
        "An IDE, tmux, layout, naming, tagging, remote host, or artifact-viewer operation.",
        "Too vague, applies globally across all agents, or cannot be confidently mapped.",
    ]) {
        actions.insert((*key).to_owned(), json!(text));
    }
    questions.insert(
        "action".to_owned(),
        Question::Choice {
            instructions: Some(json!("Which action category best matches `user_line`?")),
            criteria: actions,
        },
    );
    let mut targets = Map::new();
    for card in cards {
        targets.insert(card.name.clone(), json!(card_label(card)));
    }
    targets.insert(
        NONE.to_owned(),
        json!("No specific existing agent matches."),
    );
    questions.insert(
        "target_agent".to_owned(),
        Question::Choice {
            instructions: Some(json!(
                "Which single active agent in `active_agents` does `user_line` refer to (considering `sticky_target` if present and on-topic), or NONE if none matches?"
            )),
            criteria: targets,
        },
    );
    let mut project_options = Map::new();
    for project in projects {
        project_options.insert(
            project.clone(),
            json!(format!("The task belongs in the `{project}` repository.")),
        );
    }
    project_options.insert(
        UNKNOWN.to_owned(),
        json!("No project is mentioned or clearly implied for a new spawn."),
    );
    questions.insert(
        "spawn_project".to_owned(),
        Question::Choice {
            instructions: Some(json!(
                "If spawning a new agent for `user_line`, which project repository should it run in?"
            )),
            criteria: project_options,
        },
    );
    questions.insert(
        "spawn_effort".to_owned(),
        Question::Score {
            instructions: Some(json!(
                "If spawning a new agent for `user_line`, how complex is the requested engineering task?"
            )),
            criteria: vec![
                json!("Trivial change (typo, flag, rename, 1-line edit)"),
                json!("Small focused task (single function or test)"),
                json!("Medium task (multi-file feature or bug fix)"),
                json!("Large task (subsystem refactor or multi-module feature)"),
                json!("Complex architectural task (cross-service design or deep research)"),
            ],
        },
    );
    SystemOneRequest {
        model: model.to_owned(),
        state,
        questions,
        assets: None,
    }
}

/// The answers as a [`Classification`]; `Err` names a missing or mistyped answer.
pub fn classification(response: &SystemOneResponse) -> Result<Classification, String> {
    let choice = |id: &str| match response.answers.get(id) {
        Some(Answer::Choice { probabilities, .. }) => Ok(probabilities.clone()),
        other => Err(format!("answer {id}: expected a choice, got {other:?}")),
    };
    let is_read = match response.answers.get("is_read") {
        Some(Answer::Noul { noul }) => *noul,
        other => return Err(format!("answer is_read: expected a noul, got {other:?}")),
    };
    let spawn_effort = match response.answers.get("spawn_effort") {
        Some(Answer::Score { score, .. }) => *score,
        other => {
            return Err(format!(
                "answer spawn_effort: expected a score, got {other:?}"
            ));
        }
    };
    Ok(Classification {
        classifier: ClassifierKind::Jev,
        is_read,
        action: choice("action")?,
        target: choice("target_agent")?,
        spawn_project: choice("spawn_project")?,
        spawn_effort,
    })
}

/// The `curl --config -` text: URL, headers and body, quoted for curl's config syntax.
pub fn curl_config(url: &str, key: &str, body: &str) -> String {
    let quote = |text: &str| {
        let mut quoted = String::from("\"");
        for character in text.chars() {
            match character {
                '\\' => quoted.push_str("\\\\"),
                '"' => quoted.push_str("\\\""),
                '\n' => quoted.push_str("\\n"),
                '\r' => quoted.push_str("\\r"),
                '\t' => quoted.push_str("\\t"),
                other => quoted.push(other),
            }
        }
        quoted.push('"');
        quoted
    };
    format!(
        "url = {}\nheader = {}\nheader = {}\ndata-raw = {}\n",
        quote(url),
        quote(&format!("Authorization: Bearer {key}")),
        quote("Content-Type: application/json"),
        quote(body)
    )
}

/// `POST`s `request` to `url`; the response, or `Err` with the HTTP status and body.
pub fn post(url: &str, key: &str, request: &SystemOneRequest) -> Result<SystemOneResponse, String> {
    let body = serde_json::to_string(request).map_err(|error| error.to_string())?;
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            TIMEOUT_SECS,
            "-w",
            "\n%{http_code}",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("curl: {error}"))?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(curl_config(url, key, &body).as_bytes())
        .map_err(|error| format!("curl: {error}"))?;
    let output = child
        .wait_with_output()
        .map_err(|error| format!("curl: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (body, status) = text.rsplit_once('\n').unwrap_or(("", &text));
    if status.trim() != "200" {
        return Err(format!("jev: HTTP {}: {}", status.trim(), body.trim()));
    }
    serde_json::from_str(body).map_err(|error| format!("jev: response: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(name: &str) -> AgentCard {
        AgentCard {
            name: name.to_owned(),
            project: "backend".to_owned(),
            branch: Some("feat/auth-retry".to_owned()),
            tags: vec!["auth".to_owned()],
            state: "waiting".to_owned(),
            latest_summary: Some("waiting on retry-policy decision".to_owned()),
            recent_dispatches: vec![],
            checkout: Some("/repos/backend".into()),
        }
    }

    #[test]
    fn the_request_matches_the_wire_schema() {
        let cards = [card("auth-refactor")];
        let sticky = StickyHint {
            agent: "auth-refactor".to_owned(),
            freshness: "just now",
        };
        let state = state("make retries exponential", None, Some(&sticky), &cards);
        let request = request(DEFAULT_JEV_MODEL, state, &cards, &["backend".to_owned()]);
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["model"], "jev-1.16.0");
        assert!(wire.get("assets").is_none());
        assert_eq!(wire["state"]["sticky_target"]["freshness"], "just now");
        assert!(
            wire["state"]["active_agents"][0].get("checkout").is_none(),
            "no local paths"
        );
        assert_eq!(wire["questions"]["is_read"]["type"], "noul");
        assert!(wire["questions"]["is_read"]["criteria"]["true"].is_string());
        let target = &wire["questions"]["target_agent"];
        assert_eq!(target["type"], "choice");
        let options: Vec<&String> = target["criteria"].as_object().unwrap().keys().collect();
        assert_eq!(options, ["auth-refactor", "NONE"], "NONE last");
        let projects: Vec<&String> = wire["questions"]["spawn_project"]["criteria"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(projects, ["backend", "UNKNOWN"]);
        let effort = &wire["questions"]["spawn_effort"];
        assert_eq!(effort["type"], "score");
        assert_eq!(effort["criteria"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn a_response_reads_into_a_classification() {
        let response: SystemOneResponse = serde_json::from_value(json!({
            "model": "jev-1.16.0",
            "answers": {
                "is_read": {"type": "noul", "noul": 0.03},
                "action": {"type": "choice", "choice": "existing_agent", "confidence": 0.96,
                           "probabilities": {"existing_agent": 0.97, "new_agent": 0.01, "ide_chore": 0.01, "unclear": 0.01}},
                "target_agent": {"type": "choice", "choice": "auth-refactor", "confidence": 0.955,
                                 "probabilities": {"auth-refactor": 0.96, "NONE": 0.04}},
                "spawn_project": {"type": "choice", "choice": "UNKNOWN", "confidence": 0.87,
                                  "probabilities": {"UNKNOWN": 0.9, "backend": 0.1}},
                "spawn_effort": {"type": "score", "score": 1.83, "confidence": 0.57,
                                 "legend": {"0": "Trivial"}, "probabilities": {"0": 0.05, "1": 0.25, "2": 0.55, "3": 0.12, "4": 0.03}}
            },
            "usage": {"input_tokens": 920, "output_tokens": 24}
        }))
        .unwrap();
        let classification = classification(&response).unwrap();
        assert_eq!(classification.classifier, ClassifierKind::Jev);
        assert_eq!(classification.is_read, 0.03);
        assert_eq!(classification.target["auth-refactor"], 0.96);
        assert_eq!(classification.spawn_effort, 1.83);

        let mut broken = response.clone();
        broken.answers.remove("action");
        assert!(classification_error(&broken).contains("action"));
    }

    fn classification_error(response: &SystemOneResponse) -> String {
        classification(response).unwrap_err()
    }

    #[test]
    fn validation_errors_deserialize() {
        let error: HttpValidationError = serde_json::from_value(json!({
            "detail": [{"loc": ["body", "questions"], "msg": "field required", "type": "missing"}]
        }))
        .unwrap();
        assert_eq!(error.detail[0].error_type, "missing");
    }

    #[test]
    fn the_curl_config_quotes_the_body_and_carries_the_key() {
        let config = curl_config("https://x/v1/systemone", "k\"ey", r#"{"a":"b\\c"}"#);
        assert!(config.contains(r#"header = "Authorization: Bearer k\"ey""#));
        assert!(config.contains(r#"data-raw = "{\"a\":\"b\\\\c\"}""#));
    }
}
