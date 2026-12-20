//! An agent's last public reply, as a one-line summary, read straight from its transcript
//! (`TxCore::conversation`) without starting its engine. Per engine, [`classify`] allowlists the
//! public text shapes (W0-A, artifact `21c02620`): Claude assistant text blocks with
//! `end_turn`/`stop_sequence` (final) or `tool_use` (commentary), never sidechains, API errors or
//! aborted streams; Codex `response_item` messages with `phase` `final_answer` or `commentary`;
//! Antigravity `PLANNER_RESPONSE` content with status `DONE`. Thinking, tool arguments and tool
//! results are never read.
//!
//! [`scan`] reads at most a [`TAIL_BUDGET`] tail in append order, starts over at each genuine
//! user turn, and keeps the current turn's latest final and latest public candidate; [`select`]
//! picks between them by the agent's fresh state. Anything else is a state fallback, never an
//! older turn's answer.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::Value;
use tx_core::{Agent, EngineKind, IdleReason, LlmEngineState, TxCore};

/// The most of a transcript's end that is read: an engineering bound, not an engine limit.
pub const TAIL_BUDGET: u64 = 8 * 1024 * 1024;
/// The longest summary, in characters, before an ellipsis: a finished reply in full, or nearly.
pub const SUMMARY_CHARACTERS: usize = 1200;
/// The longest one-line summary ([`summarize_line`]), in characters, before an ellipsis.
pub const LINE_CHARACTERS: usize = 280;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Claude,
    Codex,
    Antigravity,
}

impl Engine {
    pub fn of(kind: &EngineKind) -> Option<Self> {
        if *kind == EngineKind::CLAUDE {
            Some(Engine::Claude)
        } else if *kind == EngineKind::CODEX {
            Some(Engine::Codex)
        } else if *kind == EngineKind::ANTIGRAVITY {
            Some(Engine::Antigravity)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyKind {
    Final,
    Commentary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub text: String,
    pub kind: ReplyKind,
}

fn blocks(content: &Value, expected: &str) -> Option<String> {
    blocks_any(content, &[expected])
}

fn blocks_any(content: &Value, expected: &[&str]) -> Option<String> {
    let text = content
        .as_array()?
        .iter()
        .filter(|block| {
            block["type"]
                .as_str()
                .is_some_and(|kind| expected.contains(&kind))
        })
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (!text.trim().is_empty()).then(|| text.trim().to_owned())
}

/// One transcript record's public reply text, if it is one (an external JSON boundary).
pub fn classify(engine: Engine, record: &Value) -> Option<Candidate> {
    let (text, kind) = match engine {
        Engine::Claude => {
            if record["type"] != "assistant"
                || record["isSidechain"] == true
                || record["isApiErrorMessage"] == true
                || record["isAbortedMidStream"] == true
            {
                return None;
            }
            let message = &record["message"];
            if message["role"] != "assistant" {
                return None;
            }
            let kind = match message["stop_reason"].as_str() {
                Some("end_turn" | "stop_sequence") => ReplyKind::Final,
                Some("tool_use") => ReplyKind::Commentary,
                _ => return None,
            };
            (blocks(&message["content"], "text")?, kind)
        }
        Engine::Codex => {
            let payload = &record["payload"];
            if record["type"] != "response_item"
                || payload["type"] != "message"
                || payload["role"] != "assistant"
            {
                return None;
            }
            if !payload["status"].is_null() && payload["status"] != "completed" {
                return None;
            }
            let channel = payload["channel"].as_str();
            if matches!(channel, Some("analysis" | "summary")) {
                return None;
            }
            let kind = match payload["phase"].as_str().or(channel) {
                Some("final_answer" | "final") => ReplyKind::Final,
                Some("commentary") => ReplyKind::Commentary,
                _ => return None,
            };
            (blocks(&payload["content"], "output_text")?, kind)
        }
        Engine::Antigravity => {
            if record["type"] != "PLANNER_RESPONSE" || record["status"] != "DONE" {
                return None;
            }
            let text = record["content"].as_str()?.trim();
            if text.is_empty() {
                return None;
            }
            let has_tools = record["tool_calls"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty());
            let kind = if has_tools {
                ReplyKind::Commentary
            } else {
                ReplyKind::Final
            };
            (text.to_owned(), kind)
        }
    };
    Some(Candidate { text, kind })
}

/// Whether `record` starts a genuine user turn: what came before it is no longer current.
pub fn is_turn_boundary(engine: Engine, record: &Value) -> bool {
    match engine {
        Engine::Claude => {
            if record["type"] != "user" || record["isSidechain"] == true || record["isMeta"] == true
            {
                return false;
            }
            match &record["message"]["content"] {
                Value::String(text) => !text.trim().is_empty(),
                Value::Array(content) => {
                    content.iter().any(|block| block["type"] == "text")
                        && !content.iter().any(|block| block["type"] == "tool_result")
                }
                _ => false,
            }
        }
        Engine::Codex => {
            let payload = &record["payload"];
            (record["type"] == "event_msg" && payload["type"] == "task_started")
                || (record["type"] == "response_item"
                    && payload["type"] == "message"
                    && payload["role"] == "user")
        }
        Engine::Antigravity => record["type"] == "USER_INPUT",
    }
}

/// The words of `line`, control characters dropped, one space apart.
fn collapse(line: &str) -> String {
    line.split_whitespace()
        .map(|word| {
            word.chars()
                .filter(|character| !character.is_control())
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// At most `limit` characters of `text`, then `…` when it was longer.
fn bounded(text: &str, limit: usize) -> String {
    let mut characters = text.chars();
    let kept: String = characters.by_ref().take(limit).collect();
    if characters.next().is_some() {
        format!("{}…", kept.trim_end())
    } else {
        kept
    }
}

/// The reply kept for reading: each line's whitespace collapsed and control characters dropped,
/// line breaks kept and runs of blank lines made one paragraph break, at most
/// [`SUMMARY_CHARACTERS`] characters then `…`.
pub fn summarize(text: &str) -> String {
    let mut kept: Vec<String> = Vec::new();
    for line in text.lines().map(collapse) {
        if !line.is_empty() || kept.last().is_some_and(|last| !last.is_empty()) {
            kept.push(line);
        }
    }
    while kept.last().is_some_and(String::is_empty) {
        kept.pop();
    }
    bounded(&kept.join("\n"), SUMMARY_CHARACTERS)
}

/// One line: whitespace collapsed, control characters dropped, at most [`LINE_CHARACTERS`]
/// characters then `…`.
pub fn summarize_line(text: &str) -> String {
    bounded(&collapse(text), LINE_CHARACTERS)
}

/// Strips an outer `<tag ...>…</tag>` (or `<tag>…</tag>`) wrapper.
fn strip_tag_pair<'text>(text: &'text str, tag: &str) -> Option<&'text str> {
    let rest = text.strip_prefix('<')?.strip_prefix(tag)?;
    let open_end = match rest.as_bytes().first() {
        Some(b'>') => 0,
        Some(byte) if byte.is_ascii_whitespace() => rest.find('>')?,
        _ => return None,
    };
    let after_open = &rest[open_end + 1..];
    let closing = format!("</{tag}>");
    after_open.strip_suffix(&closing)
}

/// Strips a leading self-closing `<tx-command-prompt …/>` focus envelope.
fn strip_command_prompt(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("<tx-command-prompt")?;
    let next = rest.chars().next()?;
    if next.is_alphanumeric() || next == '_' || next == '-' {
        return None;
    }
    let close = rest.find('>')?;
    if !rest[..close].ends_with('/') {
        return None;
    }
    Some(&rest[close + 1..])
}

/// Cleans an operator prompt: strips `<from-user ...>…</from-user>`, `<from-agent ...>…</from-agent>`
/// and `<tx-command-prompt .../>` XML envelopes plus control characters, keeps line breaks, and
/// caps at [`SUMMARY_CHARACTERS`] characters.
pub fn clean_prompt(text: &str) -> Option<String> {
    fn trim_outer(value: &str) -> &str {
        value.trim_matches(|character: char| character.is_whitespace() || character.is_control())
    }
    let mut current = trim_outer(text);
    while let Some(inner) = strip_tag_pair(current, "from-user")
        .or_else(|| strip_tag_pair(current, "from-agent"))
        .or_else(|| strip_command_prompt(current))
    {
        current = trim_outer(inner);
    }
    let cleaned = summarize(current);
    (!cleaned.is_empty()).then_some(cleaned)
}

/// The cleaned operator prompt carried by a user turn boundary record, if any.
pub fn user_prompt(engine: Engine, record: &Value) -> Option<String> {
    let raw = match engine {
        Engine::Claude => {
            if record["type"] != "user" || record["isSidechain"] == true || record["isMeta"] == true
            {
                return None;
            }
            match &record["message"]["content"] {
                Value::String(text) => text.clone(),
                Value::Array(content) => {
                    if content.iter().any(|block| block["type"] == "tool_result") {
                        return None;
                    }
                    blocks_any(&record["message"]["content"], &["text"])?
                }
                _ => return None,
            }
        }
        Engine::Codex => {
            let payload = &record["payload"];
            if record["type"] != "response_item"
                || payload["type"] != "message"
                || payload["role"] != "user"
            {
                return None;
            }
            match &payload["content"] {
                Value::String(text) => text.clone(),
                Value::Array(_) => blocks_any(&payload["content"], &["input_text", "text"])?,
                _ => return None,
            }
        }
        Engine::Antigravity => {
            if record["type"] != "USER_INPUT" {
                return None;
            }
            record["content"].as_str()?.to_owned()
        }
    };
    clean_prompt(&raw)
}

/// What a bounded read of one transcript found in its current turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub latest_final: Option<String>,
    /// The latest public candidate of either kind.
    pub latest: Option<Candidate>,
    /// The current turn's cleaned operator prompt, if the boundary carried one.
    pub prompt: Option<String>,
    pub boundary_seen: bool,
    /// The read began after the file's start.
    pub truncated: bool,
    pub malformed_lines: usize,
    /// The last line is not (yet) a JSON record: a writer is mid-line.
    pub incomplete_tail: bool,
}

/// The last `budget` bytes of `path`, and whether that is not the whole file.
pub fn read_tail(path: &Path, budget: u64) -> io::Result<(Vec<u8>, bool)> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(budget);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((length - start) as usize);
    file.take(length - start).read_to_end(&mut bytes)?;
    Ok((bytes, start > 0))
}

/// Walks `bytes` (a transcript, or its tail when `truncated`) in append order.
pub fn scan(engine: Engine, bytes: &[u8], truncated: bool) -> Scan {
    let mut result = Scan {
        truncated,
        ..Scan::default()
    };
    let mut lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    if truncated && !lines.is_empty() {
        // the read began mid-line
        lines.remove(0);
    }
    // Claude writes one record per content block: same message, same slot, joined.
    let mut current_message: Option<(String, ReplyKind)> = None;
    let mut seen_uuids: Vec<String> = Vec::new();
    let last = lines.len().saturating_sub(1);
    for (number, line) in lines.iter().enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let record: Value = match serde_json::from_slice(line) {
            Ok(record) => record,
            Err(_) => {
                result.malformed_lines += 1;
                if number == last {
                    result.incomplete_tail = true;
                }
                continue;
            }
        };
        if is_turn_boundary(engine, &record) {
            result.boundary_seen = true;
            result.latest_final = None;
            result.latest = None;
            result.prompt = user_prompt(engine, &record);
            current_message = None;
            continue;
        }
        if engine == Engine::Claude
            && let Some(uuid) = record["uuid"].as_str()
        {
            if seen_uuids.iter().any(|seen| seen == uuid) {
                continue;
            }
            seen_uuids.push(uuid.to_owned());
        }
        let Some(mut candidate) = classify(engine, &record) else {
            continue;
        };
        let message_id = record["message"]["id"].as_str().map(str::to_owned);
        if let (Some(message_id), Some(latest)) = (&message_id, &result.latest)
            && current_message.as_ref() == Some(&(message_id.clone(), candidate.kind))
        {
            candidate.text = format!("{}\n{}", latest.text, candidate.text);
        }
        current_message = message_id.map(|id| (id, candidate.kind));
        if candidate.kind == ReplyKind::Final {
            result.latest_final = Some(candidate.text.clone());
        }
        result.latest = Some(candidate);
    }
    result
}

/// Why there is no transcript summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    EngineUnsupported,
    ConversationUnknown,
    ConversationUnavailable(String),
    TranscriptMissing,
    TranscriptUnreadable(String),
    NoCurrentPublicReply,
    ScanLimit,
    NotIdle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplySource {
    Transcript { kind: ReplyKind },
    StateFallback(FallbackReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastReply {
    pub summary: String,
    pub prompt: Option<String>,
    pub source: ReplySource,
}

impl LastReply {
    pub fn is_fallback(&self) -> bool {
        matches!(self.source, ReplySource::StateFallback(_))
    }
}

/// The reply a scan offers for an agent in `state`: a finished turn's final answer, a waiting
/// agent's latest public text, nothing while it starts or works.
pub fn select(
    scan: &Scan,
    state: LlmEngineState,
    idle_reason: Option<IdleReason>,
) -> Result<Candidate, FallbackReason> {
    if state != LlmEngineState::Idle {
        return Err(FallbackReason::NotIdle);
    }
    if scan.truncated && !scan.boundary_seen {
        return Err(FallbackReason::ScanLimit);
    }
    let candidate = match idle_reason {
        Some(IdleReason::Waiting) => scan.latest.clone(),
        Some(IdleReason::Finished) | None => scan.latest_final.clone().map(|text| Candidate {
            text,
            kind: ReplyKind::Final,
        }),
    };
    candidate.ok_or(FallbackReason::NoCurrentPublicReply)
}

/// What the inbox says when the transcript says nothing usable.
pub fn fallback_text(agent: &Agent) -> String {
    match (agent.state, agent.idle_reason) {
        (LlmEngineState::Idle, Some(IdleReason::Waiting)) => {
            format!("{} is waiting for input.", agent.name)
        }
        (LlmEngineState::Idle, _) => format!("{} finished a turn.", agent.name),
        (state, _) => format!("{} is {}.", agent.name, state.as_str()),
    }
}

fn transcript_reply(
    core: &TxCore,
    agent: &Agent,
) -> Result<(Candidate, Option<String>), (FallbackReason, Option<String>)> {
    let engine = Engine::of(&agent.engine).ok_or((FallbackReason::EngineUnsupported, None))?;
    let conversation = core
        .conversation(&agent.id)
        .map_err(|error| {
            (
                FallbackReason::ConversationUnavailable(error.to_string()),
                None,
            )
        })?
        .ok_or((FallbackReason::ConversationUnknown, None))?;
    let (bytes, truncated) =
        read_tail(&conversation.transcript_path, TAIL_BUDGET).map_err(|error| {
            let reason = if error.kind() == io::ErrorKind::NotFound {
                FallbackReason::TranscriptMissing
            } else {
                FallbackReason::TranscriptUnreadable(error.to_string())
            };
            (reason, None)
        })?;
    let scanned = scan(engine, &bytes, truncated);
    match select(&scanned, agent.state, agent.idle_reason) {
        Ok(candidate) => Ok((candidate, scanned.prompt)),
        Err(reason) => {
            let prompt = (reason == FallbackReason::NoCurrentPublicReply)
                .then_some(scanned.prompt)
                .flatten();
            Err((reason, prompt))
        }
    }
}

/// The cleaned operator prompt of `agent`'s current turn, read from its transcript regardless of
/// whether the agent is still working or idle; `None` when unavailable.
pub fn current_prompt(core: &TxCore, agent: &Agent) -> Option<String> {
    let engine = Engine::of(&agent.engine)?;
    let conversation = core.conversation(&agent.id).ok()??;
    let (bytes, truncated) = read_tail(&conversation.transcript_path, TAIL_BUDGET).ok()?;
    scan(engine, &bytes, truncated).prompt
}

/// `agent`'s last reply by its fresh record: a transcript summary, else a state fallback.
pub fn last_reply(core: &TxCore, agent: &Agent) -> LastReply {
    match transcript_reply(core, agent) {
        Ok((candidate, prompt)) => LastReply {
            summary: summarize(&candidate.text),
            prompt,
            source: ReplySource::Transcript {
                kind: candidate.kind,
            },
        },
        Err((reason, prompt)) => LastReply {
            summary: fallback_text(agent),
            prompt,
            source: ReplySource::StateFallback(reason),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/transcripts")
            .join(name);
        std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    fn finished(scan: &Scan) -> Result<Candidate, FallbackReason> {
        select(scan, LlmEngineState::Idle, Some(IdleReason::Finished))
    }

    fn waiting(scan: &Scan) -> Result<Candidate, FallbackReason> {
        select(scan, LlmEngineState::Idle, Some(IdleReason::Waiting))
    }

    #[test]
    fn claude_final_joins_blocks_and_skips_thinking_sidechains_and_errors() {
        let scan = scan(Engine::Claude, &fixture("claude.jsonl"), false);
        assert_eq!(scan.malformed_lines, 0);
        assert_eq!(scan.prompt.as_deref(), Some("Migrate the schema."));
        assert_eq!(
            finished(&scan).unwrap().text,
            "Finished the migration.\nAll tests pass."
        );
    }

    #[test]
    fn claude_waiting_shows_commentary_of_the_current_turn() {
        let scan = scan(Engine::Claude, &fixture("claude-waiting.jsonl"), false);
        assert_eq!(scan.prompt.as_deref(), Some("Now run the migration."));
        let candidate = waiting(&scan).unwrap();
        assert_eq!(
            candidate,
            Candidate {
                text: "I need to run the migration; approve?".to_owned(),
                kind: ReplyKind::Commentary
            }
        );
        // a finished read of the same turn has no final: never the previous turn's
        assert_eq!(finished(&scan), Err(FallbackReason::NoCurrentPublicReply));
    }

    #[test]
    fn codex_final_answer_only_from_response_items() {
        let scan = scan(Engine::Codex, &fixture("codex.jsonl"), false);
        assert_eq!(scan.prompt.as_deref(), Some("Make retries exponential."));
        assert_eq!(
            finished(&scan).unwrap().text,
            "Retry policy is now exponential."
        );
        assert_eq!(scan.latest.unwrap().kind, ReplyKind::Final);
    }

    #[test]
    fn antigravity_planner_content_and_tool_only_steps() {
        let scan = scan(Engine::Antigravity, &fixture("antigravity.jsonl"), false);
        assert_eq!(scan.prompt.as_deref(), Some("Review PR 2449."));
        assert_eq!(finished(&scan).unwrap().text, "Review posted on PR 2449.");
    }

    #[test]
    fn a_new_user_turn_forgets_the_previous_answer() {
        let bytes = br#"{"type":"PLANNER_RESPONSE","status":"DONE","content":"old answer"}
{"type":"USER_INPUT","content":"next question"}
{"type":"PLANNER_RESPONSE","status":"DONE","content":"reading","tool_calls":[{"name":"read_file"}]}
"#;
        let scan = scan(Engine::Antigravity, bytes, false);
        assert!(scan.boundary_seen);
        assert_eq!(scan.prompt.as_deref(), Some("next question"));
        assert_eq!(finished(&scan), Err(FallbackReason::NoCurrentPublicReply));
        assert_eq!(waiting(&scan).unwrap().kind, ReplyKind::Commentary);
    }

    #[test]
    fn prompt_extraction_handles_blocks_and_strips_xml_envelopes() {
        assert_eq!(
            clean_prompt("<from-user>hi</from-user>").as_deref(),
            Some("hi")
        );
        assert_eq!(
            clean_prompt("<from-user session=\"dispatch\">Fix the retry bug.</from-user>")
                .as_deref(),
            Some("Fix the retry bug.")
        );
        assert_eq!(
            clean_prompt("<from-agent session=\"frontdoor-orch\">Implement UX-NEON</from-agent>")
                .as_deref(),
            Some("Implement UX-NEON")
        );
        assert_eq!(
            clean_prompt("<tx-command-prompt session-name='home' pane-id='%5'/> status?")
                .as_deref(),
            Some("status?")
        );
        assert_eq!(
            clean_prompt(
                "\u{1c}<from-user session=\"prefix+/\"><tx-command-prompt pane-id='%5'/>\nCheck line 1\n\nCheck line 2\u{0007}</from-user>\u{1f}"
            )
            .as_deref(),
            Some("Check line 1\n\nCheck line 2")
        );
        assert_eq!(clean_prompt("<from-user>   </from-user>"), None);
        assert_eq!(
            clean_prompt("<from-userx>keep</from-userx>").as_deref(),
            Some("<from-userx>keep</from-userx>")
        );

        let long = "a".repeat(SUMMARY_CHARACTERS + 50);
        let capped = clean_prompt(&format!("<from-user>{long}</from-user>")).unwrap();
        assert_eq!(capped.chars().count(), SUMMARY_CHARACTERS + 1);
        assert!(capped.ends_with('…'));

        // Claude text-block user turn with XML envelope.
        let claude = br#"{"type":"user","uuid":"u1","isSidechain":false,"message":{"role":"user","content":[{"type":"text","text":"<from-user session=\"notes\">First line\nSecond line</from-user>"}]}}
{"type":"assistant","uuid":"a1","isSidechain":false,"message":{"id":"m1","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Done."}]}}
"#;
        let claude_scan = scan(Engine::Claude, claude, false);
        assert_eq!(
            claude_scan.prompt.as_deref(),
            Some("First line\nSecond line")
        );

        // Codex text block user turn with envelope; new task_started clears old prompt.
        let codex = br#"{"type":"event_msg","payload":{"type":"task_started"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"text","text":"<from-agent session=\"lead\">Run tests</from-agent>"}]}}
{"type":"response_item","payload":{"type":"message","id":"r1","status":"completed","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"All green."}]}}
"#;
        let codex_scan = scan(Engine::Codex, codex, false);
        assert_eq!(codex_scan.prompt.as_deref(), Some("Run tests"));

        let codex_next = br#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Old prompt"}]}}
{"type":"event_msg","payload":{"type":"task_started"}}
"#;
        assert_eq!(scan(Engine::Codex, codex_next, false).prompt, None);

        // Antigravity USER_INPUT with focus envelope.
        let agy = br#"{"type":"USER_INPUT","content":"<from-user session=\"home\"><tx-command-prompt session-name='home'/> Summarize PR</from-user>"}
{"type":"PLANNER_RESPONSE","status":"DONE","content":"Summary ready."}
"#;
        let agy_scan = scan(Engine::Antigravity, agy, false);
        assert_eq!(agy_scan.prompt.as_deref(), Some("Summarize PR"));
    }

    #[test]
    fn torn_tail_and_missing_newline() {
        let complete = br#"{"type":"PLANNER_RESPONSE","status":"DONE","content":"done"}"#;
        let scan_complete = scan(Engine::Antigravity, complete, false);
        assert_eq!(finished(&scan_complete).unwrap().text, "done");
        let torn = br#"{"type":"PLANNER_RESPONSE","status":"DONE","content":"done"}
{"type":"PLANNER_RES"#;
        let scan_torn = scan(Engine::Antigravity, torn, false);
        assert_eq!(scan_torn.malformed_lines, 1);
        assert!(scan_torn.incomplete_tail);
        assert_eq!(finished(&scan_torn).unwrap().text, "done");
        assert_eq!(scan(Engine::Claude, b"", false), Scan::default());
    }

    #[test]
    fn a_truncated_read_without_a_boundary_is_a_scan_limit() {
        let bytes = br#"partial line from the middle"}
{"type":"PLANNER_RESPONSE","status":"DONE","content":"maybe old"}
"#;
        let scan = scan(Engine::Antigravity, bytes, true);
        assert_eq!(scan.malformed_lines, 0, "the cut first line is dropped");
        assert_eq!(finished(&scan), Err(FallbackReason::ScanLimit));
    }

    #[test]
    fn read_tail_bounds_the_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        std::fs::write(&path, b"0123456789").unwrap();
        assert_eq!(read_tail(&path, 4).unwrap(), (b"6789".to_vec(), true));
        assert_eq!(
            read_tail(&path, 100).unwrap(),
            (b"0123456789".to_vec(), false)
        );
    }

    #[test]
    fn working_agents_have_no_reply() {
        let scan = scan(Engine::Antigravity, &fixture("antigravity.jsonl"), false);
        assert_eq!(
            select(&scan, LlmEngineState::Working, None),
            Err(FallbackReason::NotIdle)
        );
    }

    #[test]
    fn summaries_keep_paragraphs_within_their_bound_and_lines_are_one_line() {
        assert_eq!(
            summarize("  Fixed  the\tretry. \u{1b}[31m\n\n\n\nAll tests pass.\nPR #12.\n\n"),
            "Fixed the retry. [31m\n\nAll tests pass.\nPR #12."
        );
        let long = "é".repeat(SUMMARY_CHARACTERS + 1);
        let summary = summarize(&long);
        assert_eq!(summary.chars().count(), SUMMARY_CHARACTERS + 1);
        assert!(summary.ends_with('…'));
        assert_eq!(summarize_line("  a\n\tb \u{1b}[31mc  "), "a b [31mc");
        let line = summarize_line(&"word ".repeat(100));
        assert!(
            line.chars().count() <= LINE_CHARACTERS + 1 && line.ends_with('…'),
            "{line}"
        );
    }
}
