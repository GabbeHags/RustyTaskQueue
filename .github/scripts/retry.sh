#!/usr/bin/env bash
# Usage: retry.sh <command> [argument...]
#
# Runs a command that asks another server, and when it fails runs it again, up to
# 3 times, so that a short network fault does not fail the job. Only for a single
# request that can safely be repeated, never for a build or a test. What the
# command prints is passed on once, from the last try.
set -uo pipefail

out=$(mktemp)
trap 'rm -f "$out"' EXIT
pause=1
for left in 3 2 1 0; do
  "$@" > "$out"
  code=$?
  if [ "$code" = 0 ] || [ "$left" = 0 ]; then break; fi
  echo "$1 ended with $code, trying again in $pause s." >&2
  sleep "$pause"
  pause=$((pause * 2))
done
cat "$out"
exit "$code"
