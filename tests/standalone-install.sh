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
cli="$XDG_DATA_HOME/soulsteads-agent-skillstore-cli/stable-v0.3.0/bin/soulsteads-skillstore"
[[ -x $cli ]] || { printf '%s\n' 'No durable CLI after the default Bash install' >&2; exit 1; }
"$cli" --help | grep -F 'usage: soulsteads-skillstore' > /dev/null
[[ ! -e $XDG_CONFIG_HOME && ! -e $HOME/systemctl-called ]]
[[ ! -e ${cli%/bin/*}/registry && ! -e ${cli%/bin/*}/demo-skill ]]
! grep -Eq 'Ready registry:|Private demo directory:|Optional browser demo' "$work/install.log"
if bash -s < "$installer" > "$work/reinstall.log" 2>&1; then
  printf '%s\n' 'Default installer unexpectedly replaced the existing prefix' >&2
  exit 1
fi
"$cli" --help >/dev/null
bash -s -- --demo < "$installer" > "$work/demo.log"
grep -F 'Optional browser demo' "$work/demo.log" > /dev/null
PATH="${cli%/*}:$PATH" bash -s -- --installed < "$installer" > "$work/installed-demo.log"
grep -F 'Ready registry:' "$work/installed-demo.log" > /dev/null
if [[ $(uname -s) == Linux && $EUID != 0 ]]; then
  # Preparing a service after a normal install must work in the same HOME.
  if ! bash -s -- --prepare-service < "$installer" > "$work/prepare.log" 2>&1; then
    cat "$work/prepare.log" >&2
    printf '%s\n' 'Service preparation failed after the default install in the same home.' >&2
    exit 1
  fi
  service="$XDG_DATA_HOME/soulsteads-agent-skillstore"
  unit="$XDG_CONFIG_HOME/systemd/user/soulsteads-agent-skillstore.service"
  grep -qF -- '"--host" "127.0.0.1" "--port" "8765" "--private-read"' "$unit"
  [[ -d $service/registry && $(stat -c '%a' "$service/local-agent.token") == 600 ]]
  [[ ! -e $HOME/systemctl-called ]]
  "$cli" --help >/dev/null
  printf '%s\n' 'Verified: prepare-only works after the default install in the same home.'
fi
printf '%s\n' 'Verified: durable stable CLI, no default demo/service, no replacement, explicit demo works.'
