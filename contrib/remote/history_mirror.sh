#!/bin/sh
# Keep a local copy of the remote Claude transcript up to date over one ssh stream.
# The transcript is append-only, so after a dropped connection the stream restarts from
# the local copy's size and nothing is sent twice.
#
#   history_mirror.sh <ssh-host> <remote transcript path> <local copy>
host=$1 remote=$2 copy=$3
. "$(cd "$(dirname "$(readlink -f "$0")")" && pwd)/ssh.sh"
touch "$copy"
while true; do
  offset=$(($(wc -c < "$copy") + 1))
  remote_ssh "$host" "tail -c +$offset -F '$remote'" >> "$copy"
  sleep 2
done
