#!/bin/sh
# A local, read-only, live copy of an artifact that lives on a remote host's tx, in nvim:
# reading and scrolling are local and instant; the copy is refreshed every few seconds
# over one shared ssh connection while the view is open.
#   remote_artifact.sh <host> <artifact id>
host=$1 id=$2
control="$HOME/.ssh/cm-txq-%r@%h:%p"
remote() {
  ssh -o BatchMode=yes -o ControlMaster=auto -o ControlPath="$control" -o ControlPersist=120 \
    "$host" "$@"
}
directory=$(remote "PATH=\$HOME/.cargo/bin:\$PATH tx artifact path $id")
name=current.md
remote "test -f '$directory/current.md'" || name=current.patch   # a diff artifact
copy=$HOME/.cache/tx-remote/$host/artifacts/$id
mkdir -p "$copy"
fetch() { remote "cat '$directory/$name'" > "$copy/.$name" && mv "$copy/.$name" "$copy/$name"; }
fetch
( while sleep 5; do fetch; done ) &
refresher=$!
trap 'kill $refresher 2>/dev/null' EXIT INT TERM HUP
# read-only; picks up each refreshed copy on its own
nvim -R -c 'set autoread' \
  -c "call timer_start(2000, {-> execute('checktime')}, {'repeat': -1})" "$copy/$name"
