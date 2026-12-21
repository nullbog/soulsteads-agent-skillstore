#!/usr/bin/env bash
set -euo pipefail
umask 022
channel=${1:?stable or rust}
out=${2:?output directory}
python=${PYTHON:-python3.12}
root=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
cd "$root"
mkdir -p "$out"
out=$(cd "$out" && pwd -P)
case "$(uname -s):$(uname -m)" in
    Linux:x86_64) platform=linux-amd64; debarch=amd64 ;;
    Linux:aarch64|Linux:arm64) platform=linux-arm64; debarch=arm64 ;;
    Darwin:arm64) platform=macos-arm64; debarch= ;;
    Darwin:x86_64) platform=macos-x86_64; debarch= ;;
    *) printf 'Unsupported release host\n' >&2; exit 2 ;;
esac
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
case "$channel" in
    stable)
        version=$("$python" -c 'import tomllib; print(tomllib.load(open("pyproject.toml","rb"))["project"]["version"])')
        name=soulsteads-agent-skillstore
        ;;
    rust)
        version=$("$python" -c 'import tomllib; print(tomllib.load(open("rust/Cargo.toml","rb"))["package"]["version"])')
        name=soulsteads-agent-skillstore-rust
        ;;
    *) exit 2 ;;
esac
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-beta\.[0-9]+)?$ ]]
bundle="$name-$version-$platform"
payload="$scratch/$bundle"
mkdir "$payload"
install -m 0644 LICENSE NOTICE "$payload/"
if [[ "$channel" == stable ]]; then
    mkdir "$payload/wheels"
    uv build --python "$python" --out-dir "$scratch/dist"
    cp "$scratch"/dist/*.whl "$payload/wheels/"
    # PyYAML is required and must be present even on an offline archive install.
    "$python" -m pip download --only-binary=:all: --no-deps --dest "$payload/wheels" 'PyYAML==6.0.3'
    install -m 0755 scripts/install-stable-bundle.sh "$payload/install.sh"
    "$python" - "$payload/wheels" scripts/release-pyyaml.sha256 <<'PYTHON'
import hashlib, sys
from pathlib import Path
wheels, manifest = map(Path, sys.argv[1:])
pins = {name: digest for digest, name in (line.split() for line in manifest.read_text().splitlines())}
dependency, = wheels.glob("pyyaml-*.whl")
with dependency.open("rb") as stream:
    if hashlib.file_digest(stream, "sha256").hexdigest() != pins.get(dependency.name):
        raise SystemExit("unexpected PyYAML wheel digest")
PYTHON
    if [[ -n "$debarch" ]]; then
        scripts/build-deb.sh --out-dir "$out"
    fi
    if [[ "$platform" == linux-amd64 ]]; then
        cp "$scratch"/dist/* "$out/"
    fi
else
    cargo build --locked --release --manifest-path rust/Cargo.toml --bin skillstore-rust
    binary="${CARGO_TARGET_DIR:-$root/rust/target}/release/skillstore-rust"
    [[ $("$binary" --version) == "skillstore-rust $version" ]]
    mkdir "$payload/bin"
    install -m 0755 "$binary" "$payload/bin/soulsteads-skillstore-rust"
    cp -R plugins integrations "$payload/"
    "$python" scripts/rust-release-notices.py rust/Cargo.toml "$payload/third-party"
    if [[ -n "$debarch" ]]; then
        dpkgroot="$scratch/debian"
        private="usr/lib/$name"
        mkdir -p "$dpkgroot"/{DEBIAN,usr/bin,usr/share/doc/"$name","$private"}
        cp -R "$payload"/{bin,plugins,integrations} "$dpkgroot/$private/"
        install -m 0644 LICENSE NOTICE "$dpkgroot/usr/share/doc/$name/"
        cp -R "$payload/third-party" "$dpkgroot/usr/share/doc/$name/"
        dynamic=$(readelf -d "$binary")
        while IFS= read -r dependency; do
            case "$dependency" in
                libc.so.6|libm.so.6|libgcc_s.so.1|ld-linux-x86-64.so.2|ld-linux-aarch64.so.1) ;;
                *) printf 'Undeclared ELF dependency: %s\n' "$dependency" >&2; exit 1 ;;
            esac
        done < <(sed -n '/(NEEDED)/s/.*\[\([^]]*\)\].*/\1/p' <<<"$dynamic")
        ln -s "../lib/$name/bin/soulsteads-skillstore-rust" "$dpkgroot/usr/bin/soulsteads-skillstore-rust"
        libc=$(readelf --version-info "$binary" | sed -n 's/.*Name: GLIBC_\([0-9][0-9.]*\) .*/\1/p' | sort -V | tail -1)
        [[ "$libc" =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ ]]
        debversion=${version/-/\~}
        deb_filename_version=${version/-/.}
        cat > "$dpkgroot/DEBIAN/control" <<DEB
Package: $name
Version: $debversion
Architecture: $debarch
Maintainer: Soulsteads <soulsteads@gmail.com>
Depends: libc6 (>= $libc), libgcc-s1, ca-certificates
Recommends: git
Description: Native preview of Soulsteads Agent Skillstore
 Installs separately from the stable Python Skillstore.
DEB
        dpkg-deb --root-owner-group --build "$dpkgroot" "$out/${name}_${deb_filename_version}_${debarch}.deb"
    fi
fi
tar -czf "$out/$bundle.tar.gz" -C "$scratch" "$bundle"
