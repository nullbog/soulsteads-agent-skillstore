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
[[ -f $binary && ! -L $binary && -x $binary && $(realpath -e -- "$binary") == "$binary" ]] ||
    fail 'expected an executable, regular, canonical candidate binary'
[[ -d $destination && ! -L $destination && -O $destination && $(realpath -e -- "$destination") == "$destination" ]] ||
    fail 'output directory must already exist and be canonical and owned by you'
mode=$(stat -c '%a' -- "$destination")
[[ $mode =~ ^[0-7]{3,4}$ ]] && (( (8#$mode & 0022) == 0 )) ||
    fail 'output directory cannot be writable by other users'

case "$(uname -s):$(uname -m)" in
    Linux:x86_64) arch=x86_64; machine='Advanced Micro Devices X86-64' ;;
    Linux:aarch64) arch=aarch64; machine=AArch64 ;;
    *) fail 'local candidate packaging supports Linux x86_64 and aarch64' ;;
esac
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)
version=$(awk '
    /^\[/ { package = ($0 == "[package]") }
    package && /^version[[:space:]]*=/ { split($0, fields, /"/); print fields[2] }
' "$repo/rust/Cargo.toml")
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?(\+[a-zA-Z0-9.-]+)?$ ]] ||
    fail 'could not read a single safe Rust package version'

bundle="soulsteads-agent-skillstore-${version}-native-candidate-linux-${arch}"
archive="$destination/$bundle.tar.gz"
[[ ! -e $archive && ! -L $archive ]] || fail 'candidate archive already exists; nothing was replaced'
stage=$(mktemp -d -- "$destination/.skillstore-candidate.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
payload="$stage/$bundle"
mkdir -p -- "$payload/bin" "$payload/plugins/skillstore" "$payload/plugins/skillstore-backup"

existing_sha=$(sha256sum < "$binary")
install -m 0755 -- "$binary" "$payload/bin/soulsteads-skillstore"
binary_sha=$(sha256sum < "$payload/bin/soulsteads-skillstore")
[[ $existing_sha == "$binary_sha" && $(sha256sum < "$binary") == "$binary_sha" ]] ||
    fail 'the source executable changed while packaging'
elf=$(readelf -h -- "$payload/bin/soulsteads-skillstore")
grep -Eq 'Class:[[:space:]]+ELF64' <<< "$elf" &&
    grep -Eq "Machine:[[:space:]]+$machine$" <<< "$elf" ||
    fail 'candidate executable is not an ELF64 binary for the current architecture'
ln -s -- soulsteads-skillstore "$payload/bin/skillstore"
for alias in soulsteads-skillstore skillstore; do
    [[ $(env -i PATH="$PATH" LC_ALL=C "$payload/bin/$alias" --version) == "skillstore-rust $version" ]] ||
        fail 'candidate CLI version does not match rust/Cargo.toml'
done

for path in LICENSE NOTICE plugins/skillstore/__init__.py plugins/skillstore/plugin.yaml \
    plugins/skillstore-backup/__init__.py plugins/skillstore-backup/plugin.yaml; do
    [[ -f $repo/$path && ! -L $repo/$path ]] || fail "required bundle file is missing or linked: $path"
    install -m 0644 -- "$repo/$path" "$payload/$path"
    cmp -s -- "$repo/$path" "$payload/$path" || fail "bundle file changed during packaging: $path"
done

cat > "$payload/README.txt" <<'NOTICE'
Native Skillstore candidate for local review only. Not a published release.

Run bin/soulsteads-skillstore or bin/skillstore. Both names use the same native binary.
The optional plugins/ directories contain the unchanged Hermes-host adapters;
they are not required for native CLI use. No Python Skillstore core is bundled.
The candidate does not install these files into your system or Hermes configuration.
NOTICE
printf 'Rust version: %s\nPlatform: linux-%s\nExecutable SHA-256: %s\nInput: caller-supplied native executable; source commit is not attested by this package.\n' \
    "$version" "$arch" "${binary_sha%% *}" > "$payload/CANDIDATE.txt"

tar --format=ustar --sort=name --mtime='@0' --owner=0 --group=0 --numeric-owner \
    -C "$stage" -cf - "$bundle" | gzip -n > "$stage/archive.tar.gz"
digest=$(sha256sum < "$stage/archive.tar.gz")
# One atomically published file; never use a replacement rename.
ln -- "$stage/archive.tar.gz" "$archive" || fail 'archive could not be published without replacing an existing path'
printf '%s  %s\n' "${digest%% *}" "$archive"

