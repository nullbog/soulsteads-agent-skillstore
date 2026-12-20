#!/usr/bin/env bash
# Assemble a native review-only .deb without replacing the installed Python CLI.
set -euo pipefail
umask 022
export LC_ALL=C
fail() { printf 'package-candidate-deb: %s\n' "$*" >&2; exit 1; }
[[ $# == 2 ]] || fail 'usage: bash rust/scripts/package-candidate-deb.sh /absolute/native-executable /absolute/existing/output-directory'
[[ $(uname -s) == Linux ]] || fail 'Debian packages require Linux'
case "$(uname -m)" in
    x86_64) architecture=amd64 ;;
    aarch64) architecture=arm64 ;;
    *) fail 'supported architectures are amd64 and arm64' ;;
esac
[[ $2 == /* && -d $2 && ! -L $2 && -O $2 && $(cd -- "$2" && pwd -P) == "$2" ]] ||
    fail 'output directory must be existing, canonical and owned by you'
mode=$(stat -c '%a' "$2")
[[ $mode =~ ^[0-7]{3,4}$ ]] && (( (8#$mode & 0022) == 0 )) ||
    fail 'output directory cannot be writable by other users'
for utility in dpkg-deb readelf tar; do
    command -v "$utility" >/dev/null || fail "$utility is required"
done
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
work=$(mktemp -d "$2/.skillstore-candidate-deb.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/extracted" "$work/stage" "$work/stage/DEBIAN"
bash "$here/package-candidate.sh" "$1" "$work" >"$work/archive.sha256"
sha256sum --check --status "$work/archive.sha256"
tar -xzf "$work/"*.tar.gz -C "$work/extracted"
shopt -s nullglob
roots=("$work/extracted/"*)
[[ ${#roots[@]} == 1 ]] || fail 'expected one candidate payload'
payload=${roots[0]}
version=$("$payload/bin/soulsteads-skillstore" --version)
version=${version#skillstore-rust }
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-beta\.[0-9]+)?$ ]] ||
    fail 'candidate Debian packaging requires a numeric or beta version'
version=${version/-/\~}
package=soulsteads-agent-skillstore-native-candidate
file="$2/${package}_${version}_${architecture}.deb"
[[ ! -e $file && ! -L $file ]] || fail 'package already exists; nothing was replaced'

binary="$payload/bin/soulsteads-skillstore"
dynamic=$(readelf -d "$binary")
while IFS= read -r dependency; do
    case "$dependency" in
        libc.so.6|libm.so.6|libgcc_s.so.1|ld-linux-x86-64.so.2|ld-linux-aarch64.so.1) ;;
        *) fail "unexpected unqualified shared dependency: $dependency" ;;
    esac
done < <(sed -n '/(NEEDED)/s/.*\[\([^]]*\)\].*/\1/p' <<<"$dynamic")
versions=$(readelf --version-info "$binary")
libc=$(sed -n 's/.*Name: GLIBC_\([0-9][0-9.]*\) .*/\1/p' <<<"$versions" | sort -V | tail -n 1)
[[ $libc =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ ]] || fail 'could not determine the required glibc version'

destination="$work/stage/usr/lib/$package"
mkdir -p "$destination" "$work/stage/usr/share/doc/$package"
cp -a -- "$payload/bin" "$payload/plugins" "$payload/integrations" "$destination/"
for notice in LICENSE NOTICE README.txt CANDIDATE.txt; do
    install -m0644 "$payload/$notice" "$work/stage/usr/share/doc/$package/$notice"
done
cat > "$work/stage/DEBIAN/control" <<EOF
Package: $package
Version: $version
Section: devel
Priority: optional
Architecture: $architecture
Maintainer: Soulsteads <soulsteads@gmail.com>
Depends: libc6 (>= $libc), libgcc-s1, ca-certificates
Recommends: git
Description: Private review candidate for the native Soulsteads Skillstore
 Ships the Rust CLI under /usr/lib/$package without replacing
 the supported Python command, activating services or migrating data.
EOF
chmod 0755 "$work/stage" "$work/stage/DEBIAN"
dpkg-deb --root-owner-group --build "$work/stage" "$work/package.deb" >&2
ln -- "$work/package.deb" "$file" || fail 'could not publish candidate without replacing an existing file'
digest=$(sha256sum < "$file")
printf '%s  %s\n' "${digest%% *}" "$file"
