import base64
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import selectors
import subprocess
import threading

import pytest

from skillstore.agent_library import AgentLibrary
from skillstore import package as pkg
from skillstore.server import add_token, make_server
from skillstore.store import LocalStore, make_actor


@contextmanager
def browser_server(root):
    candidate = os.getenv('SKILLSTORE_TEST_NATIVE')
    if not candidate:
        with make_server(str(root), require_token_for_read=True, quiet=True) as server:
            worker = threading.Thread(target=server.serve_forever)
            worker.start()
            try:
                yield f'http://127.0.0.1:{server.server_port}/'
            finally:
                server.shutdown()
                worker.join()
        return

    binary = Path(candidate).resolve(strict=True)
    with subprocess.Popen(
        [str(binary), '--store', str(root.resolve()), 'serve', '--host', '127.0.0.1',
         '--port', '0', '--private-read'],
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
    ) as process:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(process.stderr, selectors.EVENT_READ)
                assert selector.select(10), 'native service did not announce its local address'
                line = process.stderr.readline().strip()
            address = re.fullmatch(r'Skillstore Rust listening on (http://127\.0\.0\.1:[0-9]+)', line)
            assert address, f'native service did not start: {line}'
            yield address.group(1) + '/'
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)


def test_browser_operator_visual_contract(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    files = {'SKILL.md': (b'---\nname: sample-skill\ndescription: A browser test skill.\n---\n# Test skill\n', False)}
    store.submit(pkg.pack(files), '1.0.0', make_actor('author'), {
        'uri': 'https://example.org/skills.git', 'revision': 'test-revision',
    })
    reviewer = add_token(store.root, 'reviewer')
    with browser_server(store.root) as url:
        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            for width in (320, 390, 1440):
                page = browser.new_page(viewport={'width': width, 'height': 844}, color_scheme='dark')
                page.set_default_timeout(5000)
                page.goto(url)
                assert page.locator('header').evaluate("node => getComputedStyle(node).backgroundColor") == 'rgb(19, 33, 49)'
                assert page.get_by_role('banner').get_by_role('link', name='Documentation').is_visible()
                assert page.locator('body').evaluate("node => getComputedStyle(node).backgroundColor") == 'rgb(243, 245, 247)'
                browser_api.expect(page.get_by_role('navigation', name='Registry sections')).not_to_be_visible()
                page.get_by_label('Skillstore access token').fill(reviewer)
                page.get_by_role('button', name='Connect', exact=True).click()
                browser_api.expect(page.get_by_role('heading', name='Skill catalog')).to_be_visible()
                nav = page.get_by_role('navigation', name='Registry sections')
                catalog = nav.locator('[data-section="catalog"]')
                browser_api.expect(catalog).to_have_attribute('aria-pressed', 'true')
                assert catalog.evaluate("el => getComputedStyle(el).backgroundColor") == 'rgb(232, 243, 239)'
                nav_box = nav.bounding_box()
                view_box = page.get_by_role('region', name='Registry content').bounding_box()
                assert nav_box is not None and view_box is not None
                if width >= 1024:
                    assert nav_box['x'] + nav_box['width'] < view_box['x']
                    assert nav.evaluate("el => getComputedStyle(el).position") == 'sticky'
                else:
                    assert nav_box['y'] + nav_box['height'] < view_box['y']
                    assert nav_box['x'] + nav_box['width'] <= width
                proposals = nav.get_by_role('button', name='Proposals', exact=True)
                proposals.click()
                browser_api.expect(proposals).to_have_attribute('aria-pressed', 'true')
                browser_api.expect(page.get_by_role('heading', name='Proposal queue')).to_be_visible()
                catalog.click()
                page.get_by_label('Include unreviewed').check()
                page.get_by_role('button', name='Apply filters').click()
                disconnect = page.get_by_role('button', name='Disconnect', exact=True)
                assert disconnect.is_visible()
                assert disconnect.evaluate('button => button.getBoundingClientRect().right <= window.innerWidth')
                for _ in range(20):
                    page.keyboard.press('Tab')
                    if disconnect.evaluate('button => button === document.activeElement'):
                        break
                else:
                    pytest.fail('Disconnect is not reachable by keyboard')
                page.get_by_role('button', name='View skill').click()
                browser_api.expect(page.locator('#detail-title')).to_have_text('sample-skill')
                assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
                # Wait for the asynchronous detail controls before traversing the modal.
                browser_api.expect(page.locator('#detail-content summary', has_text='Approve release')).to_be_visible()
                close = page.locator('#close')
                for _ in range(20):
                    page.keyboard.press('Tab')
                    if close.evaluate('button => button === document.activeElement'):
                        break
                else:
                    pytest.fail('Close is not reachable by keyboard')
                focus = close.evaluate("node => { const style = getComputedStyle(node); return [style.outlineStyle, style.outlineWidth, style.outlineColor]; }")
                assert focus == ['solid', '3px', 'rgb(18, 97, 193)']
                page.close()
            browser.close()


@pytest.mark.skipif(bool(os.getenv('SKILLSTORE_TEST_NATIVE')), reason='browser sessions are supported by the Python service')
def test_browser_connection_survives_reload_until_disconnect(tmp_path):
    api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    token = add_token(store.root, 'reviewer')
    with browser_server(store.root) as url, api.sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
        page = browser.new_page()
        page.goto(url)
        page.get_by_label('Skillstore access token').fill(token)
        page.get_by_role('button', name='Connect', exact=True).click()
        administration = page.locator('[data-section="administration"]')
        api.expect(administration).to_be_visible()

        page.reload()
        api.expect(administration).to_be_visible()
        api.expect(page.get_by_role('heading', name='Skill catalog')).to_be_visible()
        api.expect(page.get_by_role('button', name='Connect', exact=True)).not_to_be_visible()
        assert page.evaluate('document.cookie') == ''
        assert not page.evaluate('value => JSON.stringify(sessionStorage).includes(value)', token)

        page.get_by_role('button', name='Disconnect').click()
        api.expect(page.get_by_role('button', name='Connect', exact=True)).to_be_enabled()
        page.reload()
        api.expect(page.get_by_role('button', name='Connect', exact=True)).to_be_visible()
        api.expect(administration).not_to_be_visible()
        assert not page.context.cookies()
        browser.close()


def test_browser_catalog_can_clear_a_search_with_no_matches(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    for name, approved in [('sample-skill', True), ('pending-skill', False)]:
        body = f'---\nname: {name}\ndescription: Browser test fixture.\n---\n# Example\n'.encode()
        store.submit(pkg.pack({'SKILL.md': (body, False)}), '1.0.0', make_actor('author'), {
            'uri': 'https://example.org/skills.git', 'revision': 'test-revision',
        })
        if approved:
            store.review(name, '1.0.0', 'approve', make_actor('reviewer'))
    token = add_token(store.root, 'reader')
    with browser_server(store.root) as url:
        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page(viewport={'width': 390, 'height': 844})
            page.set_default_timeout(5000)
            page.goto(url)
            page.get_by_label('Skillstore access token').fill(token)
            page.get_by_role('button', name='Connect', exact=True).click()
            browser_api.expect(page.get_by_role('heading', name='sample-skill')).to_be_visible()

            query = page.get_by_label('Name or description')
            include = page.get_by_label('Include unreviewed')
            query.fill('unmatched term')
            include.check()
            page.get_by_role('button', name='Apply filters').click()
            browser_api.expect(page.get_by_role('status').first).to_have_text('0 skills found.')
            browser_api.expect(page.get_by_role('heading', name='No matching skills')).to_be_visible()

            clear = page.get_by_role('button', name='Clear filters', exact=True)
            clear.focus()
            page.keyboard.press('Enter')
            browser_api.expect(page.get_by_role('heading', name='sample-skill')).to_be_visible()
            browser_api.expect(page.get_by_role('heading', name='pending-skill')).to_have_count(0)
            browser_api.expect(query).to_have_value('')
            browser_api.expect(include).not_to_be_checked()
            browser_api.expect(query).to_be_focused()
            browser_api.expect(clear).to_have_count(0)
            browser.close()


def test_browser_empty_catalog_and_named_review_queues(tmp_path):
    api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    tokens = [(False, add_token(store.root, 'reader')), (True, add_token(store.root, 'reviewer'))]
    with browser_server(store.root) as url:
        with api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            for reviewer, token in tokens:
                page = browser.new_page(viewport={'width': 390, 'height': 844})
                page.set_default_timeout(5000)
                page.goto(url)
                api.expect(page.get_by_text(
                    'Use an agent token to submit and install skills.', exact=False)).to_be_visible()
                api.expect(page.get_by_text(
                    'Use a reviewer token to approve catalog releases and agent revisions.', exact=False)).to_be_visible()
                page.get_by_label('Skillstore access token').fill(token)
                page.get_by_role('button', name='Connect', exact=True).click()
                api.expect(page.get_by_role('heading', name='No reviewed skills yet', exact=True)).to_be_visible()
                api.expect(page.get_by_text(
                    'Submit a skill package, have a reviewer approve the catalog release, then install the reviewed version into an agent home.',
                    exact=True)).to_be_visible()
                api.expect(page.get_by_role('button', name='Clear filters', exact=True)).to_have_count(0)
                query = page.get_by_label('Name or description')
                include = page.get_by_label('Include unreviewed')
                include.check()
                page.get_by_role('button', name='Apply filters', exact=True).click()
                api.expect(page.get_by_role('heading', name='No matching skills', exact=True)).to_be_visible()
                page.get_by_role('button', name='Clear filters', exact=True).click()
                api.expect(page.get_by_role('heading', name='No reviewed skills yet', exact=True)).to_be_visible()
                api.expect(query).to_have_value('')
                api.expect(include).not_to_be_checked()
                nav = page.get_by_role('navigation', name='Registry sections')
                for label, section in (
                    ('Catalog release review', 'administration'),
                    ('Agent revision review', 'tracked-review'),
                ):
                    button = nav.get_by_role('button', name=label, exact=True)
                    if reviewer:
                        api.expect(button).to_be_visible()
                        button.click()
                        api.expect(button).to_have_attribute('aria-pressed', 'true')
                        api.expect(page.get_by_role('heading', name=label, exact=True)).to_be_visible()
                        api.expect(nav.get_by_role('button', name='Global catalog', exact=True)).to_have_attribute(
                            'aria-pressed', 'false')
                    else:
                        api.expect(button).to_have_count(0)
                        api.expect(nav.locator(f'[data-section="{section}"]')).to_be_hidden()
                page.close()
            browser.close()


def test_browser_review_and_withdraw(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    files = {'SKILL.md': (b'---\nname: sample-skill\ndescription: A browser test skill.\n---\n# Test skill\n', False)}
    store.submit(pkg.pack(files), '1.0.0', make_actor('author'), {
        'uri': 'https://example.org/skills.git', 'revision': 'test-revision',
    })
    reviewer = add_token(store.root, 'reviewer')
    reader = add_token(store.root, 'reader')
    with browser_server(store.root) as url:
        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page(viewport={'width': 390, 'height': 844})
            page.set_default_timeout(5000)
            page.goto(url)

            def open_pending(token):
                page.get_by_label('Skillstore access token').fill(token)
                page.get_by_role('button', name='Connect', exact=True).click()
                page.get_by_label('Include unreviewed').check()
                page.get_by_role('button', name='Apply filters').click()
                page.get_by_role('button', name='View skill').click()
                return page.locator('#detail-content')

            reader_detail = open_pending(reader)
            browser_api.expect(reader_detail.get_by_text('Read-only: only reviewers can decide this release.')).to_be_visible()
            browser_api.expect(reader_detail.locator('summary', has_text='Approve release')).to_have_count(0)
            assert store.release('sample-skill', '1.0.0')['status'] == 'pending'
            page.get_by_role('button', name='Close', exact=True).click()
            page.get_by_role('button', name='Disconnect').click()

            reviewer_detail = open_pending(reviewer)
            reviewer_detail.locator('summary', has_text='Approve release').click()
            form = reviewer_detail.locator('details[open]')
            form.get_by_role('button', name='Approve release').click()
            assert store.release('sample-skill', '1.0.0')['status'] == 'pending'
            form.get_by_label('Confirm this registry change').check()
            form.get_by_role('button', name='Approve release').click()
            browser_api.expect(page.locator('#status')).to_have_text('Registry updated.')
            assert store.release('sample-skill', '1.0.0')['status'] == 'reviewed'
            proposed = {'SKILL.md': (files['SKILL.md'][0] + b'\nProposed clarification.\n', False)}
            proposal = store.propose(pkg.pack(proposed), 'sample-skill', make_actor('author'), 'Test change')
            page.get_by_role('button', name='Proposals', exact=True).click()
            page.get_by_role('button', name='Review proposal').click()
            page.get_by_role('button', name='Show proposed changes').click()
            browser_api.expect(page.locator('#detail-content pre').last).to_contain_text('Proposed clarification.')
            page.locator('summary', has_text='Reject proposal').click()
            form = page.locator('details[open]')
            form.get_by_label('Confirm this registry change').check()
            form.get_by_role('button', name='Reject proposal').click()
            browser_api.expect(page.locator('#status')).to_have_text('Registry updated.')
            assert store.proposal(proposal['id'])['status'] == 'rejected'
            page.get_by_role('navigation', name='Registry sections').locator('[data-section="catalog"]').click()
            page.get_by_role('button', name='View skill').click()
            page.locator('summary', has_text='Withdraw release').click()
            form = page.locator('details[open]')
            form.get_by_label('Reason').fill('Browser test rollback')
            form.get_by_label('Confirm this registry change').check()
            form.get_by_role('button', name='Withdraw release').click()
            browser_api.expect(page.locator('#status')).to_have_text('Registry updated.')
            assert store.release('sample-skill', '1.0.0')['status'] == 'withdrawn'
            assert page.evaluate('localStorage.length') == 0
            assert not page.evaluate('value => JSON.stringify(sessionStorage).includes(value)', reviewer)
            browser.close()



def test_browser_publishes_package_and_proposal_with_review(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    author = add_token(store.root, 'author')
    reviewer = add_token(store.root, 'reviewer')

    def bundle(title):
        return pkg.pack({'SKILL.md': (
            f'---\nname: sample-skill\ndescription: A browser test skill.\n---\n# {title}\n'.encode(), False,
        )})

    initial, proposed = bundle('Original'), bundle('Proposed clarification')
    with browser_server(store.root) as url:
        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page(viewport={'width': 390, 'height': 844})
            page.set_default_timeout(5000)
            page.goto(url)

            def connect(token):
                page.get_by_label('Skillstore access token').fill(token)
                page.get_by_role('button', name='Connect', exact=True).click()

            def action(label):
                details = page.locator('details').filter(has=page.get_by_text(label, exact=True))
                details.locator('summary').click()
                return details

            def upload(form, contents):
                form.get_by_label('Skill package (.tar.gz)').set_input_files({
                    'name': 'sample-skill.tar.gz', 'mimeType': 'application/gzip', 'buffer': contents,
                })

            def submit(form, label):
                form.get_by_label('Confirm this registry change').check()
                form.get_by_role('button', name=label, exact=True).click()

            connect(author)
            package = action('Submit release candidate')
            upload(package, initial)
            package.get_by_label('Release version').fill('1.0.0')
            package.get_by_label('Source URI').fill('https://example.org/skills.git')
            package.get_by_label('Source revision').fill('fixture-revision')
            package.get_by_role('button', name='Submit release candidate', exact=True).click()
            assert store.list_skills(include_unreviewed=True) == []
            submit(package, 'Submit release candidate')
            browser_api.expect(page.locator('#status')).to_contain_text('1.0.0 submitted for review')
            release = store.release('sample-skill', '1.0.0')
            assert release['status'] == 'pending'
            assert release['provenance']['submitted_by']['actor'] == 'author'
            assert release['provenance']['source']['revision'] == 'fixture-revision'

            page.get_by_role('button', name='Disconnect').click()
            connect(reviewer)
            page.get_by_label('Include unreviewed').check()
            page.get_by_role('button', name='Apply filters').click()
            page.get_by_role('button', name='View skill').click()
            approval = action('Approve release')
            pending = page.get_by_role('heading', name='1.0.0 · pending').locator('xpath=..')
            browser_api.expect(pending.get_by_text('Preview installation and recovery', exact=True)).to_have_count(0)
            submit(approval, 'Approve release')
            browser_api.expect(page.locator('#status')).to_have_text('Registry updated.')
            assert store.release('sample-skill', '1.0.0')['status'] == 'reviewed'

            page.get_by_role('button', name='Disconnect').click()
            connect(author)
            page.get_by_role('button', name='View skill').click()
            proposal = action('Propose an improvement')
            upload(proposal, b'not a skill archive')
            proposal.get_by_label('Rationale').fill('Explain the sample more clearly.')
            submit(proposal, 'Propose an improvement')
            package_input = proposal.get_by_label('Skill package (.tar.gz)')
            feedback = proposal.get_by_role('alert')
            browser_api.expect(feedback).to_contain_text('unreadable package archive')
            browser_api.expect(package_input).to_be_focused()
            browser_api.expect(package_input).to_have_attribute('aria-invalid', 'true')
            assert package_input.get_attribute('aria-describedby') == feedback.get_attribute('id')
            assert feedback.evaluate('(element) => element.getBoundingClientRect().bottom <= innerHeight')
            assert store.list_proposals(skill='sample-skill') == []
            upload(proposal, proposed)
            browser_api.expect(feedback).to_be_hidden()
            submit(proposal, 'Propose an improvement')
            browser_api.expect(page.locator('#status')).to_contain_text('submitted for review')
            (record,) = store.list_proposals(skill='sample-skill')
            assert record['status'] == 'open' and record['base_version'] == '1.0.0'

            page.get_by_role('button', name='Disconnect').click()
            connect(reviewer)
            page.get_by_role('button', name='Proposals', exact=True).click()
            page.get_by_role('button', name='Review proposal').click()
            page.get_by_role('button', name='Show proposed changes').click()
            browser_api.expect(page.locator('#detail-content pre').last).to_contain_text('Proposed clarification')
            acceptance = action('Accept and publish proposal')
            acceptance.get_by_label('Release version').fill('1.1.0')
            submit(acceptance, 'Accept and publish proposal')
            browser_api.expect(page.locator('#status')).to_have_text('Registry updated.')
            published = store.release('sample-skill', '1.1.0')
            assert published['status'] == 'reviewed'
            assert published['provenance']['origin']['proposal_id'] == record['id']
            page.get_by_role('button', name='Global catalog', exact=True).click()
            page.get_by_role('button', name='View skill').click()
            row = page.get_by_role('heading', name='1.1.0 · reviewed').locator('xpath=..')
            summary = row.get_by_text('Preview installation and recovery', exact=True)
            summary.focus()
            summary.press('Enter')
            commands = summary.locator('xpath=..').locator('pre')
            browser_api.expect(commands.first).to_be_visible()
            browser_api.expect(commands).to_have_text([
                '''soulsteads-skillstore --store "$SKILLSTORE_STORE" preview 'sample-skill' --version '1.1.0' --target "$SKILLS_DIR"''',
                '''soulsteads-skillstore rollback 'sample-skill' "$PREVIOUS_VERSION" --target "$SKILLS_DIR"''',
            ])
            browser_api.expect(commands.first).to_be_in_viewport(ratio=1)
            summary.press('Tab')
            preview_select = row.get_by_role('button', name='Select preview command')
            browser_api.expect(preview_select).to_be_focused()
            assert preview_select.evaluate('button => getComputedStyle(button).outlineWidth') == '3px'
            preview_select.press('Enter')
            browser_api.expect(commands.first).to_be_focused()
            assert page.evaluate('() => getSelection().toString()') == commands.first.text_content()
            row.get_by_role('button', name='Select rollback command').press('Enter')
            browser_api.expect(commands.last).to_be_focused()
            assert page.evaluate('() => getSelection().toString()') == commands.last.text_content()
            with page.expect_download() as downloaded:
                row.get_by_role('button', name='Download release').click()
            assert downloaded.value.suggested_filename == 'sample-skill-1.1.0.tar.gz'
            assert pkg.unpack(downloaded.value.path().read_bytes()) == pkg.unpack(proposed)
            assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
            browser.close()



@pytest.mark.parametrize(('method', 'layout'), [
    ('submit', 'standard'), ('propose', 'standard'),
    ('submit', 'short-500'), ('submit', 'short-460'),
    ('submit', 'visual-zoom'), ('submit', 'dynamic-height'),
])
def test_browser_delayed_upload_keeps_new_draft(tmp_path, method, layout):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    token = add_token(store.root, 'author')

    def bundle(title):
        return pkg.pack({'SKILL.md': (
            f'---\nname: sample-skill\ndescription: A browser test skill.\n---\n# {title}\n'.encode(), False,
        )})

    store.submit(bundle('Original'), '1.0.0', make_actor('author'), {})
    store.review('sample-skill', '1.0.0', 'approve', make_actor('reviewer'))
    proposals = method == 'propose'
    label = 'Propose an improvement' if proposals else 'Submit release candidate'
    metadata_label = 'Rationale' if proposals else 'Release version'
    first = 'Earlier draft for review' if proposals else '2.0.0'
    second = 'New draft for review' if proposals else '3.0.0'

    def submitted():
        if proposals:
            return {entry['rationale'] for entry in store.list_proposals(skill='sample-skill')}
        return {entry['version'] for entry in store.skill_info('sample-skill')['versions']} - {'1.0.0'}

    with browser_server(store.root) as url:
        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            width = 390 if layout in {'short-460', 'dynamic-height'} else 320
            height = {'short-500': 500, 'short-460': 460}.get(layout, 675)
            page = browser.new_page(viewport={'width': width, 'height': height}, has_touch=layout == 'visual-zoom')
            page.set_default_timeout(5000)
            page.goto(url)
            page.get_by_label('Skillstore access token').fill(token)
            page.get_by_role('button', name='Connect', exact=True).press('Enter')
            if proposals:
                page.get_by_role('button', name='View skill').press('Enter')
            summary = page.locator('summary').filter(has_text=re.compile(f'^{label}$'))
            summary.press('Enter')
            form = summary.locator('..')
            package_input = form.get_by_label('Skill package (.tar.gz)')
            metadata = form.get_by_label(metadata_label)
            editing = form.get_by_label('Rationale' if proposals else 'Changelog')
            confirm = form.get_by_label('Confirm this registry change')
            submit = form.get_by_role('button', name=label, exact=True)
            status = page.locator('#detail-status' if proposals else '#status')

            def upload(contents):
                package_input.set_input_files({
                    'name': 'same-name.tar.gz', 'mimeType': 'application/gzip', 'buffer': contents,
                })

            held = []

            def defer_upload(route):
                if route.request.post_data_json['method'] != method:
                    route.continue_()
                    return
                held.append((route, route.fetch()))
                page.evaluate('(count) => { window.fixtureUploadCount = count; }', len(held))

            page.route('**/v1/{browser/,}rpc', defer_upload)
            metadata.fill(first)
            upload(b'invalid skill archive')
            confirm.check()
            submit.press('Enter')
            page.wait_for_function('() => window.fixtureUploadCount === 1')
            route, response = held[0]
            assert response.status == 422
            assert response.json()['error'] == 'validation_failed'
            editing.fill(second)
            editing.press('End')
            editing.press('ArrowLeft')
            caret = editing.evaluate('field => field.selectionStart')
            if layout == 'visual-zoom':
                session = page.context.new_cdp_session(page)
                session.send('Emulation.setPageScaleFactor', {'pageScaleFactor': 1.65})
                page.wait_for_function('() => visualViewport.scale > 1.6')
            elif layout == 'dynamic-height':
                page.set_viewport_size({'width': width, 'height': 460})
            route.fulfill(response=response)
            browser_api.expect(submit).to_be_enabled()
            browser_api.expect(editing).to_be_focused()
            browser_api.expect(editing).to_have_value(second)
            assert editing.evaluate('field => [field.selectionStart, field.selectionEnd]') == [caret, caret]
            browser_api.expect(package_input).to_have_attribute('aria-invalid', 'true')
            feedback = form.get_by_role('alert')
            browser_api.expect(feedback).to_be_visible()
            assert feedback.evaluate('''alert => {
                const field = document.querySelector(`[aria-describedby="${alert.id}"]`);
                const focused = document.activeElement;
                const dialog = alert.closest('dialog')?.getBoundingClientRect();
                const clipTop = dialog?.top ?? document.querySelector('.topbar').getBoundingClientRect().bottom;
                const viewport = window.visualViewport;
                const top = Math.max(clipTop, viewport.offsetTop);
                const bottom = Math.min(dialog?.bottom ?? innerHeight, viewport.offsetTop + viewport.height);
                const feedbackBounds = alert.getBoundingClientRect();
                return feedbackBounds.left >= viewport.offsetLeft &&
                    feedbackBounds.right <= viewport.offsetLeft + viewport.width &&
                    [alert, field, focused].every(element => {
                        const bounds = element.getBoundingClientRect();
                        return bounds.top >= top && bounds.bottom <= bottom;
                    }) && getComputedStyle(focused).outlineWidth === '3px';
            }''')
            assert submitted() == set()
            if layout != 'standard':
                browser.close()
                return

            metadata.fill(first)
            confirm.check()
            submit.press('Enter')
            page.wait_for_function('() => window.fixtureUploadCount === 2')
            route, response = held[1]
            assert response.status == 422
            upload(bundle('Earlier valid draft'))
            metadata.focus()
            route.fulfill(response=response)
            browser_api.expect(submit).to_be_enabled()
            browser_api.expect(metadata).to_be_focused()
            assert package_input.get_attribute('aria-invalid') is None
            assert not form.get_by_role('alert').is_visible()
            assert submitted() == set()

            confirm.check()
            submit.press('Enter')
            page.wait_for_function('() => window.fixtureUploadCount === 3')
            route, response = held[2]
            assert response.ok
            assert submitted() == {first}
            upload(bundle('Later valid draft'))
            metadata.fill(second)
            metadata.focus()
            route.fulfill(response=response)
            browser_api.expect(submit).to_be_enabled()
            browser_api.expect(metadata).to_have_value(second)
            browser_api.expect(metadata).to_be_focused()
            browser_api.expect(package_input).to_have_value(re.compile('same-name.tar.gz$'))
            browser_api.expect(status).to_contain_text('Earlier draft:')
            browser_api.expect(confirm).not_to_be_checked()
            assert submitted() == {first}

            page.unroute('**/v1/{browser/,}rpc')
            confirm.check()
            submit.press('Enter')
            browser_api.expect(page.locator('#status')).to_contain_text('submitted for review')
            assert submitted() == {first, second}

            if proposals:
                page.get_by_role('button', name='View skill').press('Enter')
            summary.press('Enter')
            unacknowledged = 'Committed without acknowledgment' if proposals else '4.0.0'
            metadata.fill(unacknowledged)
            upload(bundle('Unacknowledged draft'))

            def drop_response(route):
                if route.request.post_data_json['method'] != method:
                    route.continue_()
                    return
                response = route.fetch()
                assert response.ok
                held.append(response.json()['result'])
                route.abort('connectionreset')

            page.route('**/v1/{browser/,}rpc', drop_response)
            confirm.check()
            submit.press('Enter')
            check = form.get_by_role('button', name='Check submission status')
            browser_api.expect(check).to_be_visible()
            browser_api.expect(submit).to_be_disabled()
            assert submitted() == {first, second, unacknowledged}
            check.press('Enter')
            browser_api.expect(status).to_contain_text('Earlier draft confirmed in the registry.')
            identity = held[-1]['id'] if proposals else f'sample-skill {unacknowledged}'
            browser_api.expect(status).to_contain_text(identity)
            browser_api.expect(submit).to_be_disabled()
            assert len(held) == 4
            assert submitted() == {first, second, unacknowledged}
            browser.close()


def test_browser_restores_private_revision_as_new(tmp_path):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    agent = AgentLibrary(store, {'actor': 'browser-agent', 'kind': 'agent', 'authenticated': True})

    def bundle(title):
        files = {'SKILL.md': (f'---\nname: sample-skill\ndescription: A browser test skill.\n---\n# {title}\n'.encode(), False)}
        return base64.b64encode(pkg.pack(files)).decode()

    agent.tracked_save(bundle('Original'), 0)
    agent.tracked_save(bundle('Current'), 1)
    owner_key = add_token(store.root, 'browser-agent', 'agent')
    operator_key = add_token(store.root, 'operator', tracked_operator=True)

    with browser_server(store.root) as url:
        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page(viewport={'width': 1280, 'height': 900})
            page.set_default_timeout(5000)
            page.goto(url)
            nav = page.get_by_role('navigation', name='Registry sections')
            token_field = page.get_by_label('Skillstore access token')
            connect = page.get_by_role('button', name='Connect', exact=True)
            disconnect = page.get_by_role('button', name='Disconnect', exact=True)
            library = nav.get_by_role('button', name='Agent skills', exact=True)

            token_field.fill(operator_key)
            connect.click()
            library.click()
            browser_api.expect(nav.get_by_role('button', name='Agent revision review', exact=True)).to_have_count(0)
            page.get_by_label('Agent ID', exact=True).fill('browser-agent')
            page.get_by_role('button', name='Open agent library').click()
            page.get_by_role('button', name='Show revisions').click()
            page.get_by_role('heading', name='Revision 1').wait_for()

            revision_one = page.get_by_role('heading', name='Revision 1').locator('xpath=..')
            with page.expect_download() as pending_download:
                revision_one.get_by_role('button', name='Download revision').click()
            assert pending_download.value.suggested_filename == 'sample-skill-r1.tar.gz'

            restore_label = 'Restore revision 1 as new saved revision'
            details = page.locator('details').filter(has=page.get_by_text(restore_label, exact=True))
            details.locator('summary').click()
            browser_api.expect(details.get_by_text(
                'This appends the archived contents of revision 1 if revision 2 is still current.'
            )).to_be_visible()
            details.get_by_role('button', name=restore_label, exact=True).click()
            assert [item['revision'] for item in agent.tracked_history(name='sample-skill')] == [2, 1]
            details.get_by_role('checkbox', name='Confirm this registry change').check()
            details.get_by_role('button', name=restore_label, exact=True).click()
            page.get_by_text('Restored revision 1 as revision 3.', exact=True).wait_for()
            history = agent.tracked_history(name='sample-skill')
            assert [item['revision'] for item in history] == [3, 2, 1]
            assert history[0]['saved_by'] == 'operator'
            assert agent.tracked_package('sample-skill', 3) == agent.tracked_package('sample-skill', 1)
            guidance = page.locator('.restore-guidance')
            request = json.loads(guidance.get_by_label('Resume request fields').input_value())
            assert request == {'resume': {'name': 'sample-skill', 'previous_revision': 2,
                                          'source_revision': 1, 'revision': 3,
                                          'digest': history[0]['digest']}}
            with page.expect_download() as restored_download:
                guidance.get_by_role('button', name='Download restored revision').click()
            assert restored_download.value.path().read_bytes() == agent.tracked_package('sample-skill', 3)

            # Submit revision 1, then make a new private edit before reviewing.
            disconnect.click()
            token_field.fill(owner_key)
            connect.click()
            library.click()
            browser_api.expect(page.get_by_label('Agent ID', exact=True)).to_have_count(0)
            page.get_by_role('button', name='Show revisions').click()
            revision_one = page.get_by_role('heading', name='Revision 1').locator('xpath=..')
            submission = revision_one.locator('details').filter(has_text='Submit for global review')
            submission.locator('summary').click()
            submission.get_by_label('Global version').fill('2.0.0')
            submission.get_by_label('Confirm this registry change').check()
            submission.get_by_role('button', name='Submit for global review').click()
            browser_api.expect(submission.get_by_role('status')).to_have_text(
                'Revision 1, version 2.0.0: pending independent review.')
            agent.tracked_save(bundle('New private draft'), 3)

            disconnect.click()
            token_field.fill(add_token(store.root, 'reader'))
            connect.click()
            browser_api.expect(nav).to_be_visible()
            browser_api.expect(library).to_have_count(0)
            browser_api.expect(nav.get_by_role('button', name='Agent revision review', exact=True)).to_have_count(0)
            disconnect.click()

            token_field.fill(add_token(store.root, 'reviewer'))
            connect.click()
            nav.get_by_role('button', name='Agent revision review', exact=True).click()
            browser_api.expect(library).to_have_count(0)
            ticket = page.locator('article').filter(has=page.get_by_role('heading', name='sample-skill 2.0.0'))
            browser_api.expect(ticket.get_by_text('browser-agent · revision 1 · submitted by browser-agent')).to_be_visible()
            with page.expect_download() as downloaded:
                ticket.get_by_role('button', name='Download submitted version').click()
            submitted_bytes = downloaded.value.path().read_bytes()
            assert pkg.unpack(submitted_bytes) == pkg.unpack(base64.b64decode(bundle('Original')))
            ticket.get_by_role('button', name='Open agent review').click()
            approval = page.locator('#detail-content details').filter(has_text='Approve and publish globally')
            approval.locator('summary').click()
            approval.get_by_label('Confirm this registry change').check()
            approval.get_by_role('button', name='Approve and publish globally').click()
            browser_api.expect(page.get_by_text('No agent revisions awaiting review.')).to_be_visible()
            published = store.release('sample-skill', '2.0.0')
            assert published['status'] == 'reviewed'
            assert published['review']['reviewer'] == 'reviewer'
            assert pkg.unpack(store.package('sample-skill', '2.0.0')) == pkg.unpack(submitted_bytes)
            assert agent.tracked_history(name='sample-skill')[0]['revision'] == 4

            browser.close()



@pytest.mark.parametrize('phase', ['package-read', 'save-response', 'list-readback'])
def test_browser_restore_keeps_write_and_view_lifetimes_separate(tmp_path, phase):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    agent = AgentLibrary(store, {'actor': 'browser-agent', 'kind': 'agent', 'authenticated': True})

    def bundle(title):
        return pkg.pack({'SKILL.md': (
            f'---\nname: sample-skill\ndescription: A browser test skill.\n---\n# {title}\n'.encode(), False,
        )})

    agent.tracked_save(base64.b64encode(bundle('Original')).decode(), 0)
    agent.tracked_save(base64.b64encode(bundle('Current')).decode(), 1)
    key = add_token(store.root, 'browser-agent', 'agent')
    with browser_server(store.root) as url:
        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page()
            page.set_default_timeout(5000)
            origin = url.rstrip('/')
            page.goto(origin)
            page.get_by_label('Skillstore access token').fill(key)
            page.get_by_role('button', name='Connect', exact=True).click()
            nav = page.get_by_role('navigation', name='Registry sections')
            nav.get_by_role('button', name='Agent skills').click()
            page.get_by_role('button', name='Show revisions').click()
            label = 'Restore revision 1 as new saved revision'
            details = page.locator('details').filter(has=page.get_by_text(label, exact=True))
            details.locator('summary').click()
            details.get_by_label('Confirm this registry change').check()
            restore = details.get_by_role('button', name=label, exact=True)
            restore_button = restore.element_handle()
            method = {'package-read': 'tracked_package', 'save-response': 'tracked_save',
                      'list-readback': 'tracked_list'}[phase]
            held = []

            def hold_request(route):
                if route.request.post_data_json['method'] == method and not held:
                    held.append((route, route.fetch()))
                    page.evaluate('() => { window.fixtureResponseHeld = true; }')
                else:
                    route.continue_()

            page.route(f'{origin}/v1/{{browser/,}}rpc', hold_request)
            restore.click()
            page.wait_for_function('() => window.fixtureResponseHeld === true')
            assert restore_button.evaluate('button => button.disabled')
            route, response = held[0]
            if phase == 'save-response':
                # The restore committed, but the browser hasn't received the acknowledgment.
                assert agent.tracked_history(name='sample-skill')[0]['revision'] == 3
                page.get_by_role('button', name='Show revisions').click()
                route.fulfill(response=response)
                page.wait_for_function('(button) => !button.disabled', arg=restore_button)
                browser_api.expect(page.locator('#view article > p').filter(has_text='Revision 3')).to_be_visible()
                browser.close()
                return

            if phase == 'list-readback':
                # The restore write has resolved, but its list refresh is still pending.
                page.get_by_label('Skill package (.tar.gz)').set_input_files({
                    'name': 'sample-skill.tar.gz', 'mimeType': 'application/gzip', 'buffer': bundle('Another edit'),
                })
                page.get_by_label('Current revision (0 for a new skill)').fill('3')
                save = page.get_by_role('button', name='Save private revision')
                assert agent.tracked_history(name='sample-skill')[0]['revision'] == 3
                save.click()
                assert save.is_enabled(), 'A second write started before the first readback completed'

            nav.get_by_role('button', name='Catalog').click()
            status = page.locator('#status')
            browser_api.expect(status).to_have_text('0 skills found.')
            assert len(held) == 1, 'Expected exactly one deferred response'
            route.fulfill(response=response)
            page.wait_for_function('(button) => !button.disabled', arg=restore_button)
            expected_revisions = [2, 1] if phase == 'package-read' else [3, 2, 1]
            assert [item['revision'] for item in agent.tracked_history(name='sample-skill')] == expected_revisions
            browser_api.expect(status).to_have_text('0 skills found.')
            browser.close()



@pytest.mark.parametrize('width', [320, 1440])
def test_browser_keyboard_focus_after_connect_and_filter(tmp_path, width):
    browser_api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    reviewer = add_token(store.root, 'reviewer')
    with browser_server(store.root) as url:
        with browser_api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page(viewport={'width': width, 'height': 844})
            page.goto(url)
            token = page.get_by_label('Skillstore access token')
            status = page.locator('#status')

            token.fill('mistyped-token')
            token.press('Tab')
            browser_api.expect(page.get_by_role('button', name='Connect', exact=True)).to_be_focused()
            page.keyboard.press('Enter')
            browser_api.expect(status).to_contain_text('Access denied')
            browser_api.expect(token).to_be_focused()

            token.fill(reviewer)
            token.press('Tab')
            page.keyboard.press('Enter')
            browser_api.expect(status).to_contain_text('0 skills found.')
            browser_api.expect(page.get_by_role('button', name='Global catalog', exact=True)).to_be_focused()

            filters = page.get_by_role('button', name='Apply filters')
            page.get_by_label('Include unreviewed').press('Tab')
            browser_api.expect(filters).to_be_focused()
            page.keyboard.press('Enter')
            browser_api.expect(filters).to_be_enabled()
            browser_api.expect(filters).to_be_focused()
            browser.close()



def test_browser_improvement_draft_requires_discard_confirmation(tmp_path):
    api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    archive = pkg.pack({'SKILL.md': (
        b'---\nname: sample-skill\ndescription: A browser test skill.\n---\n# Test skill\n', False
    )})
    store.submit(archive, '1.0.0', make_actor('author'), {})
    store.review('sample-skill', '1.0.0', 'approve', make_actor('reviewer'))
    author = add_token(store.root, 'author')
    with browser_server(store.root) as url:
        with api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            for width in (390, 1440):
                page = browser.new_page(viewport={'width': width, 'height': 844})
                page.set_default_timeout(5000)
                writes = []

                def record(request):
                    if request.url.endswith(('/v1/rpc', '/v1/browser/rpc')) and request.post_data_json.get('method') == 'propose':
                        writes.append(request)

                page.on('request', record)
                page.goto(url)
                page.get_by_label('Skillstore access token').fill(author)
                page.get_by_role('button', name='Connect', exact=True).click()
                view = page.get_by_role('button', name='View skill')
                dialog = page.locator('#detail')

                def open_proposal():
                    view.click()
                    dialog.locator('summary', has_text='Propose an improvement').click()
                    return dialog.locator('details[open]')

                form = open_proposal()
                rationale = form.get_by_label('Rationale')
                source = form.get_by_label('Source revision')
                package = form.get_by_label('Skill package')
                rationale.fill('Proposal draft to keep')
                source.fill('test-source')
                package.set_input_files({'name': 'draft.tar.gz', 'mimeType': 'application/gzip', 'buffer': archive})

                def check_draft():
                    api.expect(dialog).to_be_visible()
                    api.expect(rationale).to_have_value('Proposal draft to keep')
                    api.expect(source).to_have_value('test-source')
                    assert package.evaluate('input => input.files[0]?.name') == 'draft.tar.gz'

                for dismiss in (lambda: page.keyboard.press('Escape'),
                                lambda: dialog.get_by_role('button', name='Close', exact=True).click()):
                    warnings = []

                    def keep(alert):
                        warnings.append(alert.message)
                        alert.dismiss()

                    page.once('dialog', keep)
                    dismiss()
                    assert warnings == ['Discard this unsent improvement proposal?']
                    check_draft()

                page.once('dialog', lambda alert: alert.accept())
                page.keyboard.press('Escape')
                api.expect(dialog).not_to_be_visible()
                open_proposal()
                api.expect(rationale).to_have_value('')
                api.expect(source).to_have_value('')
                assert package.evaluate('input => input.files.length') == 0
                page.keyboard.press('Escape')
                api.expect(dialog).not_to_be_visible()
                assert not writes
                page.close()
            browser.close()


def test_browser_review_controls_follow_registry_role(tmp_path):
    api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])

    def bundle(text):
        return pkg.pack({'SKILL.md': (
            ('---\nname: sample-skill\ndescription: Role fixture.\n---\n# ' + text + '\n').encode(), False
        )})

    store.submit(bundle('baseline'), '1.0.0', make_actor('author'), {})
    store.review('sample-skill', '1.0.0', 'approve', make_actor('reviewer'))
    store.submit(bundle('candidate'), '2.0.0', make_actor('author'), {})
    proposal = store.propose(bundle('proposed revision'), 'sample-skill', make_actor('author'), 'Suggestion')
    tokens = [(False, add_token(store.root, 'reader')), (True, add_token(store.root, 'reviewer'))]
    with browser_server(store.root) as url:
        with api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            for width in (390, 1440):
                for reviewer, token in tokens:
                    page = browser.new_page(viewport={'width': width, 'height': 844})
                    page.set_default_timeout(5000)
                    decisions = []

                    def record(request):
                        if request.url.endswith(('/v1/rpc', '/v1/browser/rpc')) and request.post_data_json.get('method') in {
                            'decide_proposal', 'review'
                        }:
                            decisions.append(request)

                    page.on('request', record)
                    page.goto(url)
                    page.get_by_label('Skillstore access token').fill(token)
                    page.get_by_role('button', name='Connect', exact=True).click()
                    page.get_by_role('button', name='Proposals', exact=True).click()
                    page.get_by_role('button', name='Review proposal' if reviewer else 'View proposal').click()
                    dialog = page.locator('#detail')
                    dialog.get_by_role('button', name='Show proposed changes').click()
                    api.expect(dialog.locator('pre').last).to_contain_text('proposed revision')
                    for label in ('Accept and publish proposal', 'Reject proposal'):
                        api.expect(dialog.locator('summary', has_text=label)).to_have_count(int(reviewer))
                    api.expect(dialog.get_by_text('Read-only: only reviewers can decide this proposal.')).to_have_count(
                        int(not reviewer))
                    dialog.get_by_role('button', name='Close', exact=True).click()
                    page.get_by_role('button', name='Global catalog', exact=True).click()
                    page.get_by_label('Include unreviewed').check()
                    page.get_by_role('button', name='Apply filters').click()
                    page.get_by_role('button', name='View skill').click()
                    pending = dialog.locator('.release', has=page.get_by_role(
                        'heading', name='2.0.0 · pending', exact=True))
                    pending.get_by_role('button', name='Release details').click()
                    api.expect(pending.locator('pre')).to_contain_text('2.0.0')
                    for label in ('Approve release', 'Reject release'):
                        api.expect(pending.locator('summary', has_text=label)).to_have_count(int(reviewer))
                    api.expect(pending.get_by_text('Read-only: only reviewers can decide this release.')).to_have_count(
                        int(not reviewer))
                    assert not decisions
                    page.close()
            browser.close()
        assert store.release('sample-skill', '2.0.0')['status'] == 'pending'
        assert store.proposal(proposal['id'])['status'] == 'open'


def test_browser_proposal_queue_empty_recovery_and_review_keep_filters(tmp_path):
    api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    proposals = {}
    for name in ('alpha-skill', 'bravo-skill'):
        archive = pkg.pack({'SKILL.md': (
            f'---\nname: {name}\ndescription: Queue fixture.\n---\n# Baseline\n'.encode(), False
        )})
        update = pkg.pack({'SKILL.md': (
            f'---\nname: {name}\ndescription: Queue fixture.\n---\n# Updated\n'.encode(), False
        )})
        store.submit(archive, '1.0.0', make_actor('author'), {})
        store.review(name, '1.0.0', 'approve', make_actor('reviewer'))
        proposals[name] = store.propose(update, name, make_actor('author'), 'Improve it')['id']
    token = add_token(store.root, 'reviewer')
    with browser_server(store.root) as url:
        with api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page(viewport={'width': 390, 'height': 700})
            page.set_default_timeout(5000)
            page.goto(url)
            page.get_by_label('Skillstore access token').fill(token)
            page.get_by_role('button', name='Connect', exact=True).click()
            page.get_by_role('button', name='Proposals', exact=True).click()
            query = page.get_by_label('Skill name')
            open_only = page.get_by_label('Open only')
            apply = page.get_by_role('button', name='Apply filters')
            results = page.get_by_role('button', name='Review proposal')
            api.expect(results).to_have_count(2)
            query.fill('no-such-skill')
            apply.click()
            api.expect(page.get_by_role('heading', name='No matching proposals')).to_be_visible()
            page.get_by_role('button', name='Clear filters').click()
            api.expect(results).to_have_count(2)
            api.expect(query).to_be_focused()
            api.expect(query).to_have_value('')
            api.expect(open_only).to_be_checked()

            def reject_visible_proposal():
                results.click()
                page.locator('#detail summary', has_text='Reject proposal').click()
                form = page.locator('#detail details[open]')
                form.get_by_label('Confirm this registry change').check()
                form.get_by_role('button', name='Reject proposal').click()
                api.expect(page.locator('#status')).to_have_text('Registry updated.')

            query.fill('alpha-skill')
            open_only.uncheck()
            apply.click()
            api.expect(results).to_have_count(1)
            reject_visible_proposal()
            assert store.proposal(proposals['alpha-skill'])['status'] == 'rejected'
            api.expect(query).to_have_value('alpha-skill')
            api.expect(open_only).not_to_be_checked()
            api.expect(page.get_by_role('heading', name='alpha-skill')).to_be_visible()
            api.expect(page.get_by_role('heading', name='bravo-skill')).to_have_count(0)
            api.expect(results).to_be_focused()

            query.fill('')
            open_only.check()
            apply.click()
            api.expect(results).to_have_count(1)
            reject_visible_proposal()
            assert store.proposal(proposals['bravo-skill'])['status'] == 'rejected'
            api.expect(page.get_by_role('heading', name='No open proposals')).to_be_visible()
            api.expect(page.get_by_role('button', name='Clear filters')).to_have_count(0)
            api.expect(page.get_by_role('heading', name='Proposal queue')).to_be_focused()
            browser.close()


def test_browser_mobile_release_upload_error_is_visible_and_retryable(tmp_path):
    api = pytest.importorskip('playwright.sync_api')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    token = add_token(store.root, 'author')
    bundle = pkg.pack({'SKILL.md': (
        b'---\nname: sample-skill\ndescription: Upload fixture.\n---\n# Test skill\n', False
    )})
    with browser_server(store.root) as url:
        with api.sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=os.getenv('SKILLSTORE_TEST_CHROMIUM'))
            page = browser.new_page(viewport={'width': 320, 'height': 660})
            page.set_default_timeout(5000)
            page.goto(url)
            page.get_by_label('Skillstore access token').fill(token)
            page.get_by_role('button', name='Connect', exact=True).click()
            page.locator('summary', has_text='Submit release candidate').click()
            form = page.locator('#view details[open]')
            package = form.get_by_label('Skill package')
            version = form.get_by_label('Release version')
            confirm = form.get_by_label('Confirm this registry change')
            submit = form.get_by_role('button', name='Submit release candidate')
            package.set_input_files({'name': 'candidate.tar.gz', 'mimeType': 'application/gzip',
                                     'buffer': b'not a gzip archive'})
            version.fill('2.0.0')
            confirm.check()
            submit.click()
            feedback = form.get_by_role('alert')
            api.expect(feedback).to_contain_text('unreadable package archive')
            api.expect(feedback).to_be_in_viewport()
            api.expect(package).to_be_focused()
            api.expect(package).to_have_attribute('aria-invalid', 'true')
            assert feedback.get_attribute('id') == package.get_attribute('aria-describedby')
            assert store.list_skills(include_unreviewed=True) == []
            api.expect(version).to_have_value('2.0.0')
            assert package.evaluate('input => input.files[0]?.name') == 'candidate.tar.gz'
            api.expect(submit).to_be_enabled()
            package.set_input_files({'name': 'corrected.tar.gz', 'mimeType': 'application/gzip',
                                     'buffer': bundle})
            api.expect(feedback).not_to_be_visible()
            confirm.check()
            submit.click()
            api.expect(page.locator('#status')).to_contain_text('sample-skill 2.0.0 submitted for review')
            assert store.release('sample-skill', '2.0.0')['status'] == 'pending'

            page.locator('summary', has_text='Submit release candidate').click()
            package.set_input_files({'name': 'duplicate.tar.gz', 'mimeType': 'application/gzip',
                                     'buffer': bundle})
            version.fill('2.0.0')
            confirm.check()
            submit.click()
            api.expect(feedback).to_contain_text('Release candidate was not submitted:')
            api.expect(feedback).to_contain_text('already exists')
            api.expect(feedback).to_be_in_viewport()
            api.expect(submit).to_be_enabled()
            api.expect(form.get_by_role('button', name='Check submission status')).not_to_be_visible()

            # The real registry accepts a second release, but its response
            # never reaches the page. This is not a definite rejection.
            accepted = []

            def lose_submit_response(route):
                if route.request.post_data_json['method'] != 'submit':
                    route.continue_()
                    return
                response = route.fetch()
                accepted.append((response.status, response.json()['ok']))
                route.abort()

            page.route('**/v1/{browser/,}rpc', lose_submit_response)
            package.set_input_files({'name': 'keep.tar.gz', 'mimeType': 'application/gzip', 'buffer': bundle})
            version.fill('2.1.0')
            confirm.check()
            submit.click()
            recovery = form.get_by_role('status')
            check = form.get_by_role('button', name='Check submission status')
            api.expect(recovery).to_contain_text('Release 2.1.0.')
            api.expect(recovery).to_contain_text('The registry may have received the earlier submission.')
            api.expect(recovery).to_be_in_viewport()
            api.expect(check).to_be_in_viewport()
            api.expect(version).to_have_value('2.1.0')
            assert package.evaluate('input => input.files[0]?.name') == 'keep.tar.gz'
            api.expect(submit).to_be_disabled()
            assert accepted == [(200, True)]
            written = store.release('sample-skill', '2.1.0')
            assert written['status'] == 'pending'

            check.click()
            api.expect(page.locator('#status')).to_contain_text('Earlier draft confirmed in the registry.')
            api.expect(submit).to_be_disabled()
            assert accepted == [(200, True)]
            assert store.release('sample-skill', '2.1.0') == written
            browser.close()
