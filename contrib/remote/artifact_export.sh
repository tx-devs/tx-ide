# artifact_export.sh: one artifact of this machine's tx, for another machine's mirror of it.
# Fed over ssh by remote_agents.sh (`sh -s`, after a `set --` line naming the arguments):
#
#   export <id> <base held there, or ->
#       a tar on stdout: record.json (the record), path (the working copy's path here), and
#       for a document its working copy (current<ext>); for a diff patch (the checkout against
#       its base as it is now, binary-safe, untracked files as new ones) and, unless the caller
#       already holds that base, base.tar (the whole tree at the base)
#   stamp <id>
#       a line that changes whenever what `export` would send changes
data=${TX_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/tx-ide}
store=$data/plugins/artifacts
mode=$1 id=$2 held=$3
record=$store/$id.json
set -- $(python3 -c '
import json, sys
kind = json.load(open(sys.argv[1])).get("kind") or {"kind": "document"}
print(kind["kind"], kind.get("worktree", "-"), kind.get("base", "-"), kind.get("repository") or "-")
' "$record")
kind=$1 worktree=$2 base=$3 repository=$4
current=$(ls "$store/$id"/current* 2>/dev/null | head -1)
# the checkout, when it is still one (an absolute path to a git work tree)
case $worktree in
/*) git -C "$worktree" rev-parse --is-inside-work-tree >/dev/null 2>&1 || worktree=- ;;
*) worktree=- ;;
esac

# the diff of the checkout as it is now (the stored patch once the checkout is gone)
patch() {
  if [ "$worktree" != - ]; then
    git -C "$worktree" diff --binary "$base"
    git -C "$worktree" ls-files --others --exclude-standard -z |
      xargs -0 -I{} git -C "$worktree" diff --binary --no-index /dev/null {}
  else
    cat "$current"
  fi
  true
}

case $mode in
stamp)
  if [ "$kind" = diff ]; then
    { stat -c %Y "$record"; patch; } | md5sum
  else
    stat -c '%Y %s' "$record" "$current" | paste -sd' ' -
  fi
  ;;
export)
  out=$(mktemp -d)
  trap 'rm -rf "$out"' EXIT
  cp "$record" "$out/record.json"
  printf '%s\n' "$current" >"$out/path"
  if [ "$kind" = diff ]; then
    patch >"$out/patch"
    if [ "$held" != "$base" ]; then
      [ "$worktree" != - ] && from="-C $worktree" || from="--git-dir=$repository"
      git $from archive --format=tar -o "$out/base.tar" "$base"
    fi
  else
    cp "$current" "$out/"
  fi
  tar -C "$out" -cf - .
  ;;
esac
