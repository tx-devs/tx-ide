#!/bin/sh
# forward_key.sh <view socket> <raw window> <main window> <input box pane> <host prefix> <key>
#
# An agent shortcut (prefix+X, e, f, u) pressed on the view of another machine's agent: shows
# the agent's own screen (the ctrl-] window, a client of that machine's tx server) and presses
# prefix+<key> there, so that machine's tx runs the shortcut on its own agent, with its own
# prompt or popup. ctrl-] comes back. Named in the view's @tx-forward by launch.sh, run by tx's
# tmux-forward-shortcut. Exit 1 when the agent's screen is gone (the shortcut then runs here).
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
socket=$1 raw=$2 main=$3 composer=$4 prefix=$5 key=$6
tmux -L "$socket" display -p -t "$raw" '#{window_id}' >/dev/null 2>&1 || exit 1
[ "$(tmux -L "$socket" display -p '#{window_id}')" = "$raw" ] ||
  "$here/toggle.sh" "$socket" "$raw" "$main" "$composer"
tmux -L "$socket" send-keys -t "$raw" "$prefix" "$key"
