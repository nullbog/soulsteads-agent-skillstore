#!/usr/bin/env python3
"""Rehearse upgrading and falling back on one disposable Python-created deployment."""
import argparse
import base64
import os
import sys
from pathlib import Path
import json
import stat
import subprocess
import tempfile

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "src"))

from skillstore import package
from skillstore.agent_library import AgentLibrary
from skillstore.server import add_token
from skillstore.store import LocalStore, make_actor


def qualify(native, workspace, legacy=None):
    python = [str(legacy)] if legacy else [sys.executable, "-B", "-m", "skillstore"]
    root = workspace / "registry"
    source = workspace / "source"
    target = workspace / "profile/skills"
    home = workspace / "home"
    for directory in (source, target.parent, home):
        directory.mkdir(mode=0o700)
    environment = {"HOME": str(home), "PATH": os.environ["PATH"], "PYTHONNOUSERSITE": "1"}
    if legacy is None:
        environment["PYTHONPATH"] = str(REPO / "src")

    def cli(runtime, *args, success=True):
        argv = [*runtime, *args]
        result = subprocess.run(argv, env=environment, text=True, capture_output=True, timeout=30)
        if success:
            assert not result.returncode, (argv[1:], result.stderr)
            return json.loads(result.stdout)
        assert result.returncode and not result.stdout
        return json.loads(result.stderr)

    def submit(runtime, version, body):
        (source / "SKILL.md").write_text(
            f"---\nname: cutover-skill\ndescription: Cutover deployment fixture\n---\n{body}\n",
            encoding="utf-8",
        )
        cli(runtime, "--actor", "fixture-author", "--store", root, "submit", source, version,
            "--source", "https://example.invalid/skill", "--revision", version)
        cli(runtime, "--actor", "fixture-reviewer", "--store", root, "review", "cutover-skill",
            version, "approve", "--note", "Fixture review")

    cli(python, "init", root, "--reviewer", "fixture-reviewer")
    submit(python, "1.0.0", "Before migration")
    cli(python, "--store", root, "install", "--target", target, "cutover-skill")
    original = package.read_tree(target / "cutover-skill")
    pending = LocalStore(root)
    library = AgentLibrary(pending, {"actor": "fixture-agent", "kind": "agent", "authenticated": True})
    initial = library.tracked_save(base64.b64encode(package.pack(original)).decode(), 0)
    initial_id = pending.config()["store_id"]
    before_audit = pending.audit(limit=0)
    credential = add_token(root, "fixture-reader")
    assert credential  # Keep the token private and out of subprocess arguments.
    token_file = root / "access/tokens.json"
    before_tokens = token_file.read_bytes()
    assert stat.S_IMODE(token_file.stat().st_mode) == 0o600

    brownfield = [str(native)]
    assert cli(brownfield, "--store", root, "verify") == cli(python, "--store", root, "verify")
    submit(brownfield, "2.0.0", "Written by Rust")
    cli(brownfield, "--store", root, "install", "--target", target, "cutover-skill")
    rusty = package.read_tree(target / "cutover-skill")
    assert rusty != original
    assert cli(python, "--store", root, "verify") == cli(brownfield, "--store", root, "verify")

    # The fallback has no registry argument and must use retained local state.
    cli(python, "rollback", "--target", target, "cutover-skill", "1.0.0")
    assert package.read_tree(target / "cutover-skill") == original
    assert cli(python, "status", "--target", target) == cli(brownfield, "status", "--target", target)
    cli(python, "rollback", "--target", target, "cutover-skill", "2.0.0")
    assert package.read_tree(target / "cutover-skill") == rusty
    cli(python, "uninstall", "--target", target, "cutover-skill")
    assert not (target / "cutover-skill").exists()
    cli(brownfield, "rollback", "--target", target, "cutover-skill", "2.0.0")
    assert package.read_tree(target / "cutover-skill") == rusty
    submit(python, "3.0.0", "Written after fallback")
    assert cli(brownfield, "--store", root, "inspect", "cutover-skill", "--version", "3.0.0")["status"] == "reviewed"
    assert pending.config()["store_id"] == initial_id
    assert token_file.read_bytes() == before_tokens
    assert library.tracked_history(name="cutover-skill") == [initial]
    assert pending.audit(limit=0)[:len(before_audit)] == before_audit
    assert pending.verify()["ok"]
    print("PASS: Python → Rust → Python registry, offline rollback and resumed publication")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--skillstore", required=True, type=Path)
    parser.add_argument("--legacy", type=Path,
                        help="Optional isolated installed Python CLI instead of this checkout")
    args = parser.parse_args()
    legacy = args.legacy.absolute() if args.legacy else None
    with tempfile.TemporaryDirectory(prefix="skillstore-cutover-rehearsal-") as folder:
        qualify(args.skillstore.resolve(strict=True), Path(folder).resolve(), legacy)


if __name__ == "__main__":
    main()
