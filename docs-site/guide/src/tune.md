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
