#!/usr/bin/env bash
# Usage: notices.sh <file>
#
# Writes to the file the licence notices of the dependencies, which a release
# attaches: many licences require them wherever a program is handed out. Fails
# when a licence cannot be told or is not one of those in ../about.toml. Needs
# cargo-about.
set -euo pipefail

cat > "$1" << 'END'
Licences of the libraries in rtq

rtq itself is under the GPL-3.0: see LICENSE. Its programs also hold the
libraries below, each under the licence that follows it.
END

# One program at a time: asked for both at once, cargo-about also lists what
# neither holds, such as the Linux libraries of the tray icon of Windows.
part=$(mktemp)
for program in Windows:x86_64-pc-windows-msvc Linux:x86_64-unknown-linux-gnu; do
  cargo about generate --locked --fail --config .github/about.toml \
    --target "${program#*:}" --output-file "$part" .github/about.hbs
  # An empty list would pass, and attach no notices.
  grep -q '^Used by:' "$part" || { echo "::error::no licence notices for ${program%:*}"; exit 1; }
  printf '\n\n######## In the %s program ########\n' "${program%:*}" >> "$1"
  cat "$part" >> "$1"
done
rm "$part"
