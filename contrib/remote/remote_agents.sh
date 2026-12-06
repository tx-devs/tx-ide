#!/bin/sh
# remote_agents.sh: the running agents of other machines, for tx's picker (prefix+t).
#
#   remote_agents.sh list               every host's agents from the cache, one line each:
#                                       `<host> TAB <the agent's record, as tx show prints it>`;
#                                       a cache older than a few seconds is refreshed in the
#                                       background, so the list never waits on the network
#   remote_agents.sh fetch <host>       refresh one host's cache (one ssh round trip)
#   remote_agents.sh open <host> <agent>
#                                       open the view <host>-<agent> (input box view for an
#                                       inline agent, else a mosh view of its screen); not shown
#
# The hosts are the lines of ~/.config/tx-ide/remote-hosts (ssh host names; `#` comments).
# No file, no remote agents, no ssh.
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
hosts_file=${XDG_CONFIG_HOME:-$HOME/.config}/tx-ide/remote-hosts
cache=${XDG_CACHE_HOME:-$HOME/.cache}/tx-ide/remote-agents
refresh_every=5

case $1 in
list)
  [ -f "$hosts_file" ] || exit 0
  sed 's/#.*//' "$hosts_file" | while read -r host; do
    [ -n "$host" ] || continue
    [ -f "$cache/$host" ] && sed "s/^/$host	/" "$cache/$host"
    # one fetch per host at a time; it holds the lock until it is due again
    lock=$cache/$host.lock
    mkdir -p "$cache"
    if ! mkdir "$lock" 2>/dev/null; then
      kill -0 "$(cat "$lock/pid" 2>/dev/null)" 2>/dev/null && continue
      rm -rf "$lock"
      mkdir "$lock" 2>/dev/null || continue
    fi
    "$0" fetch "$host" "$lock" </dev/null >/dev/null 2>&1 &
  done
  ;;
fetch)
  host=$2 lock=$3
  [ -n "$lock" ] && { echo $$ >"$lock/pid"; trap 'rm -rf "$lock"' EXIT; }
  mkdir -p "$cache"
  # the record of every running agent, plus how to open it: engine, screen mode, tx socket
  ssh -n -o BatchMode=yes -o ConnectTimeout=5 "$host" 'PATH=$HOME/.cargo/bin:$PATH python3 -c "
import json, subprocess
def run(*command):
    return subprocess.run(command, capture_output=True, text=True).stdout
for agent in json.loads(run(\"tx\", \"ls\", \"--running\", \"--json\")):
    where = run(\"tx\", \"where\", agent[\"id\"]).split()
    if len(where) < 3:
        continue
    command, alternate = run(\"tmux\", \"-S\", where[0], \"display\", \"-p\", \"-t\", where[2],
        \"#{pane_current_command} #{alternate_on}\").split()
    record = json.loads(run(\"tx\", \"show\", agent[\"id\"]))
    record[\"remote\"] = {\"engine\": command if command in (\"codex\", \"agy\") else \"claude\",
        \"mode\": \"fullscreen\" if alternate == \"1\" else \"inline\", \"socket\": where[0]}
    print(json.dumps(record, separators=(\",\", \":\")))
"' >"$cache/$host.new" && mv "$cache/$host.new" "$cache/$host"
  rm -f "$cache/$host.new"
  [ -n "$lock" ] && sleep "$refresh_every"
  ;;
open)
  host=$2 name=$3 view=$2-$3
  record=$(grep -F "\"name\":\"$name\"," "$cache/$host") || { echo "no agent '$name' on $host" >&2; exit 1; }
  set -- $(printf '%s' "$record" | python3 -c '
import json, sys
remote = json.load(sys.stdin)["remote"]
print(remote["engine"], remote["mode"], remote["socket"])')
  if [ "$2" = inline ]; then
    "$here/launch.sh" --tx-agent "$host" "$name" "$1" "$view" >/dev/null 2>&1
  else
    tx ui view open "$view" --kind shell --tag "$host" --cwd "$HOME" -- \
      mosh --predict=adaptive "$host" -- sh -c \
      "exec tmux -S '$3' attach -f active-pane -t '=$name'" >/dev/null
  fi
  ;;
*)
  echo "usage: remote_agents.sh list | fetch <host> | open <host> <agent>" >&2
  exit 2
  ;;
esac
