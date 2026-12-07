#!/bin/sh
# Keep a local copy of the host's recording of an agent up to date over one ssh stream, for as
# long as the view's own tmux server runs. The recording is append-only, so after a dropped
# connection the stream restarts from the local copy's size and nothing is sent twice. Once
# the view is gone (closed, or its agent ended) the stream stops, and so does the host's
# recorder, whose only reader this is.
#
#   history_mirror.sh <ssh-host> <host's recording> <local copy> <view's tmux socket>
host=$1 remote=$2 copy=$3 socket=$4
. "$(cd "$(dirname "$(readlink -f "$0")")" && pwd)/ssh.sh"
stream=
stop_stream() {
  [ -n "$stream" ] && kill "$stream" 2>/dev/null
}
trap 'stop_stream; exit' TERM INT HUP
touch "$copy"
while tmux -L "$socket" has-session 2>/dev/null; do
  if [ -z "$stream" ] || ! kill -0 "$stream" 2>/dev/null; then
    offset=$(($(wc -c < "$copy") + 1))
    remote_stream "$host" "tail -c +$offset -F '$remote'" >> "$copy" &
    stream=$!
  fi
  sleep 2
done
stop_stream
# the host's recorder and its end of the stream (a tail -F that would wait for appends forever)
remote_ssh "$host" "pkill -f 'scrollbac[k].py .* $remote'; pkill -f '[t]ail -c .* -F $remote'; true"
