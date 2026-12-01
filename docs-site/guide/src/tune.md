# Tune: what shapes an agent

What an agent's engine sends to the model, and how the agent behaves because of it, is decided
by things the operator does not see from tx: which tools are offered, what tx and the engine add
on their own, the engine's own system prompt, side requests, thinking. The plugin `tune` shows
them. It has two read-only subcommands, each with `--json` so the tx-assistant can call it;
neither changes an agent, a definition or a setting.

```text
tx tune probe <definition> [--engine KIND] [--model MODEL] [--effort EFFORT] [--json]
tx tune diagnose <agent> [--json]
```

They answer different questions. `probe` says what a kind of agent sends before it has done
anything; `diagnose` says what happened in a session that ran. A session can be slow for a
reason no prompt size shows — one step that thinks for nine minutes — so a question such as "why
is this agent slow" needs the second.

## probe

`tx tune probe developer` starts the engine exactly as `tx create --agent developer` would —
the same profile, tools, skills, model and effort, the engine's own command line — and lets it
work on a one-line task. Its model server is replaced by a stand-in on a loopback port that keeps
every request and answers with a stub, so no model runs and nothing is billed. It takes a few
seconds.

```text
developer · claude · claude-opus-5-5 · effort high · claude-cli/2.1.333 (external, cli)
4 requests: 2 main (2 steps), 1 side, 1 other

every step carries                    characters  share  ~tokens
tools (9)                                 20,498    54%   ~5,125
  AskUserQuestion                          5,196    14%   ~1,299
  Agent                                    4,673    12%   ~1,168
  …
tx profile (roles and definition)          5,971    16%   ~1,493
system message: # Environment              5,949    16%   ~1,487
engine system prompt (3 parts)             4,113    11%   ~1,028
user message: As you answer the user's…      598     2%     ~150
total                                     37,709   100%   ~9,427
step 2: everything before it unchanged; 178 characters added
sent with: max_tokens 128000 · thinking {"type":"adaptive",…} · stream true · betas 9

side requests
  2  claude-opus-5-5  You are naming a coding session…  3,417  ~854
```

**What the lines mean.** A request that carries the agent's task is a *main* request, one step
of its work; any other request to the model is a *side* request, something the engine asks on its
own (naming the session, for one). *Every step carries* is the first main request without the
task: the fixed cost of this kind of agent. A part is a tool's definition, a block of the system
prompt or a block of a message, labelled by its own first line. The profile tx composed is found
in the request verbatim and shown as tx's; the rest is the engine's.

**Two steps.** The stub answers the task with a call of a harmless tool (`Read` on a file of the
probe's own, else `Bash` running `true`), so the engine sends a second request. The report says
whether everything of the first step is still there unchanged, which is what a prompt cache
needs, and names the parts that are not.

**Tokens are an estimate.** Characters are counted and exact. Nothing counts tokens offline, so
`~tokens` is the characters divided by 4.0 and marked as an estimate in the text and in the JSON
(`tokens_estimate`, `tokens_estimate_method`). The local Qwen3.6 server counted this request at
about 4.0 characters per token; Claude's own tokenizer counts more tokens for the same text. For
what a real session measured, use `diagnose`.

**What it leaves alone, and what it therefore does not see.** The probed agent is never stored,
runs in a temporary git repository, gets no hooks, and runs on a fresh engine configuration with
a dummy credential: nothing is read from or written to the operator's own, and no real server is
contacted. Only `PATH`, `HOME` and the like are taken from the caller's environment. The cost of
that isolation: whatever the operator's account or engine settings add to a real agent is not in
the figures.

**Engines.** `probe` stands in for the protocol Claude Code speaks, so it works for the `claude`
engine. For another engine it says `no stand-in for engine <kind> yet` and exits 1. When the
engine does not get through its turn (it asks to log in, it is not installed), the error shows
what its screen last said.

`--json` prints one object: `definition`, `engine`, `model`, `effort`, `client`,
`tokens_estimate_method`, `fixed`, and `requests[]`, each with its `kind`, `step`, `model`,
`settings`, sizes, `changed`, `added_characters` and `parts[]` (`where`, `group`, `label`,
`owner`, `characters`, `tokens_estimate`); then `other_requests[]` and `notes[]`.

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
