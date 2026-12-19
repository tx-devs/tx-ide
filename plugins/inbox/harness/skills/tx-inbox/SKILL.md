---
name: tx-inbox
description: Use when about to report to the operator — a finished top-level task, a blocker, or a decision only the operator can make — or when deciding whether to post to the operator's inbox at all. Covers spawner-first reporting, `tx inbox post`, kinds, priorities and summaries.
---

# Reporting through the inbox (`tx inbox`)

The operator's inbox holds one open item per agent: everything that needs them, in one place,
pulled when they choose (no notifications). Your state already reaches it on its own: when you
stop on a question or approval, or finish a turn the operator started, the inbox shows it with a
one-line summary of your last reply. Post only when you have something better to say than that.

## First: who do you report to?

Check your own record: `tx show "$(tx whoami)"` and look at `parent_id`.

- **You were spawned by another agent** (`parent_id` names a peer agent, not `tx-assistant`):
  report to that agent with `tx send <parent> -- <message>`, and do **not** post to the inbox.
  Your spawner decides what the operator needs to hear. Escalate to the inbox only when your
  spawner told you to, or it has ended and the operator must know.
- **You are top-level** (no `parent_id`, or `tx-assistant` started you): you may post, under the
  rule below.

## The rule: only what the operator personally needs

Post when, and only when, one of these is true:

- **done**: top-level work the operator asked for is complete.
- **decision**: you need a choice no spawner can make, and you cannot proceed sensibly without it.
- **blocked**: a genuine blocker or surprise (missing credentials, a broken environment, a
  destructive step you will not take on your own).

Not for progress updates, routine questions you can resolve, or anything a spawner can answer.

## How to post

```bash
tx inbox post --kind done --summary "Retry policy is exponential; tests pass." --artifact <id>
tx inbox post --kind decision --summary "Postgres or SQLite for the cache? Trade-offs in the artifact." --artifact <id>
tx inbox post --kind blocked --priority urgent --summary "No AWS credentials in this worktree; deploy halted."
```

- `--summary`: one or two sentences, the answer first. Details go into a `tx artifact` (follow the
  `tx-artifacts` skill) and its id into `--artifact`.
- `--kind`: `done`, `decision`, `blocked` or `fyi` (default). `waiting` is set by your state.
- `--priority`: `urgent` only for what must not wait; `low` for nice-to-know; default `normal`.
- `--agent` defaults to you (inside your session). Posting again updates your open item in place;
  the earlier text stays in its history.

The operator answers with `tx inbox reply`, which arrives in your session as an operator message.
Other verbs (`tx inbox ls`, `show`, `dismiss`, `snooze`, `watch --json`) are the operator's and the
dispatcher's; `tx help` lists them.
