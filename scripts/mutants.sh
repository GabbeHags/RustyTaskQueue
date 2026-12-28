#!/usr/bin/env bash
# Runs cargo-mutants on the whole workspace, on Linux or macOS. Arguments are
# passed on to it:
#
#   scripts/mutants.sh -j 4
#
# The tests run code that is wrong on purpose, so they get a home folder and a
# temporary folder of their own, out of reach of your queue and settings.
#
# cargo-mutants does not run the tests on the unchanged code here. The script
# runs the whole test suite instead, once for each state of the code.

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

extra=()
case " $* " in
    *" --list "* | *" --list-files "* | *" --baseline"[\ =]*) ;;
    *)
        # Names what is in the folder now, also what is not committed.
        state=$(export GIT_INDEX_FILE="$box/index" && git add --all && git write-tree) || state=
        passed=target/mutants-passed
        if [ -z "$state" ] || [ "$(cat "$passed" 2>/dev/null)" != "$state" ]; then
            if ! cargo test --workspace --quiet; then
                echo 'The tests fail without any mutation, so no mutant was tried.' >&2
                exit 1
            fi
            mkdir -p target
            echo "$state" >"$passed"
        fi
        extra=(--baseline skip)
        # Without that run cargo-mutants cannot tell how long the tests take.
        case " $* " in
            *" -t "* | *" --timeout"[\ =]*) ;;
            *) extra+=(--timeout 60) ;;
        esac
        ;;
esac

cargo mutants --workspace --exclude '**/windows.rs' --exclude '**/windows/**' \
    --exclude "**/$other" ${extra[@]+"${extra[@]}"} "$@"
