#!/usr/bin/env bash
# Usage: caches.sh
#
# After a push to main, says in the outputs of its step whether the job `save
# caches` can be left out (`saved`), and what the job is to name its note that
# it saved them (`note`).
#
# The keys of the dependency caches cannot be worked out here: rust-cache makes
# them on each system, also from the Rust that the machine holds. So each system
# leaves a note that it saved, named by the day, the newest Rust and the files
# the caches are made from. The job is left out only when both notes are there
# and the caches have not been removed. The day is in the name for what cannot be
# seen from here, such as a new image of a system.
#
# Needs GH_TOKEN, REPO, NEWEST, the newest Rust, and a checkout of the push.
set -euo pipefail

retry=$(dirname "$0")/retry.sh

[ -n "$NEWEST" ] || { echo "The newest Rust is not known."; exit 0; }
files=$(git ls-files -s -- ':(glob)**/Cargo.toml' Cargo.lock .cargo 'rust-toolchain*' \
  .github/workflows/ci.yml .github/actions/rust .github/scripts/rust-version.sh)
hash=$(sha256sum <<< "$files")
note=saved-$(date -u +%F)-$NEWEST-${hash:0:16}
echo "note=$note" >> "$GITHUB_OUTPUT"

# Those of main, the newest first. One that is too old to be listed counts as
# gone.
keys=$("$retry" gh api "repos/$REPO/actions/caches?ref=refs/heads/main&per_page=100" \
  --jq '.actions_caches[].key')
has() { grep -q "^$1" <<< "$keys"; }

# Each system, as GitHub and as rust-cache name it.
for names in "Linux Linux" "Windows Windows_NT"; do
  read -r os node <<< "$names"
  has "$note-$os-" || { echo "No note that $os saved its caches."; exit 0; }
  has "v0-rust-deps-$node-" || { echo "The dependency cache of $os is gone."; exit 0; }
  # A note that ends in `true` is from a machine that did not hold the newest
  # Rust, so that it was cached.
  if has "$note-$os-true" && ! has "rust-$os-X64-$NEWEST"; then
    echo "The Rust cache of $os is gone."
    exit 0
  fi
done

echo "All caches are saved."
echo "saved=true" >> "$GITHUB_OUTPUT"
