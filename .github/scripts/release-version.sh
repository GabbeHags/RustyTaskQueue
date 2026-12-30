#!/usr/bin/env bash
# Usage: release-version.sh
#
# Says whether the checked out commit can be released, and fails when it cannot
# or when that cannot be told. It has to be on main with the job `checks` passed
# there, its Cargo.lock has to follow Cargo.toml, and its version has to be
# higher than every version that has a tag. Writes to the outputs `version`
# and `tag`.
#
# Needs REPO and GH_TOKEN.
set -euo pipefail

retry=$(dirname "$0")/retry.sh

stop() {
  echo "::error::$*"
  exit 1
}

sha=$(git rev-parse HEAD)

# `behind` or `identical`: main holds the commit.
where=$("$retry" gh api "repos/$REPO/compare/main...$sha" --jq .status)
[[ $where == behind || $where == identical ]] || stop "$sha is not on main"

passed=$("$retry" gh api "repos/$REPO/commits/$sha/check-runs?check_name=checks" \
  --jq '[.check_runs[].conclusion] | length > 0 and all(. == "success")')
[ "$passed" = true ] || stop "the checks on main have not passed for $sha"

version=$(cargo metadata --locked --format-version 1 |
  jq -r '.packages[] | select(.name == "rtq" and .source == null) | .version' | tr -d '\r')
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || stop "'$version' is not a version to release"
tag=v$version

tags=$("$retry" gh api --paginate "repos/$REPO/git/matching-refs/tags/v" --jq '.[].ref')
highest=$(sed -n 's|^refs/tags/v\([0-9]*\.[0-9]*\.[0-9]*\)$|\1|p' <<< "$tags" | sort -V | tail -n 1)
if [ -n "$highest" ]; then
  [ "$version" != "$highest" ] &&
    [ "$(printf '%s\n' "$highest" "$version" | sort -V | tail -n 1)" = "$version" ] ||
    stop "version $version is not higher than $highest, which has a tag"
fi

echo "$tag of $sha can be released."
{
  echo "version=$version"
  echo "tag=$tag"
} >> "${GITHUB_OUTPUT:-/dev/stdout}"
