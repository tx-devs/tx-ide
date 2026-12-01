//! `tx tune diagnose <agent>`: how a real agent's session went, read from its transcript.

mod claude;
mod server;

use std::fmt::Write as _;
use std::path::PathBuf;

use serde::Serialize;
use tx_core::{Agent, CoreError, TxCore, VerbError, VerbIo};

use crate::output::{self, Align, Table, duration, percent, thousands};
use server::ServerHealth;

const USAGE: &str = "usage: tx tune diagnose <agent> [--json]\n";
const LONG_STEP_FLOOR_MS: u64 = 30_000;
const LONG_STEP_MEDIAN_MULTIPLIER: u64 = 5;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DiagnoseReport {
    pub agent: String,
    pub id: String,
    pub engine: String,
    pub state: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub transcript_path: Option<String>,
    pub transcript_source: &'static str,
    pub skipped_lines: u64,
    pub summary: Option<Summary>,
    pub server: Option<ServerHealth>,
    pub signals: Vec<Signal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Summary {
    pub steps: u64,
    pub turns: Option<u64>,
    pub first_prompt_tokens: Option<u64>,
    pub largest_prompt_tokens: Option<u64>,
    pub last_prompt_tokens: Option<u64>,
    pub total_prompt_tokens: u64,
    pub context_window: Option<u64>,
    pub peak_context_pct: Option<f64>,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub uncached_input_tokens: u64,
    pub cache_read_pct: Option<f64>,
    pub full_cache_misses: u64,
    pub total_step_ms: Option<u64>,
    pub median_step_ms: Option<u64>,
    pub longest_step_ms: Option<u64>,
    pub longest_step: Option<u64>,
    pub long_step_threshold_ms: Option<u64>,
    pub output_tokens: u64,
    pub thinking_tokens: Option<u64>,
    pub thinking_ms: Option<u64>,
    pub thinking_chars: Option<u64>,
    pub thinking_only_end_steps: u64,
    pub compactions: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Signal {
    FullCacheMiss {
        step: u64,
        prompt_tokens: u64,
    },
    ThinkingOnlyEnd {
        step: u64,
        output_tokens: u64,
        thinking_ms: Option<u64>,
        thinking_chars: Option<u64>,
        stop_reason: Option<String>,
    },
    ToolCallInThinking {
        step: u64,
        output_tokens: u64,
        thinking_chars: u64,
    },
    Compaction {
        after_step: u64,
        trigger: Option<String>,
        pre_tokens: Option<u64>,
        post_tokens: Option<u64>,
        duration_ms: Option<u64>,
    },
    LongStep {
        step: u64,
        duration_ms: u64,
        threshold_ms: u64,
        output_tokens: u64,
        thinking_ms: Option<u64>,
    },
}

pub(crate) struct Step {
    pub step: u64,
    pub prompt_tokens: u64,
    pub uncached_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: Option<u64>,
    pub thinking_tokens: Option<u64>,
    pub thinking_duration_ms: Option<u64>,
    pub thinking_characters: Option<u64>,
    pub stop_reason: Option<String>,
    pub thinking_only_end: bool,
    pub tool_call_in_thinking: bool,
}

pub(crate) struct Compaction {
    pub after_step: u64,
    pub trigger: Option<String>,
    pub pre_tokens: Option<u64>,
    pub post_tokens: Option<u64>,
    pub duration_ms: Option<u64>,
}

pub(crate) struct ParsedTranscript {
    pub steps: Vec<Step>,
    pub turns: Option<u64>,
    pub compactions: Vec<Compaction>,
    pub latest_model: Option<String>,
    pub skipped_lines: u64,
}

pub fn run(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let (target, json) = match parse_arguments(argv) {
        Ok(parsed) => parsed,
        Err(message) => {
            let _ = writeln!(io.stderr, "{message}\n{USAGE}");
            return Ok(2);
        }
    };
    let agent_id = match core.resolve(&target) {
        Ok(id) => id,
        Err(CoreError::NotFound(_)) => {
            let _ = writeln!(io.stderr, "tune diagnose: agent '{target}' not found");
            return Ok(1);
        }
        Err(error) => return Err(error.into()),
    };

    let agent = core.get_agent(&agent_id)?;
    let report = diagnose_agent(core, &agent)?;
    if json {
        output::json(io, &report)?;
    } else {
        output::text(io, &render_text(&report))?;
    }
    Ok(0)
}

fn parse_arguments(argv: &[String]) -> Result<(String, bool), String> {
    let mut agent = None;
    let mut json = false;
    for argument in argv {
        match argument.as_str() {
            "--json" => json = true,
            flag if flag.starts_with('-') => {
                return Err(format!("tune diagnose: unknown flag {flag:?}"));
            }
            _ if agent.is_some() => {
                return Err(format!("tune diagnose: unexpected argument {argument:?}"));
            }
            _ => agent = Some(argument.clone()),
        }
    }
    Ok((
        agent.ok_or_else(|| "tune diagnose: missing <agent>".to_owned())?,
        json,
    ))
}

fn diagnose_agent(core: &TxCore, agent: &Agent) -> Result<DiagnoseReport, VerbError> {
    let engine = agent.engine.as_str();
    let extension = agent.ext.get(engine);
    let mut model = extension
        .and_then(|data| data["model"].as_str())
        .map(str::to_owned);
    let effort = extension
        .and_then(|data| data["effort"].as_str())
        .map(str::to_owned);
    let server = extension
        .and_then(|data| data["base_url"].as_str())
        .and_then(server::fetch_health);
    let context_window = server
        .as_ref()
        .and_then(|health| health.effective_context_limit);
    let (transcript_source, transcript_path) = locate_transcript(core, agent)?;

    let mut skipped_lines = 0;
    let mut summary = None;
    let mut signals = Vec::new();
    let mut note = None;

    match (engine, transcript_source, transcript_path.as_deref()) {
        ("claude" | "neywa", "live" | "archive", Some(path)) => {
            let parsed = claude::parse_file(path)
                .map_err(|error| VerbError::Failed(format!("{}: {error}", path.display())))?;
            skipped_lines = parsed.skipped_lines;
            if let Some(transcript_model) = parsed.latest_model.clone() {
                model = Some(transcript_model);
            }
            if parsed.steps.is_empty() {
                note = Some("transcript contains no recorded model steps yet".to_owned());
            }
            let (built_summary, built_signals) = summarize(&parsed, context_window);
            summary = Some(built_summary);
            signals = built_signals;
        }
        ("claude" | "neywa", _, _) => {
            note = Some("no live or archived transcript found for this agent".to_owned());
        }
        _ => {
            note = Some(format!("no transcript reader for engine \"{engine}\" yet"));
        }
    }

    Ok(DiagnoseReport {
        agent: agent.name.clone(),
        id: agent.id.to_string(),
        engine: engine.to_owned(),
        state: agent.state.as_str().to_owned(),
        model,
        effort,
        transcript_path: transcript_path.map(|path| path.to_string_lossy().into_owned()),
        transcript_source,
        skipped_lines,
        summary,
        server,
        signals,
        note,
    })
}

fn locate_transcript(
    core: &TxCore,
    agent: &Agent,
) -> Result<(&'static str, Option<PathBuf>), VerbError> {
    let (mut conversation_id, mut live_path) = match core.conversation(&agent.id) {
        Ok(Some(conversation)) => (Some(conversation.id), Some(conversation.transcript_path)),
        // Fall back to stored ext + archive when the engine plugin is disabled (e.g. neywa).
        Ok(None) | Err(CoreError::EngineDisabled(_)) => (None, None),
        Err(error) => return Err(error.into()),
    };

    let extension = agent.ext.get(agent.engine.as_str());
    conversation_id = conversation_id
        .or_else(|| {
            extension
                .and_then(|data| data["conversation_id"].as_str())
                .map(str::to_owned)
        })
        .or_else(|| Some(agent.id.to_string()));
    live_path = live_path.or_else(|| {
        extension
            .and_then(|data| data["transcript_path"].as_str())
            .map(PathBuf::from)
    });

    if let Some(path) = live_path.as_ref().filter(|path| path.is_file()) {
        return Ok(("live", Some(path.clone())));
    }
    if let Some(id) = conversation_id.as_deref() {
        let archived = core
            .config()
            .archive_directory(&agent.id)
            .join(format!("{id}.jsonl"));
        if archived.is_file() {
            return Ok(("archive", Some(archived)));
        }
    }
    Ok(("missing", live_path))
}

fn summarize(parsed: &ParsedTranscript, context_window: Option<u64>) -> (Summary, Vec<Signal>) {
    let steps = &parsed.steps;
    let total_prompt_tokens = sum(steps.iter().map(|step| step.prompt_tokens));
    let largest_prompt_tokens = steps.iter().map(|step| step.prompt_tokens).max();
    let cache_read_tokens = sum(steps.iter().map(|step| step.cache_read_tokens));
    let cache_creation_tokens = sum(steps.iter().map(|step| step.cache_creation_tokens));
    let uncached_input_tokens = sum(steps.iter().map(|step| step.uncached_tokens));
    let output_tokens = sum(steps.iter().map(|step| step.output_tokens));

    let mut durations: Vec<u64> = steps.iter().filter_map(|step| step.duration_ms).collect();
    let total_step_ms = (!durations.is_empty()).then(|| sum(durations.iter().copied()));
    let median_step_ms = median(&mut durations);
    let longest = steps
        .iter()
        .filter_map(|step| step.duration_ms.map(|ms| (ms, step.step)))
        .max_by_key(|(ms, _)| *ms);
    let long_step_threshold_ms = median_step_ms.map(|median_ms| {
        median_ms
            .saturating_mul(LONG_STEP_MEDIAN_MULTIPLIER)
            .max(LONG_STEP_FLOOR_MS)
    });

    let mut full_cache_misses = 0u64;
    let mut thinking_only_end_steps = 0u64;
    let mut signals = Vec::new();
    for step in steps {
        if step.step > 1 && step.cache_read_tokens == 0 && step.prompt_tokens > 0 {
            full_cache_misses += 1;
            signals.push(Signal::FullCacheMiss {
                step: step.step,
                prompt_tokens: step.prompt_tokens,
            });
        }
        if step.thinking_only_end {
            thinking_only_end_steps += 1;
            signals.push(Signal::ThinkingOnlyEnd {
                step: step.step,
                output_tokens: step.output_tokens,
                thinking_ms: step.thinking_duration_ms,
                thinking_chars: step.thinking_characters,
                stop_reason: step.stop_reason.clone(),
            });
        }
        if step.tool_call_in_thinking {
            signals.push(Signal::ToolCallInThinking {
                step: step.step,
                output_tokens: step.output_tokens,
                thinking_chars: step.thinking_characters.unwrap_or(0),
            });
        }
        if let (Some(duration_ms), Some(threshold_ms)) = (step.duration_ms, long_step_threshold_ms)
            && duration_ms > threshold_ms
        {
            signals.push(Signal::LongStep {
                step: step.step,
                duration_ms,
                threshold_ms,
                output_tokens: step.output_tokens,
                thinking_ms: step.thinking_duration_ms,
            });
        }
    }
    for compaction in &parsed.compactions {
        signals.push(Signal::Compaction {
            after_step: compaction.after_step,
            trigger: compaction.trigger.clone(),
            pre_tokens: compaction.pre_tokens,
            post_tokens: compaction.post_tokens,
            duration_ms: compaction.duration_ms,
        });
    }

    let summary = Summary {
        steps: steps.len() as u64,
        turns: parsed.turns,
        first_prompt_tokens: steps.first().map(|step| step.prompt_tokens),
        largest_prompt_tokens,
        last_prompt_tokens: steps.last().map(|step| step.prompt_tokens),
        total_prompt_tokens,
        context_window,
        peak_context_pct: match (largest_prompt_tokens, context_window) {
            (Some(largest), Some(window)) if window > 0 => Some(round_tenths(largest, window)),
            _ => None,
        },
        cache_read_tokens,
        cache_creation_tokens,
        uncached_input_tokens,
        cache_read_pct: (total_prompt_tokens > 0)
            .then(|| round_tenths(cache_read_tokens, total_prompt_tokens)),
        full_cache_misses,
        total_step_ms,
        median_step_ms,
        longest_step_ms: longest.map(|(ms, _)| ms),
        longest_step: longest.map(|(_, step)| step),
        long_step_threshold_ms,
        output_tokens,
        thinking_tokens: sum_optional(steps.iter().map(|step| step.thinking_tokens)),
        thinking_ms: sum_optional(steps.iter().map(|step| step.thinking_duration_ms)),
        thinking_chars: sum_optional(steps.iter().map(|step| step.thinking_characters)),
        thinking_only_end_steps,
        compactions: parsed.compactions.len() as u64,
    };
    (summary, signals)
}

fn sum(values: impl Iterator<Item = u64>) -> u64 {
    values.fold(0u64, u64::saturating_add)
}

fn sum_optional(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    values.flatten().fold(None, |total, value| {
        Some(total.unwrap_or(0).saturating_add(value))
    })
}

fn median(values: &mut [u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let middle = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[middle])
    } else {
        let (left, right) = (values[middle - 1], values[middle]);
        Some(left / 2 + right / 2 + (left % 2 + right % 2) / 2)
    }
}

fn round_tenths(part: u64, whole: u64) -> f64 {
    ((part as f64 / whole as f64) * 1000.0).round() / 10.0
}

fn join_parts(parts: impl IntoIterator<Item = Option<String>>) -> String {
    parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

fn plural<'a>(count: u64, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

fn render_text(report: &DiagnoseReport) -> String {
    let mut out = String::new();
    let header = join_parts([
        Some(report.agent.clone()),
        Some(report.engine.clone()),
        report.model.clone(),
        report.effort.as_deref().map(|e| format!("effort {e}")),
        Some(report.state.clone()),
    ]);
    let transcript = join_parts([
        Some(report.transcript_source.to_owned()),
        report.summary.as_ref().map(|s| {
            format!(
                "{} {}",
                thousands(s.steps),
                plural(s.steps, "step", "steps")
            )
        }),
        report
            .summary
            .as_ref()
            .and_then(|s| s.turns)
            .map(|t| format!("{} {}", thousands(t), plural(t, "turn", "turns"))),
        (report.skipped_lines > 0).then(|| format!("{} skipped", thousands(report.skipped_lines))),
    ]);
    let _ = writeln!(out, "{header}\ntranscript  {transcript}");

    if let Some(summary) = &report.summary {
        let mut table = Table::new([Align::Left, Align::Right, Align::Left]);
        if let Some(first) = summary.first_prompt_tokens {
            table.row(["prompt first", &thousands(first), "tokens"]);
        }
        if let Some(largest) = summary.largest_prompt_tokens {
            let detail = match summary.context_window {
                Some(window) if window > 0 => {
                    format!(
                        "tokens ({} of {})",
                        percent(largest, window),
                        thousands(window)
                    )
                }
                _ => "tokens".to_owned(),
            };
            table.row(["prompt largest", &thousands(largest), &detail]);
        }
        if let Some(last) = summary.last_prompt_tokens {
            table.row(["prompt last", &thousands(last), "tokens"]);
        }
        table.row([
            "prompt total",
            &thousands(summary.total_prompt_tokens),
            "tokens",
        ]);
        let cache_note = if summary.total_prompt_tokens > 0 {
            format!(
                "tokens ({})",
                percent(summary.cache_read_tokens, summary.total_prompt_tokens)
            )
        } else {
            "tokens".to_owned()
        };
        table.row([
            "from cache",
            &thousands(summary.cache_read_tokens),
            &cache_note,
        ]);
        if summary.cache_creation_tokens > 0 {
            table.row([
                "cache creation",
                &thousands(summary.cache_creation_tokens),
                "tokens",
            ]);
        }
        table.row([
            "uncached",
            &thousands(summary.uncached_input_tokens),
            "tokens",
        ]);
        table.row([
            "full misses",
            &thousands(summary.full_cache_misses),
            "after step 1",
        ]);
        table.row(["output", &thousands(summary.output_tokens), "tokens"]);
        if let Some(total_ms) = summary.total_step_ms {
            let detail = join_parts([
                summary
                    .median_step_ms
                    .map(|ms| format!("median {}", duration(ms))),
                summary
                    .longest_step_ms
                    .zip(summary.longest_step)
                    .map(|(ms, step)| format!("longest {} (step {step})", duration(ms))),
            ]);
            table.row(["step time", &duration(total_ms), &detail]);
        }
        if let Some(tokens) = summary.thinking_tokens {
            table.row(["thinking tokens", &thousands(tokens), "tokens"]);
        }
        if let Some(milliseconds) = summary.thinking_ms {
            table.row(["thinking time", &duration(milliseconds), ""]);
        }
        if let Some(characters) = summary.thinking_chars {
            table.row(["thinking text", &thousands(characters), "characters"]);
        }
        table.row([
            "nothing done",
            &thousands(summary.thinking_only_end_steps),
            plural(
                summary.thinking_only_end_steps,
                "thinking-only end step",
                "thinking-only end steps",
            ),
        ]);
        if summary.compactions > 0 {
            table.row(["compactions", &thousands(summary.compactions), ""]);
        }
        out.push('\n');
        out.push_str(&table.render());
    }

    if let Some(server) = &report.server {
        let info = join_parts([
            server.loaded_model.clone(),
            server
                .effective_context_limit
                .map(|limit| format!("context {}", thousands(limit))),
        ]);
        let _ = writeln!(out, "\nserver  {}  {info}", server.base_url);
    }

    if !report.signals.is_empty() {
        let _ = writeln!(out, "\nsignals ({})", report.signals.len());
        let mut table = Table::new([Align::Left, Align::Left]);
        for signal in &report.signals {
            let (kind, detail) = format_signal(signal);
            table.row([format!("  {kind}"), detail]);
        }
        out.push_str(&table.render());
    }

    if let Some(note) = &report.note {
        let _ = writeln!(out, "\nnote: {note}");
    }
    out
}

fn format_signal(signal: &Signal) -> (&'static str, String) {
    match signal {
        Signal::FullCacheMiss {
            step,
            prompt_tokens,
        } => (
            "full_cache_miss",
            format!("step {step} · prompt {} tokens", thousands(*prompt_tokens)),
        ),
        Signal::ThinkingOnlyEnd {
            step,
            output_tokens,
            thinking_ms,
            thinking_chars,
            stop_reason,
        } => (
            "thinking_only_end",
            join_parts([
                Some(format!("step {step}")),
                Some(format!("{} output tokens", thousands(*output_tokens))),
                thinking_ms.map(|ms| format!("thinking {}", duration(ms))),
                thinking_chars.map(|chars| format!("{} chars", thousands(chars))),
                stop_reason.as_deref().map(|r| format!("stop_reason {r}")),
            ]),
        ),
        Signal::ToolCallInThinking {
            step,
            output_tokens,
            thinking_chars,
        } => (
            "tool_call_in_thinking",
            format!(
                "step {step} · <tool_call> in thinking · {} output tokens · {} chars",
                thousands(*output_tokens),
                thousands(*thinking_chars)
            ),
        ),
        Signal::Compaction {
            after_step,
            trigger,
            pre_tokens,
            post_tokens,
            duration_ms,
        } => (
            "compaction",
            join_parts([
                Some(format!("after step {after_step}")),
                trigger.clone(),
                pre_tokens
                    .zip(*post_tokens)
                    .map(|(pre, post)| format!("{} -> {} tokens", thousands(pre), thousands(post))),
                duration_ms.map(duration),
            ]),
        ),
        Signal::LongStep {
            step,
            duration_ms,
            threshold_ms,
            output_tokens,
            thinking_ms,
        } => (
            "long_step",
            join_parts([
                Some(format!("step {step}")),
                Some(format!(
                    "{} (> {} threshold)",
                    duration(*duration_ms),
                    duration(*threshold_ms)
                )),
                Some(format!("{} output tokens", thousands(*output_tokens))),
                thinking_ms.map(|ms| format!("thinking {}", duration(ms))),
            ]),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(number: u64, prompt: u64, cache_read: u64, duration_ms: u64) -> Step {
        Step {
            step: number,
            prompt_tokens: prompt,
            uncached_tokens: prompt - cache_read,
            cache_creation_tokens: 0,
            cache_read_tokens: cache_read,
            output_tokens: 100,
            duration_ms: Some(duration_ms),
            thinking_tokens: None,
            thinking_duration_ms: None,
            thinking_characters: None,
            stop_reason: Some("tool_use".to_owned()),
            thinking_only_end: false,
            tool_call_in_thinking: false,
        }
    }

    #[test]
    fn summarize_signals_and_long_step_floor() {
        let mut slow = step(3, 30_000, 0, 90_000);
        slow.thinking_only_end = true;
        slow.tool_call_in_thinking = true;
        slow.thinking_characters = Some(420);
        let parsed = ParsedTranscript {
            steps: vec![
                step(1, 10_000, 0, 10_000),
                step(2, 20_000, 15_000, 10_000),
                slow,
            ],
            turns: Some(1),
            compactions: Vec::new(),
            latest_model: None,
            skipped_lines: 0,
        };
        let (summary, signals) = summarize(&parsed, Some(100_000));
        assert_eq!(summary.peak_context_pct, Some(30.0));
        assert_eq!(summary.full_cache_misses, 1);
        assert_eq!(summary.long_step_threshold_ms, Some(50_000));
        assert_eq!(summary.thinking_tokens, None);
        assert_eq!(signals.len(), 4);

        let fast = ParsedTranscript {
            steps: vec![step(1, 10_000, 0, 300), step(2, 10_000, 9_000, 2_000)],
            turns: Some(1),
            compactions: Vec::new(),
            latest_model: None,
            skipped_lines: 0,
        };
        assert_eq!(summarize(&fast, None).1.len(), 0);
    }
}
