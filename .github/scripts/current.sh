#!/usr/bin/env bash
# Usage: current.sh <commit> <main>
#
# Succeeds when <commit> holds the last change that <main> made to the files
# that say how a change is built and checked. CI asks it two things: whether a pull request
# was tested with the checks of today, and whether a push to main changed them.
set -euo pipefail

# The workflows, what they run, and the settings of cargo: the manifests with
# the dependencies, lints and build profiles, the lock file and `.cargo/`; and
# those of nextest in `.config/`.
paths=(.github/workflows .github/actions .github/scripts scripts .cargo .config ':(glob)**/Cargo.toml' Cargo.lock)
# No check of a pull request runs these, so a change to them alone says nothing
# about how one would be checked today.
paths+=(':(exclude).github/workflows/release.yml' ':(exclude).github/scripts/release-version.sh')
paths+=(':(exclude).github/workflows/new-majors.yml' ':(exclude).github/scripts/new-majors.sh')
# Run after a push to main alone.
paths+=(':(exclude).github/scripts/recheck.sh' ':(exclude).github/scripts/already-tested.sh')
paths+=(':(exclude).github/scripts/before-passed.sh' ':(exclude).github/scripts/caches.sh')

# Along the first parents, so that a merge commit counts as the change, and not
# the commits it brought in.
last=$(git log --first-parent -1 --format=%H "$2" -- "${paths[@]}")
[ -z "$last" ] || git merge-base --is-ancestor "$last" "$1"
