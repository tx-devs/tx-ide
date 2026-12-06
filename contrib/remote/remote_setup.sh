# remote_setup.sh <session> <record> tx|composerproto: launch.sh's whole setup on the host, in
# its one ssh round trip (sent as `sh -s`, after the lines that write scrollback.py). Stops an
# old recorder of <record>, starts one on the agent's pane, and prints
# `<tmux socket of the agent> TAB <its tags> TAB <tx's prefix key>` (tx: the host's tx agent
# <session>) or `composerproto TAB TAB` (an agent in the host's `tmux -L composerproto`
# session <session>).
session=$1 record=$2 kind=$3
export PATH=$HOME/.cargo/bin:$PATH
pids=$(pgrep -f "scrollbac[k].py .* $record"); [ -n "$pids" ] && kill $pids
tags='' prefix=''
if [ "$kind" = tx ]; then
  where=$(tx where "$session" </dev/null)
  socket=$(printf '%s' "$where" | cut -f1) pane=$(printf '%s' "$where" | cut -f3)
  [ -n "$pane" ] || { echo "launch: $session is not running here" >&2; exit 1; }
  target="$socket $pane"
  prefix=$(tmux -S "$socket" show-options -gv prefix)
  tags=$(tx show "$session" </dev/null |
    python3 -c 'import json, sys; print(" ".join(json.load(sys.stdin)["tags"]))')
else
  # a plain window that follows its client
  socket=composerproto target="composerproto $session"
  tmux -L composerproto set -t "$session" window-size latest
  tmux -L composerproto set -t "$session" status off
  tmux -L composerproto set -t "$session" history-limit 50000
fi
rm -f "$record"
setsid nohup python3 ~/.cache/composer-proto/scrollback.py $target "$record" >/dev/null 2>&1 </dev/null &
printf '%s\t%s\t%s\n' "$socket" "$tags" "$prefix"
