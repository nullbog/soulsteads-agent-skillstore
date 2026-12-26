"""Reviewer workspace contracts over a synthetic, local registry."""
from __future__ import annotations

import base64
import os
from contextlib import contextmanager
from threading import Thread

import pytest

from skillstore import package as pkg
from skillstore.errors import NotFound, PermissionDenied
from skillstore.remote import RemoteStore
from skillstore.server import add_token, make_server, revoke_tokens
from skillstore.store import LocalStore, make_actor


def bundle(body: str, name: str = 'review-sample') -> bytes:
    return pkg.pack({
        'SKILL.md': (
            f'---\nname: {name}\ndescription: Reviewer workspace fixture.\n---\n\n{body}\n'.encode(),
            False,
        ),
    })


@contextmanager
def running(root):
    with make_server(str(root), require_token_for_read=True, quiet=True) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f'http://127.0.0.1:{server.server_port}'
        finally:
            server.shutdown()
            thread.join(timeout=5)


def connect_in_browser(page, url, bearer):
    page.set_default_timeout(15_000)
    page.goto(url, wait_until='load')
    token = page.get_by_label('Skillstore access token', exact=True)
    token.fill(bearer)
    # Use the native keyboard submission path, which does not depend on the
    # Connect button's animation-frame stability under a loaded renderer.
    token.press('Enter')
    page.locator('#connect-panel').wait_for(state='hidden')
    assert page.locator('#token').input_value() == ''


def test_tracked_review_context_is_reviewer_scoped_and_compares_latest_release(tmp_path):
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    store.submit(bundle('Reviewed baseline.'), '1.0.0', make_actor('author'))
    store.review('review-sample', '1.0.0', 'approve', make_actor('reviewer'), 'Reviewed baseline.')
    reviewer_token = add_token(store.root, 'reviewer')
    reader_token = add_token(store.root, 'reader')
    author_token = add_token(store.root, 'agent-author', 'agent')

    with running(store.root) as url:
        author = RemoteStore(url, author_token)
        saved = author._call(
            'tracked_save',
            expected_revision=0,
            package_b64=base64.b64encode(bundle('Candidate addition.')).decode(),
        )
        submitted = author._call(
            'tracked_submit', name=saved['name'], revision=saved['revision'], version='1.1.0',
        )

        with pytest.raises(PermissionDenied):
            RemoteStore(url, reader_token)._call('tracked_review_context', id=submitted['id'])

        context = RemoteStore(url, reviewer_token)._call('tracked_review_context', id=submitted['id'])

    assert context['submission']['id'] == submitted['id']
    assert context['submission']['digest'] == submitted['digest']
    assert context['package']['digest'] == submitted['digest']
    assert context['package']['manifest']['SKILL.md']['size'] > 0
    assert context['package']['validation']['ok'] is True
    assert context['comparison']['base'] == {'version': '1.0.0', 'digest': store.release('review-sample', '1.0.0')['digest']}
    assert context['comparison']['diff']['modified'] == ['SKILL.md']
    assert 'Candidate addition.' in context['comparison']['diff']['diff']
    assert 'package_b64' not in context


def first_submission(url, agent_token):
    agent = RemoteStore(url, agent_token)
    archive = bundle('First submitted revision.', 'first-review')
    saved = agent._call('tracked_save', expected_revision=0, package_b64=base64.b64encode(archive).decode())
    ticket = agent._call('tracked_submit', name=saved['name'], revision=saved['revision'], version='1.0.0')
    return ticket


def test_first_review_context_distinguishes_absent_and_broken_catalog_entry(tmp_path):
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    reviewer_token = add_token(store.root, 'reviewer')
    agent_token = add_token(store.root, 'agent-author', 'agent')
    with running(store.root) as url:
        ticket = first_submission(url, agent_token)
        reviewer = RemoteStore(url, reviewer_token)
        context = reviewer._call('tracked_review_context', id=ticket['id'])
        assert context['comparison'] is None
        assert context['package']['digest'] == ticket['digest']
        assert context['package']['validation']['ok'] is True
        # A skill entry exists but its versions directory is missing. Do not
        # mistake the catalog failure for a skill that has never been published.
        (store.root / 'skills' / ticket['name']).mkdir()
        with pytest.raises(NotFound, match='no skill named'):
            reviewer._call('tracked_review_context', id=ticket['id'])


def test_browser_reviews_and_publishes_first_tracked_release(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    reviewer_token = add_token(store.root, 'reviewer')
    agent_token = add_token(store.root, 'agent-author', 'agent')
    with running(store.root) as url:
        ticket = first_submission(url, agent_token)
        reviewer = RemoteStore(url, reviewer_token)
        expected = reviewer._call('tracked_review_package', id=ticket['id'])
        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page()
            connect_in_browser(page, url, reviewer_token)
            page.get_by_role('button', name='Catalog release review', exact=True).click()
            page.get_by_role('button', name='Open agent review', exact=True).click()
            view = page.locator('#detail-content')
            browser_api.expect(view.get_by_role('heading', name='Package manifest')).to_be_visible(timeout=5000)
            browser_api.expect(view.get_by_text('SKILL.md', exact=False)).to_be_visible()
            browser_api.expect(view.get_by_text('No reviewed global release exists', exact=False)).to_be_visible()
            with page.expect_download() as downloaded:
                view.get_by_role('button', name='Download submitted package').click()
            download = downloaded.value
            assert download.suggested_filename == 'first-review-1.0.0.tar.gz'
            assert download.path().read_bytes() == base64.b64decode(expected['package_b64'])

            view.locator('summary', has_text='Approve and publish globally').click()
            form = view.locator('details[open]')
            form.get_by_label('Review note').fill('Reviewed the first submission.')
            form.get_by_label('Confirm this registry change').check()
            form.get_by_role('button', name='Approve and publish globally').click()
            browser_api.expect(page.locator('#status')).to_have_text('Review decision recorded.')
            browser_api.expect(page.get_by_role('heading', name='Agent submissions (0)')).to_be_visible()
            browser.close()

        release = reviewer.release('first-review', '1.0.0')
        assert release['status'] == 'reviewed'
        assert release['digest'] == ticket['digest']
        assert release['provenance']['origin'] == {'type': 'tracked_submission', 'id': ticket['id']}
        decided = reviewer._call('tracked_review_context', id=ticket['id'])['submission']
        assert decided['status'] == 'reviewed'
        assert decided['note'] == 'Reviewed the first submission.'


def test_browser_reviewer_administration_queue_context_and_fresh_write_authorization(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    store.submit(bundle('Reviewed global baseline.', 'global-review'), '1.0.0', make_actor('author'))
    store.review('global-review', '1.0.0', 'approve', make_actor('reviewer'), 'Reviewed baseline.')
    store.submit(bundle('Pending global candidate.', 'global-review'), '1.1.0', make_actor('author'))
    store.propose(bundle('Open proposal candidate.', 'global-review'), 'global-review', make_actor('contributor'), 'Improve it.')
    store.submit(bundle('Reviewed agent baseline.', 'agent-review'), '1.0.0', make_actor('author'))
    store.review('agent-review', '1.0.0', 'approve', make_actor('reviewer'), 'Reviewed baseline.')
    reviewer_token = add_token(store.root, 'reviewer')
    author_token = add_token(store.root, 'agent-author', 'agent')

    with running(store.root) as url:
        author = RemoteStore(url, author_token)
        saved = author._call(
            'tracked_save', expected_revision=0,
            package_b64=base64.b64encode(bundle('Candidate agent revision.', 'agent-review')).decode(),
        )
        author._call('tracked_submit', name=saved['name'], revision=saved['revision'], version='1.1.0')

        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page(viewport={'width': 1440, 'height': 900})
            connect_in_browser(page, url, reviewer_token)
            include_unreviewed = page.get_by_label('Include unreviewed')
            assert include_unreviewed.evaluate('input => input.parentElement.firstChild === input')

            administration = page.get_by_role('button', name='Catalog release review', exact=True)
            browser_api.expect(administration).to_be_visible()
            administration.click()
            browser_api.expect(administration).to_have_attribute('aria-pressed', 'true')
            browser_api.expect(page.get_by_role('heading', name='Catalog release review', exact=True)).to_be_visible()
            browser_api.expect(page.get_by_role('heading', name='Catalog releases (1)')).to_be_visible()
            browser_api.expect(page.get_by_role('heading', name='Open proposals (1)')).to_be_visible()
            browser_api.expect(page.get_by_role('heading', name='Agent submissions (1)')).to_be_visible()
            queue_columns = page.locator('.review-queue').evaluate_all('nodes => nodes.map(node => node.getBoundingClientRect().x)')
            assert queue_columns[0] < queue_columns[1] < queue_columns[2]
            assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
            page.set_viewport_size({'width': 390, 'height': 844})
            assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
            page.set_viewport_size({'width': 1440, 'height': 900})

            page.get_by_role('button', name='Open agent review', exact=True).click()
            browser_api.expect(page.locator('#detail-content')).to_contain_text('Immutable package review')
            browser_api.expect(page.locator('#detail-content')).to_contain_text('Candidate agent revision.')
            page.get_by_role('button', name='Close', exact=True).click()

            page.get_by_label('Search review queue').fill('agent-review')
            browser_api.expect(page.get_by_text('No catalog release matches this search.')).to_be_visible()
            browser_api.expect(page.get_by_role('heading', name='Agent submissions (1)')).to_be_visible()

            page.get_by_label('Search review queue').fill('global-review')
            page.get_by_role('button', name='Open release review', exact=True).click()
            page.locator('#detail-content summary', has_text='Approve release').click()
            page.set_viewport_size({'width': 390, 'height': 844})
            assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
            page.screenshot(path=str(tmp_path / 'reviewer-administration-mobile.png'), full_page=True)
            assert (tmp_path / 'reviewer-administration-mobile.png').read_bytes().startswith(b'\x89PNG')

            revoke_tokens(store.root, 'reviewer')
            form = page.locator('#detail-content details[open]')
            form.get_by_label('Confirm this registry change').check()
            form.get_by_role('button', name='Approve release').click()
            browser_api.expect(page.locator('#status')).to_have_text('Session ended. Connect again.')
            browser_api.expect(page.get_by_role('button', name='Connect', exact=True)).to_be_visible()
            browser_api.expect(administration).not_to_be_visible()
            assert store.release('global-review', '1.1.0')['status'] == 'pending'
            browser.close()


def test_browser_reviewer_administration_applies_each_decision_and_keeps_catalog_ordinary(tmp_path):
    """The dashboard is a reviewer surface, not a shortcut around registry policy."""
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    store.submit(bundle('Reviewed catalog baseline.', 'catalog-review'), '1.0.0', make_actor('author'))
    store.review('catalog-review', '1.0.0', 'approve', make_actor('reviewer'), 'Reviewed baseline.')
    store.submit(bundle('Pending catalog release.', 'catalog-review'), '1.1.0', make_actor('author'))
    proposal = store.propose(bundle('Accepted proposal change.', 'catalog-review'), 'catalog-review',
                             make_actor('contributor'), 'Clarify the fixture.')
    store.submit(bundle('Reviewed agent baseline.', 'agent-review'), '1.0.0', make_actor('author'))
    store.review('agent-review', '1.0.0', 'approve', make_actor('reviewer'), 'Reviewed baseline.')
    reviewer_token = add_token(store.root, 'reviewer')
    reader_token = add_token(store.root, 'reader')
    agent_token = add_token(store.root, 'agent-author', 'agent')

    with running(store.root) as url:
        reviewer = RemoteStore(url, reviewer_token)
        agent = RemoteStore(url, agent_token)
        saved = agent._call(
            'tracked_save', expected_revision=0,
            package_b64=base64.b64encode(bundle('Approved agent submission.', 'agent-review')).decode(),
        )
        submission = agent._call('tracked_submit', name=saved['name'], revision=saved['revision'], version='1.1.0')

        # The browser must not turn catalog access into review authority.
        with pytest.raises(PermissionDenied):
            RemoteStore(url).list_skills()
        with pytest.raises(PermissionDenied):
            RemoteStore(url, reader_token).review('catalog-review', '1.1.0', 'approve', note='Not authorised')
        with pytest.raises(PermissionDenied):
            agent._call('tracked_decide', id=submission['id'], decision='approve', note='Not authorised')

        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            reader_page = browser.new_page(viewport={'width': 1440, 'height': 900})
            connect_in_browser(reader_page, url, reader_token)
            browser_api.expect(reader_page.get_by_role('heading', name='Global skill catalog')).to_be_visible()
            browser_api.expect(reader_page.locator('[data-section="administration"]')).to_be_hidden()
            browser_api.expect(reader_page.locator('#status')).to_have_text('2 skills found.')
            assert not reader_page.get_by_label('Include unreviewed').is_checked()
            assert reader_page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
            reader_page.close()

            page = browser.new_page(viewport={'width': 1440, 'height': 900})
            connect_in_browser(page, url, reviewer_token)
            assert reviewer_token not in page.locator('body').inner_text()
            browser_api.expect(page.locator('#status')).to_have_text('2 skills found.')

            administration = page.get_by_role('button', name='Catalog release review', exact=True)
            administration.click()
            browser_api.expect(page.get_by_role('heading', name='Catalog releases (1)')).to_be_visible()
            browser_api.expect(page.get_by_role('heading', name='Open proposals (1)')).to_be_visible()
            browser_api.expect(page.get_by_role('heading', name='Agent submissions (1)')).to_be_visible()
            page.get_by_role('button', name='Verify registry integrity', exact=True).click()
            browser_api.expect(page.locator('#admin-integrity-result')).to_contain_text('"ok": true')
            browser_api.expect(page.get_by_text('Integrity verified:', exact=False)).to_be_visible()
            page.get_by_label('Audit subject filter').fill('catalog-review')
            page.get_by_label('Audit entry limit (1–100)').fill('2')
            page.get_by_role('button', name='Load audit entries', exact=True).click()
            browser_api.expect(page.locator('#admin-audit-result')).to_contain_text('catalog-review@')
            browser_api.expect(page.get_by_text('2 audit entries (limit 2).', exact=True)).to_be_visible()
            assert 'agent-review' not in page.locator('#admin-audit-result').inner_text()
            assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
            page.set_viewport_size({'width': 390, 'height': 844})
            assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
            page.set_viewport_size({'width': 1440, 'height': 900})

            def decide(summary, values, success='Registry updated.'):
                page.locator('#detail-content summary', has_text=summary).click()
                form = page.locator('#detail-content details[open]')
                for label, value in values.items():
                    form.get_by_label(label, exact=True).fill(value)
                form.get_by_label('Confirm this registry change', exact=True).check()
                form.get_by_role('button', name=summary, exact=True).click()
                browser_api.expect(page.locator('#status')).to_have_text(success)

            page.get_by_role('button', name='Open release review', exact=True).click()
            decide('Approve release', {'Review note': 'Approved from reviewer administration.'})
            release = reviewer.release('catalog-review', '1.1.0')
            assert release['status'] == 'reviewed'
            assert release['review']['reviewer'] == 'reviewer'
            assert release['review']['note'] == 'Approved from reviewer administration.'
            browser_api.expect(page.get_by_role('heading', name='Catalog releases (0)')).to_be_visible()

            page.get_by_role('button', name='Open proposal review', exact=True).click()
            decide('Accept and publish proposal', {
                'Release version': '1.2.0',
                'Changelog': 'Synthetic reviewed proposal.',
                'Review note': 'Proposal checked in the browser.',
            })
            decided_proposal = reviewer.proposal(proposal['id'])
            proposal_release = reviewer.release('catalog-review', '1.2.0')
            assert decided_proposal['status'] == 'accepted'
            assert decided_proposal['decision']['reviewer'] == 'reviewer'
            assert proposal_release['status'] == 'reviewed'
            assert proposal_release['provenance']['origin']['proposal_id'] == proposal['id']
            assert proposal_release['review']['note'] == 'Proposal checked in the browser.'
            browser_api.expect(page.get_by_role('heading', name='Open proposals (0)')).to_be_visible()

            page.get_by_role('button', name='Open agent review', exact=True).click()
            browser_api.expect(page.locator('#detail-content')).to_contain_text('Immutable package review')
            browser_api.expect(page.locator('#detail-content')).to_contain_text('Approved agent submission.')
            decide('Approve and publish globally', {'Review note': 'Agent submission checked in the browser.'},
                   success='Review decision recorded.')
            decided_submission = reviewer._call('tracked_review_context', id=submission['id'])['submission']
            agent_release = reviewer.release('agent-review', '1.1.0')
            assert decided_submission['status'] == 'reviewed'
            assert decided_submission['reviewer'] == 'reviewer'
            assert agent_release['status'] == 'reviewed'
            assert agent_release['provenance']['origin'] == {'type': 'tracked_submission', 'id': submission['id']}
            assert agent_release['review']['note'] == 'Agent submission checked in the browser.'
            browser_api.expect(page.get_by_role('heading', name='Agent submissions (0)')).to_be_visible()

            page.get_by_role('button', name='Global catalog', exact=True).click()
            browser_api.expect(page.locator('#status')).to_have_text('2 skills found.')
            browser_api.expect(page.get_by_text('Reviewed: 1.2.0', exact=True)).to_be_visible()
            browser_api.expect(page.get_by_text('Reviewed: 1.1.0', exact=True)).to_be_visible()
            page.get_by_label('Name or description').fill('agent-review')
            page.get_by_role('button', name='Apply filters', exact=True).click()
            browser_api.expect(page.locator('#status')).to_have_text('1 skills found.')
            browser_api.expect(page.get_by_role('heading', name='agent-review', exact=True)).to_be_visible()
            assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
            page.set_viewport_size({'width': 390, 'height': 844})
            assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
            browser.close()



def test_global_catalog_keeps_applied_filters_after_release_decisions(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    for name in ('shelf-approve', 'shelf-reject', 'shelf-pending', 'unrelated-reviewed'):
        store.submit(bundle('Catalog filter fixture.', name), '1.0.0', make_actor('author'))
    store.review('unrelated-reviewed', '1.0.0', 'approve', make_actor('reviewer'), 'Control.')
    reviewer_token = add_token(store.root, 'reviewer')

    with running(store.root) as url, browser_api.sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
        page = browser.new_page()
        connect_in_browser(page, url, reviewer_token)
        query = page.get_by_label('Name or description')
        unreviewed = page.get_by_label('Include unreviewed')
        query.fill('shelf')
        unreviewed.check()
        page.get_by_role('button', name='Apply filters').click()
        browser_api.expect(page.locator('#status')).to_have_text('3 skills found.')

        for name, decision in (('shelf-approve', 'Approve release'), ('shelf-reject', 'Reject release')):
            card = page.locator('article').filter(has_text=name)
            card.get_by_role('button', name='View skill').click()
            page.locator('#detail-content summary', has_text=decision).click()
            form = page.locator('#detail-content details[open]')
            form.get_by_label('Review note').fill('Checked this release.')
            form.get_by_label('Confirm this registry change').check()
            form.get_by_role('button', name=decision, exact=True).click()
            browser_api.expect(page.locator('#status')).to_have_text('Registry updated.')
            browser_api.expect(query).to_have_value('shelf')
            browser_api.expect(unreviewed).to_be_checked()
            browser_api.expect(page.locator('article').filter(has_text='shelf-pending')).to_be_visible()
            browser_api.expect(page.locator('article').filter(has_text='unrelated-reviewed')).to_have_count(0)
        browser.close()


def test_administration_search_and_counts_include_later_submission_pages(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    reviewer_token = add_token(store.root, 'reviewer')
    author_token = add_token(store.root, 'agent-author', 'agent')
    with running(store.root) as url:
        author, reviewer = RemoteStore(url, author_token), RemoteStore(url, reviewer_token)
        saved = author._call('tracked_save', expected_revision=0,
                             package_b64=base64.b64encode(bundle('Pagination fixture.')).decode())
        for n in range(201):
            author._call('tracked_submit', name=saved['name'], revision=saved['revision'], version=f'1.0.{n}')
        first_page = reviewer._call('tracked_reviews')
        assert len(first_page) == 200
        omitted, = reviewer._call('tracked_reviews', after_id=first_page[-1]['id'])
        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page()
            connect_in_browser(page, url, reviewer_token)
            def fail_refresh(route):
                route.fulfill(status=503, content_type='application/json', body='{}')

            page.route('**/rpc', fail_refresh)
            page.get_by_role('button', name='Catalog release review', exact=True).click()
            status = page.locator('#status')
            search = page.get_by_label('Search review queue')
            browser_api.expect(status).to_have_attribute('data-tone', 'error')
            failure = status.inner_text()
            search.fill('pagination')
            browser_api.expect(status).to_have_text(failure)
            browser_api.expect(page.get_by_role('heading', name='Agent submissions (0)', exact=True)).to_have_count(0)
            page.unroute('**/rpc', fail_refresh)
            search.fill('')
            page.get_by_role('button', name='Refresh queue').click()
            more = page.get_by_role('button', name='Load more agent submissions', exact=True)
            browser_api.expect(status).to_contain_text('Search and counts cover only loaded agent submissions.')
            browser_api.expect(page.get_by_role('heading', name='Agent submissions (200)', exact=True)).to_be_visible()
            search.fill(omitted['version'] + ' ' + omitted['name'])
            # Select the omitted item by its exact heading even when versions share a prefix.
            title = page.get_by_role('heading', name=f"{omitted['name']} {omitted['version']}", exact=True)
            browser_api.expect(title).to_have_count(0)
            page.route('**/rpc', fail_refresh)
            page.get_by_role('button', name='Refresh queue').click()
            browser_api.expect(status).to_have_attribute('data-tone', 'error')
            browser_api.expect(status).to_contain_text('Search and counts cover only loaded agent submissions.')
            page.unroute('**/rpc', fail_refresh)
            more.click()
            browser_api.expect(title).to_be_visible()
            search.press('Enter')
            browser_api.expect(title).to_be_visible()
            browser_api.expect(more).to_be_hidden()
            browser_api.expect(status).not_to_contain_text('only loaded')
            search.fill('')
            browser_api.expect(page.get_by_role('heading', name='Agent submissions (201)', exact=True)).to_be_visible()
            page.get_by_role('button', name='Refresh queue').click()
            browser_api.expect(page.get_by_role('heading', name='Agent submissions (200)', exact=True)).to_be_visible()
            browser_api.expect(more).to_be_visible()
            browser_api.expect(title).to_have_count(0)
            browser.close()


def test_browser_audit_subject_filter_stays_usable_at_tablet_widths(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    reviewer = add_token(store.root, 'reviewer')
    with running(store.root) as url, browser_api.sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
        try:
            page = browser.new_page(viewport={'width': 820, 'height': 844})
            page.goto(url)
            page.get_by_label('Skillstore access token').fill(reviewer)
            page.get_by_role('button', name='Connect', exact=True).click()
            page.get_by_role('button', name='Catalog release review', exact=True).click()
            subject = page.get_by_label('Audit subject filter')
            for width in (320, 761, 820, 1024, 1440):
                page.set_viewport_size({'width': width, 'height': 844})
                browser_api.expect(subject).to_be_visible()
                assert subject.bounding_box()['width'] >= 144, f'Audit subject is cramped at {width}px'
                assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')

            subject.fill('sample-skill')
            page.get_by_role('button', name='Load audit entries').click()
            browser_api.expect(page.get_by_text('0 audit entries (limit 25).')).to_be_visible()
        finally:
            browser.close()
