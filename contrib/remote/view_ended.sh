#!/bin/sh
# view_ended.sh <host> <agent> <view> <view socket>: run when the agent's screen in the view of
# another machine's agent ends (its mosh client exits). If the agent no longer runs there
# (stopped, from here or there), the view goes too: the tx view and the view's own tmux server
# (whose end stops the history copy and the host's recorder, history_mirror.sh). Nothing is
# closed when the host cannot be asked.
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
. "$here/ssh.sh"
host=$1 agent=$2 view=$3 socket=$4
agents=$(remote_ssh "$host" 'PATH=$HOME/.cargo/bin:$PATH tx ls') || exit 0
printf '%s\n' "$agents" | cut -f2 | grep -qx "$agent" && exit 0
tx ui view close "$view" >/dev/null 2>&1
tmux -L "$socket" kill-server
