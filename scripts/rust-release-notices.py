#!/usr/bin/env python3
"""Collect notice files from the exact host-filtered Cargo dependency graph."""
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys

manifest = Path(sys.argv[1]).resolve()
destination = Path(sys.argv[2])
host = subprocess.check_output(["rustc", "-vV"], text=True).split("host: ", 1)[1].splitlines()[0]
metadata = json.loads(subprocess.check_output([
    "cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", host,
    "--manifest-path", str(manifest),
]))
nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
root = metadata["resolve"]["root"]
pending = [root]
included = set()
while pending:
    current = pending.pop()
    if current in included:
        continue
    included.add(current)
    pending.extend(dependency["pkg"] for dependency in nodes[current]["deps"]
                   if any(kind["kind"] != "dev" for kind in dependency["dep_kinds"]))

destination.mkdir()
inventory = ["Skillstore Rust dependency notice inventory", f"Target: {host}", ""]
for package in sorted(metadata["packages"], key=lambda row: (row["name"], row["version"])):
    if package["id"] == root or package["id"] not in included:
        continue
    directory = Path(package["manifest_path"]).parent
    name = f"{package['name']}-{package['version']}"
    inventory.append(f"{name} | {package['license'] or 'see package license file'}")
    files = {item for item in directory.iterdir()
             if item.is_file() and not item.is_symlink()
             and re.match(r"^(LICENSE|LICENCE|COPYING|NOTICE|COPYRIGHT)([._-]|$)", item.name, re.I)}
    if package["license_file"]:
        declared = (directory / package["license_file"]).resolve()
        if not declared.is_relative_to(directory.resolve()) or not declared.is_file():
            raise SystemExit(f"invalid declared license file for {name}")
        files.add(declared)
    if not files:
        fallback = manifest.parent.parent / "licenses" / "rust" / name
        if not fallback.is_dir():
            raise SystemExit(f"missing dependency notice files for {name}")
        directory = fallback
        files = {item for item in fallback.iterdir() if item.is_file() and not item.is_symlink()}
        if not files:
            raise SystemExit(f"empty dependency notice directory for {name}")
    out = destination / name
    out.mkdir()
    for source in sorted(files):
        relative = source.relative_to(directory)
        target = out / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, target)
        inventory.append(f"  {relative}")
(destination / "INDEX.txt").write_text("\n".join(inventory) + "\n")
