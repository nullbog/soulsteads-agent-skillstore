from pathlib import Path
import sys
import tomllib

import pytest

from skillstore import __version__, cli


def test_v020_declares_canonical_console_script_and_compatibility_alias():
    pyproject = Path(__file__).resolve().parents[1] / "pyproject.toml"
    metadata = tomllib.loads(pyproject.read_text(encoding="utf-8"))

    assert metadata["project"]["version"] == __version__ == "0.3.0"
    assert metadata["project"]["scripts"] == {
        "soulsteads-skillstore": "skillstore.cli:main",
        "skillstore": "skillstore.cli:main",
    }


def test_sdist_excludes_github_workflows():
    pyproject = Path(__file__).resolve().parents[1] / "pyproject.toml"
    metadata = tomllib.loads(pyproject.read_text(encoding="utf-8"))

    assert "/.github" in metadata["tool"]["hatch"]["build"]["targets"]["sdist"]["exclude"]


@pytest.mark.parametrize("command", ["soulsteads-skillstore", "skillstore"])
def test_cli_version_does_not_require_store_or_execute(command, monkeypatch, capsys, tmp_path):
    missing_store = tmp_path / "missing-registry"
    monkeypatch.setenv("SKILLSTORE_STORE", str(missing_store))
    monkeypatch.delenv("SKILLSTORE_TOKEN", raising=False)
    monkeypatch.setattr(sys, "argv", [command, "--version"])
    monkeypatch.setattr(cli, "execute", lambda _: pytest.fail("version must not execute a command"))

    with pytest.raises(SystemExit) as outcome:
        cli.main()

    assert outcome.value.code == 0
    assert capsys.readouterr() == (f"soulsteads-skillstore {__version__}\n", "")
    assert not missing_store.exists()
