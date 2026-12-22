#!/usr/bin/env bash
set -euo pipefail
umask 077

die() { printf '%s\n' "$*" >&2; exit 1; }
need() { command -v "$1" >/dev/null || die "Required command not found: $1"; }

run_demo() {
  local cli=$1 work=$2 mode=$3 registry="$2/registry" token_file
  printf 'Private demo directory: %s\n' "$work"
  mkdir "$work/demo-skill"
  cat > "$work/demo-skill/SKILL.md" <<'SKILL'
---
name: demo-skill
description: Summarize a short note in one sentence.
---
Read the note and write one sentence that preserves its main point.
SKILL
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
  fi
  printf 'Quickstart completed in %s seconds (elapsed).\n' "$SECONDS"
}

# Keep setup inside a complete function definition so a truncated stream
# does not start installing before Bash has parsed the full script.
main() {
mode=cli
installed_cli=''
case "${1-}" in
  "") [[ $# == 0 ]] || die 'See --help.' ;;
  --demo|--installed) [[ $# == 1 ]] || die 'See --help.'; mode=${1#--} ;;
  --service|--prepare-service)
    mode=${1#--}
    if [[ $# == 3 && $2 == --installed-cli && -n $3 ]]; then
      installed_cli=$3
    elif [[ $# != 1 ]]; then
      die 'See --help.'
    fi
    ;;
  -h|--help)
    [[ $# == 1 ]] || die 'See --help.'
    cat <<'HELP'
Usage: bash install.sh [--demo | --installed | {--service | --prepare-service} [--installed-cli /path/to/soulsteads-skillstore]]

Install the stable Skillstore CLI on Linux or macOS, without cloning or
building. No registry is created and no service is started by default.
Requires Python 3.11+, curl, uv, and network access.

  --demo             Run a disposable review demo with the stable release.
  --installed        Run the demo using soulsteads-skillstore already on PATH.

On Linux with systemd user services:
  --service          Set up a private registry and start the catalog/API.
  --prepare-service  Set up the same registry and unit without starting it.
  --installed-cli    Reuse the specified trusted stable v0.3.0 launcher
                     (for example from Homebrew) without installing packages.

Neither mode replaces an existing registry, unit, or CLI installation.
See https://github.com/soulsteads/soulsteads-agent-skillstore/blob/main/docs/quickstart.md
HELP
    exit 0 ;;
  *) die 'See --help.' ;;
esac

SECONDS=0
if [[ $mode == installed ]]; then
  need soulsteads-skillstore
  cli=$(command -v soulsteads-skillstore)
  work=$(mktemp -d "${TMPDIR:-/tmp}/soulsteads-agent-skillstore.XXXXXXXX")
  run_demo "$cli" "$(cd "$work" && pwd -P)" "$mode"
  return 0
fi

service=false
if [[ $mode == service || $mode == prepare-service ]]; then
  service=true
fi
platform=$(uname -s)
case "$platform" in
  Linux) ;;
  Darwin) [[ $service == false ]] || die 'Service setup here is Linux-only. See the macOS setup in docs/quickstart.md.' ;;
  *) die 'This installer supports Linux and macOS.' ;;
esac
[[ $mode == demo || $EUID != 0 ]] || die 'Install Skillstore as your normal user, without sudo.'
version=0.3.0
config_home=${XDG_CONFIG_HOME:-"$HOME/.config"}
base=${XDG_DATA_HOME:-"$HOME/.local/share"}
bin="$HOME/.local/bin"
[[ $mode == demo || ( $base == /* && $config_home == /* && $bin == /* ) ]] || die 'HOME, XDG_DATA_HOME, and XDG_CONFIG_HOME must be absolute paths.'
unit="$config_home/systemd/user/soulsteads-agent-skillstore.service"
work="$base/soulsteads-agent-skillstore"
cli="$work/venv/bin/soulsteads-skillstore"
registry="$work/registry"
token_file="$work/local-agent.token"
reviewer_token="$work/local-reviewer.token"

# The previous default installer published a versioned CLI outside the service
# state directory. Check that exact installation, not an arbitrary PATH entry.
versioned_cli="$base/soulsteads-agent-skillstore-cli/stable-v$version/venv/bin/soulsteads-skillstore"
if [[ $service == true && -z $installed_cli && ( -e $versioned_cli || -L $versioned_cli ) ]]; then
  cli=$versioned_cli
fi
reuse=false
if [[ $mode != demo && ( -n $installed_cli || -e $work || -L $work || $cli == "$versioned_cli" ) ]]; then
  [[ $service == true && ! -L $work ]] ||
    die "Refusing to reuse $work; existing files were not changed."
  if [[ -e $work ]]; then
    [[ -d $work && -O $work ]] || die "Refusing to reuse unowned or invalid directory $work."
  fi
  if [[ -n $installed_cli ]]; then
    [[ $installed_cli == /* ]] || die 'Supply an absolute --installed-cli path.'
    cli=$installed_cli
  fi
  # Brew links its wheel launcher from libexec/stable/bin. Resolve the
  # selected symlink and verify that the launcher uses that exact venv.
  cli=$(readlink -f -- "$cli") ||
    die 'Could not resolve the installed Skillstore launcher.'
  python="${cli%/*}/python"
  [[ ${cli##*/} == soulsteads-skillstore && -f $cli && -x $cli && -x $python ]] ||
    die 'Use the canonical soulsteads-skillstore launcher from a trusted stable install.'
  if ! "$python" -I - "$cli" "$version" <<'CHECK'
import shlex
import sys
from importlib.metadata import distribution
from pathlib import Path

try:
    launcher = Path(sys.argv[1])
    with launcher.open(encoding="utf-8") as handle:
        raw = handle.read(8193)
    if len(raw) > 8192:
        raise ValueError("not a Python console script")
    lines = raw.splitlines()
    if lines[0] == "#!/bin/sh":
        # pip wraps its console script when the interpreter path needs quoting.
        prefix, suffix = chr(39) * 3 + "exec' ", ' "$0" "$@"'
        if not lines[1].startswith(prefix) or not lines[1].endswith(suffix):
            raise ValueError("unrecognized launcher")
        interpreter, = shlex.split(lines[1][len(prefix):-len(suffix)])
    elif lines[0].startswith("#!"):
        interpreter = lines[0][2:]
    else:
        raise ValueError("not a Python console script")
    interpreter = Path(interpreter)
    if (not interpreter.is_absolute()
            or interpreter.parent != launcher.parent
            or not interpreter.samefile(sys.executable)
            or "from skillstore.cli import main" not in lines):
        raise ValueError("unexpected launcher interpreter or entry point")

    installed = distribution("soulsteads-agent-skillstore")
    prefix_dir = launcher.parent.parent.resolve()
    if (sys.version_info < (3, 11)
            or Path(sys.prefix).resolve() != prefix_dir
            or not Path(installed.locate_file("")).resolve().is_relative_to(prefix_dir)
            or installed.version != sys.argv[2]
            or not any(ep.group == "console_scripts" and ep.name == "soulsteads-skillstore"
                       and ep.value == "skillstore.cli:main" for ep in installed.entry_points)):
        raise ValueError("not the expected installed release")
except (OSError, ValueError, ImportError, IndexError):
    sys.exit(1)
CHECK
  then
    die 'The installed launcher must belong to the stable Soulsteads Skillstore v0.3.0 environment.'
  fi
  reuse=true
else
  need curl
  need python3
  need uv
  python=$(command -v python3)
  "$python" -c 'import sys; sys.exit(sys.version_info < (3, 11))' ||
    die 'Python 3.11 or newer is required.'
fi

if [[ $service == true ]]; then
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

if [[ $reuse == true ]]; then
  if [[ ! -d $work ]]; then
    mkdir -p -- "$base"
    mkdir -- "$work" || die "Refusing to reuse $work; existing files were not changed."
  fi
else
  if [[ $mode != demo ]]; then
    for path in "$bin/soulsteads-skillstore" "$bin/skillstore"; do
      [[ ! -e $path && ! -L $path ]] || die "Refusing to replace $path."
    done
  fi
  stage=$(mktemp -d "${TMPDIR:-/tmp}/skillstore-release.XXXXXXXX")
  trap 'rm -rf -- "$stage"' EXIT
  asset="soulsteads_agent_skillstore-$version-py3-none-any.whl"
  expected='70efbbc1ad1e16b1449aa57c8b2a346a86666d14230c26d616aeb3e4e1d83e82'
  curl -q --proto '=https' --proto-redir '=https' --fail --silent --show-error --location \
      --connect-timeout 15 --max-time 90 \
      "https://github.com/soulsteads/soulsteads-agent-skillstore/releases/download/v$version/$asset" \
      --output "$stage/$asset"
  "$python" - "$stage/$asset" "$expected" <<'PY'
import hashlib
import sys

with open(sys.argv[1], "rb") as artifact:
    actual = hashlib.file_digest(artifact, "sha256").hexdigest()
if actual != sys.argv[2]:
    sys.exit("Release wheel checksum mismatch; refusing to install.")
PY
  if [[ $mode == demo ]]; then
    work=$(mktemp -d "${TMPDIR:-/tmp}/soulsteads-agent-skillstore.XXXXXXXX")
  else
    mkdir -p -- "$base"
    mkdir -- "$work" || die "Refusing to reuse $work; existing files were not changed."
    printf 'Private Skillstore directory: %s\n' "$work"
  fi
  work=$(cd "$work" && pwd -P)
  cli="$work/venv/bin/soulsteads-skillstore"
  mv -- "$stage/$asset" "$work/$asset"
  rmdir -- "$stage"
  trap - EXIT
  UV_CACHE_DIR="$work/uv-cache" uv --no-config --no-python-downloads venv --python "$python" "$work/venv"
  UV_CACHE_DIR="$work/uv-cache" uv --no-config pip install --python "$work/venv/bin/python" "$work/$asset"
  if [[ $mode == demo ]]; then
    run_demo "$cli" "$work" "$mode"
    return 0
  fi
  mkdir -p -- "$bin"
  ln -s "$cli" "$bin/soulsteads-skillstore"
  ln -s "$work/venv/bin/skillstore" "$bin/skillstore"
fi

if [[ $reuse == true ]]; then
  printf 'Reusing installed Skillstore CLI: %s\n' "$cli"
else
  printf 'Skillstore CLI: %s\n' "$bin/soulsteads-skillstore"
  case ":$PATH:" in
    *":$bin:"*) ;;
    *) printf 'To use the CLI by name in this shell: export PATH=%q:$PATH\n' "$bin" ;;
  esac
fi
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

{
  main "$@"
}
