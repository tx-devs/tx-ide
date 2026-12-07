#!/bin/sh
# Keep a local list of when each message to a tx agent was sent (message_times.py, run on the
# agent's machine) up to date, for as long as the view's own tmux server runs. After a dropped
# connection it carries on from the last time in the list, so nothing is listed twice.
#
#   message_times.sh <ssh-host|local> <agent> <local list> <view's tmux socket>
host=$1 agent=$2 list=$3 socket=$4
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
. "$here/ssh.sh"
stream=
stop_stream() {
  [ -n "$stream" ] && kill "$stream" 2>/dev/null
}
trap 'stop_stream; exit' TERM INT HUP
touch "$list"
while tmux -L "$socket" has-session 2>/dev/null; do
  if [ -z "$stream" ] || ! kill -0 "$stream" 2>/dev/null; then
    since=$(grep . "$list" | tail -n 1 | cut -f1)
    if [ "$host" = local ]; then
      python3 "$here/message_times.py" "$agent" "${since:-0}" >> "$list" &
    else
      remote_ssh "$host" "PATH=\$HOME/.cargo/bin:\$PATH python3 - '$agent' ${since:-0}" \
        < "$here/message_times.py" >> "$list" &
    fi
    stream=$!
  fi
  sleep 2
done
stop_stream
