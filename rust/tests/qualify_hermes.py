#!/usr/bin/env python3
"""Qualify a local native archive against Hermes without loading a model."""
import argparse
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def qualify_plugin_host():
    from hermes_cli.plugins import get_plugin_manager
    from tools.registry import registry

    assert importlib.util.find_spec("skillstore") is None, "use Hermes without the Python Skillstore"
    manager = get_plugin_manager()
    manager.discover_and_load()
    commands = manager._cli_commands
    assert {"skillstore", "skillstore-backup"} <= commands.keys()

    def tool(name, args):
        key = "skillstore_" + name
        assert registry.get_entry(key), f"missing registered tool: {key}"
        raw = registry.dispatch(key, args)
        result = json.loads(raw) if isinstance(raw, str) else raw
        assert not isinstance(result, dict) or "error" not in result, (name, result)
        return result

    expected = {"name": "native-fixture", "version": "1.0.0"}
    assert tool("search", {"query": expected["name"]})[0]["name"] == expected["name"]
    assert tool("inspect", expected)["status"] == "reviewed"
    assert tool("preview", expected)["release"]["status"] == "reviewed"
    tool("install", expected)
    assert tool("status", {})["installed"][0]["version"] == expected["version"]
    receipt = tool("backup_skills", {})

    command = commands["skillstore-backup"]
    parser = argparse.ArgumentParser()
    command["setup_fn"](parser)
    output = io.StringIO()
    with contextlib.redirect_stdout(output):
        command["handler_fn"](parser.parse_args([
            "restore", Path(receipt["archive"]).name, "--sha256", receipt["sha256"],
        ]))
    restored = Path(json.loads(output.getvalue())["output"])
    assert restored.parent == Path(receipt["archive"]).parent
    skill = Path("skills") / expected["name"] / "SKILL.md"
    live = Path(os.environ["HERMES_HOME"]) / skill
    assert live.read_bytes() == (restored / skill).read_bytes()
    assert live.read_bytes() == (Path(os.environ["HOME"]).parent / "fixture" / "SKILL.md").read_bytes()
    print("PASS: real Hermes plugin discovery, tools, and staged restore with the native CLI")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--candidate", required=True, type=Path, help="Unpacked native archive root")
    p.add_argument("--hermes-source", required=True, type=Path, help="Trusted Hermes source directory")
    p.add_argument("--hermes-python", required=True, type=Path, help="Hermes interpreter, with host dependencies")
    args = p.parse_args()
    candidate = args.candidate.resolve(strict=True)
    binary = candidate / "bin/soulsteads-skillstore"
    hermes = args.hermes_source.resolve(strict=True)
    assert (hermes / "hermes_cli/plugins.py").is_file()
    # Preserve the venv entry point; resolving the interpreter symlink would bypass it.
    interpreter = args.hermes_python.absolute()
    with tempfile.TemporaryDirectory(prefix="skillstore-hermes-native-") as folder:
        root = Path(folder).resolve()
        profile = root / "home/.hermes"
        plugins = profile / "plugins"
        plugins.mkdir(parents=True, mode=0o700)
        for key in ("skillstore", "skillstore-backup"):
            shutil.copytree(candidate / "plugins" / key, plugins / key)
        for key in ("backups", "fixture", "no-bundled-plugins"):
            (root / key).mkdir(mode=0o700)
        fixture = root / "fixture"
        (fixture / "SKILL.md").write_text(
            "---\nname: native-fixture\ndescription: Offline Hermes fixture\n---\nSkill text.\n",
            encoding="utf-8",
        )
        store = root / "registry"
        env = {"PATH": os.environ["PATH"], "HOME": str(root / "home"),
               "HERMES_HOME": str(profile), "HERMES_BUNDLED_PLUGINS": str(root / "no-bundled-plugins")}
        for argv in (
            ["init", store, "--reviewer", "reviewer"],
            ["--store", store, "--actor", "author", "submit", fixture, "1.0.0",
             "--source", "https://example.invalid/fixture", "--revision", "fixture"],
            ["--store", store, "--actor", "reviewer", "review", "native-fixture", "1.0.0",
             "approve", "--note", "Hermes qualification"],
        ):
            subprocess.run([binary, *argv], env=env, check=True, stdout=subprocess.DEVNULL, timeout=30)
        (profile / "config.yaml").write_text(json.dumps({
            "plugins": {"enabled": ["skillstore", "skillstore-backup"], "entries": {
                "skillstore": {"settings": {"executable": str(binary), "store": str(store),
                                            "agent_install": True}},
                "skillstore-backup": {"settings": {"executable": str(binary), "backup_dir": str(root / "backups"),
                                                   "agent_backup": True}},
            }},
        }), encoding="utf-8")
        subprocess.run([interpreter, "-B", str(Path(__file__).resolve()), "--internal-plugin-test"],
                       cwd=hermes, env={**env, "PYTHONPATH": str(hermes)}, check=True, timeout=120)


if __name__ == "__main__":
    if sys.argv[1:] == ["--internal-plugin-test"]:
        qualify_plugin_host()
    else:
        main()
