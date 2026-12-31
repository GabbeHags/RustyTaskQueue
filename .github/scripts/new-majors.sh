#!/usr/bin/env bash
# Usage: new-majors.sh
#
# Opens an issue for each crate the workspace depends on that has a major version
# newer than the one asked for. Before 1.0 the first number that is not 0 counts,
# as cargo takes a change of it to break things too. A crate has at most one open
# issue, which a still newer major takes over. A new issue links the closed ones
# of its crate, and a major that has had an issue gets no other.
#
# Needs cargo, curl, jq, gh with GH_TOKEN, and OWNER, who the issues are for.
set -euo pipefail

retry=$(dirname "$0")/retry.sh

# The part of a version that a breaking change raises.
major() {
  local a b c
  IFS=. read -r a b c <<< "$1"
  if [ "$a" != 0 ]; then
    echo "$a"
  elif [ "${b:-0}" != 0 ]; then
    echo "0.$b"
  else
    echo "0.0.${c:-0}"
  fi
}

# Each crate from a registry with the version of each requirement on it, such as
# `serde 1.0.230`. The crates of the workspace have no source.
wanted=$(cargo metadata --no-deps --format-version 1 | jq -r '
  .packages[].dependencies[]
  | select((.source // "" | startswith("registry+")) and .req != "*")
  | "\(.name) \(.req | capture("(?<version>[0-9]+(\\.[0-9]+)*)").version)"')

# The newest of those for each crate, as two parts of the workspace can differ.
wanted=$(sort -k1,1 -k2,2Vr <<< "$wanted" | awk '!seen[$1]++')

# Every issue as `number state title`, the newest first.
issues=$("$retry" gh issue list --state all --limit 100000 --json number,state,title \
  --jq '.[] | "\(.number) \(.state) \(.title)"')

while read -r name version; do
  # Where the index of crates.io keeps a crate.
  lower=${name,,}
  case ${#lower} in
    1 | 2) path=${#lower}/$lower ;;
    3) path=3/${lower:0:1}/$lower ;;
    *) path=${lower:0:2}/${lower:2:2}/$lower ;;
  esac
  index=$("$retry" curl --fail --silent --show-error "https://index.crates.io/$path")
  # Neither withdrawn versions nor prereleases count.
  newest=$(jq -r 'select(.yanked | not) | .vers | sub("\\+.*"; "") | select(contains("-") | not)' \
    <<< "$index" | sort -V | tail -n 1)

  old=$(major "$version")
  new=$(major "$newest")
  if [ "$old" = "$new" ] || [ "$(printf '%s\n' "$old" "$new" | sort -V | tail -n 1)" != "$new" ]; then
    continue
  fi
  title="Update $name to $new"
  # Those of this crate, of any major.
  mine=$(grep -E "^[0-9]+ [A-Z]+ Update $name to [0-9.]+$" <<< "$issues" || true)
  if cut -d ' ' -f 3- <<< "$mine" | grep -qxF "$title"; then
    echo "$name $newest: there is an issue already."
    continue
  fi
  open=$(awk '$2 == "OPEN" { print $1; exit }' <<< "$mine")
  earlier=$(awk '$2 == "CLOSED" { printf " #%s", $1 }' <<< "$mine")
  body="[$name $newest](https://crates.io/crates/$name/$newest) is out, a new major version. rtq asks for $version."
  if [ -n "$earlier" ]; then
    body+=$'\n\n'"Earlier issues for $name:$earlier"
  fi
  body+=$'\n\n'"Closing this issue keeps it from being opened again for $name $new."
  if [ -n "$open" ]; then
    "$retry" gh issue edit "$open" --title "$title" --body "$body"
    # An edit tells nobody. Not retried, like the request below, as one that only
    # seemed to fail would be made twice.
    gh issue comment "$open" --body "$name $newest is out, so this issue is now for $new."
  else
    gh issue create --title "$title" --assignee "$OWNER" --body "$body"
  fi
done <<< "$wanted"
