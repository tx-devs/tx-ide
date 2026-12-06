#!/bin/sh
# view_ended.sh <host> <agent> <view> <view socket> <host's recording>: run when the agent's
# screen in the view of another machine's agent ends (its mosh client exits). If the agent no
# longer runs there (stopped, from here or there), the view goes too: its history copy, the
# host's recorder, the tx view and the view's own tmux server. Nothing is closed when the
# host cannot be asked.
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
. "$here/ssh.sh"
host=$1 agent=$2 view=$3 socket=$4 record=$5
agents=$(remote_ssh "$host" 'PATH=$HOME/.cargo/bin:$PATH tx ls') || exit 0
printf '%s\n' "$agents" | cut -f2 | grep -qx "$agent" && exit 0
remote_ssh "$host" "pkill -f 'scrollbac[k].py .* $record'; true"
# the history copy: its loop, then its ssh stream (which outlives the loop)
for pid in $(pgrep -f "history_mirro[r].sh $host $record"); do kill $pid; done
for pid in $(pgrep -f "[t]ail -c .* -F '$record'"); do kill $pid; done
tx ui view close "$view" >/dev/null 2>&1
tmux -L "$socket" kill-server
