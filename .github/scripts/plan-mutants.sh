#!/usr/bin/env bash
# Usage: plan-mutants.sh
#
# Writes mutants.diff, what a pull request changes, and says in the outputs of
# its step how many mutants of it each system tries, in how many shards. Mutants
# that an earlier push already caught, or that do not compile, are left out.
#
# mutants.out holds what is known from earlier pushes, or does not exist:
# previously_caught.txt, which `cargo mutants --iterate` reads, and the test code
# and stored files it is true for: tests.txt, those of the pull request merged into
# its base, and base-tests.txt, those of the base. All are brought up to date here.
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
base=mutants.out/base-tests.txt

# Each line of the unit tests of a commit, after the name of its file: files that
# hold only tests, and elsewhere what `#[cfg(test)]` is on, up to its closing
# brace. Then a line with the hash and name of each stored file, which they read.
tests_of() {
  local dir
  dir=$(mktemp -d)
  git archive "$1" crates | tar -x -C "$dir"
  (cd "$dir" && find crates -name '*.rs' -print0 | LC_ALL=C sort -z | xargs -0 awk '
    FNR == 1 { whole = FILENAME ~ /\/(tests|testing|properties)(\/|\.rs$)/; test = 0 }
    /^#\[cfg\(test\)\]/ { test = 1 }
    whole || test { print FILENAME ": " $0 }
    /^}/ || /^(pub(\([a-z]+\))? )?mod [a-z_]+;/ { test = 0 }
  ')
  rm -rf "$dir"
  git ls-tree -r --format='%(objectmode) %(objectname) 0%x09%(path)' "$1" \
    crates/rtq-core/stored-files
}
# The lines of the first list that were changed or removed in the second.
gone() {
  { diff -d "$1" "$2" || true; } | sed -n 's/^< //p' | LC_ALL=C sort
}

tests_of HEAD > tests.new
tests_of HEAD^1 > base.new
if [ -f "$known" ] && [ -f "$tests" ]; then
  # New tests and stored files cannot let a mutant through that the old ones
  # caught, but one that is gone or different can. Only what the pull request
  # changed itself counts, or each merge to the base would have every other pull
  # request try everything again. So a mutant that only a test changed on the
  # base caught goes unnoticed, as it does when nothing is pushed after that.
  before=$base
  [ -f "$before" ] || before=base.new
  count=$(LC_ALL=C comm -23 <(gone "$tests" tests.new) <(gone "$before" base.new) | wc -l)
  if [ "$count" != 0 ]; then
    echo "Lines about the tests and stored files that the pull request changed or removed: $((count)). Every mutant is tried again."
    : > "$known"
  fi
else
  echo "Nothing is known from an earlier push."
  : > "$known"
fi
mv tests.new "$tests"
mv base.new "$base"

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
