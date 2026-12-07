#!/bin/sh
# prefix+a in a view of a remote agent: the artifacts that agent touched on its host, as a
# menu on the client showing the view; picking one opens a local live copy
# (remote_artifact.sh) in a tx view and switches that client to it (opened from a
# run-shell, the view would otherwise appear in the background).
#   remote_artifacts_menu.sh <outer tmux socket> <view session name> <host> <agent>
outer=$1 view=$2 host=$3 agent=$4
here=$(cd "$(dirname "$0")" && pwd)
client=$(tmux -S "$outer" list-clients -t "=$view" -F '#{client_name}' | head -1)
listing=$(ssh -o BatchMode=yes -o ControlMaster=auto -o ControlPath="$HOME/.ssh/cm-txq-%r@%h:%p" \
  -o ControlPersist=120 "$host" "PATH=\$HOME/.cargo/bin:\$PATH tx artifact ls --session $agent" | sed 1d)
if [ -z "$listing" ]; then
  tmux -S "$outer" display-message -c "$client" "no artifacts of $agent on $host"
  exit 0
fi
set --
key=1
while IFS= read -r line; do
  id=$(printf '%s' "$line" | awk '{print $1}')
  kind=$(printf '%s' "$line" | awk '{print $4}')
  title=$(printf '%s' "$line" | sed -E 's/^ *[^ ]+ +[^ ]+ +[^ ]+ +[^ ]+ +//; s/ +\[.*$//')
  [ "$kind" = diff ] && title="diff: $title"
  shortcut=$key
  [ $key -gt 9 ] && shortcut=''   # number keys for the first nine
  set -- "$@" "$title" "$shortcut" \
    "run-shell -b \"$HOME/.cargo/bin/tx ui view open '$host-$id' --kind editor --tag $host --cwd '$HOME' -- '$here/remote_artifact.sh' $host $id >/dev/null; tmux -S '$outer' switch-client -c '$client' -t '=$host-$id'\""
  key=$((key + 1))
done <<LIST
$listing
LIST
tmux -S "$outer" display-menu -c "$client" -T "#[align=centre] $agent on $host " "$@"
