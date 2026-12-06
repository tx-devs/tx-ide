#!/bin/sh
# local_view.sh <tx tmux socket> <client>: tx's server runs this when a client switches
# session (hook client-session-changed, set by install_hook.sh). If the client's session is
# a running, inline agent of this machine's tx, the client is moved to that agent's view
# (conversation view + input box), opened on first use as `local-<agent>`. ctrl-] in the
# view shows the agent's own screen. Any client is moved, home's tiles included (they are
# nested clients of tx's server), except the view's own client of the agent. Anything else
# (views, home, full-screen agents) is left alone.
socket=$1 client=$2
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)

# the client's session now; the view's own client of the agent (attached with active-pane
# by launch.sh) is never moved
# (display -c names where to show a message, not whose formats: list-clients is exact)
set -- $(tmux -S "$socket" list-clients -F '#{client_name} #{client_session} #{client_flags}' |
  awk -v client="$client" '$1 == client { print $2, $3 }')
session=$1
case $2 in *active-pane*) exit 0 ;; esac
view=local-$session
tx ls | cut -f2 | grep -qx "$session" || exit 0
pane=$(tx where "$session" | cut -f3)
set -- $(tmux -S "$socket" display -p -t "$pane" '#{pane_current_command} #{alternate_on}')
[ "$2" = 0 ] || exit 0
case $1 in codex|agy) engine=$1 ;; *) engine=claude ;; esac

tmux -S "$socket" has-session -t "=$view" 2>/dev/null ||
  "$here/launch.sh" --tx-agent local "$session" "$engine" "$view" >/dev/null 2>&1
tmux -S "$socket" switch-client -c "$client" -t "=$view"
