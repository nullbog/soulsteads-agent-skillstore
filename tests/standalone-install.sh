#!/usr/bin/env bash
# Verify the public installer against real release assets, in a disposable home.
set -euo pipefail
installer=${1:-install.sh}
work=$(mktemp -d "${TMPDIR:-/tmp}/skillstore-install-test.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
export HOME="$work/home" XDG_DATA_HOME="$work/data with spaces" XDG_CONFIG_HOME="$work/config"
export XDG_CACHE_HOME="$work/unavailable-cache" TMPDIR="$work/tmp"
mkdir -p "$HOME" "$TMPDIR" "$work/fake-bin"
touch "$XDG_CACHE_HOME"
printf '#!/bin/sh\ntouch "$HOME/systemctl-called"\nexit 99\n' > "$work/fake-bin/systemctl"
chmod +x "$work/fake-bin/systemctl"
export PATH="$work/fake-bin:$PATH"
unset UV_CACHE_DIR SKILLSTORE_STORE
bash -s < "$installer" > "$work/install.log"
service="$XDG_DATA_HOME/soulsteads-agent-skillstore"
cli="$HOME/.local/bin/soulsteads-skillstore"
[[ -x $cli ]] || { printf '%s\n' 'No durable CLI after the default Bash install' >&2; exit 1; }
"$cli" --help | grep -F 'usage: soulsteads-skillstore' > /dev/null
"$HOME/.local/bin/skillstore" --help >/dev/null
[[ ! -e $XDG_CONFIG_HOME && ! -e $HOME/systemctl-called ]]
[[ ! -e $service/registry && ! -e $service/demo-skill && ! -e $HOME/Library/LaunchAgents ]]
if grep -Eq 'Ready registry:|Private demo directory:|Optional browser demo' "$work/install.log"; then
  printf '%s\n' 'Default installer unexpectedly ran the demo.' >&2
  exit 1
fi
if bash -s < "$installer" > "$work/reinstall.log" 2>&1; then
  printf '%s\n' 'Default installer unexpectedly replaced the existing prefix' >&2
  exit 1
fi
"$cli" --help >/dev/null
bash -s -- --demo < "$installer" > "$work/demo.log"
grep -F 'Optional browser demo' "$work/demo.log" > /dev/null
grep -F 'Ready registry:' "$work/demo.log" > /dev/null
mkdir "$work/no-install"
export UNEXPECTED_INSTALL_TOOL="$work/unexpected-install-tool"
for tool in curl uv; do
  printf '#!/bin/sh\nprintf "%%s\\n" "$0" >> "$UNEXPECTED_INSTALL_TOOL"\nexit 99\n' > "$work/no-install/$tool"
  chmod +x "$work/no-install/$tool"
done
PATH="$work/no-install:${cli%/*}:$PATH" bash -s -- --installed < "$installer" > "$work/installed-demo.log"
grep -F 'Ready registry:' "$work/installed-demo.log" > /dev/null
[[ ! -e $UNEXPECTED_INSTALL_TOOL && ! -e $XDG_CONFIG_HOME && ! -e $service/registry && ! -e $HOME/systemctl-called ]]
if [[ $(uname -s) == Linux && $EUID != 0 ]]; then
  # Preparing a service after a normal install must work in the same HOME.
  if ! PATH="$work/no-install:$PATH" bash -s -- --prepare-service < "$installer" > "$work/prepare.log" 2>&1; then
    cat "$work/prepare.log" >&2
    printf '%s\n' 'Service preparation failed after the default install in the same home.' >&2
    exit 1
  fi
  unit="$XDG_CONFIG_HOME/systemd/user/soulsteads-agent-skillstore.service"
  grep -qF -- '"--host" "127.0.0.1" "--port" "8765" "--private-read"' "$unit"
  [[ -d $service/registry && $(stat -c '%a' "$service/local-agent.token") == 600 ]]
  [[ ! -e $HOME/systemctl-called && ! -e $UNEXPECTED_INSTALL_TOOL ]]
  "$cli" --help >/dev/null
  printf '%s\n' 'Verified: prepare-only works after the default install in the same home.'

  # Install the same verified wheel in the versioned layout used by the previous
  # default installer. Use a separate home with no new-layout CLI or aliases.
  wheel="$service/soulsteads_agent_skillstore-0.3.0-py3-none-any.whl"
  export HOME="$work/previous-home" XDG_DATA_HOME="$work/previous data" XDG_CONFIG_HOME="$work/previous-config"
  mkdir -p "$HOME"
  release="$XDG_DATA_HOME/soulsteads-agent-skillstore-cli/stable-v0.3.0"
  UV_CACHE_DIR="$work/fixture-uv-cache" uv --no-config --no-python-downloads venv --python "$(command -v python3)" "$release/venv"
  UV_CACHE_DIR="$work/fixture-uv-cache" uv --no-config pip install --python "$release/venv/bin/python" "$wheel"
  ln -s venv/bin "$release/bin"
  "$release/bin/soulsteads-skillstore" --help >/dev/null
  PATH="$work/no-install:$PATH" bash -s -- --prepare-service < "$installer"
  service="$XDG_DATA_HOME/soulsteads-agent-skillstore"
  unit="$XDG_CONFIG_HOME/systemd/user/soulsteads-agent-skillstore.service"
  grep -qFx 'ExecStart="'"$release/venv/bin/soulsteads-skillstore"'" "--store" "'"$service/registry"'" "serve" "--host" "127.0.0.1" "--port" "8765" "--private-read"' "$unit"
  [[ -d $service/registry && ! -e $service/venv && ! -e $HOME/.local/bin ]]
  [[ ! -e $HOME/systemctl-called && ! -e $UNEXPECTED_INSTALL_TOOL ]]
  printf '%s\n' 'Verified: prepare-only reuses the versioned CLI without downloading or installing packages.'
fi
printf '%s\n' 'Verified: durable stable CLI, no default demo/service, no replacement, explicit demo works.'
