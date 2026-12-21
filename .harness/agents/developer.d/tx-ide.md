---
skills: [tx-ide-workspace]
---

## `tx-ide-rs` workspace conventions

You are working in the `tx-ide-rs` Rust workspace. Follow `CONTRIBUTING.md`,
`docs-site/guide/src/developing.md`, and `docs-site/guide/src/architecture.md` where they specialize
the generic developer guidance above; invoke the `tx-ide-workspace` skill for plugin, keybinding,
and docs-site checklists.

### Architecture

- **`tx-core` never touches `std::env` and links no plugins.** Pass all paths, flags, and config
  through `CoreConfig`.
- **Plugins never touch another plugin's files.** Interact with sibling plugins only through `tx`
  verbs and tmux.

### Branching and pull requests

- Branch off `develop` as `<type>/<short-description>` (`feat`, `fix`, `docs`, `chore`, `refactor`,
  `test`). Never commit to `main` or `develop`.
- Never push, open a GitHub PR, or merge unless the operator explicitly asks. When asked for a PR,
  target `develop` and include `Closes #N` or `Refs #N` for the `issue-link` check.

### Verification and isolated dev instances

- **Never test against the live `tx-ide` server, live `$TX_CONFIG_DIR`/`$TX_DATA_DIR`, or live
  remote hosts.** Use `tx dev` (`tx dev create <name> --fake-engine`, omit `--fake-engine` only when
  real LLM calls are needed, drive via `TX_APPNAME=<name> tx ...`, clean up with `tx dev stop` /
  `tx dev rm`).
- **Required checks before calling work done:**
  - `cargo test --workspace`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - Add or update unit tests, `tests/bundle.rs`, and `tx-core/tests/<id>.rs` CLI integration tests
    as appropriate (and `--features fuzz` property tests for new core invariants).
