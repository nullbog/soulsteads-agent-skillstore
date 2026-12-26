"""Browser regressions for private Agent skills library behavior."""
import base64
import os
from threading import Thread

import pytest

from skillstore import package as pkg
from skillstore.remote import RemoteStore
from skillstore.server import add_token, make_server, revoke_tokens
from skillstore.store import LocalStore


def archive(text, name='private-demo'):
    return pkg.pack({'SKILL.md': (
        f'---\nname: {name}\ndescription: Private fixture.\n---\n\n{text}\n'.encode(), False)})


@pytest.fixture
def library_site(tmp_path):
    pytest.importorskip('playwright.sync_api')
    root = tmp_path / 'registry'
    LocalStore.init(root, reviewers=['qa-reviewer'])
    token = add_token(root, 'qa-agent', 'agent')
    with make_server(str(root), quiet=True) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            url = f'http://127.0.0.1:{server.server_port}'
            client = RemoteStore(url, token)
            client._call('tracked_save', expected_revision=0,
                         package_b64=base64.b64encode(archive('revision one')).decode())
            yield url, token, client
        finally:
            server.shutdown()
            thread.join(timeout=5)


def open_library(pw, url, token, init_script=None, wait_skill=True):
    browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
    page = browser.new_page()
    page.set_default_timeout(8000)
    if init_script:
        page.add_init_script(init_script)
    page.goto(url)
    page.get_by_label('Skillstore access token').fill(token)
    page.get_by_role('button', name='Connect', exact=True).click()
    page.locator('[data-section="tracked"]').click()
    if wait_skill:
        page.get_by_role('heading', name='private-demo', exact=True).wait_for()
    return browser, page


def skill_card(page):
    return page.locator('article').filter(has=page.get_by_role('heading', name='private-demo', exact=True))


def upload_update(page, content):
    page.get_by_role('button', name='Use current revision for update').click()
    page.get_by_label('Skill package (.tar.gz)').set_input_files({
        'name': 'private-demo.tar.gz', 'mimeType': 'application/gzip', 'buffer': archive(content),
    })
    page.get_by_role('button', name='Save private revision', exact=True).click()


def open_review_request(page, revision):
    card = skill_card(page)
    card.get_by_role('button', name='Show revisions').press('Enter')
    row = card.locator('section.release').filter(
        has=page.get_by_role('heading', name=f'Revision {revision}', exact=True))
    row.locator('summary').filter(has_text='Submit for global review').press('Enter')
    return row.locator('.tracked-submit')


def send_review_request(form, version):
    form.get_by_label('Global version').fill(version)
    form.get_by_label('Confirm this registry change').press('Space')
    form.get_by_role('button', name='Submit for global review').press('Enter')


def test_owner_review_feedback_is_visible_and_tracks_confirmed_state(library_site, tmp_path):
    from playwright.sync_api import expect, sync_playwright

    url, token, client = library_site
    reviewer = RemoteStore(url, add_token(tmp_path / 'registry', 'qa-reviewer'))
    with sync_playwright() as pw:
        browser, page = open_library(pw, url, token)
        page.set_viewport_size({'width': 390, 'height': 460})
        form = open_review_request(page, 1)
        version = form.get_by_label('Global version')
        submit = form.get_by_role('button', name='Submit for global review')
        receipt = form.get_by_role('status')

        submit.press('Enter')
        expect(form.get_by_role('alert')).to_have_text('Enter a global version such as 1.2.0.')
        expect(version).to_be_focused()
        send_review_request(form, 'invalid')
        expect(form.get_by_role('alert')).to_contain_text('version')
        expect(receipt).to_be_empty()
        expect(version).to_have_attribute('aria-invalid', 'true')
        expect(version).to_be_focused()
        assert reviewer._call('tracked_reviews') == []

        send_review_request(form, '1.2.0')
        expect(receipt).to_have_text('Revision 1, version 1.2.0: pending independent review.')
        expect(receipt).to_be_in_viewport()
        expect(submit).to_be_focused()
        ticket, = reviewer._call('tracked_reviews')
        head, = client._call('tracked_history', name='private-demo')
        assert (ticket['revision'], ticket['version'], ticket['digest']) == (1, '1.2.0', head['digest'])
        reviewer._call('tracked_decide', id=ticket['id'], decision='approve')
        send_review_request(form, '1.2.0')
        expect(receipt).to_contain_text('approved and published')
        assert reviewer._call('tracked_reviews') == []
        release = client._call('release', name='private-demo', version='1.2.0')
        assert release['digest'] == head['digest']

        send_review_request(form, '1.2.1')
        expect(receipt).to_contain_text('pending independent review')
        rejected, = reviewer._call('tracked_reviews')
        reviewer._call('tracked_decide', id=rejected['id'], decision='reject')
        send_review_request(form, '1.2.1')
        expect(receipt).to_contain_text('rejected by a reviewer')

        assert revoke_tokens(tmp_path / 'registry', 'qa-agent') == 1
        send_review_request(form, '1.2.2')
        expect(page.locator('#status')).to_have_text('Session ended. Connect again.')
        expect(page.get_by_role('button', name='Connect', exact=True)).to_be_visible()
        expect(form).to_have_count(0)
        page.reload()
        expect(page.get_by_role('button', name='Connect', exact=True)).to_be_enabled()
        assert reviewer._call('tracked_reviews') == []
        browser.close()


def test_owner_review_lost_receipt_needs_an_explicit_exact_retry(library_site, tmp_path):
    from playwright.sync_api import expect, sync_playwright

    url, token, client = library_site
    reviewer = RemoteStore(url, add_token(tmp_path / 'registry', 'qa-reviewer'))
    with sync_playwright() as pw:
        browser, page = open_library(pw, url, token)
        page.set_viewport_size({'width': 390, 'height': 460})
        form = open_review_request(page, 1)
        attempts = []

        def drop_first_response(route):
            request = route.request.post_data_json
            if request['method'] != 'tracked_submit':
                route.continue_()
                return
            attempts.append(request['params'])
            if len(attempts) == 1:
                response = route.fetch()
                assert response.ok
                route.abort()
            else:
                route.continue_()

        page.route('**/v1/browser/rpc', drop_first_response)
        send_review_request(form, '1.2.0')
        expect(form.get_by_role('status')).to_contain_text('submission could not be confirmed')
        expect(form.get_by_role('status')).to_be_in_viewport()
        first, = reviewer._call('tracked_reviews')
        assert len(attempts) == 1
        send_review_request(form, '1.2.0')
        expect(form.get_by_role('status')).to_contain_text('pending independent review')
        assert attempts == [attempts[0], attempts[0]]
        assert reviewer._call('tracked_reviews') == [first]
        assert len(client._call('tracked_history', name='private-demo')) == 1
        browser.close()


@pytest.mark.parametrize('width,height,scale,submitted', [
    (320, 460, '', '2.3.4-' + 'a' * 115),
    (320, 460, 'text', '2.3.6'),
    (390, 640, 'text', '2.3.6'),
    (320, 460, 'zoom', '2.3.6'),
])
def test_review_receipt_keeps_keyboard_focus_visible_at_narrow_widths(
    library_site, width, height, scale, submitted,
):
    from playwright.sync_api import expect, sync_playwright

    url, token, _ = library_site
    with sync_playwright() as pw:
        browser, page = open_library(pw, url, token)
        page.set_viewport_size({'width': width, 'height': height})
        if scale == 'text':
            page.locator('html').evaluate("html => { html.style.fontSize = '200%'; }")
        if scale == 'zoom':
            page.locator('html').evaluate("html => { html.style.zoom = '2'; }")
        form = open_review_request(page, 1)

        def outage(route):
            if route.request.post_data_json['method'] == 'tracked_submit':
                route.fulfill(status=503, json={'ok': False, 'error': 'service_unavailable'})
            else:
                route.continue_()

        page.route('**/v1/browser/rpc', outage)
        send_review_request(form, submitted)
        button = form.get_by_role('button', name='Submit for global review')
        receipt = form.get_by_role('status')
        expect(receipt).to_contain_text('submission could not be confirmed')
        expect(button).to_be_focused()

        bounds = page.evaluate("""() => {
          const button = document.activeElement;
          const control = button.getBoundingClientRect();
          const header = document.querySelector('.topbar');
          const cover = getComputedStyle(header).position === 'sticky'
            ? header.getBoundingClientRect().bottom : 0;
          const result = button.form.querySelector('[role=status]');
          const range = document.createRange();
          range.selectNodeContents(result);
          const lines = range.getClientRects();
          return {visible: control.top - 6 >= cover && control.bottom + 6 <= innerHeight,
                  leading: lines[0].top >= cover && lines[0].bottom <= innerHeight,
                  remainder: result.getBoundingClientRect().bottom > innerHeight,
                  outline: getComputedStyle(button).outlineStyle,
                  overflow: document.documentElement.scrollWidth > innerWidth};
        }""")
        assert bounds['visible'] and bounds['leading'] and not bounds['overflow'], bounds
        assert bounds['outline'] == 'solid'
        if bounds['remainder']:
            scroll_y = page.evaluate('scrollY')
            page.keyboard.press('PageDown')
            page.wait_for_function('y => scrollY > y', arg=scroll_y)
            page.keyboard.press('End')
            page.wait_for_function("""() => document.activeElement.form.querySelector('[role=status]')
              .getBoundingClientRect().bottom <= innerHeight""")
            expect(button).to_be_focused()
        browser.close()


def test_owner_review_does_not_move_later_focus_or_update_reopened_history(library_site, tmp_path):
    from playwright.sync_api import expect, sync_playwright

    url, token, client = library_site
    reviewer = RemoteStore(url, add_token(tmp_path / 'registry', 'qa-reviewer'))
    client._call('tracked_save', expected_revision=1,
                 package_b64=base64.b64encode(archive('revision two')).decode())
    hold_response = """(() => {
      const original = window.fetch.bind(window);
      window.fetch = async (url, args) => {
        const response = await original(url, args);
        if (JSON.parse(args?.body || '{}').method === 'tracked_submit')
          await new Promise(resolve => { window.finishReview = resolve; });
        return response;
      };
    })();"""
    with sync_playwright() as pw:
        browser, page = open_library(pw, url, token, hold_response)
        form = open_review_request(page, 2)
        send_review_request(form, '1.2.1')
        page.wait_for_function('() => window.finishReview !== undefined')
        download = skill_card(page).get_by_role('button', name='Download revision').last
        download.focus()
        page.evaluate('() => window.finishReview()')
        expect(form.get_by_role('status')).to_contain_text('pending independent review')
        expect(download).to_be_focused()

        page.evaluate('() => delete window.finishReview')
        send_review_request(form, '1.2.2')
        page.wait_for_function('() => window.finishReview !== undefined')
        submit = form.get_by_role('button', name='Submit for global review')
        expect(submit).to_be_focused()
        page.evaluate('() => scrollTo(0, 0)')
        page.evaluate('() => window.finishReview()')
        expect(form.get_by_role('status')).to_contain_text('pending independent review')
        expect(submit).to_be_focused()
        assert page.evaluate('scrollY') == 0

        page.evaluate('() => delete window.finishReview')
        send_review_request(form, '1.2.3')
        page.wait_for_function('() => window.finishReview !== undefined')
        replacement = open_review_request(page, 1)
        version = replacement.get_by_label('Global version')
        version.focus()
        page.evaluate('() => window.finishReview()')
        expect(replacement.get_by_role('status')).to_be_empty()
        expect(version).to_be_focused()
        assert {(r['revision'], r['version']) for r in reviewer._call('tracked_reviews')} == {
            (2, '1.2.1'), (2, '1.2.2'), (2, '1.2.3'),
        }
        browser.close()


def test_successful_save_keeps_cards_and_offers_read_only_refresh_on_list_failure(library_site):
    from playwright.sync_api import sync_playwright

    url, token, _ = library_site
    with sync_playwright() as pw:
        browser, page = open_library(pw, url, token)
        failed = {'done': False, 'saved': False}

        def fail_followup(route):
            request = route.request
            import json
            method = json.loads(request.post_data or '{}').get('method')
            if method == 'tracked_save':
                failed['saved'] = True
                route.continue_()
            elif method == 'tracked_list' and failed['saved'] and not failed['done']:
                failed['done'] = True
                route.abort()
            else:
                route.continue_()

        page.route('**/v1/browser/rpc', fail_followup)
        upload_update(page, 'revision two')
        page.get_by_role('button', name='Retry library refresh').wait_for()
        assert skill_card(page).get_by_role('heading', name='private-demo').is_visible()
        assert 'Saved private-demo, revision 2' in page.locator('#status').inner_text()
        page.get_by_role('button', name='Retry library refresh').click()
        page.get_by_text('Library refreshed after saving private-demo, revision 2.').wait_for()
        assert skill_card(page).get_by_text('Revision 2', exact=True).is_visible()
        browser.close()


def test_history_head_refresh_updates_restore_base(library_site):
    from playwright.sync_api import sync_playwright

    url, token, client = library_site
    client._call('tracked_save', expected_revision=1,
                 package_b64=base64.b64encode(archive('revision two')).decode())
    with sync_playwright() as pw:
        browser, page = open_library(pw, url, token)
        client._call('tracked_save', expected_revision=2,
                     package_b64=base64.b64encode(archive('revision three')).decode())
        card = skill_card(page)
        card.get_by_role('button', name='Show revisions').click()
        page.get_by_role('heading', name='Revision 3', exact=True).wait_for()
        assert card.get_by_role('paragraph').filter(has_text='Revision 3').is_visible()
        assert card.get_by_text('Restore revision 2 as new saved revision', exact=True).count() == 2
        assert card.get_by_text('Restore revision 1 as new saved revision', exact=True).count() == 2
        browser.close()


def test_restore_disables_same_card_history_refresh_until_archive_finishes(library_site):
    from playwright.sync_api import sync_playwright

    url, token, client = library_site
    client._call('tracked_save', expected_revision=1,
                 package_b64=base64.b64encode(archive('revision two')).decode())
    delay_package = """(() => {
      const original = window.fetch.bind(window);
      window.fetch = async (...args) => {
        const request = args[0] instanceof Request ? args[0] : null;
        const body = request ? await request.clone().text() : (args[1]?.body || '');
        const response = await original(...args);
        if (JSON.parse(body || '{}').method === 'tracked_package')
          await new Promise(resolve => setTimeout(resolve, 1500));
        return response;
      };
    })();"""
    with sync_playwright() as pw:
        browser, page = open_library(pw, url, token, delay_package)
        card = skill_card(page)
        card.get_by_role('button', name='Show revisions').click()
        page.get_by_role('heading', name='Revision 2', exact=True).wait_for()
        restore_action = card.locator('details').filter(has_text='Restore revision 1 as new saved revision')
        restore_action.locator('summary').click()
        restore = restore_action.get_by_role('button', name='Restore revision 1 as new saved revision')
        restore_action.get_by_label('Confirm this registry change').check()
        restore.click()
        assert card.get_by_role('button', name='Show revisions').is_disabled()
        page.wait_for_timeout(200)
        assert card.get_by_role('button', name='Show revisions').is_disabled()
        page.get_by_text('Restored revision 1 as revision 3.').wait_for()
        card.get_by_role('button', name='Show revisions').click(timeout=2000)
        page.get_by_role('heading', name='Revision 3', exact=True).wait_for()
        browser.close()


def test_pending_save_locks_editor_and_card_shortcuts(library_site):
    from playwright.sync_api import sync_playwright

    url, token, _ = library_site
    delay_save = """(() => {
      const original = window.fetch.bind(window);
      window.fetch = async (...args) => {
        const request = args[0] instanceof Request ? args[0] : null;
        const body = request ? await request.clone().text() : (args[1]?.body || '');
        const response = await original(...args);
        if (JSON.parse(body || '{}').method === 'tracked_save')
          await new Promise(resolve => setTimeout(resolve, 1500));
        return response;
      };
    })();"""
    with sync_playwright() as pw:
        browser, page = open_library(pw, url, token, delay_save)
        upload_update(page, 'revision two')
        assert page.get_by_label('Skill package (.tar.gz)').is_disabled()
        assert page.get_by_label('Current revision (0 for a new skill)').is_disabled()
        assert skill_card(page).get_by_role('button', name='Use current revision for update').is_disabled()
        page.get_by_text('Saved private-demo, revision 2.').wait_for()
        browser.close()


def test_operator_can_page_owner_suggestions_and_open_exact_id(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    from skillstore.agent_library import AgentLibrary

    root = tmp_path / 'registry'
    LocalStore.init(root)
    token = add_token(root, 'qa-operator', tracked_operator=True)
    store = LocalStore(root)
    actor = {'authenticated': True, 'kind': 'human', 'actor': 'qa-operator', 'tracked_operator': True}
    library = AgentLibrary(store, actor)
    with library._db(write=True) as db:
        db.executemany('INSERT INTO revisions VALUES (?, ?, 1, ?, ?, ?, ?, ?)',
            [(f'qa-agent-{i:03}', 'private-demo', f'digest-{i}', 'Private fixture.', 'qa-agent',
              '2026-01-01T00:00:00Z', b'inert') for i in range(1, 202)])
    with make_server(str(root), quiet=True) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            url = f'http://127.0.0.1:{server.server_port}'
            with browser_api.sync_playwright() as pw:
                browser, page = open_library(pw, url, token, wait_skill=False)
                browser_api.expect(page.locator('#tracked-agent-ids option')).to_have_count(200)
                page.get_by_role('button', name='Load more agent IDs').click()
                browser_api.expect(page.locator('#tracked-agent-ids option')).to_have_count(201)
                assert page.locator('#tracked-agent-ids option').last.get_attribute('value') == 'qa-agent-201'
                field = page.get_by_label('Agent ID')
                field.fill('qa-agent-201')
                page.get_by_role('button', name='Open agent library').click()
                page.get_by_role('heading', name='private-demo', exact=True).wait_for()
                assert page.locator('#view').get_by_text('Revision 1', exact=True).is_visible()
                browser.close()
        finally:
            server.shutdown()
            thread.join(timeout=5)
