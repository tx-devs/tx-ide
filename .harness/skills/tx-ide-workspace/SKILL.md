---
name: tx-ide-workspace
description: Checklists for developing tx-ide-rs plugins, resources, keybindings, docs-site graph layout, and isolated verification.
---

# `tx-ide-rs` workspace checklists

Reference details from `CONTRIBUTING.md`, `docs-site/guide/src/developing.md`, and
`docs-site/guide/src/architecture.md`.

## Adding or changing a plugin

- Package lives at `plugins/<id>` named `tx-<id>`, added to `members` in root `Cargo.toml`.
- Keep `tests/bundle.rs` calling `tx_core::testing::check_bundle` so `plugin.yaml` stays in sync
  with registered verbs, engine kind, updater, and resources.
- Keep `tx-core` free of `std::env` and free of plugin dependencies; plugins talk to sibling plugins
  only through `tx` verbs and tmux, never another plugin's files.
- A plugin publishing resources must be listed in `tx-core/tests/ui.rs::update_materialises_resources`;
  a new keybinding fragment must also extend `expected_conf`, `start_server`, `update_fragment_loads`,
  and `fragments_do_nothing_outside_an_installed_server` in `tx-core/tests/ui.rs`.

## Companion files

- Adding, renaming, or removing a `pub mod` in `tx-core/src/lib.rs` requires updating `LAYOUT_ROWS`
  and `MODULE_COLORS` in `docs-site/graph.py`.
- Keybinding fragments (`keys/<id>.tmux`) read keys from `@tx-key-<id>-<action>`, declare `# keys:`
  / `# root-keys:` / `# unset:` / `# unhook:` comments, and invoke `tx` via `@tx-bin` and
  `@tx-arguments`.

## Verification gates

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --features fuzz   # when adding or changing core invariants
```

For manual/live checks, use `tx dev create <name> --fake-engine` (or omit `--fake-engine` for real
LLMs), drive with `TX_APPNAME=<name> tx ...` (or `TX_APPNAME=<name> ./target/debug/tx ...` for
`tx-core` edits), and tear down with `tx dev stop <name>` / `tx dev rm <name>`.
