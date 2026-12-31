#!/usr/bin/env bash
# Usage: passed.sh
#
# Fails, naming each one, when a job that `checks` needs did not pass. A job
# passes by succeeding, or by being skipped when it was not needed.
#
# Needs RESULTS, the `needs` of the job as JSON, and SKIP, ONLY, TESTS_ONLY and
# LICENCES, what the job `tested` said.
set -euo pipefail

results=$(jq -r 'to_entries[] | "\(.key) \(.value.result)"' <<< "$RESULTS")
failed=0
while read -r job result; do
  # When only code for one system changed, the other is not built or updated.
  case "$job $result $ONLY" in
    "release-build-linux skipped Windows" | "update-linux skipped Windows") continue ;;
    "release-build-windows skipped Linux" | "update-windows skipped Linux") continue ;;
  esac
  # When only tests in tests/ changed, the program is as it was.
  case "$job $result $TESTS_ONLY" in
    "release-build-"*" skipped true" | "update-"*" skipped true") continue ;;
  esac
  case "$job $result" in
    "tested "*) continue ;;
    # Only a pull request has a title to check, and there it must pass.
    "title skipped")
      [ "$GITHUB_EVENT_NAME" = push ] && continue
      echo "::error::$job: $result"
      failed=1
      continue
      ;;
    # Only a pull request that changes what the notices are made from.
    "licences skipped")
      [ "$GITHUB_EVENT_NAME" = push ] || [ "$LICENCES" != true ] && continue
      echo "::error::$job: $result"
      failed=1
      continue
      ;;
    # Only a pull request has a program to update to.
    "update-linux skipped" | "update-windows skipped")
      [ "$GITHUB_EVENT_NAME" = push ] || [ "$SKIP" = true ] && continue
      echo "::error::$job: $result"
      failed=1
      continue
      ;;
    *" success") continue ;;
    *" skipped") [ "$SKIP" = true ] && continue ;;
  esac
  echo "::error::$job: $result"
  failed=1
done <<< "$results"
exit "$failed"
