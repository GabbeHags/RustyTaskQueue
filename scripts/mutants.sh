#!/usr/bin/env bash
# Runs cargo-mutants on the whole workspace, on Linux or macOS. Arguments are
# passed on to it:
#
#   scripts/mutants.sh -j 4
#
# The tests run code that is wrong on purpose, so they get a home folder and a
# temporary folder of their own, out of reach of your queue and settings.

set -euo pipefail

box=$(mktemp -d "${TMPDIR:-/tmp}/rtq-mutants.XXXXXX")
# Without symbolic links, as that is how a running program's path reads.
box=$(cd "$box" && pwd -P)
mkdir "$box/home" "$box/tmp"

# A mutant can break `rtq stop` and leave a background process behind. Only
# programs built inside this run's folder are ended.
cleanup() {
    pkill -KILL -f "^$box/" || true
    sleep 1
    rm -rf "$box"
}
trap cleanup EXIT

# Cargo and rustup would otherwise be looked for in the new home folder.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$box/home"
export RTQ_HOME="$box/home/.rtq"
export TMPDIR="$box/tmp"
export RTQ_NO_TRAY=1

# Code for other systems is not compiled here, so no test could catch a change
# to it.
case $(uname) in
    Darwin) other=freedesktop.rs ;;
    *) other=macos.rs ;;
esac

cd "$(dirname "$0")/.."
cargo mutants --workspace --exclude '**/windows.rs' --exclude '**/windows/**' \
    --exclude "**/$other" "$@"
