# Remote work over an unstable link (prototype)

The agents run on a server (tx there, `ssh`/`mosh` reachable). The laptop shows each
agent in a local view so that typing and scrolling never wait on the network:

- **conversation view** (`viewer.py`): the agent's own drawing, unchanged. Its history is
  recorded on the server (`scrollback.py`), copied by byte offset (`history_mirror.sh`) and
  stacked on its live screen (seen through mosh). Scrolling is local; pills show a waiting
  dialog, new output and content below the agent's input; clicks open links locally.
- **input box** (`input_box.py`): a local line editor drawn like the engines' input
  (hanging indent, word wrap, margins, session/host/model/context in its rules). Enter
  delivers the text as one bracketed paste. The draft syncs with the agent's own input.
- **messages**: with the box above the view (the default), the latest message sent stays
  right below the box and the answer grows under it (once it fills the view, the view
  follows the newest output); Left/Right on an empty box step to the
  message before/after, each held at the top; the rule above the view says which message
  that is ("message 3/7"). The box's rules are tmux's pane borders there,
  so no blank row separates box and view.
- **background work**: with the box above the view, the rule between them counts the subagents
  and background shells the agent has running, next to the host ("2 agents - 1 shell - vps");
  no count means nothing is running. Read every 2 s from the engine's own files on the agent's machine
  (`background_tasks.py`); "1 shell at 14:02" is the last known count while the connection is
  down. Claude and Antigravity carry on by themselves when the work ends, Codex does not.
- **direct mode**: ctrl-] switches to the agent's own screen and input and back
  (`toggle.sh`).
- **artifacts**: prefix+a in a view lists the agent's artifacts on the server and opens a
  local, read-only, live copy in nvim (`remote_artifacts_menu.sh`, `remote_artifact.sh`).

## Local agents

`install` links this directory as `<tx data>/remote`, and the `ide` plugin's keys set a
tmux hook (`client-session-changed`) on tx's server: whenever a client, home's tiles
included, switches to an inline agent of this machine, `local_view.sh` moves it to that
agent's view (`local-<agent>`, opened on first use; ctrl-] for the agent's own screen,
prefix+a for its artifacts). Full-screen agents and other sessions are left alone; the
views' own clients of an agent (attached with `-f active-pane`) are never moved. To turn
it off until the next reload: `tmux set-hook -gu client-session-changed` on tx's server.

## Remote agents in the picker

List the hosts, one ssh host name per line, in `~/.config/tx-ide/remote-hosts`. tx's picker
(prefix+t) then lists their running agents next to this machine's, with a HOST column.
Picking one opens its view `<host>-<agent>` on the first pick and shows it after that.
Their views (a shell, an editor, a diff) are listed too: picking one opens `<host>-<view>`, a
mosh view of that session, so a shell started there is usable here.

The listing comes from a cache (`~/.cache/tx-ide/remote-agents/`), so the picker never waits
on the network. While the picker is open, `remote_agents.sh` refreshes the cache in the
background, with one ssh round trip per host at most every 5 s. Without the file, nothing is
fetched.

Everything for a host rides one shared ssh connection: a history stream per open view, the
live timeline, and the requests. sshd allows 10 sessions per connection by default, so on each
host raise it once:

    echo 'MaxSessions 100' | sudo tee /etc/ssh/sshd_config.d/70-tx-remote.conf
    sudo sshd -t && sudo systemctl reload ssh

## Use

    vps                # pick a running agent on the server (fzf)
    vps <agent>        # open that one
    TX_INPUT_POSITION=bottom vps <agent>   # input box below the view (default: above)
    TX_REMOTE_HOST=<host> vps           # another server (default: vps)

`vps` opens inline agents in the view above and full-screen ones as a plain mosh view.
Install it with `ln -s "$PWD/vps" ~/.local/bin/vps`.

Agents must run inline for the view. On this branch tx starts every agent inline (Claude
with `tui: default` in its launch settings, Codex with `--no-alt-screen`), so any agent
created on a server running this branch's tx works. Agents started by an older tx can be
forked with `--option command=<path>/claude-inline` (Claude) or `--engine-args
--no-alt-screen` (Codex).

`launch.sh` is the lower-level entry point (`--tx-agent <host> <agent> <engine> [view]`).
Engine specifics (input prompt, status line, keys) are in `profiles/`.

Requires: tmux, mosh, ssh, python3, fzf (picker), nvim (artifacts). No other dependencies.
Run-time state (recordings, drafts, history) goes to `cache/` (not committed).

## Branches

- `develop`: upstream.
- `feat/remote-work`: `develop` + our commits, kept linear; `develop` knows nothing about
  them. Work and commit here; when `develop` moves, `git fetch && git rebase
  origin/develop` and resolve any conflict by hand.
- `remote-work-live`: the commit we know works, checked out in its own worktree; that is
  what runs (`~/.local/share/tx-remote` and `vps` point into it). `./deploy [commit]`
  moves it (default: the tip of `feat/remote-work`); reopen a view to use the new code.

Run-time state lives in `~/.cache/tx-remote/state`; `cache` in each checkout is a symlink
to it, so checkouts and rebases never touch it.

