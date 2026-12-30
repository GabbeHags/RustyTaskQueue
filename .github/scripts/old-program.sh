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

# `--retry` alone leaves out network faults such as a TLS handshake that could
# not check for revoked certificates (CRYPT_E_REVOCATION_OFFLINE on Windows).
retry=(--retry 3 --retry-all-errors)

status=$(curl --silent --show-error "${retry[@]}" --max-time 60 \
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
      curl --fail --silent --show-error --location "${retry[@]}" --max-time 600 \
        --output "$folder/$name" "$url"
    done
    (cd "$folder" && sha256sum --check "$asset.sha256")
    mv "$folder/$asset" "$folder/rtq$suffix"
    chmod +x "$folder/rtq$suffix"
    ;;
  *)
    echo "::error::GitHub answered $status when asked for the latest release"
    exit 1
    ;;
esac
