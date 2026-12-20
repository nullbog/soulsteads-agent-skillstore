import argparse
import errno
import gzip
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
from types import ModuleType

import pytest


ROOT = Path(__file__).resolve().parents[1]


class Context:
    def __init__(self, settings):
        self.settings = settings
        self.hooks = {}
        self.tasks = {}
        self.tools = []

    def get_config(self, key, default=None):
        return self.settings.get(key, default)

    def register_cli_command(self, **spec):
        self.parser = argparse.ArgumentParser(prog=spec['name'])
        spec['setup_fn'](self.parser)
        self.cli = spec['handler_fn']

    def register_tool(self, **spec):
        self.tools.append(spec)

    def register_hook(self, name, handler):
        self.hooks[name] = handler

    def register_idle_task(self, name, handler, **settings):
        self.tasks[name] = handler, settings


@pytest.fixture
def setup_plugin(tmp_path, monkeypatch):
    profile = tmp_path / 'profile'
    skill_dir = profile / 'skills' / 'category' / 'fixture'
    skill_dir.mkdir(parents=True)
    (skill_dir / 'SKILL.md').write_bytes(b'initial\n')
    (profile / 'auth.json').write_text('must not be archived')
    backup_dir = tmp_path / 'backups'
    backup_dir.mkdir(mode=0o700)
    executable = tmp_path / 'skillstore'
    executable.write_text(f'#!{sys.executable}\nimport os, sys\n'
                          'assert "SKILLSTORE_TOKEN" not in os.environ\n'
                          f'sys.path.insert(0, {str(ROOT / "src")!r})\n'
                          'from skillstore.cli import main\nraise SystemExit(main())\n')
    executable.chmod(0o700)
    monkeypatch.setenv('SKILLSTORE_TOKEN', 'synthetic-token-not-for-child')
    hermes = ModuleType('hermes_constants')
    setattr(hermes, 'get_hermes_home', lambda: profile)
    monkeypatch.setitem(sys.modules, 'hermes_constants', hermes)
    spec = importlib.util.spec_from_file_location('skillstore_backup_plugin', ROOT / 'plugins/skillstore-backup/__init__.py')
    assert spec is not None and spec.loader is not None
    plugin = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(plugin)
    return plugin, profile, skill_dir, backup_dir, {'executable': str(executable), 'backup_dir': str(backup_dir)}


def archives(directory):
    return set(directory.glob('hermes-auto-*.tar.gz'))


def test_automatic_backup_is_separate_from_manual_and_model_tool(setup_plugin):
    plugin, _, _, dest, settings = setup_plugin
    for config in ({}, {'auto_backup': 'true'}, {'agent_backup': True}):
        ctx = Context({**settings, **config})
        plugin.register(ctx)
        assert not ctx.hooks and not ctx.tasks
    assert not list(dest.iterdir())
    ctx = Context({**settings, 'auto_backup': True})
    plugin.register(ctx)
    assert set(ctx.hooks) == {'post_tool_call', 'post_curator_run'}
    assert not ctx.tools
    assert not list(dest.iterdir())


def test_settled_tool_results_archive_exact_bytes_and_skip_failures(setup_plugin):
    plugin, _, skill, dest, settings = setup_plugin
    ctx = Context({**settings, 'auto_backup': True})
    plugin.register(ctx)
    post = ctx.hooks['post_tool_call']
    for name, result, status in [
        ('skill_manage', '{"success": false}', 'error'),
        ('skill_manage', '{"success": true, "staged": true}', 'ok'),
        ('skill_manage', '{"success": 1}', 'ok'),
        ('skill_manage', '{"success": true}', 'error'),
        ('skill_manage', 'not json', 'ok'),
        ('skill_view', '{"success": true}', 'ok'),
    ]:
        post(tool_name=name, result=result, status=status)
        assert not list(dest.iterdir())
    support = skill / 'references'
    support.mkdir()
    (support / 'example.txt').write_bytes(b'support\x00bytes')
    post(tool_name='skill_manage', result='{"success": true, "operations_applied": 2}', status='ok')
    first, = archives(dest)
    with tarfile.open(first) as saved:
        assert set(saved.getnames()) == {
            'skills', 'skills/category', 'skills/category/fixture', 'skills/category/fixture/SKILL.md',
            'skills/category/fixture/references', 'skills/category/fixture/references/example.txt',
        }
        saved_support = saved.extractfile('skills/category/fixture/references/example.txt')
        assert saved_support is not None and saved_support.read() == b'support\x00bytes'
    (support / 'example.txt').unlink()
    post(tool_name='skill_manage', result='{"success": true}', status='ok')
    second, = archives(dest) - {first}
    with tarfile.open(second) as saved:
        assert 'skills/category/fixture/references/example.txt' not in saved.getnames()
    assert first.is_file()


def test_idle_and_curator_reconcile_without_duplicate_archives_across_restart(setup_plugin, capsys):
    plugin, profile, skill, dest, settings = setup_plugin
    ctx = Context({**settings, 'auto_backup': True})
    plugin.register(ctx)
    curator = ctx.hooks['post_curator_run']
    curator(dry_run=True)
    assert not list(dest.iterdir())
    task, cadence = ctx.tasks['reconcile']
    assert cadence['first_run'] == 'immediate'
    assert task(None) == 'Created a private skills backup.'
    first, = archives(dest)
    assert first.stat().st_mode & 0o777 == 0o600
    # Restarts, timestamp-only changes, and Hermes runtime bookkeeping aren't revisions.
    restarted = Context(ctx.settings)
    plugin.register(restarted)
    os.utime(skill / 'SKILL.md', (1, 1))
    (profile / 'skills' / '.usage.json').write_text('runtime metadata')
    assert restarted.tasks['reconcile'][0](None) == 'Private skills backup is unchanged.'
    assert list(dest.iterdir()) == [first]
    (skill / 'SKILL.md').write_bytes(b'edited directly\n')
    assert restarted.tasks['reconcile'][0](None) == 'Created a private skills backup.'
    second, = archives(dest) - {first}
    (skill / 'SKILL.md').write_bytes(b'edited by Curator\n')
    curator(dry_run=False)
    third, = archives(dest) - {first, second}
    assert len(list(dest.iterdir())) == 3
    digest = third.name.removeprefix('hermes-auto-').removesuffix('.tar.gz')
    ctx.cli(ctx.parser.parse_args(['restore', third.name, '--sha256', digest]))
    receipt = json.loads(capsys.readouterr().out)
    assert (Path(receipt['skills']) / 'category/fixture/SKILL.md').read_bytes() == b'edited by Curator\n'
    assert not (Path(receipt['skills']) / '.usage.json').exists()


def test_backup_failures_log_without_changing_tool_result_and_retry(setup_plugin, caplog):
    plugin, _, _, dest, settings = setup_plugin
    ctx = Context({**settings, 'auto_backup': True})
    plugin.register(ctx)
    dest.chmod(0o755)
    assert ctx.hooks['post_tool_call'](tool_name='skill_manage', result='{"success": true}', status='ok') is None
    assert 'Automatic Skillstore backup failed' in caplog.text
    assert not list(dest.iterdir())
    with pytest.raises(ValueError, match='Automatic Skillstore backup failed'):
        ctx.tasks['reconcile'][0](None)
    dest.chmod(0o700)
    assert ctx.tasks['reconcile'][0](None) == 'Created a private skills backup.'
    assert len(archives(dest)) == 1


def test_concurrent_writers_reuse_one_verified_archive(setup_plugin):
    _, profile, _, dest, settings = setup_plugin
    argv = [settings['executable'], 'backup-hermes', '--profile-root', str(profile), '--if-changed-to', str(dest)]
    env = {k: v for k, v in os.environ.items() if k != 'SKILLSTORE_TOKEN'}
    with (subprocess.Popen(argv, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as first,
          subprocess.Popen(argv, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as second):
        results = []
        for child in (first, second):
            stdout, stderr = child.communicate(timeout=30)
            assert child.returncode == 0, stderr
            results.append(json.loads(stdout))
    assert sorted(r['created'] for r in results) == [False, True]
    archive, = list(dest.iterdir())
    assert {r['archive'] for r in results} == {str(archive)}
    assert len({r['sha256'] for r in results}) == 1


@pytest.mark.parametrize(('failure_call', 'code'), [(1, errno.ENOSPC), (2, errno.EDQUOT)])
def test_automatic_backup_publishes_when_comparison_scratch_fills(setup_plugin, monkeypatch,
                                                                 failure_call, code):
    from skillstore import backup
    from skillstore.restore import restore_hermes

    _, profile, skill, dest, _ = setup_plugin
    original = backup.backup_hermes_if_changed(str(profile), str(dest))
    archive = Path(original['archive'])
    encoded = gzip.compress(gzip.decompress(archive.read_bytes()), mtime=1)
    digest = hashlib.sha256(encoded).hexdigest()
    alternate = archive.with_name(f'hermes-auto-{digest}.tar.gz')
    archive.rename(alternate)
    alternate.write_bytes(encoded)
    resource = skill / 'asset.bin'
    resource.write_bytes(b'edited')

    inspect = backup._backup_inventory
    calls = 0

    def fill_scratch(raw, scratch):
        nonlocal calls
        calls += 1
        if calls == failure_call:
            scratch.write(b'partial expansion')
            raise OSError(code, os.strerror(code))
        return inspect(raw, scratch)

    monkeypatch.setattr(backup, '_backup_inventory', fill_scratch)
    saved = backup.backup_hermes_if_changed(str(profile), str(dest))
    assert calls == failure_call
    assert saved['created']
    assert alternate.read_bytes() == encoded
    assert set(dest.iterdir()) == {alternate, Path(saved['archive'])}
    assert backup.backup_hermes_if_changed(str(profile), str(dest)) == dict(saved, created=False)
    assert calls == failure_call
    restored = profile.parent / 'restored'
    restore_hermes(saved['archive'], saved['sha256'], str(restored))
    assert (restored / 'skills/category/fixture/asset.bin').read_bytes() == b'edited'


def test_corrupt_automatic_archive_is_not_reused_or_replaced_and_partials_are_bounded(setup_plugin):
    from skillstore.backup import backup_hermes_if_changed

    _, profile, _, dest, _ = setup_plugin
    receipt = backup_hermes_if_changed(str(profile), str(dest))
    final = Path(receipt['archive'])
    sentinel = b'x' * final.stat().st_size
    final.write_bytes(sentinel)
    for _ in range(3):
        with pytest.raises(ValueError, match='existing automatic backup failed verification'):
            backup_hermes_if_changed(str(profile), str(dest))
    assert len(list(dest.glob('.skillstore-auto-backup-*.partial'))) == 3
    with pytest.raises(ValueError, match='inspect retained automatic backup partials'):
        backup_hermes_if_changed(str(profile), str(dest))
    assert len(list(dest.iterdir())) == 4
    assert final.read_bytes() == sentinel


def test_interrupted_publication_needs_no_partial_alias_cleanup(setup_plugin):
    from skillstore.backup import backup_hermes_if_changed
    from skillstore.restore import restore_hermes

    _, profile, skill, dest, _ = setup_plugin
    # Exit the child immediately after the real filesystem call installs the
    # final name, before it can do cleanup, fsync the directory, or return JSON.
    child = subprocess.run([sys.executable, '-c', '''
import os
import sys
from skillstore import _submit


def exit_after_publish(call):
    def publish(*args, **kwargs):
        call(*args, **kwargs)
        os._exit(73)
    return publish


os.link = exit_after_publish(os.link)
_submit.rename_noreplace = exit_after_publish(_submit.rename_noreplace)
from skillstore.backup import backup_hermes_if_changed
backup_hermes_if_changed(*sys.argv[1:])
''', str(profile), str(dest)], capture_output=True, timeout=30, check=False)
    assert child.returncode == 73, child.stderr
    assert not child.stdout
    final, = archives(dest)
    original = final.read_bytes()
    digest = hashlib.sha256(original).hexdigest()
    assert final.name == f'hermes-auto-{digest}.tar.gz'
    assert final.stat().st_nlink == 1
    assert set(dest.iterdir()) == {final}

    # A fresh attempt reuses exactly the published bytes, without manual work.
    retry = backup_hermes_if_changed(str(profile), str(dest))
    assert retry == {'archive': str(final), 'sha256': digest, 'files': 1, 'created': False}
    assert set(dest.iterdir()) == {final}
    assert final.read_bytes() == original
    restored = Path(restore_hermes(str(final), digest, str(dest / 'recovered'))['skills'])
    assert (restored / 'category/fixture/SKILL.md').read_bytes() == (skill / 'SKILL.md').read_bytes()


def test_legacy_archive_with_moved_staging_alias_stays_blocked_until_verified_unlink(setup_plugin):
    from skillstore.backup import backup_hermes_if_changed

    _, profile, _, dest, _ = setup_plugin
    saved = backup_hermes_if_changed(str(profile), str(dest))
    final = Path(saved['archive'])
    partial = dest / '.skillstore-auto-backup-interrupted.partial'
    os.link(final, partial)
    quarantine = dest / 'quarantine'
    quarantine.mkdir(mode=0o700)
    alias = partial.rename(quarantine / partial.name)
    with pytest.raises(ValueError, match='existing automatic backup failed verification'):
        backup_hermes_if_changed(str(profile), str(dest))
    # Moving a name on this filesystem did not remove a link. Verify the
    # identity and intact content before removing only the extra alias.
    assert final.samefile(alias) and final.stat().st_nlink == 2
    assert hashlib.sha256(final.read_bytes()).hexdigest() == saved['sha256']
    alias.unlink()
    assert final.stat().st_nlink == 1
    assert backup_hermes_if_changed(str(profile), str(dest)) == {**saved, 'created': False}


def test_automatic_backup_refuses_nonatomic_fallback(setup_plugin, monkeypatch):
    from skillstore import backup
    from skillstore._submit import AtomicPublishUnavailable

    _, profile, _, dest, _ = setup_plugin

    def unavailable(*_args):
        raise AtomicPublishUnavailable('exclusive rename is unavailable')

    monkeypatch.setattr(backup, 'rename_noreplace', unavailable, raising=False)
    with pytest.raises(AtomicPublishUnavailable, match='exclusive rename is unavailable'):
        backup.backup_hermes_if_changed(str(profile), str(dest))
    assert not archives(dest)
    partial, = dest.iterdir()
    assert partial.name.startswith('.skillstore-auto-backup-') and partial.name.endswith('.partial')
    assert partial.stat().st_mode & 0o777 == 0o600
