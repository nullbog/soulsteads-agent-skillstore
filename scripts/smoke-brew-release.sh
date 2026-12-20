#!/usr/bin/env bash
set -euo pipefail

assets=$(cd -- "${1:?verified release assets directory}" && pwd -P)
channel=${2:?stable or rust}
case "$channel" in
  stable) formula=soulsteads-agent-skillstore ;;
  rust) formula=soulsteads-agent-skillstore-rust ;;
  *) exit 2 ;;
esac

# POSIX shasum is available on macOS as well as Linux.
(cd "$assets" && shasum -a 256 -c SHA256SUMS)
tap="$(brew --repository)/Library/Taps/soulsteads-fixture/homebrew-skillstore"
mkdir -p "$(dirname -- "$tap")"
mkdir "$tap"
mkdir "$tap/Formula"
# A local tap does not need commits, remotes or a configured Git identity.
git init --quiet "$tap"
test -z "$(git -C "$tap" remote)"
sed -E "s|https://github.com/soulsteads/soulsteads-agent-skillstore/releases/download/[^/]+/|file://$assets/|" \
  "$assets/$formula.rb" > "$tap/Formula/$formula.rb"
brew install --formula "soulsteads-fixture/skillstore/$formula"
brew test "soulsteads-fixture/skillstore/$formula"
