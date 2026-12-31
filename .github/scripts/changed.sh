#!/usr/bin/env bash
# Usage: changed.sh
#
# Says in the outputs of its step when the tests can be left out, as only
# documentation or files that no test uses changed (`skip`), or when those of
# one system are enough (`only`): a file in `unix.rs`, `unix/`, `windows.rs` or
# `windows/` is compiled for that system alone. When only the tests in `tests/` at
# the top changed, the program is as it was, so it is not built for release or
# updated (`tests-only`). Anything less certain than any of these is run. Also says
# when the licence notices of the dependencies could come out otherwise
# (`licences`), and whether there is Rust code to mutate (`rust`).
#
# Needs BEFORE, what a branch was before the push to it, and a checkout that
# holds the parent of HEAD.
set -euo pipefail

retry=$(dirname "$0")/retry.sh

# On a pull request HEAD is it merged into its base, so its first
# parent is what to compare with. A push can bring several commits.
base=HEAD^1
if [ "$GITHUB_EVENT_NAME" = push ]; then
  "$retry" git fetch --quiet --depth=1 origin "$BEFORE"
  base=$BEFORE
fi

# --no-renames also names the old path, so that code renamed to a
# document, or moved between systems, still counts.
files=$(git diff --name-only --no-renames "$base" HEAD)
# The dependencies and their features, what the notices are made from, and the
# workflow that says which cargo-about makes them.
if grep -qE '(^|/)Cargo\.(toml|lock)$|^\.github/(about\.(toml|hbs)|scripts/notices\.sh|workflows/ci\.yml)$' <<< "$files"; then
  echo "licences=true" >> "$GITHUB_OUTPUT"
fi
linux=
windows=
tests=
both=
while IFS= read -r file; do
  case $file in
    '' | *.md | LICENSE | .gitignore | .github/CODEOWNERS) ;;
    # No build or test of a pull request uses these. The jobs that try the title
    # script and the licence notices do not depend on `skip`.
    .github/scripts/title.sh | .github/about.* | .github/scripts/notices.sh) ;;
    # A release, the weekly look for new versions and Dependabot.
    .github/workflows/release.yml | .github/scripts/release-version.sh) ;;
    .github/workflows/new-majors.yml | .github/scripts/new-majors.sh) ;;
    .github/dependabot.yml) ;;
    # Run after a push to main alone.
    .github/scripts/recheck.sh | .github/scripts/already-tested.sh) ;;
    .github/scripts/before-passed.sh | .github/scripts/caches.sh) ;;
    tests/*) tests=true ;;
    crates/*/unix.rs | crates/*/unix/*) linux=true ;;
    crates/*/windows.rs | crates/*/windows/*) windows=true ;;
    *) echo "$file is for both systems."; both=true ;;
  esac
done <<< "$files"

# The tests in `tests/` are not mutated. git puts quotes around a name with
# unusual characters.
if [ -n "$both$linux$windows" ] && grep -qE '\.rs"?$' <<< "$files"; then
  echo "rust=true" >> "$GITHUB_OUTPUT"
fi
[ -z "$both" ] || exit 0

if [ -n "$tests" ]; then
  # With code for one system, tests of both changed and so did the program.
  if [ -z "$linux$windows" ]; then
    echo "Only tests in tests/ changed."
    echo "tests-only=true" >> "$GITHUB_OUTPUT"
  fi
  exit 0
fi

case "$linux $windows" in
  "true true") echo "Code for each system changed." ;;
  "true ") echo "Only Unix code changed."; echo "only=Linux" >> "$GITHUB_OUTPUT" ;;
  " true") echo "Only Windows code changed."; echo "only=Windows" >> "$GITHUB_OUTPUT" ;;
  *) echo "Only documentation or files that no test uses changed."; echo "skip=true" >> "$GITHUB_OUTPUT" ;;
esac
