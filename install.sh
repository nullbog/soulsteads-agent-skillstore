#!/usr/bin/env bash
set -euo pipefail
umask 077

die() { printf '%s\n' "$*" >&2; exit 1; }
need() { command -v "$1" >/dev/null || die "Required command not found: $1"; }

# Keep setup inside a complete function definition so a truncated stream
# does not start installing before Bash has parsed the full script.
main() {
mode=cli
case "${1-}" in
  "") [[ $# == 0 ]] || die 'See --help.' ;;
  --service|--prepare-service) [[ $# == 1 ]] || die 'See --help.'; mode=${1#--} ;;
  -h|--help)
    [[ $# == 1 ]] || die 'See --help.'
    cat <<'HELP'
Usage: bash install.sh [--service|--prepare-service]

Install the stable Skillstore CLI on Linux or macOS, without cloning or
building. No registry is created and no service is started by default.
Requires Python 3.11+, curl, uv, and network access.

On Linux with systemd user services:
  --service          Set up a private registry and start the catalog/API.
  --prepare-service  Set up the same registry and unit without starting it.

Neither mode replaces an existing registry, unit, or CLI installation.
See https://github.com/soulsteads/soulsteads-agent-skillstore/blob/main/docs/quickstart.md
HELP
    exit 0 ;;
  *) die 'See --help.' ;;
esac

SECONDS=0
platform=$(uname -s)
case "$platform" in
  Linux) ;;
  Darwin) [[ $mode == cli ]] || die 'Service setup here is Linux-only. See the macOS setup in docs/quickstart.md.' ;;
  *) die 'This installer supports Linux and macOS.' ;;
esac
[[ $EUID != 0 ]] || die 'Install Skillstore as your normal user, without sudo.'
need curl
need python3
need uv
python=$(command -v python3)
"$python" -c 'import sys; sys.exit(sys.version_info < (3, 11))' ||
  die 'Python 3.11 or newer is required.'

config_home=${XDG_CONFIG_HOME:-"$HOME/.config"}
base=${XDG_DATA_HOME:-"$HOME/.local/share"}
bin="$HOME/.local/bin"
[[ $base == /* && $config_home == /* && $bin == /* ]] || die 'HOME, XDG_DATA_HOME, and XDG_CONFIG_HOME must be absolute paths.'
unit="$config_home/systemd/user/soulsteads-agent-skillstore.service"
work="$base/soulsteads-agent-skillstore"
cli="$work/venv/bin/soulsteads-skillstore"
registry="$work/registry"
token_file="$work/local-agent.token"
reviewer_token="$work/local-reviewer.token"

if [[ $mode != cli ]]; then
  for path in "$unit" "$registry" "$token_file" "$reviewer_token"; do
    [[ ! -e $path && ! -L $path ]] || die "Refusing to replace existing Skillstore setup: $path."
  done
  if [[ $mode == service ]]; then
    need systemctl
    systemctl --user show-environment >/dev/null 2>&1 ||
      die 'No usable systemd user manager. Run from a Linux login session, or use --prepare-service to install without starting.'
    if systemctl --user cat soulsteads-agent-skillstore.service >/dev/null 2>&1; then
      die 'A user unit is already loaded; refusing to make another.'
    fi
    "$python" -c 'import socket; sock = socket.socket(); sock.bind(("127.0.0.1", 8765))' 2>/dev/null ||
      die 'Port 8765 is in use or cannot be bound. Nothing installed.'
  fi
fi

if [[ -e $work || -L $work ]]; then
  [[ $mode != cli && ! -L $work && -O $work && -x $cli ]] ||
    die "Refusing to reuse $work; existing files were not changed."
  "$work/venv/bin/python" -I -c 'from importlib.metadata import version; import sys; sys.exit(version("soulsteads-agent-skillstore") != "0.3.0")' ||
    die 'The existing CLI is not the stable v0.3.0 release expected by this installer.'
else
  for path in "$bin/soulsteads-skillstore" "$bin/skillstore"; do
    [[ ! -e $path && ! -L $path ]] || die "Refusing to replace $path."
  done
  mkdir -p -- "$base"
  mkdir -- "$work" || die "Refusing to reuse $work; existing files were not changed."
  work=$(cd "$work" && pwd -P)
  cli="$work/venv/bin/soulsteads-skillstore"
  printf 'Private Skillstore directory: %s\n' "$work"
  asset='soulsteads_agent_skillstore-0.3.0-py3-none-any.whl'
  expected='70efbbc1ad1e16b1449aa57c8b2a346a86666d14230c26d616aeb3e4e1d83e82'
  curl -q --proto '=https' --proto-redir '=https' --fail --silent --show-error --location \
      --connect-timeout 15 --max-time 90 \
      "https://github.com/soulsteads/soulsteads-agent-skillstore/releases/download/v0.3.0/$asset" \
      --output "$work/$asset"
  "$python" - "$work/$asset" "$expected" <<'PY'
import hashlib
import sys

with open(sys.argv[1], "rb") as artifact:
    actual = hashlib.file_digest(artifact, "sha256").hexdigest()
if actual != sys.argv[2]:
    sys.exit("Release wheel checksum mismatch; refusing to install.")
PY
  UV_CACHE_DIR="$work/uv-cache" uv --no-config --no-python-downloads venv --python "$python" "$work/venv"
  UV_CACHE_DIR="$work/uv-cache" uv --no-config pip install --python "$work/venv/bin/python" "$work/$asset"
  mkdir -p -- "$bin"
  ln -s "$cli" "$bin/soulsteads-skillstore"
  ln -s "$work/venv/bin/skillstore" "$bin/skillstore"
fi

printf 'Skillstore CLI: %s\n' "$bin/soulsteads-skillstore"
case ":$PATH:" in
  *":$bin:"*) ;;
  *) printf 'To use the CLI by name in this shell: export PATH=%q:$PATH\n' "$bin" ;;
esac
if [[ $mode == cli ]]; then
  printf 'No registry or service was started. To set up your own registry: https://github.com/soulsteads/soulsteads-agent-skillstore/blob/main/docs/quickstart.md#start-your-own-registry\n'
  printf 'Installed in %s seconds (elapsed).\n' "$SECONDS"
  return 0
fi

url='http://127.0.0.1:8765'
"$cli" init "$registry" --reviewer local-reviewer >/dev/null
"$cli" --store "$registry" --kind agent token local-agent --token-file "$token_file" >/dev/null
"$cli" --store "$registry" --kind human token local-reviewer --token-file "$reviewer_token" >/dev/null
"$cli" --store "$registry" service install --user >/dev/null
printf 'Registry: %s\n' "$registry"
printf 'Browser catalog and API: %s/\n' "$url"
printf 'Agent token file (submit skills): %s\n' "$token_file"
printf 'Reviewer token file (approve skills): %s\n' "$reviewer_token"
if [[ $mode == service ]]; then
  systemctl --user daemon-reload
  systemctl --user enable --now soulsteads-agent-skillstore.service
  ready=false
  for ((i=0; i<20; i++)); do
    if systemctl --user is-active --quiet soulsteads-agent-skillstore.service &&
       SKILLSTORE_TOKEN="$(cat "$reviewer_token")" "$cli" --store "$url" search >/dev/null 2>&1; then
      ready=true
      break
    fi
    sleep 0.25
  done
  [[ $ready == true ]] || die 'The service did not answer the authenticated readiness check; inspect systemctl --user status soulsteads-agent-skillstore.service.'
  printf 'Open the catalog and enter the private token from the reviewer token file. The registry is ready for your skills.\n'
else
  printf 'Installed without starting. To start: systemctl --user daemon-reload && systemctl --user enable --now soulsteads-agent-skillstore.service\n'
fi
printf 'Installed in %s seconds (elapsed).\n' "$SECONDS"
}

main "$@"
