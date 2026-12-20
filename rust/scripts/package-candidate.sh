#!/usr/bin/env bash
# Build a local review candidate from an already built native Skillstore binary.
# This script does not build, fetch, install, tag, or publish anything.
set -euo pipefail
umask 022
export LC_ALL=C

fail() { printf 'package-candidate: %s\n' "$*" >&2; exit 1; }
[[ $# == 2 ]] || fail 'usage: bash rust/scripts/package-candidate.sh /absolute/skillstore-rust /absolute/existing/output-directory'
binary=$1
destination=$2
for arg in "$binary" "$destination"; do
    [[ $arg == /* && $arg != *$'\r'* && $arg != *$'\n'* ]] || fail 'use canonical absolute paths'
done
[[ -f $binary && ! -L $binary && -x $binary &&
    $(cd -- "$(dirname -- "$binary")" && pwd -P)/${binary##*/} == "$binary" ]] ||
    fail 'expected an executable, regular, canonical candidate binary'
[[ -d $destination && ! -L $destination && -O $destination &&
    $(cd -- "$destination" && pwd -P) == "$destination" ]] ||
    fail 'output directory must already exist and be canonical and owned by you'

case "$(uname -s):$(uname -m)" in
    Linux:x86_64) platform=linux; arch=x86_64; machine='Advanced Micro Devices X86-64' ;;
    Linux:aarch64) platform=linux; arch=aarch64; machine=AArch64 ;;
    Darwin:arm64) platform=macos; arch=arm64 ;;
    Darwin:x86_64) platform=macos; arch=x86_64 ;;
    *) fail 'local candidate packaging requires Linux or macOS on x86-64 or ARM64' ;;
esac
if [[ $platform == linux ]]; then
    mode=$(stat -c '%a' "$destination")
else
    mode=$(stat -f '%Lp' "$destination")
fi
[[ $mode =~ ^[0-7]{3,4}$ ]] && (( (8#$mode & 0022) == 0 )) ||
    fail 'output directory cannot be writable by other users'

hash() {
    if [[ $platform == linux ]]; then sha256sum; else shasum -a 256; fi
}
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)
version=$(awk '
    /^\[/ { package = ($0 == "[package]") }
    package && /^version[[:space:]]*=/ { split($0, fields, /"/); print fields[2] }
' "$repo/rust/Cargo.toml")
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?(\+[a-zA-Z0-9.-]+)?$ ]] ||
    fail 'could not read a single safe Rust package version'

bundle="soulsteads-agent-skillstore-${version}-native-candidate-${platform}-${arch}"
archive="$destination/$bundle.tar.gz"
[[ ! -e $archive && ! -L $archive ]] || fail 'candidate archive already exists; nothing was replaced'
stage=$(mktemp -d "$destination/.skillstore-candidate.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
payload="$stage/$bundle"
mkdir -p -- "$payload/bin" "$payload/plugins/skillstore" "$payload/plugins/skillstore-backup" \
    "$payload/plugins/skillstore-sync" "$payload/integrations/openclaw/skillstore-sync"

existing_sha=$(hash < "$binary")
install -m 0755 -- "$binary" "$payload/bin/soulsteads-skillstore"
binary_sha=$(hash < "$payload/bin/soulsteads-skillstore")
[[ $existing_sha == "$binary_sha" && $(hash < "$binary") == "$binary_sha" ]] ||
    fail 'the source executable changed while packaging'
if [[ $platform == linux ]]; then
    elf=$(readelf -h "$payload/bin/soulsteads-skillstore")
    grep -Eq 'Class:[[:space:]]+ELF64' <<< "$elf" &&
        grep -Eq "Machine:[[:space:]]+$machine$" <<< "$elf" ||
        fail 'candidate executable is not an ELF64 binary for the current architecture'
else
    [[ $(lipo -archs "$payload/bin/soulsteads-skillstore") == "$arch" ]] ||
        fail 'candidate executable is not a single-architecture Mach-O for this Mac'
fi
ln -s -- soulsteads-skillstore "$payload/bin/skillstore"
for alias in soulsteads-skillstore skillstore; do
    [[ $(env -i PATH="$PATH" LC_ALL=C "$payload/bin/$alias" --version) == "skillstore-rust $version" ]] ||
        fail 'candidate CLI version does not match rust/Cargo.toml'
done

for path in LICENSE NOTICE plugins/skillstore/__init__.py plugins/skillstore/plugin.yaml \
    plugins/skillstore-backup/__init__.py plugins/skillstore-backup/plugin.yaml \
    plugins/skillstore-sync/__init__.py plugins/skillstore-sync/plugin.yaml plugins/skillstore-sync/sync.py \
    integrations/openclaw/skillstore-sync/index.js integrations/openclaw/skillstore-sync/package.json \
    integrations/openclaw/skillstore-sync/openclaw.plugin.json; do
    [[ -f $repo/$path && ! -L $repo/$path ]] || fail "required bundle file is missing or linked: $path"
    install -m 0644 -- "$repo/$path" "$payload/$path"
    cmp -s -- "$repo/$path" "$payload/$path" || fail "bundle file changed during packaging: $path"
done

cat > "$payload/README.txt" <<'NOTICE'
Native Skillstore candidate for local review only. Not a published release.

Run bin/soulsteads-skillstore or bin/skillstore. Both names use the same native binary.
The optional plugins/ directories contain the Hermes catalog, local backups, and
registry sync adapters. integrations/openclaw/skillstore-sync contains the
OpenClaw registry sync adapter. Both sync adapters can invoke this binary with
the auto-sync subcommand. No Python Skillstore core is bundled.
The candidate does not install these files into your system or Hermes configuration.
NOTICE
printf 'Rust version: %s\nPlatform: %s-%s\nExecutable SHA-256: %s\nInput: caller-supplied native executable; source commit is not attested by this package.\n' \
    "$version" "$platform" "$arch" "${binary_sha%% *}" > "$payload/CANDIDATE.txt"

if [[ $platform == linux ]]; then
    tar --format=ustar --sort=name --mtime='@0' --owner=0 --group=0 --numeric-owner \
        -C "$stage" -cf - "$bundle" | gzip -n > "$stage/archive.tar.gz"
else
    COPYFILE_DISABLE=1 tar --format=ustar --uid 0 --gid 0 --uname root --gname wheel \
        -C "$stage" -cf - "$bundle" | gzip -n > "$stage/archive.tar.gz"
fi
digest=$(hash < "$stage/archive.tar.gz")
# One atomically published file; never use a replacement rename.
ln -- "$stage/archive.tar.gz" "$archive" || fail 'archive could not be published without replacing an existing path'
printf '%s  %s\n' "${digest%% *}" "$archive"
