#!/usr/bin/env bash
# Signs a local build of the app on macOS: scripts/sign-app.sh target/debug/rivet
#
# The macOS keychain remembers which app you allow. It knows an app without an Apple certificate only
# by its exact contents, so it asks again after each rebuild. A signature from an Apple Development
# certificate keeps the same identity between builds. A self-signed certificate doesn't help.
#
# Cargo puts the unsigned program back on each build, so run this after every `cargo build`. It does
# nothing on other systems, or when you have no certificate.
set -euo pipefail

app=${1:?Say which program to sign: scripts/sign-app.sh target/debug/rivet}

if [ "$(uname -s)" != Darwin ]; then
  exit 0
fi

# Each line reads `1) <hash> "Apple Development: <name> (<ID>)"`. Sorting by name picks the same
# certificate each time when there are several.
identity=$(security find-identity -v -p codesigning 2>/dev/null |
  sed -n 's/^ *[0-9]*) \([0-9A-F]*\) "\(Apple Development: .*\)".*$/\2 \1/p' |
  sort | sed -n '1s/.* //p') || identity=
if [ -z "$identity" ]; then
  exit 0
fi

# The identifier is part of what the keychain remembers, so it must not change. An unsigned app still
# runs, so a failure here is only a warning.
if ! output=$(codesign --force --timestamp=none --identifier dev.rivet.Rivet --sign "$identity" "$app" 2>&1); then
  echo "$output" >&2
  echo "Couldn't sign the app, so macOS can ask for your keychain password again." >&2
fi
