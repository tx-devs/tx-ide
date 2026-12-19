#!/usr/bin/env bash
# keys: open
# unset: status-left status-left-length @tx-inbox-bar
# tx key plugin `inbox`: the operator's inbox. Run by `run-shell` from the server's tmux.conf,
# which `tx update` writes.
#
#   prefix+I        (`keys.open`) the resident inbox in a popup (`_inbox-open`); q detaches it
#                   while the resident stays warm. Set `keys.open: Space` once attention is off:
#                   tx update refuses two plugins on one key.
#   status-left     the `tx` chip, attention's bar (empty while attention is off), then the
#                   inbox's unread count (`@tx-inbox-bar`, written by the plugin, kept in
#                   LOCKSTEP with plugins/inbox/src/bar.rs)
#
# No notifications, and none of attention's options or focus hooks are touched. The same status
# line embeds both bars, so whichever of the two fragments runs last, the other bar stays;
# attention's own fragment sets status-left without the inbox bar.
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
# empty when the user unbound it.
KEY=$(tmux show-option -gqv @tx-key-inbox-open)

CONF=$(mktemp -t tx-inbox-keys.XXXXXX)
trap 'rm -f "$CONF"' EXIT

if [ -n "$KEY" ]; then
  cat >>"$CONF" <<EOF2
bind -N "Inbox" '$KEY' run-shell -b "$TX _inbox-open '#{pane_id}' '#{client_name}' >/dev/null 2>&1 || true"
EOF2
fi

cat >>"$CONF" <<EOF2
set -g status-left-length 80
set -g status-left "#[#{@tx-chip-style}] #{@tx-mark} #[default]#{E:@tx-attention-bar}#{E:@tx-inbox-bar}"
run-shell -b "$TX inbox bar >/dev/null 2>&1 || true"
EOF2

tmux source-file "$CONF"
