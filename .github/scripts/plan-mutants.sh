#!/usr/bin/env bash
# Usage: plan-mutants.sh
#
# Writes mutants.diff, what a pull request changes, and says in the outputs of
# its step how many mutants of it each system tries, in how many shards. Mutants
# that an earlier push already caught, or that do not compile, are left out.
#
# mutants.out holds what is known from earlier pushes, or does not exist:
# previously_caught.txt, which `cargo mutants --iterate` reads, and tests.txt, the
# test code and stored files it is true for. Both are brought up to date here.
# Every shard needs this same previously_caught.txt, as cargo-mutants leaves out
# what is in it before it divides the rest into shards.
#
# Needs cargo-mutants, and a checkout of a pull request merged into its base that
# holds the parent of HEAD.
set -euo pipefail

git diff HEAD^1 HEAD --output=mutants.diff

mkdir -p mutants.out
known=mutants.out/previously_caught.txt
tests=mutants.out/tests.txt
# Each line of the unit tests, after the name of its file: files that hold only
# tests, and elsewhere what `#[cfg(test)]` is on, up to its closing brace.
git ls-files -z 'crates/*.rs' | xargs -0 awk '
  FNR == 1 { whole = FILENAME ~ /\/(tests|testing|properties)(\/|\.rs$)/; test = 0 }
  /^#\[cfg\(test\)\]/ { test = 1 }
  whole || test { print FILENAME ": " $0 }
  /^}/ || /^(pub(\([a-z]+\))? )?mod [a-z_]+;/ { test = 0 }
' > tests.new
# The unit tests read these too: a line with the hash and name of each.
git ls-files -s crates/rtq-core/stored-files >> tests.new
if [ -f "$known" ] && [ -f "$tests" ]; then
  # New tests and stored files cannot let a mutant through that the old ones
  # caught, but one that is gone or different can.
  gone=$(diff -d "$tests" tests.new | grep -c '^<' || true)
  if [ "$gone" != 0 ]; then
    echo "Lines about the tests and stored files that were changed or removed: $gone. Every mutant is tried again."
    : > "$known"
  fi
else
  echo "Nothing is known from an earlier push."
  : > "$known"
fi
mv tests.new "$tests"

# How many runners a system gets: about 20 mutants each, at most 8.
plan() {
  mutants=$(grep -c '^crates/' <<< "$2" || true)
  count=$(( (mutants + 19) / 20 ))
  count=$(( count > 8 ? 8 : count ))
  echo "$1: $mutants mutants in $count shards."
  echo "$1count=$count" >> "$GITHUB_OUTPUT"
  echo "$1shards=$(seq 0 $(( count - 1 )) | jq -cs .)" >> "$GITHUB_OUTPUT"
}
# In variables first, so that a listing that fails is not taken for no mutants.
linux=$(scripts/mutants.sh --list --iterate --in-diff mutants.diff)
# The script leaves out the Windows files here, so they are listed
# without it. Listing does not run the code.
windows=$(cargo mutants --workspace --list --iterate --in-diff mutants.diff \
  --file '**/windows.rs' --file '**/windows/**')
plan '' "$linux"
plan windows- "$windows"
