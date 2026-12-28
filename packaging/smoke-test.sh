#!/usr/bin/env bash
# smoke-test.sh ARCHIVE: runs the one-line installer on the archive in a throwaway home, on a PATH
# without Rust, and checks that every plugin works there. Nothing outside the throwaway directory
# is touched.
set -euo pipefail

directory=$(cd "$(dirname "$1")" && pwd)
archive="$directory/$(basename "$1")"
installer="$(cd "$(dirname "$0")" && pwd)/install.sh"
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
mkdir "$home/run"

in_home() {
  env -i HOME="$home" USER=smoke LANG=en_US.UTF-8 TMPDIR="$home/run" \
    PATH="$home/.local/bin:/usr/bin:/bin" TX_RELEASE_URL="file://$directory" "$@"
}

if in_home bash -c 'command -v cargo'; then
  echo "cargo is on the PATH of the smoke test: it would not show that Rust is not needed" >&2
  exit 1
fi
in_home sh "$installer"

plugins=$(in_home tx plugins)
echo "$plugins"
shipped=$(tar -tJf "$archive" | grep -c '/plugin\.yaml$')
active=$(awk '$2 == "active" { count++ } END { print count + 0 }' <<<"$plugins")
if ((active != shipped)); then
  echo "$active of $shipped plugins are active" >&2
  exit 1
fi
