<p>
  <img src="docs-site/assets/tx-mark.svg" alt="tx" width="80" height="44">
</p>

# tx-ide

**tx-ide** is an IDE in tmux for running a swarm of interactive coding agents.
It is for developers who work with several **Claude Code**, **Codex**, **Cursor** or **Antigravity** agents at once.
Each agent runs its engine's own CLI, unwrapped, in a git worktree and branch of its own.

- Every agent has a durable record on disk and lives in a detached session on tx's **own** tmux
  server.
- An agent outlives the command that started it. Attach to see its native terminal; detach and it
  keeps running.
- An ended agent respawns into the same worktree and conversation.
- Agents and the operator message each other with `tx send`.
- Every action goes through one front end, `tx`, whoever takes it: the operator, a key binding or
  an agent.

<p align="center">
  <img src="docs/media/home-and-agent.gif" alt="The tx-ide home screen, starting a new agent with prefix+n, entering its unwrapped terminal, and opening the home popup with prefix+m" width="880">
  <br>
  <em>The home (<code>tx ui attach</code>), starting an agent in its own worktree (<code>prefix+n</code>), entering its native terminal, and popping the home back up (<code>prefix+m</code>).</em>
</p>

Read the guide at <https://tx-devs.github.io/tx-ide/guide/> to learn how it all works. The
`tx-core` API docs sit next to it. Run `tx help` for every verb and flag.

**Contents:** [Tour](#tour) · [Install](#install) · [Get started](#get-started) · [Keys](#keys) ·
[Commands](#commands) · [Agent definitions](#pick-an-agent-definition) ·
[Configure](#configure) · [Where files live](#where-do-files-live) ·
[Develop](#develop-tx-ide)

## Tour

Everything around the core is a plugin. Enable only the plugins you want. Toggle them live with
`prefix+P`. Press `prefix+?` to see every shortcut on an interactive keyboard.

| group | covers |
|---|---|
| [Home, views and layouts](#home-views-and-layouts) | the home, the assistant, views and saved layouts, shared list keys |
| [Artifacts, diff review and code tours](#artifacts-diff-review-and-code-tours) | versioned deliverables, inline review in nvim, guided walkthroughs |
| [Watch the swarm](#watch-the-swarm) | agent graph, timeline, issue board, attention |
| [Also in the box](#also-in-the-box) | mockups, tutor, `tx nuke`, `tx gc` |

### Home, views and layouts

<details>
<summary><em>Expand — home · assistant · views and layouts · shared list keys</em></summary>
<br>

#### The home — `tx ui attach`, `prefix+m`

Shows projects with their agents and views, live. One key starts, enters, unfolds, stops or
resumes an agent. Press `b` to cycle the animated backdrops (`home-themes`).

#### The assistant — `prefix+/`

Ask `tx-assistant`, a resident agent that knows tx, one line from any pane. It is told which pane
you are in. Use it to start agents, write layouts, change defaults or ask about a key.

#### Views and layouts — `tx ui view`, `tx layout`

Open nvim editors, shells and diffviews beside your agents on tx's server. Move between them with
`C-h`/`C-j`/`C-k`/`C-l`. Save any arrangement as YAML with `tx layout save`. Or press `w` then `n`
in the home and let `layout-author` write one from a one-line description.

#### Shared list keys

The session picker (`prefix+t`), timeline (`prefix+T`), board (`prefix+b`) and artifacts menu
(`prefix+a`) share one set of keys:

- `Enter` focuses the item.
- `a` attaches it into a pane you pick.
- `p` opens it in a full-screen popup.

</details>

<p align="center">
  <img src="docs/media/layout-open.gif" alt="Opening a saved pane layout with tx layout open: a developer agent on the left, nvim on its worktree top-right, and a shell bottom-right" width="880">
  <br>
  <em><code>tx layout open workbench</code>: a developer agent, nvim on its worktree, and a shell, arranged in one command.</em>
</p>

### Artifacts, diff review and code tours

<details>
<summary><em>Expand — artifacts · diff review in nvim · code tours</em></summary>
<br>

#### Artifacts — `prefix+a`, `tx artifact`

Durable, versioned deliverables that outlive an agent's worktree. Kinds: `document`, `diff` and
`tour`.

#### Diff review in nvim

1. Open an agent's diff artifact in `diffview.nvim`.
2. Queue review comments on specific lines, across files, with `Space a Q`.
3. Send the batch back to the agent with `Space a q`. Each comment carries its file and line.
4. Run `:DiffviewRefresh` to load the artifact's latest revision.

#### Code tours — `tx tour`

Ask an agent for a walkthrough of a change or subsystem. Open the tour artifact from `prefix+a`.
Step through its stops with `]n` / `[n`. Read each stop's note with `Space c n`.

</details>

<p align="center">
  <img src="docs/media/code-review.gif" alt="Opening a diff artifact with prefix+a, queueing inline review comments in nvim diffview, and sending them back to the agent" width="880">
  <br>
  <em>Diff review in nvim: <code>prefix+a</code> opens the diff, <code>Space a Q</code> queues inline comments, and <code>Space a q</code> delivers them to the agent.</em>
</p>

<p align="center">
  <img src="docs/media/code-tour.gif" alt="Opening a code tour artifact from prefix+a, walking stops with ]n and reading full diagnostic notes with Space c n" width="880">
  <br>
  <em>Interactive code tour: an agent pins its reasoning directly onto the code as ordered stops in nvim.</em>
</p>

### Watch the swarm

<details>
<summary><em>Expand — agent graph · timeline · issue board · attention</em></summary>
<br>

#### The agent graph — `prefix+g`

Arranges agents by lineage depth. An edge pulses live for every message between agents and you.
Act on the selected agent from the graph:

| key | does |
|---|---|
| `s` | send a message |
| `f` | fork |
| `x` | stop |
| `r` | respawn |
| `a` | open its artifacts |
| `Enter` | jump to it |

#### The timeline — `prefix+T`

Shows a swimlane per agent with its working turns, idle turns and messages. Zoom with `]` / `[`.

#### The issue board — `prefix+b`

Shows the checkout's GitHub issues as a kanban, through `gh`. Each card lists the agents tagged
`issue-<n>`. Press `s` to start a `developer` agent on an issue. Press `/` to filter with GitHub
search syntax.

#### Attention — `prefix+Space`

Marks agents on the status line when they wait on you (`▲`) or finish a turn (`○`). Each mark also
sends a terminal notification: OSC 9 on iTerm2, Ghostty and WezTerm, or a custom command.
`prefix+Space` jumps to the next marked agent.

</details>

<p align="center">
  <img src="docs/media/swarm-graph.gif" alt="The live agent graph (prefix+g) showing messages pulsing between the operator and agents" width="880">
  <br>
  <em>The live graph (<code>prefix+g</code>): sending a message with <code>s</code> and watching inter-agent traffic travel its edges.</em>
</p>

<p align="center">
  <img src="docs/media/timeline-and-board.gif" alt="The timeline swimlanes (prefix+T) and GitHub issue board (prefix+b) starting an agent on an issue" width="880">
  <br>
  <em>The timeline (<code>prefix+T</code>) and GitHub issue board (<code>prefix+b</code>): pressing <code>s</code> on an issue starts a tagged agent and moves the card to In progress.</em>
</p>

### Also in the box

<details>
<summary><em>Expand — mockups · tutor · nuke · gc</em></summary>
<br>

#### Mockups — `tx mockup`

Brainstorm a ratatui UI with an agent.

#### Tutor — `tx tutor start`, `L` in the home

Learn tx in a ten-minute hands-on walkthrough.

#### Nuke — `tx nuke`, `prefix+Q`

Restart the server clean.

#### Garbage collection — `tx gc`

Reclaim build outputs (`target/`, `node_modules/`, …) from ended agents' worktrees.

</details>

## Install

tx targets macOS. You need:

- **Rust 1.92+** (`cargo`)
- **tmux** — 3.6 recommended, for automatic dark/light theme detection
- **jq**
- **git**

```sh
git clone https://github.com/tx-devs/tx-ide ~/tx-ide
~/tx-ide/install --dry-run   # print what every step would do, change nothing
~/tx-ide/install             # on a terminal: a checklist of the shipped plugins, all ticked
tx ui attach                 # enter the IDE (lands on the home)
```

Other programs depend on the plugins you choose. `install` warns about any program a selected
plugin needs that is missing from `PATH`:

| program | needed by |
|---|---|
| `nvim` | `ide`, `spawn` (`prefix+n`), `artifacts`, `tour`, `tutor` |
| `fzf` | `picker` (`prefix+t`), `chat` (`prefix+f`), `edit` (`prefix+e`) |
| `gh` (signed in) | `board` (`prefix+b`) |
| `python3` | `tutor` |
| `sqlite3` | `engine-antigravity` (`tx fork`) |
| `claude` | `engine-claude` (default engine) and `assistant` |
| `codex`, `cursor-agent`, `agy` | only if you use those engines |

> **Diff review and dotfiles:** opening a diff artifact runs `:DiffviewOpen`. It needs
> `diffview.nvim`, and so do the review comment mappings `Space a Q` / `Space a q`. Pass
> `--link-dotfiles`, or tick the checklist's last row, to link `~/.config/nvim` and
> `~/.tmux.conf` to this repo's `config/`. Existing files are backed up as `<path>.bak.<stamp>`.
> Without the flag, your own dotfiles stay untouched.

> **Tips:**
> - On Ghostty, set `macos-option-as-alt = true` so `Option+1…9` selects panes.
> - With `engine-claude`, add `.claude/` to your global gitignore. Each Claude worktree receives
>   an untracked `.claude/tx-plugin/`.

### Choose plugins

Three presets ship:

- **`headless`** (`core` tier): what an agent needs without the IDE. That is the four engines,
  `artifacts`, `chat`, `kill`, `labels` and `setup`.
- **`ide`** (`core` + `ide` tiers): `headless` plus the tmux IDE, home, picker, spawn, edit,
  assistant, attention, graph, timeline, board, layouts, switch, keymap, nuke and home-themes.
- **`full`** (all three tiers, the default): `ide` plus `mockup`, `tour` and `tutor`.

```sh
./install                          # interactive checklist: 1/2/3 pick a preset, space toggles a row
./install --preset ide             # headless, ide, full, or a custom preset in ~/.config/tx-ide/presets/
./install --plugins mockup,tour    # exactly these plugins and what they require
./install --yes                    # non-interactive: full
./install --link-dotfiles          # also link ~/.config/nvim and ~/.tmux.conf to config/
./install --upgrade                # after git pull: rebuild the recorded selection
```

Plugins outside your selection are neither built nor installed. Their verbs are absent from `tx`.

### What gets installed?

- **`~/.cargo/bin/{tx,txi}`**: the only two binaries added to `PATH`.
- **`~/.local/share/tx-ide/shipped/<id>/`**: the selected plugins — manifest, release binary and
  resources — laid out by `tx update --bundles plugins --binaries target/release`. The selection
  lives in `shipped/.selection`.
- **`~/.config/tx-ide/config.yaml`**: written once by `tx setup`, with every default and selected
  plugin spelled out. An existing file is never overwritten.

`install` is idempotent. Re-run it with a different `--preset` or `--plugins` to change the
selection.

### Upgrade

```sh
cd ~/tx-ide && git pull && ./install --upgrade
```

`--upgrade`:

- resolves your recorded preset again, so new plugins in `full` arrive
- rebuilds
- runs any pending update steps (`<data>/update-version`)
- republishes roles, harness and plugin resources
- reloads the IDE's tmux config

It leaves `config.yaml` and your dotfiles alone.

For local development, `tx update --bundles plugins --binaries target/debug --link` symlinks the
shipped plugins to your checkout and debug build.

## Get started

The tmux prefix is `C-a`. Enter the IDE:

```sh
tx ui attach
```

It lands on the home screen and warms `tx-assistant` in the background.

- **Start an agent**: press `n` in the home, or `prefix+n` anywhere, for the new-agent form. Or run
  `tx create NAME --cwd DIR --prompt TEXT`. The agent runs in its own git worktree of `DIR` at
  `HEAD`. It uses the `developer` definition by default.
- **Go in and out**: press `Enter` on an agent to nest its terminal into the home pane. `C-a C-a d`
  detaches the nested agent and returns to the home; the agent keeps working. `C-a d` detaches
  your terminal. `tx ui attach` restores everything as you left it.
- **Talk**: type into the agent, run `tx send NAME -- TEXT` from anywhere, or press `prefix+/` to
  ask the assistant one line from any pane.
- **Review and monitor**: `prefix+a` opens an agent's artifacts — diffs, documents, tours.
  `prefix+g` opens the live graph, `prefix+T` the timeline, `prefix+b` the issue board and
  `prefix+t` the session picker. `prefix+Space` jumps to the next agent that needs you. `prefix+?`
  shows the full prefix keyboard.
- **Finish and resume**: press `x` then `y` in the home to end an agent, or run `tx stop NAME`, or
  press `prefix+X`. Press `Enter` on an ended agent, or run `tx respawn NAME`, to resume it in the
  same worktree and conversation. `tx gc` deletes build outputs from agents ended more than a day
  ago.

## Keys

The prefix is `C-a`. Every key belongs to a plugin. Disable the plugin and its keys go with it.

| keys | does |
|---|---|
| `prefix+m` | the home in a popup (`home`) |
| `prefix+t` | the session picker: `Enter` focus, `a` attach to pane, `p` popup (`picker`) |
| `prefix+n` | new-agent form (`spawn`) |
| `prefix+f` | fork the agent in the active pane into a new worktree (`chat`) |
| `prefix+e` | edit the session's name, tags and group (`edit`) |
| `prefix+X` | stop the agent or close the view in the pane, after confirmation (`kill`) |
| `prefix+Q` | `tx nuke`: stop all agents, restart the server fresh, new assistant (`nuke`) |
| `prefix+/` | ask the assistant one line (`assistant`) |
| `prefix+g` | the live agent graph (`graph`) |
| `prefix+T` | the activity timeline (`timeline`) |
| `prefix+b` | the GitHub issue board of the pane's checkout (`board`) |
| `prefix+a` | this agent's artifacts, parent and children; in a view, back to its agent (`artifacts`) |
| `prefix+Space` | jump to the next agent that needs you (`attention`) |
| `prefix+P` | switch plugins on and off (`switch`) |
| `prefix+?` | interactive keyboard of every prefix binding (`keymap`) |
| `prefix+s` | refresh pane labels, then `choose-tree` (`labels`) |
| `prefix+\|` / `prefix+-` | split right / below (`ide`) |
| `C-h` / `C-j` / `C-k` / `C-l` | move between nvim splits, panes and nested sessions (`ide`) |
| `C-u` / `C-d` | page an agent's scrollback (`ide`) |
| `C-a C-a d` | leave a nested agent or view; it keeps running |

In the home:

| keys | does |
|---|---|
| `j` / `k` | move |
| `Enter` | attach, or resume an ended agent |
| `→` / `←` | unfold history |
| `Tab` | expand ended agents |
| `n` | new agent |
| `x` | stop |
| `r` | resume or restart |
| `a` | artifacts |
| `t` / `T` | timeline |
| `/` | ask the assistant |
| `f` | find |
| `L` | tutor |
| `w` | saved layouts; `n` inside `w` starts `layout-author` |
| `b` | next backdrop |
| `p` | plugins |
| `?` | key sheet |
| `q` | close the popup |

## Commands

Core verbs, one per entry. Expand an entry for its flags and behaviour.

<details>
<summary><code>tx create NAME --cwd DIR --prompt T</code> — start an agent in its own worktree</summary>
<br>

Prints the new agent's id. The worktree is of the checkout `DIR`. Flags: `--agent`, `--engine`,
`--model`, `--effort`, `--tag`, `--parent`, `--role`, `--skill`, `--mcp`, `--tool`,
`--engine-args`. A flag left out comes from `agent:` in the config file.
</details>

<details>
<summary><code>tx fork SOURCE --prompt T</code> — branch SOURCE's conversation into a new agent</summary>
<br>

The new agent gets its own worktree at SOURCE's committed `HEAD`. Uncommitted changes are not
carried over.
</details>

<details>
<summary><code>tx ls [--running|--ended] [--json]</code> — list running or ended agents</summary>
<br>

Lists running agents by default. Filter with `--parent` and `--tag`. `--json` prints one array of
records.
</details>

<details>
<summary><code>tx send [--via NAME] TARGET -- TEXT</code> — deliver a message to an agent</summary>
<br>

The message arrives wrapped in a sender envelope.
</details>

<details>
<summary><code>tx stop TARGET</code> — end an agent cleanly</summary>
<br>

Marks the agent ended and kills its tmux session. `tx respawn` brings it back.
</details>

<details>
<summary><code>tx interrupt TARGET</code> — abort an agent's running turn</summary>
<br>

The agent stays running.
</details>

<details>
<summary><code>tx respawn TARGET</code> — resume an ended agent</summary>
<br>

Starts it again with the same record, worktree and conversation.
</details>

<details>
<summary><code>tx show TARGET</code> — print an agent's record as JSON</summary>
<br>

`TARGET` is a session id or name, as for every verb that takes one.
</details>

<details>
<summary><code>tx where TARGET</code> — print an agent's tmux socket, session and pane</summary>
<br>

Use the socket for read-only raw `tmux` inspection.
</details>

<details>
<summary><code>tx attach TARGET</code> — attach your terminal to an agent's session</summary>
<br>

Detach with `C-a d`; the agent keeps running.
</details>

<details>
<summary><code>tx rename TARGET NEW</code> — rename an agent</summary>
<br>

The agent keeps its id.
</details>

<details>
<summary><code>tx tag TARGET [TAG]…</code> — replace an agent's tags</summary>
<br>

Pass no tag to clear the list.
</details>

<details>
<summary><code>tx gc [--older-than 1d] [--dry-run]</code> — remove build outputs from ended agents' worktrees</summary>
<br>

Deletes the paths in `worktree.build_outputs`. The worktree, branch, record and conversation stay,
so `tx respawn` still works. `--dry-run` reports the space without deleting anything.
</details>

<details>
<summary><code>tx engines</code> — list enabled engines</summary>
<br>

Prints one engine kind per line.
</details>

<details>
<summary><code>tx plugins [--json]</code> — list plugins and their status</summary>
<br>

Status is `active`, `disabled`, `error` or `missing`, with the reason for an error.
</details>

<details>
<summary><code>tx harness ls</code> — list agent definitions, skills and MCP servers</summary>
<br>

Yours in `~/.config/tx-ide/harness/` win by name over the shipped ones.
</details>

<details>
<summary><code>tx harness check [--engine E | --plugins]</code> — validate the harness and installed plugins</summary>
<br>

Reports `path:line` per problem and exits 1. `--engine E` also checks what that engine adds.
`--plugins` checks only the plugins.
</details>

<details>
<summary><code>tx update [--bundles DIR --binaries DIR [--link]]</code> — install shipped plugins and reload</summary>
<br>

Runs pending update steps, publishes resources and reloads the server. `--bundles` and
`--binaries` lay the shipped plugins out under `<data>/shipped`. `--link` symlinks them instead of
copying.
</details>

Plugins add `ui`, `home`, `pick`, `kill`, `nuke`, `whoami`, `chat`, `doctor`, `assistant`,
`artifact`, `group`, `tour`, `timeline`, `board`, `switch`, `keymap`, `attention`, `graph`,
`layout`, `mockup`, `setup` and `tutor`. Run `tx help` for every verb and flag. Verbs starting with
`_` are internal; key bindings and hooks invoke them.

## Pick an agent definition

An agent's system prompt combines its **roles** with its **agent definition**:

- **Roles** are shared prompt text. `COMMON` sits under every shipped definition except `claude`;
  `TX-ASSISTANT` is for the assistant.
- **An agent definition** has `name`, `description`, `tools`, `mcpServers`, `disallowedTools`,
  `skills`, `roles` and a body.

| definition | purpose |
|---|---|
| `developer` | default: writes code with the operator in conversation; short chat, reasoning in artifacts |
| `qa` | verifies a PR in a sandbox as a real user would; never edits the repository |
| `orchestrator` | plans and coordinates a multi-team swarm of implementers and QA; never writes code |
| `layout-author` | writes and validates one saved layout YAML from a description; started from `w` → `n` |
| `claude` | plain Claude Code: every built-in tool, no skills, no MCP servers, no custom prompt |

Pick a definition with `tx create NAME --agent qa …`. Add extras with `--skill`, `--mcp` and
`--tool`.

The shipped definitions, the tx skills (`tx-sessions`, `tx-artifacts`, `tx-diff-review`,
`tx-code-tours`, `tx-mockup`, `tx-agents`) and `mcp.json` live in `config/tx/`. They publish to
`<data>/harness/`. Put your own overrides in `~/.config/tx-ide/harness/` (`agents/<name>.md`,
`skills/<name>/SKILL.md`, `mcp.json`) and `~/.config/tx-ide/roles/`. Yours win by name. Validate
with `tx harness ls` and `tx harness check`.

## Configure

tx reads one file, `~/.config/tx-ide/config.yaml`. `tx help` prints the active path. `tx setup`
writes it once and never overwrites it. Every key is optional:

```yaml
agent:                         # defaults for `tx create`; CLI flags override
  engine: claude               # claude | codex | cursor | antigravity
  roles: []                    # empty: the definition's own `roles`
  definition: developer        # default without --agent; null: roles alone
  model: claude-opus-5-5       # null: the engine's own default
  effort: 3                    # 1–5 (low..max) or the engine's word; null: engine default

worktree:
  build_outputs: [target]      # paths `tx gc` may delete in ended worktrees

theme:
  name: terminal               # terminal | tokyo-night | a file in themes/
  glyphs: unicode              # unicode | ascii
  # colors:                    # optional per-role overrides (ANSI color name or #rrggbb)
  #   accent: magenta

plugins:                       # missing entry defaults to enabled: true
  engine-codex: { enabled: true }
  assistant:
    settings: { model: opus, effort: 2 }
  artifacts:
    settings: { editor: nvim }
  home-themes:
    settings: { theme: koi }   # koi | stars | fireflies | rain | garden | abyss | snow | campfire | life
```

`model` applies only when the engine matches `agent.engine`. For example, `--engine codex` falls
back to Codex's own default. `engine-claude` also accepts `claude_settings`, merged into every
launch.

### Change the theme

The default, `theme.name: terminal`, carries no hardcoded palette. Every colour comes from your
terminal's foreground or 16-colour palette, so tx inherits your terminal theme. tmux 3.6 adds
automatic dark/light detection.

- `tokyo-night` ships as a fixed 24-bit alternative.
- Custom themes live in `~/.config/tx-ide/themes/<name>.yaml`.
- Run `tx update` to apply a theme change live across tmux, fzf, ratatui screens and nvim forms.
- `NO_COLOR` strips all colour and keeps bold, dim and reverse.

See the [theme guide](docs-site/guide/src/theme.md).

## Where do files live?

tx uses five XDG directories, on macOS too. They are scoped by application name: `tx-ide`, or
`TX_APPNAME` for an isolated parallel install. Each also accepts a flag (`--config-dir`, …) or an
environment variable (`TX_CONFIG_DIR`, …). tx propagates these into every agent session.

| directory | default | holds |
|---|---|---|
| config | `~/.config/tx-ide` | `config.yaml`; your `roles/`, `harness/`, `layouts/`, `themes/`, `presets/`, `plugins/` |
| data | `~/.local/share/tx-ide` | agent records & archived transcripts, `log.jsonl`, `worktrees/`, `plugins/`, `shipped/`, published resources, `tmux.conf` |
| state | `~/.local/state/tx-ide` | file locks, assembled agent prompts (`profiles/`) |
| cache | `~/.cache/tx-ide` | `plugins-index.json`, cached engine tool lists |
| run | `$XDG_RUNTIME_DIR/tx-ide`, else `$TMPDIR/tx-ide.$USER` | `tmux.sock`, tx's own tmux server |

## Develop tx-ide

```sh
cargo test --workspace                                  # needs tmux and git; uses private sockets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --features fuzz                  # includes property-based suites
cargo run -p tx-core -- help                            # run tx directly from the workspace
```

The repo is one Cargo workspace of 30 crates:

- **`tx-core`**: agent records, lifecycle, messaging, harness, plugin host & SDK, and the `tx` and
  `txi` binaries. It links no plugins. `tx` dispatches a plugin verb by `exec`ing that plugin's
  binary.
- **`tx-client`**: the shared tmux, views, theme, fzf and nvim layer that IDE plugins use.
- **`plugins/*`**: 27 standalone plugin bundles across the `core`, `ide` and `extra` tiers. Each
  has a `plugin.yaml` manifest, a binary and resources. `plugins/home-backdrop` is shared by `home`
  and `home-themes`.

The architecture, the plugin authoring guide and the rustdoc structure graph live under
`docs-site/` — see [docs-site/README.md](docs-site/README.md). Branching, checks and release rules
are in [CONTRIBUTING.md](CONTRIBUTING.md).
