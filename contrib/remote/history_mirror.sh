#!/bin/sh
# Keep a local copy of the remote Claude transcript up to date over one ssh stream.
# The transcript is append-only, so after a dropped connection the stream restarts from
# the local copy's size and nothing is sent twice.
#
#   history_mirror.sh <ssh-host> <remote transcript path> <local copy>
host=$1 remote=$2 copy=$3
touch "$copy"
while true; do
  offset=$(($(wc -c < "$copy") + 1))
  ssh -o BatchMode=yes -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -o Compression=yes \
    "$host" "tail -c +$offset -F '$remote'" >> "$copy"
  sleep 2
done
