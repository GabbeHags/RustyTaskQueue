#!/usr/bin/env bash
# Usage: old-program.sh <folder>
#
# Puts in the folder, as `rtq` (`rtq.exe` on Windows), the program that the
# update of a pull request is tested from: that of the latest release, checked
# against its checksum. Fails when there is none. Says the tag of the release in
# the output `release`.
#
# Needs REPO and GH_TOKEN.
set -euo pipefail

folder=$1
mkdir -p "$folder"
suffix=
asset=rtq-x86_64-linux
if [[ $(uname -s) != Linux ]]; then
  suffix=.exe
  asset=rtq-x86_64-windows.exe
fi

retry=$(dirname "$0")/retry.sh

# `gh` has no time limit of its own, so each try gets one from `timeout`.
tag=$("$retry" timeout 120 gh release view --repo "$REPO" --json tagName --jq .tagName)
echo "The latest release is $tag."
echo "release=$tag" >> "$GITHUB_OUTPUT"
# `--clobber`, so that a new try can write over what a failed one left.
"$retry" timeout 120 gh release download "$tag" --repo "$REPO" --dir "$folder" --clobber \
  --pattern "$asset" --pattern "$asset.sha256"
# The download also succeeds when only one of the two is in the release.
for name in "$asset" "$asset.sha256"; do
  [ -f "$folder/$name" ] || { echo "::error::release $tag has no $name"; exit 1; }
done
(cd "$folder" && sha256sum --check "$asset.sha256")
mv "$folder/$asset" "$folder/rtq$suffix"
chmod +x "$folder/rtq$suffix"
