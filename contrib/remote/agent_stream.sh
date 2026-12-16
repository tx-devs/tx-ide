#!/bin/sh
# Keep a local copy of what a script prints about a tx agent (message_times.py, background_tasks.py;
# run on the agent's machine) up to date, for as long as the view's own tmux server runs. Every
# line starts with its time: after a dropped connection the script carries on from the last one
# here, so nothing is listed twice.
#
#   agent_stream.sh <script> <ssh-host|local> <agent> <local copy> <view's tmux socket>
script=$1 host=$2 agent=$3 copy=$4 socket=$5
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
. "$here/ssh.sh"
stream=
stop_stream() {
  # its child first: killing only the shell around remote_ssh would leave ssh, and the script on
  # the agent's machine, running
  [ -n "$stream" ] && { pkill -P "$stream"; kill "$stream" 2>/dev/null; }
}
trap 'stop_stream; exit' TERM INT HUP
touch "$copy"
while tmux -L "$socket" has-session 2>/dev/null; do
  if [ -z "$stream" ] || ! kill -0 "$stream" 2>/dev/null; then
    since=$(grep . "$copy" | tail -n 1 | cut -f1)
    if [ "$host" = local ]; then
      python3 "$here/$script" "$agent" "${since:-0}" >> "$copy" &
    else
      remote_ssh "$host" "PATH=\$HOME/.cargo/bin:\$PATH python3 - '$agent' ${since:-0}" \
        < "$here/$script" >> "$copy" &
    fi
    stream=$!
  fi
  sleep 2
done
stop_stream
