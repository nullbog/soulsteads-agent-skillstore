#!/usr/bin/env bash
set -euo pipefail
channel=${1:?stable or rust}
directory=${2:?asset directory}
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
shopt -s nullglob
archives=("$directory"/*-linux-*.tar.gz "$directory"/*-macos-*.tar.gz)
(( ${#archives[@]} == 1 ))
tar -xzf "${archives[0]}" -C "$scratch"
roots=("$scratch"/*)
(( ${#roots[@]} == 1 ))
if [[ "$channel" == stable ]]; then
    bash "${roots[0]}/install.sh" "$scratch/stable"
    "$scratch/stable/bin/soulsteads-skillstore" --help >/dev/null
    "$scratch/stable/bin/skillstore" --help >/dev/null
    version=$("$scratch/stable/bin/python" -I -c 'from importlib.metadata import version; print(version("soulsteads-agent-skillstore"))')
    for name in soulsteads-skillstore skillstore; do
        test "$(SKILLSTORE_STORE="$scratch/missing-registry" SKILLSTORE_TOKEN="" "$scratch/stable/bin/$name" --version)" = "soulsteads-skillstore $version"
    done
else
    "${roots[0]}/bin/soulsteads-skillstore-rust" --version
    "${roots[0]}/bin/soulsteads-skillstore-rust" --help >/dev/null
    test ! -e "${roots[0]}/bin/soulsteads-skillstore"
fi
for package in "$directory"/*.deb; do
    case "$channel" in
        stable) dpkg-deb -f "$package" Architecture | grep -Fx all ;;
        rust)
            dpkg-deb -x "$package" "$scratch/deb"
            command="$scratch/deb/usr/bin/soulsteads-skillstore-rust"
            "$command" --version
            test ! -e "$scratch/deb/usr/bin/soulsteads-skillstore"
            ;;
    esac
done
