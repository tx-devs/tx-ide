#!/bin/sh
# Installs the latest release of tx, or upgrades to it:
#
#   curl -fsSL https://github.com/tx-devs/tx-ide/releases/latest/download/install.sh | sh
#
# tx, txi and tx-harness go to ~/.local/bin, the plugins to tx's data directory. Your config, the
# agents' records and the selection of plugins stay as they are.
#
# TX_RELEASE_URL: where the archive and its checksum are, instead of the latest release.
set -eu

repository=https://github.com/tx-devs/tx-ide

stop() {
  printf 'tx was not installed: %s\n' "$1" >&2
  exit 1
}

target() {
  case "$(uname -s) $(uname -m)" in
    "Darwin arm64") echo aarch64-apple-darwin ;;
    "Linux x86_64") echo x86_64-unknown-linux-gnu ;;
    "Linux aarch64") echo aarch64-unknown-linux-gnu ;;
    *) return 1 ;;
  esac
}

# The directory a program lies in, without links.
directory_of() { (cd "$(dirname "$1")" 2>/dev/null && pwd -P); }

# The tx of a source install: cargo's, wherever cargo put it, or another one on PATH.
source_install() {
  if grep -qs '"tx-core ' "$HOME/.local/.crates.toml"; then
    echo "$bin/tx"
    return
  fi
  for found in "${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin/tx" "$(command -v tx)"; do
    if [ -e "$found" ] && [ "$(directory_of "$found")" != "$(directory_of "$bin/tx")" ]; then
      echo "$found"
      return
    fi
  done
}

checksum_matches() {
  if command -v sha256sum >/dev/null; then sha256sum -c "$1" >/dev/null; else shasum -a 256 -c "$1" >/dev/null; fi
}

# A function, called on the last line: a download that was cut off runs nothing.
main() {
  bin="$HOME/.local/bin"
  target=$(target) ||
    stop "there is no archive for $(uname -s) $(uname -m). Install from source: $repository/blob/main/CONTRIBUTING.md"
  other=$(source_install)
  if [ -n "$other" ]; then
    stop "$other is already there, from a source install.
Upgrade that one in its checkout: git pull && ./install --upgrade
Or replace it: stop your agents, run
\`cargo uninstall --root $(dirname "$(dirname "$other")") tx-core tx-harness\`, and run this again.
Your config, records and worktrees stay either way."
  fi
  if [ -L "$bin/tx" ]; then
    stop "$bin/tx is a link to $(readlink "$bin/tx"), the tx of an older install.
Keep it under another name, then run this again: mv $bin/tx $bin/tx-old"
  fi

  archive="tx-ide-$target.tar.xz"
  url="${TX_RELEASE_URL:-$repository/releases/latest/download}"
  download=$(mktemp -d)
  trap 'rm -rf "$download"' EXIT
  echo "Downloading $url/$archive"
  for file in "$archive" "$archive.sha256"; do
    curl -fsSL -o "$download/$file" "$url/$file" || stop "the download of $file failed"
  done
  (cd "$download" && checksum_matches "$archive.sha256") ||
    stop "the archive does not match its checksum"
  tar -C "$download" --strip-components 1 -xJf "$download/$archive" ||
    stop "the archive could not be unpacked (on Linux, tar needs xz: the package xz or xz-utils)"

  "$download/bin/tx-setup" --bundles "$download/plugins" --upgrade >/dev/null ||
    stop "its programs do not run here"
  mkdir -p "$bin"
  # Renamed into place, so that a running tx keeps the file it started from.
  for program in tx txi tx-harness; do
    cp "$download/bin/$program" "$bin/.$program.new"
    mv -f "$bin/.$program.new" "$bin/$program"
  done
  "$bin/tx" update --bundles "$download/plugins" --binaries "$download/bin"

  echo
  echo "tx is installed in $bin."
  if ! command -v tx >/dev/null; then
    echo "It is not on your PATH yet. Add this line to your shell profile, then open a new terminal:"
    echo "  export PATH=\"$bin:\$PATH\""
  fi
  echo "Start with: tx ui attach"
  echo "To change tx's own code, clone it and install from source: $repository/blob/main/CONTRIBUTING.md"
}

main
