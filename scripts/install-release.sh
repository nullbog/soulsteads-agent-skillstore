#!/usr/bin/env bash
set -euo pipefail
umask 077
channel=${1:-stable}
prefix=${2:?absolute new installation prefix}
case "$prefix" in /*) ;; *) exit 2 ;; esac
[[ ! -e "$prefix" && ! -L "$prefix" ]]
case "$channel" in
    stable) name=soulsteads-agent-skillstore; tag=v0.3.0; version=${tag#v} ;;
    rust) name=soulsteads-agent-skillstore-rust; tag=rust-v0.2.0-beta.1; version=${tag#rust-v} ;;
    *) printf 'Choose stable or rust\n' >&2; exit 2 ;;
esac
case "$(uname -s):$(uname -m)" in
    Linux:x86_64) platform=linux-amd64 ;;
    Linux:aarch64|Linux:arm64) platform=linux-arm64 ;;
    Darwin:arm64) platform=macos-arm64 ;;
    Darwin:x86_64) platform=macos-x86_64 ;;
    *) exit 2 ;;
esac
bundle="$name-$version-$platform"
archive="$bundle.tar.gz"
base="https://github.com/soulsteads/soulsteads-agent-skillstore/releases/download/$tag"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
get() { curl --proto '=https' --proto-redir '=https' --fail --silent --show-error --location --max-time 120 "$base/$1" -o "$work/$1"; }
get SHA256SUMS
get "$archive"
expected=$(awk -v name="$archive" '$2 == name { print $1 }' "$work/SHA256SUMS")
[[ "$expected" =~ ^[[:xdigit:]]{64}$ ]]
actual=$(shasum -a 256 < "$work/$archive")
[[ "${actual%% *}" == "$expected" ]]
tar -xzf "$work/$archive" -C "$work"
if [[ "$channel" == stable ]]; then
    "${PYTHON:-python3.12}" --version >/dev/null
    PYTHON="${PYTHON:-python3.12}" bash "$work/$bundle/install.sh" "$prefix"
else
    mkdir "$prefix"
    cp -R "$work/$bundle/." "$prefix/"
    "$prefix/bin/soulsteads-skillstore-rust" --version
fi
