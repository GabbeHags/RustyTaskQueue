#!/usr/bin/env bash
# Usage: rust-version.sh
#
# Says in the outputs of its step which toolchain to install (`toolchain`),
# whether it is one to cache (`cached`), and where rustup keeps it (`home`).
# That is `stable` when the machine holds the newest release, and otherwise the
# version of that release: its folder does not clash with the older `stable` of
# the machine.
set -euo pipefail

newest=$(curl --proto '=https' --tlsv1.2 --retry 5 --silent --show-error --fail \
  https://static.rust-lang.org/dist/channel-rust-stable.toml |
  sed -n '/^\[pkg\.rust\]$/,/^version/s/^version = "\([0-9.]*\) .*/\1/p')
[ -n "$newest" ] || { echo "::error::Could not tell the newest Rust."; exit 1; }
# With forward slashes, which bash and the cache take on Windows too.
home=$(rustup show home | tr '\\' '/')
# Read from the file rustup keeps beside the toolchain: the first run of its
# rustc takes several seconds on Windows.
held=$(sed -n '/^\[pkg\.rust\]$/,/^version/s/^version = "\([0-9.]*\) .*/\1/p' \
  "$home"/toolchains/stable-*/lib/rustlib/multirust-channel-manifest.toml 2>/dev/null) || held=

if [ "$held" = "$newest" ]; then
  echo "The machine holds Rust $newest."
  toolchain=stable
  cached=false
else
  echo "The machine holds Rust ${held:-none}, the newest is $newest."
  toolchain=$newest
  cached=true
fi
{
  echo "toolchain=$toolchain"
  echo "cached=$cached"
  echo "home=$home"
} >> "$GITHUB_OUTPUT"
