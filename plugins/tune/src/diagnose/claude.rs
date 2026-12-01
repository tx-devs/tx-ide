//! Transcript reader for Claude Code and Neywa JSONL transcripts.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use serde_json::Value;
use tx_chat::transcript::clock::parse_iso;

use super::{Compaction, ParsedTranscript, Step};

pub fn parse_file(path: &Path) -> io::Result<ParsedTranscript> {
    parse_reader(BufReader::new(File::open(path)?))
}

pub fn parse_reader(reader: impl BufRead) -> io::Result<ParsedTranscript> {
    let mut api_request_starts: HashMap<String, i64> = HashMap::new();
    let mut builders: Vec<StepBuilder> = Vec::new();
    let mut index_by_message_id: HashMap<String, usize> = HashMap::new();
    let mut compactions = Vec::new();
    let mut turns = 0u64;
    let mut latest_model = None;
    let mut skipped_lines = 0u64;

    for line_result in reader.lines() {
        let line = line_result?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(trimmed) else {
            skipped_lines += 1;
            continue;
        };
        if !entry.is_object() {
            skipped_lines += 1;
            continue;
        }
        if entry["isSidechain"].as_bool() == Some(true) {
            continue;
        }

        match entry["type"].as_str() {
            Some("api-request") => {
                if let (Some(request_id), Some(timestamp)) = (
                    entry["id"].as_str(),
                    entry["timestamp"].as_str().and_then(parse_milliseconds),
                ) {
                    api_request_starts.insert(request_id.to_owned(), timestamp);
                }
            }
            Some("system") => match entry["subtype"].as_str() {
                Some("turn_duration") => turns += 1,
                Some("compact_boundary") => {
                    let metadata = &entry["compactMetadata"];
                    compactions.push(Compaction {
                        after_step: builders.len() as u64,
                        trigger: metadata["trigger"].as_str().map(str::to_owned),
                        pre_tokens: metadata["preTokens"].as_u64(),
                        post_tokens: metadata["postTokens"].as_u64(),
                        duration_ms: metadata["durationMs"].as_u64(),
                    });
                }
                _ => {}
            },
            Some("assistant") => {
                let message = &entry["message"];
                let model = message["model"].as_str();
                if model == Some("<synthetic>") || !message["usage"].is_object() {
                    continue;
                }
                let Some(message_id) = message["id"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                if let Some(model_name) = model {
                    latest_model = Some(model_name.to_owned());
                }
                let index = *index_by_message_id
                    .entry(message_id.to_owned())
                    .or_insert_with(|| {
                        let next = builders.len();
                        builders.push(StepBuilder::default());
                        next
                    });
                builders[index].merge(&entry, message);
            }
            _ => {}
        }
    }

    let steps = builders
        .into_iter()
        .enumerate()
        .map(|(index, builder)| builder.finish((index + 1) as u64, &api_request_starts))
        .collect();

    Ok(ParsedTranscript {
        steps,
        turns,
        compactions,
        latest_model,
        skipped_lines,
    })
}

fn parse_milliseconds(text: &str) -> Option<i64> {
    parse_iso(text).map(|seconds| (seconds * 1000.0).round() as i64)
}

#[derive(Default)]
struct StepBuilder {
    request_reference: Option<String>,
    last_timestamp_ms: Option<i64>,
    uncached_tokens: u64,
    cache_creation_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
    thinking_tokens: Option<u64>,
    thinking_duration_ms: Option<u64>,
    thinking_characters: u64,
    has_thinking: bool,
    has_text: bool,
    has_tool_use: bool,
    has_tool_call_in_thinking: bool,
    stop_reason: Option<String>,
}

impl StepBuilder {
    fn merge(&mut self, entry: &Value, message: &Value) {
        if let Some(reference) = entry["requestRef"].as_str() {
            self.request_reference = Some(reference.to_owned());
        }
        if let Some(milliseconds) = entry["timestamp"].as_str().and_then(parse_milliseconds) {
            self.last_timestamp_ms = Some(milliseconds);
        }
        if let Some(reason) = message["stop_reason"].as_str() {
            self.stop_reason = Some(reason.to_owned());
        }
        if let Some(milliseconds) = entry["thinkingDurationMs"].as_u64() {
            self.thinking_duration_ms = Some(self.thinking_duration_ms.unwrap_or(0) + milliseconds);
        }

        let usage = &message["usage"];
        self.uncached_tokens = usage["input_tokens"].as_u64().unwrap_or(0);
        self.cache_creation_tokens = usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        self.cache_read_tokens = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
        self.output_tokens = usage["output_tokens"].as_u64().unwrap_or(0);
        if let Some(tokens) = usage["output_tokens_details"]["thinking_tokens"]
            .as_u64()
            .filter(|count| *count > 0)
        {
            self.thinking_tokens = Some(tokens);
        }

        if let Some(blocks) = message["content"].as_array() {
            for block in blocks {
                match block["type"].as_str() {
                    Some("thinking") => {
                        self.has_thinking = true;
                        if let Some(text) = block["thinking"].as_str() {
                            self.thinking_characters += text.chars().count() as u64;
                            self.has_tool_call_in_thinking |= text.contains("<tool_call>");
                        }
                    }
                    Some("text")
                        if block["text"]
                            .as_str()
                            .is_some_and(|text| !text.trim().is_empty()) =>
                    {
                        self.has_text = true;
                    }
                    Some("tool_use") => self.has_tool_use = true,
                    _ => {}
                }
            }
        }
    }

    fn finish(self, step: u64, api_request_starts: &HashMap<String, i64>) -> Step {
        let prompt_tokens =
            self.uncached_tokens + self.cache_creation_tokens + self.cache_read_tokens;
        let start = self
            .request_reference
            .as_deref()
            .and_then(|reference| api_request_starts.get(reference).copied());
        let duration_ms = match (start, self.last_timestamp_ms) {
            (Some(start), Some(end)) if end >= start => Some((end - start) as u64),
            _ => None,
        };
        let thinking_only_end = self.has_thinking
            && !self.has_text
            && !self.has_tool_use
            && matches!(
                self.stop_reason.as_deref(),
                Some("end_turn" | "max_tokens") | None
            );

        Step {
            step,
            prompt_tokens,
            uncached_tokens: self.uncached_tokens,
            cache_creation_tokens: self.cache_creation_tokens,
            cache_read_tokens: self.cache_read_tokens,
            output_tokens: self.output_tokens,
            duration_ms,
            thinking_tokens: self.thinking_tokens,
            thinking_duration_ms: self.thinking_duration_ms,
            thinking_characters: (self.thinking_characters > 0).then_some(self.thinking_characters),
            stop_reason: self.stop_reason,
            thinking_only_end,
            tool_call_in_thinking: self.has_tool_call_in_thinking && !self.has_tool_use,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn groups_multiline_messages_durations_thinking_and_compaction() {
        let transcript = "\
bad json\n\
{\"type\":\"api-request\",\"id\":\"r1\",\"timestamp\":\"2026-12-01T13:45:01.000Z\"}\n\
{\"type\":\"assistant\",\"requestRef\":\"r1\",\"timestamp\":\"2026-12-01T13:45:05.000Z\",\"thinkingDurationMs\":3500,\"message\":{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"\"}],\"usage\":{\"input_tokens\":2,\"cache_creation_input_tokens\":7811,\"cache_read_input_tokens\":8050,\"output_tokens\":286,\"output_tokens_details\":{\"thinking_tokens\":22}}}}\n\
{\"type\":\"assistant\",\"requestRef\":\"r1\",\"timestamp\":\"2026-12-01T13:45:06.200Z\",\"message\":{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"tool_use\",\"name\":\"Read\"}],\"usage\":{\"input_tokens\":2,\"cache_creation_input_tokens\":7811,\"cache_read_input_tokens\":8050,\"output_tokens\":286,\"output_tokens_details\":{\"thinking_tokens\":22}}}}\n\
{\"type\":\"assistant\",\"timestamp\":\"2026-12-01T13:45:07.000Z\",\"message\":{\"id\":\"syn\",\"model\":\"<synthetic>\",\"content\":[{\"type\":\"text\",\"text\":\"err\"}],\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}}\n\
{\"type\":\"assistant\",\"isSidechain\":true,\"timestamp\":\"2026-12-01T13:45:08.000Z\",\"message\":{\"id\":\"side\",\"model\":\"claude-opus-5-5\",\"content\":[{\"type\":\"text\",\"text\":\"sub\"}],\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\
{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"compactMetadata\":{\"trigger\":\"auto\",\"preTokens\":15863,\"postTokens\":4000,\"durationMs\":1200}}\n\
{\"type\":\"api-request\",\"id\":\"r2\",\"timestamp\":\"2026-12-01T13:46:05.000Z\"}\n\
{\"type\":\"assistant\",\"requestRef\":\"r2\",\"timestamp\":\"2026-12-01T13:46:15.000Z\",\"thinkingDurationMs\":9200,\"message\":{\"id\":\"m2\",\"model\":\"qwen\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"try <tool_call>bash</tool_call>\"}],\"usage\":{\"input_tokens\":49049,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":127,\"output_tokens_details\":{\"thinking_tokens\":0}}}}\n\
{\"type\":\"system\",\"subtype\":\"turn_duration\",\"durationMs\":74000}\n";

        let parsed = parse_reader(Cursor::new(transcript)).unwrap();
        assert_eq!(parsed.skipped_lines, 1);
        assert_eq!(parsed.steps.len(), 2);
        assert_eq!(parsed.turns, 1);
        assert_eq!(parsed.compactions[0].after_step, 1);
        assert_eq!(parsed.steps[0].prompt_tokens, 15_863);
        assert_eq!(parsed.steps[0].duration_ms, Some(5_200));
        assert_eq!(parsed.steps[0].thinking_tokens, Some(22));
        assert_eq!(parsed.steps[1].thinking_tokens, None);
        assert!(parsed.steps[1].thinking_only_end);
        assert!(parsed.steps[1].tool_call_in_thinking);
    }
}
