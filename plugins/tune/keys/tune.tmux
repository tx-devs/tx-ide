#!/usr/bin/env bash
# keys: open
# unset: @tx-model-stats
# tx key plugin `tune`. Run by `run-shell` from the server's tmux.conf, which `tx update` writes.
#
#   prefix+u          (`keys.open`) the tune screen (`tx tune ui`) in a popup for the agent in the
#                     active pane (nested session first)
#   @tx-model-stats   how the model servers of the running agents are doing (`tx tune stats
#                     --status`), shown by the ide's status-right
#
# `#{E:@tx-model-stats}` expands the option on every redraw, and tmux runs the `#()` in it at
# most once per `status-interval`, whatever the number of clients: the server is asked once.
#
# Composes a tmux.conf fragment and source-file's it, so tmux's own parser handles the quoting.
# The user's own <config>/tmux.conf is sourced after every fragment, so anything it re-binds wins.
set -u

TX_BIN=$(tmux show-option -gv @tx-bin 2>/dev/null)
ARGUMENTS=$(tmux show-option -gv @tx-arguments 2>/dev/null)
[ -n "$ARGUMENTS" ] || exit 0
[ -n "$TX_BIN" ] || exit 0
TX="$TX_BIN $ARGUMENTS"

# The key is the plugin's `keys.open` setting, which `tx update` writes into this option;
# empty when the user unbound it. The status segment does not depend on the key.
KEY=$(tmux show-option -gqv @tx-key-tune-open)

CONF=$(mktemp -t tx-tune-keys.XXXXXX)
trap 'rm -f "$CONF"' EXIT

cat >>"$CONF" <<EOF2
set -g @tx-model-stats "#($TX tune stats --status 2>/dev/null)"
EOF2

if [ -n "$KEY" ]; then
  cat >>"$CONF" <<EOF2
bind -N "Tune this agent" '$KEY' run-shell -b "$TX tune ui --open '#{pane_id}' '#{client_name}' >/dev/null 2>&1 || true"
EOF2
fi

tmux source-file "$CONF"
