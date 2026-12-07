#!/bin/sh
# forward_key.sh <view socket> <raw window> <main window> <input box pane> <host prefix> <key>
#
# An agent shortcut (prefix+e, f, u) pressed on the view of another machine's agent: shows
# the agent's own screen (the ctrl-] window, a client of that machine's tx server) and presses
# prefix+<key> there, so that machine's tx runs the shortcut on its own agent, with its own
# prompt or popup. ctrl-] comes back. Named in the view's @tx-forward by launch.sh, run by tx's
# tmux-forward-shortcut. Exit 1 when the agent's screen is gone (the shortcut then runs here).
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
socket=$1 raw=$2 main=$3 composer=$4 prefix=$5 key=$6
# X asks here and stops the agent with one request to that machine's tx: no screen to switch
# to, and no prompt left waiting out of sight (the view closes once the agent's screen ends)
if [ "$key" = X ]; then
  # the view's "<host> <agent>": the session whose @tx-forward names this view's socket
  set -- $(tmux list-sessions -F '#{@tx-forward}	#{@tx-remote-agent}' |
    awk -F'\t' -v socket="$socket" 'index($1, " " socket " ") { print $2; exit }')
  [ -n "$2" ] || exit 1
  exec tmux confirm-before -p "kill \"$2\" on $1? (y/n)" \
    "run-shell -b \"'$here/remote_agents.sh' kill $1 $2\""
fi
tmux -L "$socket" display -p -t "$raw" '#{window_id}' >/dev/null 2>&1 || exit 1
[ "$(tmux -L "$socket" display -p '#{window_id}')" = "$raw" ] ||
  "$here/toggle.sh" "$socket" "$raw" "$main" "$composer"
tmux -L "$socket" send-keys -t "$raw" "$prefix" "$key"
