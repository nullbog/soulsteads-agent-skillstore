import os
import threading

import pytest

from skillstore import package as pkg
from skillstore.server import add_token, make_server
from skillstore.store import LocalStore, make_actor


def bundle(text='Original'):
    return pkg.pack({'SKILL.md': (f'---\nname: review-sample\ndescription: A browser test skill.\n---\n# {text}\n'.encode(), False)})


def run_browser(store, callback):
    browser_api = pytest.importorskip('playwright.sync_api')
    with make_server(str(store.root), require_token_for_read=True, quiet=True) as server:
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        try:
            with browser_api.sync_playwright() as pw:
                browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
                page = browser.new_page(viewport={'width': 1000, 'height': 850})
                page.set_default_timeout(5000)
                page.goto(f'http://127.0.0.1:{server.server_port}/')
                callback(page, browser_api, browser, server)
                browser.close()
        finally:
            server.shutdown()
            worker.join()


def connect(page, token):
    page.get_by_label('Skillstore access token').fill(token)
    page.get_by_role('button', name='Connect', exact=True).click()


def submit(store, name='review-sample', version='1.0.0'):
    return store.submit(bundle(version), version, make_actor('author'), {
        'uri': 'https://example.org/skills.git', 'revision': f'revision-{version}',
    })


def test_agent_does_not_get_withdraw_form(tmp_path):
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    submit(store)
    store.review('review-sample', '1.0.0', 'approve', make_actor('reviewer'))
    agent = add_token(store.root, 'agent', 'agent')

    def check(page, api, browser, server):
        connect(page, agent)
        page.get_by_role('button', name='View skill').click()
        api.expect(page.get_by_text('Withdraw release', exact=True)).to_have_count(0)
        api.expect(page.get_by_role('heading', name='1.0.0 · reviewed')).to_be_visible()

    run_browser(store, check)


def test_decided_submission_is_read_only_in_review_dialog(tmp_path):
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    from skillstore.agent_library import AgentLibrary
    import base64
    agent = AgentLibrary(store, {'actor': 'author', 'kind': 'agent', 'authenticated': True})
    saved = agent.tracked_save(base64.b64encode(bundle()).decode(), 0)
    ticket = agent.tracked_submit('review-sample', saved['revision'], '1.0.0')
    reviewer = add_token(store.root, 'reviewer')

    def check(page, api, browser, server):
        connect(page, reviewer)
        page.get_by_role('button', name='Agent revision review', exact=True).click()
        AgentLibrary(store, {'actor': 'reviewer', 'kind': 'human', 'authenticated': True}).tracked_decide(
            ticket['id'], 'reject', 'Already assessed')
        page.get_by_role('button', name='Open agent review').click()
        api.expect(page.get_by_text('Already assessed')).to_be_visible()
        api.expect(page.get_by_text('Decision: Rejected')).to_be_visible()
        api.expect(page.get_by_text('Reviewer', exact=True)).to_be_visible()
        api.expect(page.get_by_text('Reject submitted version', exact=True)).to_have_count(0)
        api.expect(page.get_by_text('Approve and publish globally', exact=True)).to_have_count(0)

    run_browser(store, check)


def test_admin_release_shortcut_targets_exact_version(tmp_path):
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    submit(store, version='1.0.0')
    store.review('review-sample', '1.0.0', 'approve', make_actor('reviewer'))
    submit(store, version='1.1.0')
    reviewer = add_token(store.root, 'reviewer')

    def check(page, api, browser, server):
        connect(page, reviewer)
        page.get_by_role('button', name='Catalog release review', exact=True).click()
        page.get_by_role('button', name='Open release review').click()
        api.expect(page.locator('#detail-content [data-review-target="true"]')).to_be_visible()
        api.expect(page.locator('#detail-content [data-review-target="true"] h4')).to_have_text('1.1.0 · pending')
        assert page.locator('#detail-content [data-review-target="true"]').evaluate('node => getComputedStyle(node).outlineWidth') == '3px'
        api.expect(page.locator('#detail-content details[open]')).to_have_count(0)
        api.expect(page.get_by_role('button', name='View skill')).to_have_count(0)
        page.get_by_role('button', name='Close', exact=True).click()
        page.get_by_role('button', name='Global catalog').click()
        page.get_by_role('button', name='View skill').click()
        api.expect(page.locator('#detail-content [data-review-target]')).to_have_count(0)
        api.expect(page.locator('#detail-content .release-target')).to_have_count(0)

    run_browser(store, check)


def test_latest_release_inspection_response_wins(tmp_path):
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    submit(store, version='1.0.0')
    store.review('review-sample', '1.0.0', 'approve', make_actor('reviewer'))
    submit(store, version='2.0.0')
    store.review('review-sample', '2.0.0', 'approve', make_actor('reviewer'))
    reviewer = add_token(store.root, 'reviewer')

    def check(page, api, browser, server):
        connect(page, reviewer)
        page.get_by_role('button', name='View skill').click()
        output = page.locator('.release').filter(has=page.get_by_role('heading', name='1.0.0 · reviewed'))
        page.route('**/v1/browser/rpc', lambda route: route.continue_())
        # Hold the older compare response while the later details response renders.
        held = []
        def delay(route):
            method = route.request.post_data_json.get('method')
            if method == 'diff':
                held.append(route)
                page.evaluate('window.__heldDiff = true')
            else:
                route.continue_()
        page.unroute('**/v1/browser/rpc')
        page.route('**/v1/browser/rpc', delay)
        output.get_by_role('button', name='Compare to latest reviewed').click()
        page.wait_for_function('() => window.__heldDiff === true', timeout=5000)
        output.get_by_role('button', name='Release details').click()
        inspection = output.locator(':scope > div > pre')
        api.expect(inspection).to_contain_text('"status": "reviewed"')
        api.expect(inspection).to_contain_text('"status": "reviewed"')

    run_browser(store, check)


@pytest.mark.parametrize('queue_view', ['Agent revision review', 'Catalog release review'])
def test_decision_success_survives_queue_read_failure_and_retries_without_writing(tmp_path, queue_view):
    import base64
    from skillstore.agent_library import AgentLibrary
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    agent = AgentLibrary(store, {'actor': 'author', 'kind': 'agent', 'authenticated': True})
    saved = agent.tracked_save(base64.b64encode(bundle()).decode(), 0)
    ticket = agent.tracked_submit('review-sample', saved['revision'], '1.0.0')
    reviewer = add_token(store.root, 'reviewer')

    def check(page, api, browser, server):
        connect(page, reviewer)
        page.get_by_role('button', name=queue_view, exact=True).click()
        requests = {'decision': 0, 'queue': 0}
        def fail_queue(route):
            body = route.request.post_data_json
            if body.get('method') == 'tracked_decide':
                requests['decision'] += 1
                return route.continue_()
            if body.get('method') == 'tracked_reviews':
                requests['queue'] += 1
                if requests['queue'] == 1:
                    return route.fulfill(status=503, json={'ok': False, 'message': 'injected queue failure'})
            return route.continue_()
        page.route('**/v1/browser/rpc', fail_queue)
        page.get_by_role('button', name='Open agent review').click()
        details = page.locator('details').filter(has=page.get_by_text('Approve and publish globally', exact=True))
        details.locator('summary').click()
        details.get_by_label('Confirm this registry change').check()
        details.get_by_role('button', name='Approve and publish globally').click()
        api.expect(page.locator('#status')).to_contain_text('Review decision recorded.')
        api.expect(page.locator('#status')).to_contain_text('injected queue failure')
        page.get_by_role('button', name='Retry queue refresh').click()
        api.expect(page.locator('#status')).to_have_text('Review decision recorded. Queue refreshed.')
        assert requests == {'decision': 1, 'queue': 2}
        assert AgentLibrary(store, {'actor': 'reviewer', 'kind': 'human', 'authenticated': True}).tracked_review_context(ticket['id'])['submission']['status'] == 'reviewed'

    run_browser(store, check)


def test_empty_added_file_is_named_in_review_comparison(tmp_path):
    import base64
    from skillstore.agent_library import AgentLibrary
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    submit(store)
    store.review('review-sample', '1.0.0', 'approve', make_actor('reviewer'))
    files = {
        'SKILL.md': (b'---\nname: review-sample\ndescription: A browser test skill.\n---\n# Original\n', False),
        'py.typed': (b'', False),
    }
    agent = AgentLibrary(store, {'actor': 'author', 'kind': 'agent', 'authenticated': True})
    saved = agent.tracked_save(base64.b64encode(pkg.pack(files)).decode(), 0)
    agent.tracked_submit('review-sample', saved['revision'], '1.1.0')
    reviewer = add_token(store.root, 'reviewer')

    def check(page, api, browser, server):
        connect(page, reviewer)
        page.get_by_role('button', name='Agent revision review', exact=True).click()
        page.get_by_role('button', name='Open agent review').click()
        api.expect(page.locator('#detail-content pre').last).to_contain_text('Added file: py.typed')
        api.expect(page.locator('#detail-content')).not_to_contain_text('No content changes.')

    run_browser(store, check)

    run_browser(store, check)
