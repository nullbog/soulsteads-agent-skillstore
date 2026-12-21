#!/usr/bin/env python3
"""Combine the exact hosted artifacts, reject unexpected names, and seal them."""
import hashlib
from pathlib import Path
import re
import shutil
import subprocess
import sys

channel, tag, staging, output = sys.argv[1:]
staging, output = Path(staging), Path(output)
platforms = ("linux-amd64", "linux-arm64", "macos-arm64", "macos-x86_64")
if channel == "stable":
    assert re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag)
    version = tag[1:]
    name = "soulsteads-agent-skillstore"
    tarballs = {
        f"soulsteads_agent_skillstore-{version}.tar.gz",
        f"soulsteads_agent_skillstore-{version}-py3-none-any.whl",
        f"{name}_{version}_all.deb",
    }
else:
    assert channel == "rust" and re.fullmatch(r"rust-v[0-9]+\.[0-9]+\.[0-9]+-beta\.[0-9]+", tag)
    version = tag.removeprefix("rust-v")
    name = "soulsteads-agent-skillstore-rust"
    deb_filename_version = version.replace("-", ".", 1)
    tarballs = {f"{name}_{deb_filename_version}_{arch}.deb" for arch in ("amd64", "arm64")}
expected = tarballs | {f"{name}-{version}-{platform}.tar.gz" for platform in platforms}
files = [entry for entry in staging.glob("*/*") if entry.is_file()]
# Some local Debian builders emit a sidecar. The release has one manifest.
files = [entry for entry in files if not entry.name.endswith(".sha256")]
assert len(files) == len(expected) and {entry.name for entry in files} == expected, sorted(entry.name for entry in files)
output.mkdir()
for entry in files:
    assert not entry.is_symlink()
    shutil.copyfile(entry, output / entry.name)

def checksum(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()

def manifest():
    members = sorted(path for path in output.iterdir() if path.name != "SHA256SUMS")
    (output / "SHA256SUMS").write_text("".join(f"{checksum(path)}  {path.name}\n" for path in members))

manifest()
subprocess.run([sys.executable, str(Path(__file__).with_name("release-formula.py")), channel, version, str(output)], check=True)
manifest()
