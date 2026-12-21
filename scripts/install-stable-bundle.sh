#!/usr/bin/env bash
set -euo pipefail
umask 077
prefix=${1:?private installation prefix (must not exist)}
case "$prefix" in /*) ;; *) printf 'Use an absolute prefix\n' >&2; exit 2 ;; esac
bundle=$(cd -- "$(dirname -- "$0")" && pwd -P)
python=${PYTHON:-python3.12}
"$python" -c 'import sys; raise SystemExit(0 if sys.version_info[:2] == (3, 12) else "Python 3.12 is required for this archive")'
mkdir "$prefix"
ready=0
trap 'if [[ "$ready" == 0 ]]; then rm -rf -- "$prefix"; fi' EXIT
"$python" -m venv "$prefix"
"$prefix/bin/python" -m pip install --disable-pip-version-check --no-index --find-links "$bundle/wheels" soulsteads-agent-skillstore
"$prefix/bin/soulsteads-skillstore" --help >/dev/null
ready=1
