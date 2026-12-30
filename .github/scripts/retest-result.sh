#!/usr/bin/env bash
# Usage: retest-result.sh <job>
#
# Waits for the job <job> (`checks` or `mutants`) of the run that recheck.sh
# started to test a pull request on a newer main, and succeeds when it passed.
# Ends with 3 when no such run was started, and with 1 when the run is out of date
# or the job did not pass.
#
# Needs GH_TOKEN, REPO, PR, HEAD_SHA and a checkout with the history of main.
set -euo pipefail

# The `run-name` of ci.yml, without the main commit that ends it.
title="Retest #$PR at $HEAD_SHA on "
run=
# A run can take a moment to be listed.
for attempt in 1 2 3 4 5 6; do
  [ "$attempt" = 1 ] || sleep 10
  run=$(gh api "repos/$REPO/actions/workflows/ci.yml/runs?event=workflow_dispatch&branch=main&per_page=100" \
    --jq "[.workflow_runs[] | select(.display_title | startswith(\"$title\"))][0] // empty |
      \"\(.id) \(.display_title | split(\" \") | last) \(.html_url)\"")
  [ -z "$run" ] || break
done
if [ -z "$run" ]; then
  echo "::error::The CI or Cargo files on main changed after this run. Rebase on main."
  exit 3
fi
read -r id main url <<< "$run"

if ! "$(dirname "$0")/current.sh" "$main" origin/main; then
  echo "::error::The CI or Cargo files on main changed after $url. Rebase on main."
  exit 1
fi

echo "main changed its CI or Cargo files, so the result is that of $url"
while true; do
  # The status first: a run that ended has all its jobs listed.
  status=$(gh api "repos/$REPO/actions/runs/$id" --jq .status)
  conclusion=$(gh api "repos/$REPO/actions/runs/$id/jobs?filter=latest&per_page=100" \
    --jq ".jobs[] | select(.name == \"retest $1\" and .status == \"completed\") | .conclusion")
  [ -z "$conclusion" ] && [ "$status" != completed ] || break
  sleep 60
done
if [ "$conclusion" != success ]; then
  echo "::error::\`$1\` did not pass on the current main (${conclusion:-it did not run}): $url"
  exit 1
fi
echo "\`$1\` passed on the current main."
