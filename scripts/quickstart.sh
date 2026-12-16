#!/usr/bin/env bash
set -euo pipefail
umask 077

die() { printf '%s\n' "$*" >&2; exit 1; }
need() { command -v "$1" >/dev/null || die "Required command not found: $1"; }

# Keep setup inside a complete function definition so a truncated stream
# does not start installing before Bash has parsed the full script.
main() {
mode=release
case "${1-}" in
  "") [[ $# == 0 ]] || die 'See --help.' ;;
  --installed) [[ $# == 1 ]] || die 'See --help.'; mode=installed ;;
  -h|--help)
    [[ $# == 1 ]] || die 'See --help.'
    cat <<'HELP'
Usage: bash scripts/quickstart.sh [--installed]

Create a disposable Skillstore registry, publish a sample version, and
find it in the catalog. No harness, model, or login needed. Default:
download the verified release wheel from GitHub and install its PyYAML
dependency with uv; needs Python 3.11+, curl, uv, and network access.
--installed uses a soulsteads-skillstore command already on PATH.

Leaves the private demo directory for inspection; does not install a skill
into any active skill root or change global packages.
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

work=$(mktemp -d "${TMPDIR:-/tmp}/soulsteads-agent-skillstore.XXXXXXXX")
work=$(cd "$work" && pwd -P)
printf 'Private demo directory: %s\n' "$work"
if [[ $mode == release ]]; then
  asset='soulsteads_agent_skillstore-0.2.0-py3-none-any.whl'
  expected='b59bcdb402f39108e3a83d6ca9dfaf4763b3a448b1762f1762a7ac1e168159b9'
  curl --proto '=https' --proto-redir '=https' --fail --silent --show-error --location \
    --connect-timeout 15 --max-time 90 \
    "https://github.com/soulsteads/soulsteads-agent-skillstore/releases/download/v0.2.0/$asset" \
    --output "$work/$asset"
  "$python" - "$work/$asset" "$expected" <<'PY'
import hashlib
import sys

with open(sys.argv[1], "rb") as artifact:
    actual = hashlib.file_digest(artifact, "sha256").hexdigest()
if actual != sys.argv[2]:
    sys.exit("Release wheel checksum mismatch; refusing to install.")
PY
  uv --no-config --no-python-downloads venv --python "$python" "$work/venv"
  UV_CACHE_DIR="$work/uv-cache" uv --no-config pip install --python "$work/venv/bin/python" "$work/$asset"
  cli="$work/venv/bin/soulsteads-skillstore"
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
printf 'Quickstart completed in %s seconds (elapsed).\n' "$SECONDS"
}

main "$@"
