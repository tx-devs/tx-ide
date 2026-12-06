#!/bin/sh
# Ctrl-] : switch between the tx view (local conversation view + tx input box) and the
# agent's own full screen with its own input (direct mode). The tx view has no status
# line; direct mode shows one, only to mark it and say how to get back.
# The draft follows: going direct, the input box hands its text to the engine's input
# (SIGUSR2); coming back, the view moves whatever is unsent there into the box.
# Usage: toggle.sh <tmux-socket-name> <raw-window> <main-window> <composer-pane>
socket=$1 raw_window=$2 main_window=$3 composer=$4
tmux_proto() { tmux -L "$socket" "$@"; }
if [ "$(tmux_proto display -p '#{window_id}')" != "$raw_window" ]; then
  kill -USR2 "$(tmux_proto display -p -t "$composer" '#{pane_pid}')"
  tmux_proto select-window -t "$raw_window"
  tmux_proto set -g status on
else
  # what was typed in the engine's own input moves to the box: the view does that for a
  # few seconds after this (@tx_pull_until; at other times text there is someone else's)
  tmux_proto set -g @tx_pull_until $(( $(date +%s) + 4 ))
  tmux_proto select-window -t "$main_window"
  tmux_proto select-pane -t "$composer"
  tmux_proto set -g status off
fi
