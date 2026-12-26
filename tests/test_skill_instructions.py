"""Exercise validated, digest-pinned instructions through HTTP and the dashboard."""

import base64
from contextlib import contextmanager
import os
from threading import Thread

import pytest

from skillstore import package
from skillstore.errors import Conflict, IntegrityError, NotReviewed, PermissionDenied, UsageError
from skillstore.remote import RemoteStore
from skillstore.server import add_token, make_server
from skillstore.store import LocalStore, make_actor


def skill(name, body):
    return f"---\r\nname: {name}\r\ndescription: Synthetic instruction fixture.\r\n---\r\n{body}".encode()


def archive(source):
    return package.pack({"SKILL.md": (source, False)})


@contextmanager
def running(root):
    with make_server(str(root), require_token_for_read=True, quiet=True) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join(5)


@pytest.fixture
def stored(tmp_path):
    root = tmp_path / "registry"
    store = LocalStore.init(root, ["reviewer"])
    tokens = {actor: add_token(root, actor, kind, tracked_operator=actor == "operator")
              for actor, kind in [("owner", "agent"), ("peer", "agent"), ("reader", "human"),
                                  ("operator", "human"), ("reviewer", "human")]}
    reviewed = skill("catalog-skill", "## Read the catalog fixture\r\n\r\n1. Compare the checked label.\r\n")
    draft = skill("catalog-skill", "# Unreleased marker\r\n")
    other = skill("different-skill", "## Second catalog skill\r\n")
    private = skill("pending-skill", "# First private review ✓\r\n\r\n- Check the item.\r\n- Keep the reference.\r\n\r\n"
                    "```text\r\nexact code sample\r\n```\r\n\r\n"
                    "<b>Literal markup</b> [literal link](https://example.invalid/resource)\r\n")
    publisher, reviewer = make_actor("publisher", "agent"), make_actor("reviewer")

    def release(source, version, approve=False):
        row = store.submit(archive(source), version, actor=publisher)
        return store.review(row["name"], version, "approve", actor=reviewer) if approve else row

    published = release(reviewed, "1.0.0", approve=True)
    unpublished = release(draft, "2.0.0")
    another = release(other, "1.0.0", approve=True)
    with running(root) as url:
        clients = {actor: RemoteStore(url, token) for actor, token in tokens.items()}
        owner = clients["owner"]
        owner._call("tracked_save", expected_revision=0, package_b64=base64.b64encode(archive(private)).decode())
        ticket = owner._call("tracked_submit", name="pending-skill", revision=1, version="1.0.0")
        updated = skill("pending-skill", "# Unsubmitted revision\r\n")
        owner._call("tracked_save", expected_revision=1, package_b64=base64.b64encode(archive(updated)).decode())
        yield url, store, clients, tokens, (published, unpublished, another, ticket), (reviewed, draft, other, private)


def test_instruction_reads_are_exact_and_authorized(stored):
    url, store, clients, _, rows, sources = stored
    public, draft, _, ticket = rows
    reviewed_bytes, _, _, private_bytes = sources
    public_ref = {key: public[key] for key in ("name", "version", "digest")}
    private_ref = {key: ticket[key] for key in ("id", "digest")}
    assert clients["reader"]._call("skill_instructions", **public_ref) == {
        **public_ref, "text": reviewed_bytes.decode(),
    }
    assert clients["owner"]._call("skill_instructions", **public_ref)["text"] == reviewed_bytes.decode()
    assert clients["reviewer"]._call("tracked_review_instructions", **private_ref) == {
        **private_ref, "name": ticket["name"], "version": ticket["version"], "revision": 1,
        "text": private_bytes.decode(),
    }
    context = clients["reviewer"]._call("tracked_review_context", id=ticket["id"])
    assert context["comparison"] is None and "instructions" not in context["package"] and "text" not in context["package"]
    for actor in ("owner", "peer", "operator", "reader"):
        with pytest.raises(PermissionDenied):
            clients[actor]._call("tracked_review_instructions", **private_ref)
    with pytest.raises(PermissionDenied):
        RemoteStore(url)._call("skill_instructions", **public_ref)
    with pytest.raises(NotReviewed):
        clients["reader"]._call("skill_instructions", **{key: draft[key] for key in ("name", "version", "digest")})
    with pytest.raises(Conflict):
        clients["reader"]._call("skill_instructions", **{**public_ref, "digest": "sha256:" + "0"*64})
    with pytest.raises(Conflict):
        clients["reviewer"]._call("tracked_review_instructions", **{**private_ref, "digest": "sha256:" + "0"*64})
    with pytest.raises(UsageError):
        clients["reviewer"]._call("tracked_review_instructions", **{**private_ref, "digest": "not-a-digest"})

    store.withdraw(public["name"], public["version"], reason="Synthetic withdrawal", actor=make_actor("reviewer"))
    with pytest.raises(NotReviewed):
        clients["reader"]._call("skill_instructions", **public_ref)


def test_instruction_read_refuses_corrupt_package(stored):
    _, store, clients, _, rows, _ = stored
    public, _, _, ticket = rows
    package_path = store._version_dir(public["name"], public["version"]) / "package" / "SKILL.md"
    package_path.write_bytes(skill(public["name"], "Different bytes.\r\n"))
    with pytest.raises(IntegrityError, match="failed verification") as error:
        clients["reader"]._call("skill_instructions", **{key: public[key] for key in ("name", "version", "digest")})
    assert str(store.root) not in error.value.message
    # The unrelated tracked ticket's immutable bytes still work.
    assert clients["reviewer"]._call("tracked_review_instructions", id=ticket["id"],
                                     digest=ticket["digest"])["revision"] == 1


def connect(page, url, token):
    page.goto(url)
    page.get_by_label("Skillstore access token").fill(token)
    page.get_by_role("button", name="Connect", exact=True).click()


def launch(pw):
    engine = os.getenv("SKILLSTORE_TEST_BROWSER", "chromium")
    if engine == "chromium":
        return pw.chromium.launch(executable_path=os.getenv("SKILLSTORE_TEST_CHROMIUM"), chromium_sandbox=True)
    return getattr(pw, engine).launch()


@pytest.mark.parametrize("width", [320, 390, 1440])
def test_browser_first_pending_and_reviewed_instructions(stored, width):
    api = pytest.importorskip("playwright.sync_api")
    url, _, _, tokens, _, (_, _, _, exact) = stored
    with api.sync_playwright() as pw:
        browser = launch(pw)
        page = browser.new_page(viewport={"width": width, "height": 510})
        page.set_default_timeout(7000)
        calls = []

        def record(request):
            if request.url.endswith("/v1/browser/rpc"):
                calls.append(request.post_data_json["method"])

        page.on("request", record)
        connect(page, url, tokens["reviewer"])
        page.get_by_role("button", name="Agent revision review", exact=True).click()
        page.get_by_role("button", name="Open agent review", exact=True).click()
        dialog = page.get_by_role("dialog")
        api.expect(dialog.get_by_text("No reviewed global release exists for this skill.")).to_be_visible()
        assert "tracked_review_instructions" not in calls
        control = dialog.get_by_text("Read skill instructions", exact=True)
        control.focus()
        page.keyboard.press("Enter")
        reading = dialog.get_by_role("region", name="Rendered skill instructions")
        api.expect(reading.get_by_role("heading", name="First private review ✓")).to_be_visible()
        api.expect(control).to_be_focused()
        api.expect(reading.get_by_text("Check the item.", exact=True)).to_be_visible()
        api.expect(reading.locator("pre code")).to_have_text("exact code sample")
        assert "<b>Literal markup</b>" in reading.inner_text()
        assert not reading.locator("b, a, img, script, iframe").count()
        assert calls.count("tracked_review_instructions") == 1
        raw = dialog.get_by_text("View SKILL.md source", exact=True)
        raw.focus()
        page.keyboard.press("Enter")
        assert dialog.locator('pre[aria-label="Exact SKILL.md source"]').text_content() == exact.decode()
        if width == 390 and browser.browser_type.name == "chromium":
            page.context.new_cdp_session(page).send("Emulation.setPageScaleFactor", {"pageScaleFactor": 1.25})
            assert page.evaluate("() => window.visualViewport.scale") == 1.25
        assert page.locator("dialog").evaluate("node => node.scrollWidth <= node.clientWidth + 1")
        page.keyboard.press("Escape")
        api.expect(dialog).not_to_be_visible()
        page.get_by_role("button", name="Global catalog", exact=True).click()
        page.get_by_role("article").filter(has=page.get_by_role("heading", name="catalog-skill", exact=True)
                                          ).get_by_role("button", name="View skill").click()
        api.expect(dialog.get_by_role("heading", name="2.0.0 · pending")).to_be_visible()
        api.expect(dialog.get_by_text("Read skill instructions", exact=True)).to_have_count(1)
        assert "skill_instructions" not in calls
        dialog.get_by_text("Read skill instructions", exact=True).click()
        api.expect(dialog.get_by_role("heading", name="Read the catalog fixture")).to_be_visible()
        api.expect(dialog.get_by_text("Compare the checked label.", exact=True)).to_be_visible()
        assert calls.count("skill_instructions") == 1
        assert "First private review" not in dialog.inner_text()
        assert "Unreleased marker" not in dialog.inner_text()
        browser.close()


def test_browser_ignores_delayed_instruction_from_previous_selection(stored):
    api = pytest.importorskip("playwright.sync_api")
    url, _, _, tokens, _, _ = stored
    with api.sync_playwright() as pw:
        browser = launch(pw)
        page = browser.new_page(viewport={"width": 390, "height": 510})
        page.set_default_timeout(7000)
        attempted = []
        held = []

        def gate(route):
            request = route.request.post_data_json
            if request["method"] != "skill_instructions":
                route.continue_()
                return
            target = request["params"]["name"]
            attempted.append(target)
            if target == "catalog-skill":
                held.append((route, route.fetch()))
                page.evaluate('() => { document.body.dataset.instructionResponseHeld = "true"; }')
                return
            if attempted.count(target) == 1:
                reply = route.fetch().json()
                reply["result"].update(digest="sha256:" + "0"*64, text="Wrong package marker")
                route.fulfill(json=reply)
            else:
                route.continue_()

        page.route(f"{url}/v1/browser/rpc", gate)
        connect(page, url, tokens["reader"])
        dialog = page.get_by_role("dialog")

        def show(name):
            page.get_by_role("article").filter(has=page.get_by_role("heading", name=name, exact=True)
                                              ).get_by_role("button", name="View skill").click()
            dialog.get_by_text("Read skill instructions", exact=True).click()

        show("catalog-skill")
        api.expect(dialog.get_by_text("Loading skill instructions…")).to_be_visible()
        api.expect(page.locator("body")).to_have_attribute("data-instruction-response-held", "true")
        assert len(held) == 1
        page.keyboard.press("Escape")
        show("different-skill")
        api.expect(dialog.get_by_text("The instructions did not match the selected package.")).to_be_visible()
        assert "Wrong package marker" not in dialog.inner_text()
        route, response = held[0]
        route.fulfill(response=response)
        retry = dialog.get_by_role("button", name="Retry instructions")
        retry.press("Enter")
        api.expect(dialog.get_by_role("heading", name="Second catalog skill")).to_be_visible()
        assert "Read the catalog fixture" not in dialog.inner_text()
        assert attempted == ["catalog-skill", "different-skill", "different-skill"]
        browser.close()
