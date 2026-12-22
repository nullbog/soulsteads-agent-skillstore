#!/usr/bin/env bash
# Run on Linux x86-64 with CPython 3.12. Homebrew's stable formula invokes
# the published bundle installer at libexec/stable and symlinks its CLI.
set -euo pipefail
umask 077
repo=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
fixture=$(mktemp -d "${TMPDIR:-/tmp}/skillstore-installed-cli.XXXXXXXX")
pid=''
trap 'if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi; rm -rf -- "$fixture"' EXIT
asset=soulsteads-agent-skillstore-0.3.0-linux-amd64
mkdir "$fixture/install-path" "$fixture/home" "$fixture/bin"
export HOME="$fixture/home" XDG_CONFIG_HOME="$fixture/config" XDG_DATA_HOME="$fixture/data"
export SKILLSTORE_TOOL_WITNESS="$fixture/installer-called-unneeded-tool"
curl -q --proto '=https' --proto-redir '=https' --fail --silent --show-error --location \
  --connect-timeout 15 --max-time 90 \
  "https://github.com/soulsteads/soulsteads-agent-skillstore/releases/download/v0.3.0/$asset.tar.gz" \
  --output "$fixture/$asset.tar.gz"
(
  cd "$fixture"
  printf '%s  %s\n' '9bd3834f667918394c455a6e53cfac12c161f7074c51465d5d00090e98b3a9a7' "$asset.tar.gz" | sha256sum -c -
  tar -xzf "$asset.tar.gz"
)
keg="$fixture/brew prefix/Cellar/soulsteads-agent-skillstore/0.3.0/libexec/stable"
mkdir -p -- "${keg%/*}"
PYTHON="$(command -v python3.12)" bash "$fixture/$asset/install.sh" "$keg"
actual="$keg/bin/soulsteads-skillstore"
launcher="$fixture/bin/soulsteads-skillstore"
ln -s "$actual" "$launcher"

# Explicit setup should only need these host tools, never uv or another
# download. For prepare-only, even a systemctl read is a regression.
bash_path=$(command -v bash)
for tool in uname readlink mkdir; do
  ln -s "$(command -v "$tool")" "$fixture/install-path/$tool"
done
for tool in curl systemctl; do
  cat > "$fixture/install-path/$tool" <<'DENY'
#!/bin/sh
printf '%s\n' "$0" >> "$SKILLSTORE_TOOL_WITNESS"
exit 97
DENY
  chmod 700 "$fixture/install-path/$tool"
done
invoke() {
  PATH="$fixture/install-path" "$bash_path" "$repo/install.sh" --prepare-service --installed-cli "$1"
}

if invoke /bin/false > "$fixture/bad-launcher.log" 2>&1; then
  printf '%s\n' 'Unrelated launcher unexpectedly accepted.' >&2
  exit 1
fi
grep -qF 'canonical soulsteads-skillstore launcher' "$fixture/bad-launcher.log"
metadata=$(find "$keg" -path '*/soulsteads_agent_skillstore-0.3.0.dist-info/METADATA')
cp "$metadata" "$fixture/original.metadata"
sed -i 's/^Version: 0.3.0$/Version: 0.2.0/' "$metadata"
if invoke "$launcher" > "$fixture/bad-version.log" 2>&1; then
  printf '%s\n' 'Wrong package version unexpectedly accepted.' >&2
  exit 1
fi
grep -qF 'stable Soulsteads Skillstore v0.3.0 environment' "$fixture/bad-version.log"
cp "$fixture/original.metadata" "$metadata"
test ! -e "$XDG_CONFIG_HOME"
test ! -e "$XDG_DATA_HOME"
test ! -e "$SKILLSTORE_TOOL_WITNESS"

invoke "$launcher" > "$fixture/install.log"
grep -qF "Reusing installed Skillstore CLI: $actual" "$fixture/install.log"
state="$XDG_DATA_HOME/soulsteads-agent-skillstore"
unit="$XDG_CONFIG_HOME/systemd/user/soulsteads-agent-skillstore.service"
test ! -e "$SKILLSTORE_TOOL_WITNESS"
test ! -e "$state/venv"
test ! -e "$HOME/.local/bin"
for role in local-agent local-reviewer; do
  test "$(stat -c '%a' "$state/$role.token")" = 600
done

# Run the actual generated command as a disposable loopback process, without
# loading a unit into the runner's session.
"$keg/bin/python" - "$unit" "$actual" "$state/registry" <<'PY' > "$fixture/server.log" 2>&1 &
import os
from pathlib import Path
import shlex
import sys

unit, launcher, registry = sys.argv[1:]
line = next(row for row in Path(unit).read_text().splitlines() if row.startswith("ExecStart="))
args = shlex.split(line.removeprefix("ExecStart="))
assert args == [launcher, "--store", registry, "serve", "--host", "127.0.0.1", "--port", "8765", "--private-read"]
os.execv(args[0], args)
PY
pid=$!
url=http://127.0.0.1:8765
curl -q -fsS --noproxy '*' --retry 5 --retry-connrefused --retry-delay 1 --max-time 10 "$url/" > "$fixture/catalog.html"
grep -qF 'Skillstore access token' "$fixture/catalog.html"
for role in local-agent local-reviewer; do
  SKILLSTORE_TOKEN="$(cat "$state/$role.token")" "$launcher" --store "$url" search > "$fixture/$role.json"
  "$keg/bin/python" -c 'import json,sys; assert json.load(sys.stdin) == []' < "$fixture/$role.json"
done
printf '%s\n' 'Verified: packaged launcher reuse without uv, download, or systemd; exact unit and private registry.'
