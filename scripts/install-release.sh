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
if [[ "$channel" == rust && "$platform" == linux-* ]]; then
    minimum='^glibc ([0-9]{1,4})\.([0-9]{1,4})(\.[0-9]{1,4})?$'
    if ! libc=$(LC_ALL=C getconf GNU_LIBC_VERSION 2>/dev/null) ||
        [[ ! "$libc" =~ $minimum ]] ||
        (( 10#${BASH_REMATCH[1]} < 2 || (10#${BASH_REMATCH[1]} == 2 && 10#${BASH_REMATCH[2]} < 39) )); then
        printf 'Skillstore Rust preview on Linux requires glibc 2.39 or later.\n' >&2
        exit 2
    fi
fi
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
    # Smoke the verified payload before creating the user's prefix.
    preview="$work/$bundle/bin/soulsteads-skillstore-rust"
    test "$("$preview" --version)" = "skillstore-rust $version"
    "$preview" --help >/dev/null
    mkdir "$prefix"
    # Roll back only the directory this process just created. Do not remove a
    # moved/replaced prefix, or walk through a user-controlled symlink.
    identity=$(ls -di -- "$prefix")
    cleanup_preview() {
        if [[ ! -L "$prefix" && -d "$prefix" && $(ls -di -- "$prefix") == "$identity" ]]; then
            rm -rf -- "$prefix"
        fi
        rm -rf -- "$work"
    }
    trap cleanup_preview EXIT
    cp -R "$work/$bundle/." "$prefix/"
    trap 'rm -rf -- "$work"' EXIT
fi
