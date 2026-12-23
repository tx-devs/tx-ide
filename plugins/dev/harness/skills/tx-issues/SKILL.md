---
name: tx-issues
description: Use when filing, editing, or commenting on GitHub issues in tx-devs/tx-ide — fetches live labels, checks for similar issues, formats issues using the repo's standardized schema, and waits for operator approval.
---

# `tx-ide` GitHub issues (`tx-devs/tx-ide`)

Work against `tx-devs/tx-ide` via `gh` (always pass the repo explicitly, since agents may not run in `tx-ide-rs`).

- **Labels:** Fetch the live labels and descriptions from GitHub and pick only from them. Leave unclear axes blank; never create labels silently.
- **Similar issues:** Do a quick search for similar issues to flag potential matches and add a single `Related: #n` link in the body.
- **Draft inline first:** Always show the draft (title, labels, body) or planned edit inline in chat and wait for approval before mutating, unless told to apply right away.
- **Format** (matches `.github/ISSUE_TEMPLATE/`, keep it short, no proposed solution unless the operator dictates one):
  - **Title:** `<area>: <short summary>` (or plain sentence when cross-cutting).
  - **Bug:** `## Problem`, `## Steps to reproduce`, `## Wanted`, optional `## Version` / `## Logs`, `Related: #n`.
  - **Feature / maintenance:** `## Problem`, `## Wanted`, optional `## Context`, `Related: #n`.
