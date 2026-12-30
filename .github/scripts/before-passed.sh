#!/usr/bin/env bash
# Usage: before-passed.sh
#
# After a push to main, says in the outputs of its step when the job `checks`
# passed on what main was before the push (`passed`). Only then may tests be
# left out: otherwise a commit that changes only documentation, or the code of
# one system, would pass on top of one that failed, and could be released.
#
# Needs GH_TOKEN, REPO and BEFORE.
set -euo pipefail

retry=$(dirname "$0")/retry.sh

# As release-version.sh asks it. A run that is still going on has no conclusion
# yet, or no job `checks` at all.
passed=$("$retry" gh api "repos/$REPO/commits/$BEFORE/check-runs?check_name=checks" \
  --jq '[.check_runs[].conclusion] | length > 0 and all(. == "success")')
[ "$passed" = true ] ||
  { echo "The checks have not passed for $BEFORE, so everything is tested."; exit 0; }

echo "passed=true" >> "$GITHUB_OUTPUT"
