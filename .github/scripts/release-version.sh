#!/usr/bin/env bash
# Usage: release-version.sh
#
# Says whether the checked out commit can be released and as which version, and
# fails when it cannot or when that cannot be told. It has to be on main with the
# job `checks` passed there, and its Cargo.lock has to follow Cargo.toml.
#
# The version is the highest one that has a tag, raised by the biggest change in
# the titles of the pull requests merged since that tag. A version in Cargo.toml
# that is higher than that is taken instead, which is how 1.0.0 is made, and it
# is the one of the first release. Writes to the outputs `version` and `tag`.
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

tags=$("$retry" gh api --paginate "repos/$REPO/git/matching-refs/tags/v" --jq '.[].ref')
highest=$(sed -n 's|^refs/tags/v\([0-9]*\.[0-9]*\.[0-9]*\)$|\1|p' <<< "$tags" | sort -V | tail -n 1)
if [ -n "$highest" ]; then
  commits=$("$retry" gh api --paginate "repos/$REPO/compare/v$highest...$sha" --jq '.commits[].sha')
  titles=
  for commit in $commits; do
    titles+=$("$retry" gh api "repos/$REPO/commits/$commit/pulls" \
      --jq '.[] | select(.merged_at and .base.ref == "main") | "\(.number) \(.title)"')$'\n'
  done

  # 3 for a breaking change, 2 for a new feature, 1 for a patch.
  raise=0
  while read -r number title; do
    [ -n "$number" ] || continue
    # CI checked the title before the merge, but it can be changed after.
    "$(dirname "$0")/title.sh" "$title" > /dev/null ||
      stop "correct the title of pull request $number, \`$title\`, and start again"
    kind=${title%%[(!:]*}
    if [[ ${title%%:*} == *! ]]; then
      level=3
    else
      case $kind in
        feat) level=2 ;;
        fix | perf | refactor | build | revert) level=1 ;;
        *) level=0 ;;
      esac
    fi
    echo "$level: $title (#$number)"
    ((level <= raise)) || raise=$level
  done <<< "$(sort -u <<< "$titles")"

  IFS=. read -r major minor patch <<< "$highest"
  # Before 1.0 a breaking change raises the minor number.
  ((raise != 3 || major > 0)) || raise=2
  case $raise in
    3) next=$((major + 1)).0.0 ;;
    2) next=$major.$((minor + 1)).0 ;;
    1) next=$major.$minor.$((patch + 1)) ;;
    *) next=$highest ;;
  esac

  version=$(printf '%s\n' "$next" "$version" | sort -V | tail -n 1)
  [ "$version" != "$highest" ] ||
    stop "nothing to release: no pull request merged since v$highest changes the program"
fi
tag=v$version

echo "$tag of $sha can be released."
{
  echo "version=$version"
  echo "tag=$tag"
} >> "${GITHUB_OUTPUT:-/dev/stdout}"
