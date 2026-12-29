#!/usr/bin/env bash
# Usage: plan-mutants.sh
#
# Writes mutants.diff, what a pull request changes, and says in the outputs of
# its step how many mutants of it each system tries, in how many shards.
#
# Needs cargo-mutants, and a checkout of a pull request merged into its base that
# holds the parent of HEAD.
set -euo pipefail

git diff HEAD^1 HEAD --output=mutants.diff
# How many runners a system gets: about 20 mutants each, at most 8.
plan() {
  mutants=$(grep -c '^crates/' <<< "$2" || true)
  count=$(( (mutants + 19) / 20 ))
  count=$(( count > 8 ? 8 : count ))
  echo "$1: $mutants mutants in $count shards."
  echo "$1count=$count" >> "$GITHUB_OUTPUT"
  echo "$1shards=$(seq 0 $(( count - 1 )) | jq -cs .)" >> "$GITHUB_OUTPUT"
}
plan '' "$(scripts/mutants.sh --list --in-diff mutants.diff)"
# The script leaves out the Windows files here, so they are listed
# without it. Listing does not run the code.
plan windows- "$(cargo mutants --workspace --list --in-diff mutants.diff \
  --file '**/windows.rs' --file '**/windows/**')"
