#!/usr/bin/env bash
set -euo pipefail
umask 077

die() { printf '%s\n' "$*" >&2; exit 1; }
need() { command -v "$1" >/dev/null || die "Required command not found: $1"; }

# Keep setup inside a complete function definition so a truncated stream
# does not start installing before Bash has parsed the full script.
main() {
mode=install
case "${1-}" in
  "") [[ $# == 0 ]] || die 'See --help.' ;;
  --demo) [[ $# == 1 ]] || die 'See --help.'; mode=demo ;;
  --installed) [[ $# == 1 ]] || die 'See --help.'; mode=installed ;;
  --service|--prepare-service) [[ $# == 1 ]] || die 'See --help.'; mode=${1#--} ;;
  -h|--help)
    [[ $# == 1 ]] || die 'See --help.'
    cat <<'HELP'
Usage: bash install.sh [--demo|--installed|--service|--prepare-service]

Default: install the stable Skillstore CLI in a permanent per-user location.
Does not create a registry or start a service. Needs Python 3.11+, curl, uv,
and network access to download the verified release wheel and PyYAML.
--demo creates a disposable registry and sample skill. --installed runs the
same CLI demo using a soulsteads-skillstore command already on PATH.

Leaves the private demo directory for inspection; does not install a skill
into any active skill root or change global packages.

--service installs and starts the private loopback API as a Linux systemd
user service. It needs a working user manager and free port 8765.
--prepare-service writes the same private registry, token file, and unit
without starting systemd. The running service offers a private browser catalog and API.
HELP
    exit 0 ;;
  *) die 'See --help.' ;;
esac

SECONDS=0
: # No Git or harness required for the local registry demo.
if [[ $mode == installed ]]; then
  need soulsteads-skillstore
  cli=$(command -v soulsteads-skillstore)
else
  need curl
  need python3
  need uv
  python=$(command -v python3)
  "$python" -c 'import sys; sys.exit(sys.version_info < (3, 11))' ||
    die 'Python 3.11 or newer is required.'
fi

version=0.3.0
if [[ $mode == install ]]; then
  base=${XDG_DATA_HOME:-"$HOME/.local/share"}
  [[ $base == /* ]] || die 'XDG_DATA_HOME must be absolute.'
  # The service installer reserves its own directory exclusively.
  work="$base/soulsteads-agent-skillstore-cli/stable-v$version"
  mkdir -p -- "${work%/*}"
  mkdir -- "$work" || die "Refusing to reuse $work; existing files were not changed. If this was an incomplete install, move it aside before retrying."
  work=$(cd "$work" && pwd -P)
elif [[ $mode == service || $mode == prepare-service ]]; then
  [[ $(uname -s) == Linux && $EUID != 0 ]] || die 'User services require Linux and must not be installed as root.'
  config_home=${XDG_CONFIG_HOME:-"$HOME/.config"}
  base=${XDG_DATA_HOME:-"$HOME/.local/share"}
  [[ $base == /* && $config_home == /* ]] || die 'XDG_DATA_HOME and XDG_CONFIG_HOME must be absolute paths.'
  unit="$config_home/systemd/user/soulsteads-agent-skillstore.service"
  [[ ! -e $unit && ! -L $unit ]] || die "Service unit already exists: $unit."
  if [[ $mode == service ]]; then
    need systemctl
    systemctl --user show-environment >/dev/null 2>&1 ||
      die 'No usable systemd user manager. Run the demo without --service, or use --prepare-service.'
    if systemctl --user cat soulsteads-agent-skillstore.service >/dev/null 2>&1; then
      die 'A user unit is already loaded; refusing to make another.'
    fi
  fi
  mkdir -p -- "$base"
  work="$base/soulsteads-agent-skillstore"
  mkdir -- "$work" || die "Refusing to reuse $work; existing files were not changed."
  work=$(cd "$work" && pwd -P)
  printf 'Private service directory: %s\n' "$work"
else
  work=$(mktemp -d "${TMPDIR:-/tmp}/soulsteads-agent-skillstore.XXXXXXXX")
  work=$(cd "$work" && pwd -P)
  printf 'Private demo directory: %s\n' "$work"
fi
if [[ $mode != installed ]]; then
  asset="soulsteads_agent_skillstore-$version-py3-none-any.whl"
  expected='70efbbc1ad1e16b1449aa57c8b2a346a86666d14230c26d616aeb3e4e1d83e82'
  curl -q --proto '=https' --proto-redir '=https' --fail --silent --show-error --location \
    --connect-timeout 15 --max-time 90 \
    "https://github.com/soulsteads/soulsteads-agent-skillstore/releases/download/v$version/$asset" \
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
  cli="$work/venv/bin/soulsteads-skillstore"
fi

if [[ $mode == install ]]; then
  "$cli" --help >/dev/null
  "$python" - "$work/bin" <<'PY'
import os
import sys

os.symlink('venv/bin', sys.argv[1])
PY
  printf 'Installed Skillstore v%s: %s\n' "$version" "$work/bin/soulsteads-skillstore"
  printf 'Check the install: %q --help\n' "$work/bin/soulsteads-skillstore"
  printf 'Use short command names in Bash: export PATH=%q:"$PATH"\n' "$work/bin"
  printf '%s\n' 'No registry was created and no service was started.'
  return 0
fi

if [[ $mode == service || $mode == prepare-service ]]; then
  registry="$work/registry"
  token_file="$work/local-agent.token"
  url='http://127.0.0.1:8765'
  "$cli" init "$registry" --reviewer local-reviewer
  "$cli" --store "$registry" --kind agent token local-agent --token-file "$token_file"
  "$cli" --store "$registry" service install --user >/dev/null
  printf 'Skillstore CLI: %s\n' "$cli"
  printf 'Browser catalog and API: %s (health: %s/v1/health)\n' "$url" "$url"
  printf 'Private access token file: %s\n' "$token_file"
  # Print a command the operator can run without reading the token here.
  # shellcheck disable=SC2016
  printf 'Try: SKILLSTORE_TOKEN="$(cat %q)" %q --store %q search\n' "$token_file" "$cli" "$url"
  if [[ $mode == service ]]; then
    systemctl --user daemon-reload
    systemctl --user enable --now soulsteads-agent-skillstore.service
    ready=false
    for ((i=0; i<20; i++)); do
      if systemctl --user is-active --quiet soulsteads-agent-skillstore.service &&
         SKILLSTORE_TOKEN="$(cat "$token_file")" "$cli" --store "$url" search >/dev/null 2>&1; then
        ready=true
        break
      fi
      sleep 0.25
    done
    [[ $ready == true ]] || die 'The service did not answer the authenticated readiness check; inspect systemctl --user status soulsteads-agent-skillstore.service.'
    printf 'Skillstore user service is running. Stop it with: systemctl --user disable --now soulsteads-agent-skillstore.service\n'
  else
    printf '%s\n' 'Unit installed but not started. To start: systemctl --user daemon-reload && systemctl --user enable --now soulsteads-agent-skillstore.service'
  fi
  printf 'Quickstart completed in %s seconds (elapsed).\n' "$SECONDS"
  return 0
fi

mkdir "$work/demo-skill"
cat > "$work/demo-skill/SKILL.md" <<'SKILL'
---
name: demo-skill
description: Summarize a short note in one sentence.
---
Read the note and write one sentence that preserves its main point.
SKILL
registry="$work/registry"
"$cli" init "$registry" --reviewer demo-reviewer
"$cli" --store "$registry" --actor demo-author submit "$work/demo-skill" 1.0.0 \
  --source https://example.org/demo-skills.git --revision quickstart-v1
"$cli" --store "$registry" --actor demo-reviewer review demo-skill 1.0.0 approve \
  --note 'Reviewed the demonstration instructions'
"$cli" --store "$registry" search demo-skill
"$cli" --store "$registry" inspect demo-skill --version 1.0.0
printf 'Ready registry: %s\n' "$registry"
printf 'Search again: %q --store %q search demo-skill\n' "$cli" "$registry"
if [[ $mode == demo ]]; then
  token_file="$work/demo-browser.token"
  printf 'Optional browser demo (copy both commands):\n'
  printf '  %q --store %q --kind agent token demo-browser --token-file %q\n' "$cli" "$registry" "$token_file"
  printf '  %q --store %q serve --host 127.0.0.1 --port 8765 --private-read\n' "$cli" "$registry"
  printf 'If port 8765 is free, open http://127.0.0.1:8765/ on this computer. Enter the token from %s privately. Stop with Ctrl-C.\n' "$token_file"
fi
printf 'Quickstart completed in %s seconds (elapsed).\n' "$SECONDS"
}

main "$@"
