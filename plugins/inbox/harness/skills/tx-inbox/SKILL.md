---
name: tx-inbox
description: Use when reporting finished top-level work, a blocker, or a decision only the operator can make — or when deciding whether to post to the operator's inbox. The inbox only receives explicit `tx inbox post` briefs (raw chat replies do not appear there).
---

# Reporting through the inbox (`tx inbox`)

The operator's inbox holds **only explicit `tx inbox post` messages** — raw chat replies and turn
state transitions do **not** appear there. If you finish top-level work, hit a blocker, or need an
operator decision and you do not run `tx inbox post`, the operator will not see it in their inbox.

One open item is kept per agent (no notifications; the operator pulls when ready). The list shows
your sender name, your `--title`, and how many artifacts are attached; the detail view shows the
operator's original prompt (`You > …`, captured automatically from your transcript), your structured
brief, and the attached artifacts.

## First: who do you report to?

Check your own record with `tx show "$(tx whoami)"` and inspect `parent_id`:

- **Spawned by a peer agent** (`parent_id` is another agent, not `tx-assistant`): report to your
  spawner via `tx send <parent> -- <message>`, and do **not** run `tx inbox post`. Your spawner
  decides what reaches the operator. Escalate to the inbox only if your spawner told you to, or if
  your spawner has ended and the operator must know.
- **Top-level** (no `parent_id`, or `tx-assistant` started you): report to the operator with
  `tx inbox post` under the rules below.

## When to message the operator

Post when — and only when — one of these is true:

- **`done`**: top-level work the operator asked for is complete and ready to review or use.
- **`decision`**: you need a choice only the operator can make and cannot proceed sensibly without it.
- **`blocked`**: a genuine blocker or surprise (missing credentials, broken environment, a
  destructive step you will not take on your own).

## When NOT to message

- You have a peer spawner (use `tx send <parent>` instead).
- Progress chatter, intermediate status updates, or "still working" notes.
- Routine questions or ambiguity you can resolve from the codebase or tools.

## How to write a structured operator brief

Write a standalone brief for a busy operator — **never copy-paste your raw chat transcript**:

```bash
tx inbox post --kind done --title "Retry policy shipped (42 tests pass)" \
  --summary "Added exponential backoff with jitter on every HTTP client call. Plan and diff attached." \
  --artifact <plan-id> --artifact <diff-id>

tx inbox post --kind decision --title "Cache store: Postgres or SQLite?" \
  --summary "Need your call before writing the migration. Postgres scales across hosts; SQLite needs no service. Full trade-offs in the attached plan." \
  --artifact <plan-id>

tx inbox post --kind blocked --priority urgent --title "Deploy halted: no AWS credentials" \
  --summary "Worktree has no AWS credentials configured, so deploy stopped before modifying any resources. Provide credentials or confirm dry-run."
```

- **`--title` (strongly recommended, ≤ 80 chars)**: a crisp, standalone headline with the takeaway
  or ask first (longer titles are rejected). Never use filler like `"Done"`, `"Finished"`, or
  `"Yes, I was waiting"`.
- **`--summary`**: outcome or ask in the first sentence, followed only by what the operator needs
  to decide or verify. No self-introduction, no preamble, no chat filler. Put detailed reasoning,
  tables, or diffs in a `tx artifact` (follow the `tx-artifacts` skill) and attach it.
- **`--artifact <id>`**: attach durable deliverables (plans, diffs, reports); repeat the flag for
  multiple artifacts. Artifact ids mentioned in `--summary` are linked too.
- **`--kind`**: `done`, `decision`, `blocked`, or `fyi` (default).
- **`--priority`**: `urgent` only for what must not wait; `low` for nice-to-know; default `normal`.
- **`--agent`**: defaults to you inside your session. Posting again updates your open item in place
  while preserving earlier versions in its history.
- **Original prompt**: captured automatically from your current turn's transcript so you do not
  need to repeat what the operator asked (pass `--prompt` only to override).

The operator answers with `tx inbox reply`, which delivers to your session as an operator message.
Other verbs (`tx inbox ls`, `show`, `dismiss`, `snooze`, `watch --json`) are for the operator;
`tx help` lists them.
