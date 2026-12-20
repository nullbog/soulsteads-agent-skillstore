"""Exercise bearer identity and the tracked → approved lifecycle over real HTTP."""
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
import subprocess
import sys
from threading import Thread

import pytest

from skillstore import package as pkg
from skillstore.errors import Conflict, NotFound, PermissionDenied, SkillstoreError, UsageError
from skillstore.remote import RemoteStore
from skillstore.server import add_token, make_server, revoke_tokens
from skillstore.store import LocalStore


def bundle(text, name='test-skill'):
    return pkg.pack({'SKILL.md': (f'---\nname: {name}\ndescription: Test fixture.\n---\n\n{text}\n'.encode(), False)})


@contextmanager
def running(root):
    with make_server(str(root), quiet=True) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f'http://127.0.0.1:{server.server_port}'
        finally:
            server.shutdown()
            thread.join(timeout=5)


def save(client, text, base=0, **params):
    return client._call('tracked_save', package_b64=base64.b64encode(bundle(text)).decode(),
                        expected_revision=base, **params)


def cli(store, *args, token=None):
    env = {**os.environ, 'SKILLSTORE_TOKEN': token or ''}
    result = subprocess.run([sys.executable, '-B', '-c', 'from skillstore.cli import main; raise SystemExit(main())',
                             '--store', str(store), *map(str, args)],
                            env=env, capture_output=True, text=True, timeout=10)
    assert result.returncode == 0, result.stderr
    return json.loads(result.stdout)


def test_guarded_submission_serializes_versions_and_preserves_old_tuples(tmp_path):
    root = tmp_path / 'registry'
    LocalStore.init(root, ['reviewer'])
    with running(root) as url:
        owner, peer, reviewer = (
            RemoteStore(url, add_token(root, name, role))
            for name, role in [('alpha', 'agent'), ('peer', 'agent'), ('reviewer', 'human')]
        )
        save(owner, 'First')
        save(owner, 'Second', base=1)
        save(owner, 'Third', base=2)
        save(peer, 'Other owner')

        def submit(client, revision, version, **params):
            return client._call('tracked_submit', name='test-skill', revision=revision, version=version, **params)

        def guarded(revision):
            try:
                return submit(owner, revision, '1.0.0', guard_version=True)
            except Conflict as error:
                assert error.details == {'reason': 'review-version-conflict'}
                return None

        with ThreadPoolExecutor(max_workers=2) as pool:
            original, = [ticket for ticket in pool.map(guarded, (1, 2)) if ticket]
        losing_revision = 3 - original['revision']
        other = submit(peer, 1, '1.0.0', guard_version=True)
        assert other['owner'] == 'peer' and other['id'] != original['id']
        with pytest.raises(PermissionDenied):
            submit(peer, 1, '1.0.0', guard_version=True, owner='alpha')
        with pytest.raises(UsageError, match='boolean'):
            submit(owner, losing_revision, '1.0.0', guard_version=1)
        with pytest.raises(NotFound):
            submit(owner, 4, '1.0.0', guard_version=True)

        legacy = submit(owner, losing_revision, '1.0.0')  # prior manual behavior
        assert legacy['id'] != original['id']
        assert guarded(losing_revision) == legacy
        reviewed = reviewer._call('tracked_decide', id=original['id'], decision='reject')
        assert guarded(original['revision']) == reviewed
        assert not guarded(3)
        assert {row['id'] for row in reviewer._call('tracked_reviews')} == {legacy['id'], other['id']}


@pytest.fixture
def populated_library(tmp_path, monkeypatch):
    root = tmp_path / 'registry'
    LocalStore.init(root, ['reviewer'])
    owner_token = add_token(root, 'alpha', 'agent')
    reviewer_token = add_token(root, 'reviewer')
    monkeypatch.setattr('skillstore.agent_library.now', lambda: '2026-01-01T00:00:00Z')
    with running(root) as url:
        owner = RemoteStore(url, owner_token)
        for i in range(201):
            name = f'skill-{i:03}'
            owner._call('tracked_save', expected_revision=0,
                        package_b64=base64.b64encode(bundle(name, name)).decode())
            owner._call('tracked_submit', name=name, revision=1, version='1.0.0')
        for base in range(1, 201):
            owner._call('tracked_save', expected_revision=base,
                        package_b64=base64.b64encode(bundle(f'Revision {base + 1}', 'skill-000')).decode())
        yield url, owner_token, reviewer_token


def test_tracked_skill_list_has_bounded_continuation(populated_library):
    url, token, reviewer_token = populated_library
    owner = RemoteStore(url, token)
    first = owner._call('tracked_list')
    assert [row['name'] for row in first] == [f'skill-{i:03}' for i in range(200)]
    assert first[0]['revision'] == 201
    rest = owner._call('tracked_list', after_name=first[-1]['name'])
    assert [row['name'] for row in rest] == ['skill-200']
    assert cli(url, 'tracked', 'list', '--after-name', first[-1]['name'], token=token) == rest
    assert owner._call('tracked_list', after_name=rest[-1]['name']) == []
    with pytest.raises(UsageError, match='invalid skill name'):
        owner._call('tracked_list', after_name='not a skill name')
    with pytest.raises(PermissionDenied):
        RemoteStore(url, reviewer_token)._call('tracked_list', owner='alpha', after_name='skill-199')


def test_tracked_review_cursor_handles_timestamp_ties_and_decisions(populated_library):
    url, owner_token, token = populated_library
    reviewer = RemoteStore(url, token)
    first = reviewer._call('tracked_reviews')
    ids = [row['id'] for row in first]
    assert len(ids) == 200 and ids == sorted(set(ids))
    reviewer._call('tracked_decide', id=ids[-1], decision='reject')
    rest = reviewer._call('tracked_reviews', after_id=ids[-1])
    assert len(rest) == 1 and rest[0]['id'] > ids[-1]
    assert cli(url, 'tracked', 'reviews', '--after-id', ids[-1], token=token) == rest
    assert reviewer._call('tracked_reviews', after_id=rest[0]['id']) == []
    with pytest.raises(UsageError, match='invalid review ID'):
        reviewer._call('tracked_reviews', after_id='invalid')
    with pytest.raises(PermissionDenied):
        RemoteStore(url, owner_token)._call('tracked_reviews', after_id=ids[-1])


def test_browser_can_reach_all_tracked_pages(populated_library):
    browser_api = pytest.importorskip('playwright.sync_api')
    url, owner_token, reviewer_token = populated_library
    expect = browser_api.expect
    with browser_api.sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
        page = browser.new_page()
        page.set_default_timeout(5000)
        page.goto(url)

        def connect(token):
            page.get_by_label('Skillstore access token').fill(token)
            page.get_by_role('button', name='Connect', exact=True).click()

        connect(owner_token)
        page.locator('[data-section="tracked"]').click()
        skills = page.locator('#view h3')
        expect(skills).to_have_count(200)
        more_skills = page.get_by_role('button', name='Load more skills', exact=True)
        more_skills.click()
        expect(skills).to_have_count(201)
        expect(skills.last).to_have_text('skill-200')
        expect(more_skills).to_have_count(0)

        card = page.locator('article').filter(has=page.get_by_role('heading', name='skill-000', exact=True))
        card.get_by_role('button', name='Show revisions').click()
        revisions = card.get_by_role('heading', level=4)
        expect(revisions).to_have_count(200)
        expect(revisions.last).to_have_text('Revision 2')
        older = card.get_by_role('button', name='Load older revisions', exact=True)
        older.click()
        expect(revisions).to_have_count(201)
        expect(revisions.last).to_have_text('Revision 1')
        expect(older).to_have_count(0)
        with page.expect_download() as download:
            card.get_by_role('button', name='Download revision').last.click()
        assert pkg.unpack(download.value.path().read_bytes()) == pkg.unpack(bundle('skill-000', 'skill-000'))

        page.get_by_role('button', name='Disconnect', exact=True).click()
        connect(reviewer_token)
        page.locator('[data-section="tracked-review"]').click()
        expect(page.locator('#view article')).to_have_count(200)
        more_reviews = page.get_by_role('button', name='Load more submissions', exact=True)
        more_reviews.click()
        expect(page.locator('#view article')).to_have_count(201)
        expect(more_reviews).to_have_count(0)
        browser.close()


def test_save_and_restore_immutable_revisions(tmp_path):
    root = tmp_path / 'registry'
    LocalStore.init(root)
    token = add_token(root, 'alpha', 'agent')
    with running(root) as url:
        client = RemoteStore(url, token)
        assert client._call('tracked_list') == []
        assert save(client, 'first')['revision'] == 1
        assert save(client, 'second', 1)['revision'] == 2
        with pytest.raises(Conflict):
            save(client, 'stale', 1)
    with running(root) as url:
        client = RemoteStore(url, token)
        assert [r['revision'] for r in client._call('tracked_history', name='test-skill')] == [2, 1]
        old = client._call('tracked_package', name='test-skill', revision=1)['package_b64']
        assert pkg.unpack(base64.b64decode(old)) == pkg.unpack(bundle('first'))
        assert client.list_skills(include_unreviewed=True) == []


def test_operator_can_manage_other_agents_but_reviewer_cannot(tmp_path):
    root = tmp_path / 'registry'
    LocalStore.init(root, ['reviewer'])
    owner_key = add_token(root, 'alpha', 'agent')
    peer_key = add_token(root, 'beta', 'agent')
    reviewer_key = add_token(root, 'reviewer')
    operator_key = add_token(root, 'operator', tracked_operator=True)
    with running(root) as url:
        owner, peer, reviewer, operator, anon = [RemoteStore(url, key) for key in
                                                (owner_key, peer_key, reviewer_key, operator_key, None)]
        assert save(owner, 'private first')['owner'] == 'alpha'
        assert save(peer, 'independent same-name skill')['owner'] == 'beta'
        assert operator._call('tracked_owners') == ['alpha', 'beta']
        assert operator._call('tracked_access') == {'own': False, 'operate': True, 'review': False}
        assert reviewer._call('tracked_access') == {'own': False, 'operate': False, 'review': True}
        assert peer._call('tracked_access') == {'own': True, 'operate': False, 'review': False}
        assert operator._call('tracked_list', owner='alpha')[0]['revision'] == 1
        assert save(operator, 'operator revision', 1, owner='alpha')['saved_by'] == 'operator'
        assert owner._call('tracked_list')[0]['revision'] == 2
        assert peer._call('tracked_list')[0]['revision'] == 1
        for unauthorized in (peer, reviewer, anon):
            with pytest.raises(PermissionDenied):
                unauthorized._call('tracked_history', owner='alpha', name='test-skill')
            with pytest.raises(PermissionDenied):
                unauthorized._call('tracked_package', owner='alpha', name='test-skill', revision=1)
            with pytest.raises(PermissionDenied):
                save(unauthorized, 'not authorized', 2, owner='alpha')
        assert revoke_tokens(root, 'operator') == 1
        with pytest.raises(PermissionDenied):
            operator._call('tracked_list', owner='alpha')


def test_tracked_owners_has_bounded_continuation(tmp_path):
    root = tmp_path / 'registry'
    LocalStore.init(root)
    operator_key = add_token(root, 'operator', tracked_operator=True)
    with running(root) as url:
        operator = RemoteStore(url, operator_key)
        library = __import__('skillstore.agent_library', fromlist=['AgentLibrary']).AgentLibrary
        store = LocalStore(root)
        actor = {'authenticated': True, 'kind': 'human', 'actor': 'operator', 'tracked_operator': True}
        owners = library(store, actor)
        with owners._db(write=True) as db:
            db.executemany('INSERT INTO revisions VALUES (?, ?, 1, ?, ?, ?, ?, ?)',
                [(f'qa-agent-{i:03}', 'demo', str(i), '', 'operator', '2026-01-01T00:00:00Z', b'x')
                 for i in range(1, 202)])
        first = operator._call('tracked_owners')
        assert first == [f'qa-agent-{i:03}' for i in range(1, 201)]
        second = operator._call('tracked_owners', after_owner=first[-1])
        assert second == ['qa-agent-201']
        assert operator._call('tracked_owners', after_owner=second[-1]) == []
        with pytest.raises(UsageError, match='agent/actor ID must'):
            operator._call('tracked_owners', after_owner='not a valid ID')


def test_submit_pins_a_revision_and_only_review_publishes_it(tmp_path):
    root = tmp_path / 'registry'
    LocalStore.init(root, ['reviewer', 'operator'])
    with running(root) as url:
        owner = RemoteStore(url, add_token(root, 'alpha', 'agent'))
        operator = RemoteStore(url, add_token(root, 'operator', tracked_operator=True))
        reviewer = RemoteStore(url, add_token(root, 'reviewer'))
        peer = RemoteStore(url, add_token(root, 'beta', 'agent'))
        save(owner, 'to approve')
        assert reviewer._call('tracked_reviews') == []
        submitted = operator._call('tracked_submit', owner='alpha', name='test-skill', revision=1,
                                   version='1.0.0')
        ticket = submitted['id']
        save(owner, 'still private', 1)
        assert peer.list_skills(include_unreviewed=True) == []
        with pytest.raises(NotFound):
            peer.package('test-skill', '1.0.0')
        with pytest.raises(PermissionDenied):
            peer._call('tracked_review_package', id=ticket)
        with pytest.raises(PermissionDenied):
            operator._call('tracked_decide', id=ticket, decision='approve')
        assert reviewer._call('tracked_reviews')[0]['digest'] == submitted['digest']
        review_bytes = reviewer._call('tracked_review_package', id=ticket)['package_b64']
        assert pkg.unpack(base64.b64decode(review_bytes)) == pkg.unpack(bundle('to approve'))
        assert reviewer._call('tracked_decide', id=ticket, decision='approve')['status'] == 'reviewed'
        assert reviewer._call('tracked_reviews') == []
        assert peer.list_skills()[0]['latest_reviewed'] == '1.0.0'
        assert pkg.unpack(peer.package('test-skill', '1.0.0')) == pkg.unpack(bundle('to approve'))
        assert owner._call('tracked_list')[0]['revision'] == 2


def test_cli_token_grant_and_operator_updates(tmp_path):
    root = tmp_path / 'registry'
    LocalStore.init(root)
    key = tmp_path / 'operator.key'
    content = tmp_path / 'test-skill'
    pkg.write_tree(pkg.unpack(bundle('operator saved this')), content)


    cli(root, 'token', 'operator', '--token-file', key, '--tracked-operator')
    assert key.stat().st_mode & 0o777 == 0o600
    token = key.read_text().strip()
    with running(root) as url:
        saved = cli(url, 'tracked', 'save', content, '--owner', 'alpha', '--expected-revision', 0, token=token)
        assert saved['revision'] == 1 and saved['saved_by'] == 'operator' and saved['owner'] == 'alpha'
        output = tmp_path / 'recovered.tar.gz'
        cli(url, 'tracked', 'get', 'test-skill', 1, output, '--owner', 'alpha', token=token)
        assert pkg.unpack(output.read_bytes()) == pkg.read_tree(content)


def test_retries_approval_after_publication_without_losing_audit(tmp_path, monkeypatch):
    root = tmp_path / 'registry'
    LocalStore.init(root, ['reviewer'])
    original = LocalStore._audit
    failed = False

    def audit(store, actor, action, subject, details=None, event_id=None):
        nonlocal failed
        if action == 'version.approved' and not failed:
            failed = True
            raise OSError('fixture interrupted the audit after publication')
        return original(store, actor, action, subject, details, event_id)

    monkeypatch.setattr(LocalStore, '_audit', audit)
    with running(root) as url:
        owner = RemoteStore(url, add_token(root, 'alpha', 'agent'))
        reviewer = RemoteStore(url, add_token(root, 'reviewer'))
        save(owner, 'immutable package')
        ticket = owner._call('tracked_submit', name='test-skill', revision=1, version='1.0.0')['id']
        with pytest.raises(SkillstoreError, match='internal server error'):
            reviewer._call('tracked_decide', id=ticket, decision='approve')
        assert reviewer.release('test-skill', '1.0.0')['status'] == 'reviewed'
        with pytest.raises(Conflict):
            reviewer._call('tracked_decide', id=ticket, decision='reject')
        for _ in range(2):
            assert reviewer._call('tracked_decide', id=ticket, decision='approve')['status'] == 'reviewed'
        assert len([event for event in reviewer.audit() if event['action'] == 'version.approved']) == 1
