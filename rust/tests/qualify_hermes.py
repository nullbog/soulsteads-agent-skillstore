#!/usr/bin/env python3
"""Qualify a local native archive against Hermes without loading a model."""
import argparse
import contextlib
from datetime import datetime, timedelta, timezone
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shlex
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile


AUTO_SKILL = "native-auto-fixture"
AUTO_RESOURCE = "references/check.txt"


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


def qualify_automatic(phase):
    from hermes_cli.plugins import get_plugin_manager
    from hermes_cli.plugins_idle_tasks import run_plugin_idle_tasks
    from model_tools import handle_function_call
    from tools.registry import registry

    assert importlib.util.find_spec("skillstore") is None
    manager = get_plugin_manager()
    manager.discover_and_load()
    profile = Path(os.environ["HERMES_HOME"])
    root = Path(os.environ["HOME"]).parent
    backups = root / "backups"
    skill = profile / "skills" / AUTO_SKILL
    resource = skill / AUTO_RESOURCE
    pending_response = root / "lose-receipt"
    lost_response = root / "lost-receipt.json"

    def tool(name, arguments):
        assert registry.get_entry(name), name
        raw = handle_function_call(name, arguments, task_id="native-automatic", session_id="native-automatic")
        return json.loads(raw) if isinstance(raw, str) else raw

    def mutate(**arguments):
        result = tool("skill_manage", arguments)
        assert result.get("success") is True and not result.get("staged") and "error" not in result, result

    def write(content):
        mutate(action="write_file", name=AUTO_SKILL, file_path=AUTO_RESOURCE, file_content=content)

    def history():
        paths = set(backups.glob("hermes-auto-*.tar.gz"))
        for archive in paths:
            info = archive.stat()
            assert stat.S_IMODE(info.st_mode) == 0o600 and info.st_nlink == 1
            assert archive.name == f"hermes-auto-{hashlib.sha256(archive.read_bytes()).hexdigest()}.tar.gz"
        return paths

    def contents(archive):
        with tarfile.open(archive, "r:gz") as data:
            return {item.name: data.extractfile(item).read() for item in data if item.isfile()}

    def expected():
        files = [skill / "SKILL.md"]
        if resource.exists():
            files.append(resource)
        return {path.relative_to(profile).as_posix(): path.read_bytes() for path in files}

    def saved(before):
        after = history()
        assert before < after
        archive, = after - before
        assert contents(archive) == expected()
        return archive

    def poll(hours):
        now = datetime.now(timezone.utc) + timedelta(hours=hours)
        assert not run_plugin_idle_tasks(idle_for_seconds=0, manager=manager, now=now)
        runs = run_plugin_idle_tasks(idle_for_seconds=301, manager=manager, now=now)
        task = runs["skillstore-backup:reconcile"]
        task.join(40)
        assert not task.is_alive()

    before = history()
    if phase == "initial":
        assert not before
        assert registry.get_entry("skillstore_backup_skills") is None
        (profile / "skills" / ".runtime-metadata").write_text("excluded fixture\n", encoding="utf-8")
        failed = tool("skill_manage", {"action": "create", "name": "invalid name", "content": "no"})
        assert failed.get("success") is False and not history()
        mutate(action="create", name=AUTO_SKILL,
               content=f"---\nname: {AUTO_SKILL}\ndescription: Native automatic test.\n---\nFirst text.\n")
        created = saved(before)
        write("First resource.\n")
        supported = saved({created})
        mutate(operations=[
            {"action": "patch", "name": AUTO_SKILL, "old_string": "First text.", "new_string": "Changed text."},
            {"action": "write_file", "name": AUTO_SKILL, "file_path": AUTO_RESOURCE, "file_content": "Changed resource.\n"},
        ])
        edited = saved({created, supported})
        write("Changed resource.\n")
        assert history() == {created, supported, edited}
    elif phase == "lose-receipt":
        assert len(before) == 3
        pending_response.touch(exist_ok=False)
        write("Committed without a receipt.\n")
        published = saved(before)
        dropped = json.loads(lost_response.read_text(encoding="utf-8"))
        assert dropped["created"] is True and Path(dropped["archive"]) == published
    elif phase == "reconcile-lost-receipt":
        assert len(before) == 4
        poll(0)
        assert history() == before
        assert any(contents(archive) == expected() for archive in before)
    elif phase == "outage":
        assert len(before) == 4
        backups.chmod(0o755)
        try:
            write("Saved while backups were offline.\n")
            assert resource.read_bytes() == b"Saved while backups were offline.\n"
            assert history() == before
        finally:
            backups.chmod(0o700)
    elif phase == "reconcile-outage":
        assert len(before) == 4
        poll(2)
        archive = saved(before)
        command = manager._cli_commands["skillstore-backup"]
        parser = argparse.ArgumentParser()
        command["setup_fn"](parser)
        invalid = parser.parse_args(["restore", archive.name, "--sha256", "0" * 64])
        try:
            command["handler_fn"](invalid)
        except SystemExit:
            assert not list(backups.glob("restored-*"))
        else:
            raise AssertionError("wrong-digest restore succeeded")
        digest = archive.name.removeprefix("hermes-auto-").removesuffix(".tar.gz")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            command["handler_fn"](parser.parse_args(["restore", archive.name, "--sha256", digest]))
        receipt = json.loads(output.getvalue())
        restored = Path(receipt["output"])
        assert restored.parent == backups
        assert receipt["sha256"] == digest and receipt["files"] == 2
        assert {path: (restored / path).read_bytes() for path in expected()} == expected()
        assert sorted(str(path.relative_to(restored)) for path in restored.rglob("*") if path.is_file()) == sorted(expected())
    elif phase == "reconcile-unchanged":
        assert len(before) == 5
        poll(4)
        assert history() == before
    elif phase == "restored-discovery":
        visible = tool("skills_list", {})
        assert AUTO_SKILL in {item["name"] for item in visible["skills"]}
        assert "Changed text." in tool("skill_view", {"name": AUTO_SKILL})["content"]
        assert tool("skill_view", {"name": AUTO_SKILL, "file_path": AUTO_RESOURCE})["content"] == "Saved while backups were offline.\n"
    else:
        raise AssertionError(phase)
    print(f"PASS: real Hermes automatic backup {phase}, {len(history())} retained archives", flush=True)


def run_automatic(root, candidate, binary, hermes, interpreter, env):
    root.mkdir(mode=0o700)
    home = root / "home"
    profile = home / ".hermes"
    plugins = profile / "plugins"
    plugins.mkdir(parents=True, mode=0o700)
    (profile / "skills").mkdir(mode=0o700)
    (root / "backups").mkdir(mode=0o700)
    shutil.copytree(candidate / "plugins/skillstore-backup", plugins / "skillstore-backup")
    # A test-only process drops one successful CLI receipt after atomic publication.
    # The actual plugin still invokes the packaged executable, even on this call.
    fault = root / "backup-cli"
    marker = shlex.quote(str(root / "lose-receipt"))
    payload = shlex.quote(str(root / "lost-receipt.json"))
    executable = shlex.quote(str(binary))
    fault.write_text(f"""#!/bin/sh
if [ "$1" = backup-hermes ] && [ "$4" = --if-changed-to ] && [ -f {marker} ]; then
    rm -- {marker}
    {executable} "$@" > {payload} || exit "$?"
    exit 75
fi
exec {executable} "$@"
""", encoding="utf-8")
    fault.chmod(0o700)
    (profile / "config.yaml").write_text(json.dumps({
        "plugins": {"enabled": ["skillstore-backup"], "entries": {"skillstore-backup": {"settings": {
            "executable": str(fault), "backup_dir": str(root / "backups"), "auto_backup": True,
        }}}},
    }), encoding="utf-8")
    phases = ("initial", "lose-receipt", "reconcile-lost-receipt", "outage", "reconcile-outage", "reconcile-unchanged")
    script = [str(interpreter), "-B", str(Path(__file__).resolve()), "--internal-automatic"]
    env = {**env, "HOME": str(home), "HERMES_HOME": str(profile), "PYTHONPATH": str(hermes)}
    for phase in phases:
        subprocess.run([*script, phase], cwd=hermes, env=env, check=True, timeout=90)
    restored, = (root / "backups").glob("restored-*")
    subprocess.run([*script, "restored-discovery"], cwd=hermes, env={**env, "HERMES_HOME": str(restored)},
                   check=True, timeout=90)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--candidate", required=True, type=Path, help="Unpacked native archive root")
    p.add_argument("--hermes-source", required=True, type=Path, help="Trusted Hermes source directory")
    p.add_argument("--hermes-python", required=True, type=Path, help="Hermes interpreter, with host dependencies")
    p.add_argument("--include-automatic", action="store_true", help="Exercise automatic backups using Hermes idle tasks")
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
        if args.include_automatic:
            run_automatic(root / "automatic", candidate, binary, hermes, interpreter, env)


if __name__ == "__main__":
    if sys.argv[1:] == ["--internal-plugin-test"]:
        qualify_plugin_host()
    elif len(sys.argv) == 3 and sys.argv[1] == "--internal-automatic":
        qualify_automatic(sys.argv[2])
    else:
        main()
