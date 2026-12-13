#!/bin/sh
# remote_agents.sh: the running agents of other machines, for tx's picker (prefix+t).
#
#   remote_agents.sh list               every host's agents from the cache, one line each:
#                                       `<host> TAB <the agent's record, as tx show prints it>`;
#                                       a cache older than a few seconds is refreshed in the
#                                       background, so the list never waits on the network
#   remote_agents.sh show <host> <agent>
#                                       that agent's line, as `list` prints it (the tile header
#                                       of its view; refreshed the same way)
#   remote_agents.sh views              every host's views (shell, editor, diff…) from the cache,
#                                       one line each: `<host> TAB <the view's tmux session, as
#                                       tx's own view list reads it>`; refreshed as `list` is
#   remote_agents.sh hosts              the configured hosts, one per line
#   remote_agents.sh loading            the hosts whose cache is missing or older than two
#                                       refreshes (a fetch is still on its way), one per line
#   remote_agents.sh follow-timeline <host> <days>
#                                       that host's timeline lanes, live: one line each time
#                                       they change (at most every two seconds) and an empty
#                                       line every few seconds, over one ssh stream, until
#                                       killed (the timeline runs it while it is on screen)
#   remote_agents.sh fetch <host>       refresh one host's cache (one ssh round trip): its
#                                       running agents, and a mirror of the artifacts they
#                                       touched (records only) for tx's prefix+a
#   remote_agents.sh mirror <host>      the directory of that host's mirrored artifact store
#   remote_agents.sh artifact <host> <id>
#                                       bring one artifact into the mirror as it is now, ready
#                                       for tx to open (one ssh round trip; a diff's base tree
#                                       only the first time)
#   remote_agents.sh sync <host> <id> <view>
#                                       while the view is open, every few seconds: an edit of
#                                       the mirrored document goes back to the host, a change
#                                       there comes here (one small round trip per check)
#   remote_agents.sh send <host> <agent id> <via>
#                                       stdin to that agent, as tx send --via <via> there
#   remote_agents.sh open <host> <agent or view>
#                                       open the view <host>-<name> (input box view for an
#                                       inline agent, else a mosh view of its screen; a mosh view
#                                       of that host's view for one of its views); not shown
#
# The hosts are the lines of ~/.config/tx-ide/remote-hosts (ssh host names; `#` comments).
# No file, no remote agents, no ssh.
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
hosts_file=${XDG_CONFIG_HOME:-$HOME/.config}/tx-ide/remote-hosts
cache=${XDG_CACHE_HOME:-$HOME/.cache}/tx-ide/remote-agents
refresh_every=5
sync_every=3
. "$here/ssh.sh"

# refresh_in_background <cache file> <fetch command...>: one fetch per cache file at a time; it
# holds the lock until it is due again, so a host is asked at most every few seconds however
# often it is listed. On a dead link the fetch waits for ssh's own timeouts, and the cache
# keeps its last answer meanwhile.
refresh_in_background() {
  lock=$cache/$1.lock
  shift
  mkdir -p "$cache"
  if ! mkdir "$lock" 2>/dev/null; then
    # held while its fetch runs; taken over only from a fetch that died. A lock without a pid
    # yet was taken a moment ago (the pid follows the spawn), so it is held too.
    pid=$(cat "$lock/pid" 2>/dev/null)
    [ -z "$pid" ] && [ -n "$(find "$lock" -maxdepth 0 -mmin -1 2>/dev/null)" ] && return
    kill -0 "$pid" 2>/dev/null && return
    rm -rf "$lock"
    mkdir "$lock" 2>/dev/null || return
  fi
  "$0" "$@" "$lock" </dev/null >/dev/null 2>&1 &
  echo $! >"$lock/pid" 2>/dev/null
}

# hosts: the configured ssh hosts, one per line
hosts() {
  [ -f "$hosts_file" ] && sed 's/#.*//' "$hosts_file" | while read -r host; do
    [ -n "$host" ] && echo "$host"
  done
}

case $1 in
list)
  hosts | while read -r host; do
    [ -f "$cache/$host" ] && sed "s/^/$host	/" "$cache/$host"
    refresh_in_background "$host" fetch "$host"
  done
  ;;
show)
  host=$2 name=$3
  [ -f "$cache/$host" ] && grep -F "\"name\":\"$name\"," "$cache/$host" | sed "s/^/$host	/"
  refresh_in_background "$host" fetch "$host"
  ;;
views)
  hosts | while read -r host; do
    [ -f "$cache/$host.views" ] && cut -f2- "$cache/$host.views" | sed "s/^/$host	/"
    refresh_in_background "$host" fetch "$host"
  done
  ;;
hosts)
  hosts
  ;;
loading)
  now=$(date +%s)
  hosts | while read -r host; do
    fetched=$(cat "$cache/$host.fetched" 2>/dev/null || echo 0)
    [ $((now - fetched)) -gt $((2 * refresh_every)) ] && echo "$host"
  done
  ;;
follow-timeline)
  host=$2 days=$3
  remote_ssh -n "$host" "PATH=\$HOME/.cargo/bin:\$PATH exec tx _timeline-follow --days $days"
  ;;
fetch)
  host=$2 lock=$3
  [ -n "$lock" ] && trap 'rm -rf "$lock"' EXIT
  mirror=$cache/$host.artifacts
  mkdir -p "$mirror"
  # the record of every running agent, plus how to open it (engine, screen mode, tx socket),
  # and the artifacts they touched that changed since the last fetch (host_state.py)
  since=$(cat "$mirror/.since" 2>/dev/null || echo 0)
  known=$(cat "$mirror/.known" 2>/dev/null)
  remote_ssh "$host" "PATH=\$HOME/.cargo/bin:\$PATH python3 - $since '$known'" \
    <"$here/host_state.py" >"$cache/$host.state" &&
    # an answer without its first line is empty (a session the shared connection refused): the
    # cache keeps its last one
    grep -q '^now	' "$cache/$host.state" || { rm -f "$cache/$host.state"; exit 1; }
  awk -F'\t' -v agents="$cache/$host.new" -v views="$cache/$host.views.new" -v mirror="$mirror" '
    $1 == "agent"    { sub(/^agent\t/, ""); print > agents }
    $1 == "view"     { sub(/^view\t/, ""); print > views }
    $1 == "artifact" { file = mirror "/" $2 ".json.new"; print $3 > file; close(file) }
    $1 == "name"     { print $2 "\t" $3 >> (mirror "/.names") }
    $1 == "now"      { print $2 > (mirror "/.since.new") }' "$cache/$host.state"
  awk -F'\t' '{ name[$1] = $2 } END { for (id in name) print id "\t" name[id] }' \
    "$mirror/.names" >"$mirror/.names.new" 2>/dev/null && mv "$mirror/.names.new" "$mirror/.names"
  : >>"$cache/$host.new"
  : >>"$cache/$host.views.new"
  mv "$cache/$host.views.new" "$cache/$host.views"
  for record in "$mirror"/*.json.new; do
    [ -f "$record" ] && mv "$record" "${record%.new}"
  done
  python3 -c 'import json, sys; print(",".join(json.loads(line)["id"] for line in sys.stdin))' \
    <"$cache/$host.new" >"$mirror/.known"
  mv "$cache/$host.new" "$cache/$host"
  date +%s >"$cache/$host.fetched"
  mv "$mirror/.since.new" "$mirror/.since"
  rm -f "$cache/$host.state"
  [ -n "$lock" ] && sleep "$refresh_every"
  ;;
mirror)
  mkdir -p "$cache/$2.artifacts"
  echo "$cache/$2.artifacts"
  ;;
artifact)
  host=$2 id=$3
  mirror=$cache/$host.artifacts
  held=$(cat "$mirror/$id/.base" 2>/dev/null || echo -)
  incoming=$(mktemp -d)
  trap 'rm -rf "$incoming"' EXIT
  { echo "set -- export $id $held"; cat "$here/artifact_export.sh"; } |
    remote_ssh "$host" "PATH=\$HOME/.cargo/bin:\$PATH sh -s" | tar -C "$incoming" -xf - &&
    python3 "$here/artifact_import.py" "$incoming" "$mirror" "$id"
  ;;
sync)
  host=$2 id=$3 view=$4
  content=$cache/$host.artifacts/$id
  # one loop per artifact, however many views show it
  kill -0 "$(cat "$content/.sync" 2>/dev/null)" 2>/dev/null && exit 0
  echo $$ >"$content/.sync"
  stamp() {
    { echo "set -- stamp $id"; cat "$here/artifact_export.sh"; } |
      remote_ssh "$host" "PATH=\$HOME/.cargo/bin:\$PATH sh -s"
  }
  last=$(stamp)
  while tx ui view ls | cut -f1 | grep -qx "$view"; do
    sleep "$sync_every"
    # an edit here (a document's working copy saved in its view) goes back first
    for copy in "$content"/current*; do
      [ -f "$content/.imported" ] && ! cmp -s "$copy" "$content/.imported" || continue
      remote_ssh "$host" "cat > '$(cat "$content/.remote-path")'" <"$copy" &&
        cp "$copy" "$content/.imported" && last=$(stamp)
    done
    now=$(stamp) || continue   # the link is down: try again next time
    [ "$now" = "$last" ] && continue
    "$0" artifact "$host" "$id" && last=$now
  done
  rm -f "$content/.sync"
  ;;
kill)
  # kill <host> <agent>: stops that agent through its machine's own tx (prefix+X on its view)
  host=$2 name=$3
  remote_ssh "$host" "PATH=\$HOME/.cargo/bin:\$PATH tx kill '$name'"
  ;;
send)
  # send <host> <agent id> <via>: the question on stdin, to that agent through its machine's
  # own tx send (tx-ask in a view of that machine's artifact)
  host=$2 id=$3 via=$4
  remote_ssh "$host" "PATH=\$HOME/.cargo/bin:\$HOME/.local/bin:\$PATH; tx send --via '$via' $id -- \"\$(cat)\""
  ;;
open)
  host=$2 name=$3 view=$2-$3
  # one of the host's views: a mosh view of its session (`<socket> TAB <session> TAB …`)
  socket=$(awk -F'\t' -v name="$name" '$2 == name { print $1 }' "$cache/$host.views" 2>/dev/null)
  if [ -n "$socket" ]; then
    tx ui view open "$view" --kind shell --tag "$host" --cwd "$HOME" -- \
      mosh --predict=adaptive "$host" -- sh -c \
      "exec tmux -S '$socket' attach -f active-pane -t '=$name'" >/dev/null
    exit
  fi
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
  echo "usage: remote_agents.sh list | views | show <host> <agent> | hosts | loading | follow-timeline <host> <days> | fetch <host> | mirror <host> | artifact <host> <id> | sync <host> <id> <view> | kill <host> <agent> | send <host> <agent id> <via> | open <host> <agent>" >&2
  exit 2
  ;;
esac
