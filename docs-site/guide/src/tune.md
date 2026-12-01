# Tune: what shapes an agent

What an agent's engine sends to the model, and how the agent behaves because of it, is decided
by things the operator does not see from tx: which tools are offered, what tx and the engine add
on their own, the engine's own system prompt, side requests, thinking. The plugin `tune` shows
them. It has two read-only subcommands, each with `--json` so the tx-assistant can call it;
neither changes an agent, a definition or a setting.

```text
tx tune probe <definition> [--engine KIND] [--model MODEL] [--effort EFFORT] [--env KEY=VALUE]…
                           [--save DIRECTORY] [--json]
tx tune diagnose <agent> [--steps] [--json]
```

They answer different questions. `probe` says what a kind of agent sends before it has done
anything; `diagnose` says what happened in a session that ran. A session can be slow for a
reason no prompt size shows — one step that thinks for nine minutes — so a question such as "why
is this agent slow" needs the second.

## probe

## diagnose

`tx tune diagnose <agent> [--json]` reads a running or ended agent's session transcript (live, or
tx's archive when the live file is gone or its engine plugin is disabled) and reports what
happened in the session:

- **Prompt and cache:** first, largest and last prompt tokens (`input + cache_creation +
  cache_read`), tokens served from cache and their share, cache creation tokens, uncached tokens,
  and full cache misses after step 1.
- **Steps and thinking:** total, median and longest wall-clock step time (from each `api-request`
  to the message's final block, with the longest step's output tokens and thinking time), total
  output tokens, and thinking tokens, thinking time and thinking text length — each shown only
  when the transcript recorded it, never fabricated or zeroed.
- **Signals:** `full_cache_miss`, `thinking_only_end` (a step whose only content was thinking and
  that ended the turn with nothing done, noting whether `<tool_call>` appeared inside thinking),
  and `compaction`.
- **Local server:** when engine data names a `base_url` (as `neywa` does), a read-only
  `GET /health` (1 s timeout) reads `loaded_model` and `effective_context_limit`. The context
  limit is applied to peak utilization only when the server currently holds the session's model;
  the section is omitted quietly when the server is unreachable.

Claude-based transcripts (`claude`, `neywa`) are read in step 1; other engines exit 0 with
`summary: null` and a note stating there is no reader for that engine yet.
