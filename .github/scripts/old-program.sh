#!/usr/bin/env bash
# Usage: old-program.sh <folder>
#
# Puts in the folder, as `rtq` (`rtq.exe` on Windows), the program that the
# update of a pull request is tested from: that of the latest release, checked
# against its checksum. While there is no release it is built from BASE, what is
# on main. Says the tag of the release, if any, in the output `release`.
#
# Needs REPO, GH_TOKEN and BASE.
set -euo pipefail

folder=$1
mkdir -p "$folder"
suffix=
asset=rtq-x86_64-linux
if [[ $(uname -s) != Linux ]]; then
  suffix=.exe
  asset=rtq-x86_64-windows.exe
fi

status=$(curl --silent --show-error --retry 3 --max-time 60 \
  --header "Authorization: Bearer $GH_TOKEN" --header "Accept: application/vnd.github+json" \
  --output "$folder/release.json" --write-out '%{http_code}' \
  "https://api.github.com/repos/$REPO/releases/latest")

case $status in
  200)
    tag=$(jq -r .tag_name "$folder/release.json" | tr -d '\r')
    echo "The latest release is $tag."
    echo "release=$tag" >> "$GITHUB_OUTPUT"
    for name in "$asset" "$asset.sha256"; do
      url=$(jq -r --arg name "$name" '.assets[] | select(.name == $name) | .browser_download_url' \
        "$folder/release.json" | tr -d '\r')
      [ -n "$url" ] || { echo "::error::release $tag has no $name"; exit 1; }
      curl --fail --silent --show-error --location --retry 3 --max-time 600 \
        --output "$folder/$name" "$url"
    done
    (cd "$folder" && sha256sum --check "$asset.sha256")
    mv "$folder/$asset" "$folder/rtq$suffix"
    chmod +x "$folder/rtq$suffix"
    ;;
  404)
    echo "There is no release yet, so the old program is built from what is on main."
    git worktree add --detach "$folder/source" "$BASE"
    # A target folder of its own: Cargo would take the files of this older
    # checkout for those of the pull request.
    (cd "$folder/source" &&
      CARGO_TARGET_DIR="$folder/target" cargo build --locked --profile ci-release)
    cp "$folder/target/ci-release/rtq$suffix" "$folder/rtq$suffix"
    ;;
  *)
    echo "::error::GitHub answered $status when asked for the latest release"
    exit 1
    ;;
esac
