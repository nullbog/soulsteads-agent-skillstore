"""Private hook reconciliation through the actual Skillstore HTTP registry."""

import base64
from contextlib import closing, contextmanager, suppress
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
from threading import Event, Thread
from types import ModuleType

import pytest

from skillstore import package
from skillstore.errors import PermissionDenied
from skillstore.install import Installation
from skillstore.remote import RemoteStore
from skillstore.server import TRACKED_METHODS, add_token, make_server
from skillstore.store import LocalStore, make_actor


ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "plugins" / "skillstore-sync"
NAME = "test-skill"
FILE = "references/rule.txt"


@contextmanager
def registry(store, drops):
    with make_server(str(store), require_token_for_read=True, quiet=True) as server:
        send = server.RequestHandlerClass._send

        def send_or_drop(handler, status, payload):
            receipt = payload.get("result")
            if status == 200 and isinstance(receipt, dict) and drops and drops[0] in receipt:
                drops.pop(0)
                handler.connection.shutdown(socket.SHUT_RDWR)
                return
            send(handler, status, payload)

        server.RequestHandlerClass._send = send_or_drop
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join(5)


@pytest.fixture
def system(tmp_path):
    store = tmp_path / "registry"
    LocalStore.init(store, ["reviewer"])
    tokens = {name: add_token(store, name, kind) for name, kind in (
        ("agent", "agent"), ("peer", "agent"), ("reviewer", "human"),
    )}
    token_file = tmp_path / "agent.token"
    token_file.write_text(tokens["agent"] + "\n")
    token_file.chmod(0o600)
    executable = tmp_path / "skillstore"
    executable.write_text(f"#!{sys.executable}\n"
                          "import os, sys\n"
                          "assert 'SKILLSTORE_TOKEN' not in os.environ\n"
                          f"sys.path.insert(0, {str(ROOT / 'src')!r})\n"
                          "from skillstore.cli import main\n"
                          "raise SystemExit(main())\n")
    executable.chmod(0o700)
    profile = tmp_path / "profile"
    skill = profile / "skills" / "category" / NAME
    (skill / "references").mkdir(parents=True)
    skill.parent.chmod(0o755)
    (skill / "SKILL.md").write_text(f"---\nname: {NAME}\ndescription: Synthetic skill.\n---\nUse the rule.\n")
    (skill / FILE).write_text("first\n")
    drops = []
    with registry(store, drops) as url:
        request = {
            "schema": 1, "profile": str(profile), "scope": "hermes-profile", "root": str(profile),
            "state_dir": str(profile / "skillstore-sync"), "registry": url, "owner": "agent",
            "token_file": str(token_file), "executable": str(executable),
            "skills": {NAME: {"expected_revision": 0, "path": f"category/{NAME}"}},
        }
        clients = {name: RemoteStore(url, token) for name, token in tokens.items()}
        yield request, skill, clients, drops, store


def helper(request, *, check=True):
    result = subprocess.run([sys.executable, "-IB", str(PLUGIN / "sync.py")],
                            input=json.dumps(request), text=True, capture_output=True,
                            timeout=15, env={**os.environ, "SKILLSTORE_TOKEN": "must-not-reach-cli"})
    if not check:
        return result
    assert result.returncode == 0, result.stderr
    return json.loads(result.stdout)["skills"][NAME]


def history(clients):
    return clients["agent"]._call("tracked_history", name=NAME)


def tracked_files(client, revision):
    receipt = client._call("tracked_package", name=NAME, revision=revision)
    return package.unpack(base64.b64decode(receipt["package_b64"]))


@contextmanager
def interrupted_delivery(registry_url, outcomes):
    """Forward raw RPC bytes and deliberately break only tracked-save responses."""
    delayed = []
    saves = []
    answered = Event()

    def upstream(body, authorization):
        with closing(HTTPConnection("127.0.0.1", int(registry_url.rsplit(":", 1)[1]), timeout=5)) as connection:
            connection.request("POST", "/v1/rpc", body, {"Content-Type": "application/json",
                                                        "Authorization": authorization})
            response = connection.getresponse()
            return response.status, response.read()

    class Relay(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            destination = body, self.headers["Authorization"]
            is_save = json.loads(body)["method"] == "tracked_save"
            if is_save:
                action = next(outcomes, None)
                if action == "hold":
                    delayed.append(destination)
                    saves.append("held")
                    self.connection.shutdown(socket.SHUT_RDWR)
                    return
                if action == "release-first":
                    status, _ = upstream(*delayed.pop(0))
                    saves.append(status)
            status, receipt = upstream(*destination)
            if is_save:
                saves.append(status)
                answered.set()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            with suppress(BrokenPipeError, ConnectionResetError):
                self.wfile.write(receipt)

    with ThreadingHTTPServer(("127.0.0.1", 0), Relay) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", saves, answered
        finally:
            server.shutdown()
            thread.join(5)


@pytest.mark.parametrize("late", [False, True])
def test_two_uncertain_save_candidates_recover_exact_winner(system, late):
    request, skill, clients, _, _ = system
    policy = request["skills"][NAME]
    policy["review_version"] = "1.0.0"
    state_file = Path(request["state_dir"], "state.json")
    with interrupted_delivery(request["registry"], iter(["hold", "release-first" if late else "discard"])) as (url, saves, answered):
        request["registry"] = url
        assert helper(request)["status"] == "registry-unavailable"
        first = json.loads(state_file.read_text())
        assert first["schema"] == 1
        assert not history(clients)
        policy["review_version"] = "2.0.0"
        (skill / FILE).write_text("second body\n")
        second = helper(request)
        if late:
            assert second["status"] in ("conflict", "registry-unavailable")
            assert answered.wait(5) and saves == ["held", 200, 409]
            state = json.loads(state_file.read_text())
            assert state["schema"] == 2 and state["skills"][NAME]["save"] == first["skills"][NAME]["save"]
            alternate, = state["skills"][NAME]["save_alternates"]
            assert alternate["version"] == "2.0.0"
            assert tracked_files(clients["agent"], 1)[FILE][0] == b"first\n"
            assert clients["reviewer"]._call("tracked_reviews") == []
            assert helper(request)["revision"] == 2
            assert tracked_files(clients["agent"], 2)[FILE][0] == b"second body\n"
            assert saves == ["held", 200, 409, 200]
        else:
            assert second["status"] == "submitted" and second["revision"] == 1
            assert tracked_files(clients["agent"], 1)[FILE][0] == b"second body\n"
            assert saves == ["held", 200]
        ticket, = clients["reviewer"]._call("tracked_reviews")
        assert ticket["version"] == "2.0.0" and ticket["revision"] == (2 if late else 1)
        assert ticket["digest"] == history(clients)[0]["digest"]
        assert json.loads(state_file.read_text())["schema"] == 1
        assert "save_alternates" not in json.loads(state_file.read_text())["skills"][NAME]
        assert helper(request)["status"] == "unchanged"
        assert clients["reviewer"]._call("tracked_reviews") == [ticket]
        if late:
            policy["review_version"] = "1.0.0"
            assert helper(request)["revision"] == 1
            old_ticket, = [row for row in clients["reviewer"]._call("tracked_reviews")
                           if row["version"] == "1.0.0"]
            assert old_ticket["revision"] == 1 and old_ticket["digest"] == history(clients)[1]["digest"]


def test_uncertain_same_digest_keeps_original_policy(system):
    request, _, clients, _, _ = system
    policy = request["skills"][NAME]
    with interrupted_delivery(request["registry"], iter(["hold"])) as (url, _, _):
        request["registry"] = url
        policy["review_version"] = "1.0.0"
        assert helper(request)["status"] == "registry-unavailable"
        policy["review_version"] = "2.0.0"
        assert helper(request) == {"status": "saved", "revision": 1}
        assert clients["reviewer"]._call("tracked_reviews") == []
        policy["review_version"] = "1.0.0"
        assert helper(request)["status"] == "submitted"
        ticket, = clients["reviewer"]._call("tracked_reviews")
        assert ticket["version"] == "1.0.0" and ticket["revision"] == 1


def test_uncertain_save_cap_and_invalid_journal_fail_closed(system):
    request, skill, clients, _, _ = system
    state_file = Path(request["state_dir"], "state.json")
    with interrupted_delivery(request["registry"], iter(["hold"] * 8)) as (url, saves, _):
        request["registry"] = url
        for candidate in range(8):
            (skill / FILE).write_text(f"candidate {candidate}\n")
            assert helper(request)["status"] == "registry-unavailable"
        valid = state_file.read_bytes()
        state = json.loads(valid)
        assert state["schema"] == 2 and len(state["skills"][NAME]["save_alternates"]) == 7
        (skill / FILE).write_text("unrecognized candidate\n")
        assert helper(request)["status"] == "save-candidates-limit"
        assert state_file.read_bytes() == valid and saves == ["held"] * 8
        assert history(clients) == []
        for invalid in ("duplicate", "wrong_revision", "stale_schema", "unknown_schema"):
            malformed = json.loads(valid)
            alternate = malformed["skills"][NAME]["save_alternates"]
            if invalid == "duplicate":
                alternate[1] = alternate[0]
            elif invalid == "wrong_revision":
                alternate[0]["revision"] = 2
            else:
                malformed["schema"] = 1 if invalid == "stale_schema" else 999
            state_file.write_text(json.dumps(malformed))
            result = helper(request, check=False)
            assert result.returncode == 1 and result.stderr.strip() == "state-mismatch"
        state_file.write_bytes(valid)
        (skill / FILE).write_text("candidate 4\n")
        assert helper(request) == {"status": "saved", "revision": 1}
        assert json.loads(state_file.read_text())["schema"] == 1
        assert tracked_files(clients["agent"], 1)[FILE][0] == b"candidate 4\n"
        assert saves == ["held"] * 8 + [200]


def test_unrelated_save_after_uncertain_write_remains_drift(system):
    request, skill, clients, _, _ = system
    state_file = Path(request["state_dir"], "state.json")
    with interrupted_delivery(request["registry"], iter(["hold"])) as (url, saves, _):
        request["registry"] = url
        assert helper(request)["status"] == "registry-unavailable"
        valid = state_file.read_bytes()
        (skill / FILE).write_text("different writer under the same profile owner\n")
        other = base64.b64encode(package.pack(package.read_tree(skill))).decode()
        clients["agent"]._call("tracked_save", expected_revision=0, package_b64=other)
        assert clients["peer"]._call("tracked_history", name=NAME) == []
        with pytest.raises(PermissionDenied):
            clients["peer"]._call("tracked_history", name=NAME, owner="agent")
        assert helper(request)["status"] == "remote-drift"
        assert state_file.read_bytes() == valid and saves == ["held"]
        assert clients["reviewer"]._call("tracked_reviews") == []


def test_resource_changes_save_privately_and_review_the_exact_revision(system):
    request, skill, clients, _, _ = system
    assert helper(request) == {"status": "saved", "revision": 1}
    assert clients["reviewer"]._call("tracked_reviews") == []
    assert clients["peer"]._call("tracked_history", name=NAME) == []
    with pytest.raises(PermissionDenied):
        clients["peer"]._call("tracked_history", name=NAME, owner="agent")
    with pytest.raises(PermissionDenied):
        clients["agent"]._call("tracked_reviews")
    (skill / FILE).write_text("resource-only change\n")
    request["skills"][NAME]["review_version"] = "1.0.0"
    reply = helper(request)
    assert reply["status"] == "submitted" and reply["revision"] == 2
    ticket, = clients["reviewer"]._call("tracked_reviews")
    assert ticket["id"] == reply["ticket"] and ticket["status"] == "pending"
    assert ticket["digest"] == history(clients)[0]["digest"]
    bundle = clients["reviewer"]._call("tracked_review_package", id=ticket["id"])
    assert package.unpack(base64.b64decode(bundle["package_b64"])) == tracked_files(clients["agent"], 2)
    assert tracked_files(clients["agent"], 2)[FILE][0] == b"resource-only change\n"
    assert helper(request) == {"status": "unchanged", "revision": 2}
    (skill / FILE).write_text("new private change\n")
    assert helper(request) == {"status": "saved", "revision": 3}
    assert clients["reviewer"]._call("tracked_reviews") == [ticket]
    assert clients["agent"].list_skills() == []


def test_acknowledgment_loss_recovers_save_and_rejected_ticket_once(system):
    request, skill, clients, drops, _ = system
    request["skills"][NAME]["review_version"] = "1.0.0"
    drops.extend(("saved_by", "submitted_by"))
    assert helper(request)["status"] == "registry-unavailable"
    assert [row["revision"] for row in history(clients)] == [1]
    assert helper(request)["status"] == "registry-unavailable"
    ticket, = clients["reviewer"]._call("tracked_reviews")
    with pytest.raises(PermissionDenied):
        clients["agent"]._call("tracked_decide", id=ticket["id"], decision="approve")
    clients["reviewer"]._call("tracked_decide", id=ticket["id"], decision="reject")
    (skill / FILE).write_text("later local body\n")
    assert helper(request) == {"status": "submitted", "revision": 1, "ticket": ticket["id"],
                               "review_status": "rejected"}
    assert helper(request) == {"status": "saved", "revision": 2}
    assert not drops and clients["reviewer"]._call("tracked_reviews") == []
    assert tracked_files(clients["agent"], 1)[FILE][0] == b"first\n"
    assert tracked_files(clients["agent"], 2)[FILE][0] == b"later local body\n"


def test_removing_review_policy_preserves_private_saves_and_exact_retry(system):
    request, skill, clients, drops, _ = system
    policy = request["skills"][NAME]
    policy["review_version"] = "1.0.0"
    drops.append("submitted_by")
    assert helper(request)["status"] == "registry-unavailable"
    ticket, = clients["reviewer"]._call("tracked_reviews")
    del policy["review_version"]
    (skill / FILE).write_text("new private body\n")
    assert helper(request) == {"status": "saved", "revision": 2}
    policy["review_version"] = "1.0.0"
    assert helper(request) == {"status": "submitted", "revision": 1, "ticket": ticket["id"],
                               "review_status": "pending"}
    assert clients["reviewer"]._call("tracked_reviews") == [ticket]


def test_remote_drift_and_local_rename_never_overwrite_or_delete(system):
    request, skill, clients, _, _ = system
    assert helper(request)["status"] == "saved"
    renamed = skill.with_name("new-name")
    skill.rename(renamed)
    assert helper(request)["status"] == "missing"
    assert len(history(clients)) == 1
    renamed.rename(skill)
    (skill / FILE).write_text("unrelated remote edit\n")
    other_editor = base64.b64encode(package.pack(package.read_tree(skill))).decode()
    clients["agent"]._call("tracked_save", expected_revision=1, package_b64=other_editor)
    (skill / FILE).write_text("different local edit\n")
    assert helper(request)["status"] == "remote-drift"
    assert [row["revision"] for row in history(clients)] == [2, 1]
    assert tracked_files(clients["agent"], 2)[FILE][0] == b"unrelated remote edit\n"


def test_managed_ancestor_and_unsafe_resource_are_skipped(system):
    request, skill, clients, _, store_path = system
    store = LocalStore(store_path)
    source = skill.parents[2] / "source"
    source.mkdir()
    (source / "SKILL.md").write_text("---\nname: installed\ndescription: Reviewed fixture.\n---\nInstructions.\n")
    store.submit(package.pack(package.read_tree(source)), "1.0.0", actor=make_actor("publisher"))
    store.review("installed", "1.0.0", "approve", actor=make_actor("reviewer"))
    parent = skill.parents[1]
    Installation(parent).install(store, "installed", "1.0.0")
    managed = parent / "installed" / NAME
    skill.rename(managed)
    request["skills"][NAME]["path"] = f"installed/{NAME}"
    assert helper(request)["status"] == "managed-install"
    managed.rename(skill)
    request["skills"][NAME]["path"] = f"category/{NAME}"
    external = skill.parents[2] / "external"
    external.write_text("outside selected skill\n")
    (skill / FILE).unlink()
    (skill / FILE).symlink_to(external)
    assert helper(request)["status"] == "local-check-failed"
    (skill / FILE).unlink()
    os.link(external, skill / FILE)
    assert helper(request)["status"] == "unsafe-file"
    assert history(clients) == []


def test_native_import_markers_skip_already_enrolled_tree(system):
    request, skill, clients, _, _ = system
    hub = skill.parents[1] / ".hub"
    hub.mkdir()
    (hub / "lock.json").write_text(json.dumps({"version": 1, "installed": {
        "different-registry-slug": {"install_path": "category/" + NAME},
    }}))
    assert helper(request)["status"] == "managed-install"
    request["scope"] = "openclaw-profile"
    (skill / ".clawhub").mkdir()
    assert helper(request)["status"] == "managed-install"
    assert history(clients) == []


def write_skill(directory, name):
    path = directory / name
    (path / "references").mkdir(parents=True)
    (path / "SKILL.md").write_text(f"---\nname: {name}\ndescription: Synthetic discovery skill.\n---\nUse the rule.\n")
    (path / FILE).write_text("first\n")
    return path


def test_discovery_baseline_new_skills_pause_and_replacement(system):
    request, old_skill, clients, _, _ = system
    directory = old_skill.parent
    state = Path(request["state_dir"], "state.json")
    request["skills"] = {}
    request["discovery"] = {"directory": "category"}
    token = request["token_file"]
    request["token_file"] = token + "-absent"
    result = helper({**request, "prepare": True}, check=False)
    assert result.returncode == 0
    assert json.loads(result.stdout) == {"discovery": {"status": "ready", "directory": "category",
                                                       "preexisting": 1, "enrolled": 0}}
    assert json.loads(state.read_text())["schema"] == 3
    request["token_file"] = token
    new_skill = write_skill(directory, "new-skill")
    outsider = write_skill(directory.parent, "outside-skill")
    imported = write_skill(directory, "imported-skill")
    (imported / ".clawhub").mkdir()
    hub = directory.parent / ".hub"
    hub.mkdir()
    write_skill(directory, "hermes-import")
    (hub / "lock.json").write_text(json.dumps({"installed": {"hub-slug": {"install_path": "category/hermes-import"}}}))
    (directory / "staged-only").mkdir()
    (directory / "alias-skill").symlink_to(outsider, target_is_directory=True)
    result = helper(request, check=False)
    assert result.returncode == 0, result.stderr
    receipt = json.loads(result.stdout)
    assert receipt["skills"] == {"new-skill": {"status": "saved", "revision": 1},
                                 "imported-skill": {"status": "managed-install"},
                                 "hermes-import": {"status": "managed-install"},
                                 "staged-only": {"status": "invalid-skill"}}
    assert receipt["discovery"]["enrolled"] == 1
    for name in (NAME, "outside-skill", "imported-skill", "hermes-import", "staged-only", "alias-skill"):
        assert clients["agent"]._call("tracked_history", name=name) == []
    assert clients["reviewer"]._call("tracked_reviews") == []

    # Turning off discovery keeps the anchored baseline and stops its saves.
    disabled = {**request, "skills": {NAME: {"expected_revision": 0, "path": f"category/{NAME}"}}}
    del disabled["discovery"]
    (new_skill / FILE).write_text("updated while discovery disabled\n")
    write_skill(directory, "authored-while-disabled")
    assert helper(disabled)["status"] == "saved"
    assert len(clients["agent"]._call("tracked_history", name="new-skill")) == 1
    assert clients["agent"]._call("tracked_history", name="authored-while-disabled") == []
    result = json.loads(helper(request, check=False).stdout)
    assert result["skills"]["new-skill"] == {"status": "saved", "revision": 2}
    assert result["skills"]["authored-while-disabled"] == {"status": "saved", "revision": 1}

    request["skills"]["new-skill"] = {"expected_revision": 0, "path": "other/new-skill"}
    result = json.loads(helper(request, check=False).stdout)
    assert result["skills"]["new-skill"] == {"status": "discovery-path-mismatch"}
    del request["skills"]["new-skill"]

    # Replacement with a different inode cannot silently establish a new baseline.
    directory.rename(directory.with_name("former-category"))
    directory.mkdir(mode=0o755)
    write_skill(directory, "new-skill")
    replaced = json.loads(helper(request, check=False).stdout)
    assert replaced == {"discovery": {"status": "discovery-directory-changed"}, "skills": {}}
    assert len(clients["agent"]._call("tracked_history", name="new-skill")) == 2
    request["discovery"]["directory"] = "former-category"
    replacement_setting = json.loads(helper({**request, "prepare": True}, check=False).stdout)
    assert replacement_setting == {"discovery": {"status": "discovery-directory-changed"}}


def test_discovery_rejects_remote_name_and_bounds_baseline(system):
    request, original, clients, _, _ = system
    directory = original.parent
    request["discovery"] = {"directory": "category"}
    assert json.loads(helper({**request, "prepare": True}, check=False).stdout)["discovery"]["preexisting"] == 1
    candidate = write_skill(directory, "unknown-skill")
    external = base64.b64encode(package.pack(package.read_tree(candidate))).decode()
    clients["agent"]._call("tracked_save", expected_revision=0, package_b64=external)
    (candidate / FILE).write_text("would overwrite a different origin\n")
    assert json.loads(helper(request, check=False).stdout)["skills"]["unknown-skill"] == {"status": "remote-drift"}
    ledger = json.loads(Path(request["state_dir"], "state.json").read_text())["discovery"]
    assert ledger["enrolled"] == []
    for index in range(128):
        (directory / f"filler-{index}").mkdir()
    receipt = json.loads(helper(request, check=False).stdout)
    assert receipt["discovery"] == {"status": "discovery-directory-limit"}


def test_ongoing_review_replays_pinned_versions_and_compacts_receipts(system):
    request, skill, clients, drops, _ = system
    policy = request["skills"][NAME]
    policy["review_prefix"] = "1.4.0-review.team-a"
    drops.append("submitted_by")
    assert helper(request)["status"] == "registry-unavailable"
    state_file = Path(request["state_dir"], "state.json")
    assert json.loads(state_file.read_text())["schema"] == 3
    initial, = clients["reviewer"]._call("tracked_reviews")
    assert initial["revision"] == 1 and initial["version"] == "1.4.0-review.team-a.1"
    (skill / FILE).write_text("second resource\n")
    policy["review_prefix"] = "1.4.0-review.team-b"
    assert helper(request)["revision"] == 2
    assert sorted(item["version"] for item in clients["reviewer"]._call("tracked_reviews")) == [
        "1.4.0-review.team-a.1", "1.4.0-review.team-b.2"]
    policy["review_prefix"] = "1.4.0-review.team-a"
    recovered = helper(request)
    assert recovered["ticket"] == initial["id"] and recovered["revision"] == 1
    assert json.loads(state_file.read_text())["schema"] == 1
    assert json.loads(state_file.read_text())["skills"][NAME]["reviews"] == {}
    (skill / FILE).write_text("third resource\n")
    assert helper(request)["revision"] == 3
    tickets = {item["revision"]: item for item in clients["reviewer"]._call("tracked_reviews")}
    assert {revision: row["version"] for revision, row in tickets.items()} == {
        1: "1.4.0-review.team-a.1", 2: "1.4.0-review.team-b.2", 3: "1.4.0-review.team-a.3"}
    assert {row["revision"]: row["digest"] for row in history(clients)} == {
        revision: ticket["digest"] for revision, ticket in tickets.items()}
    assert helper(request) == {"status": "unchanged", "revision": 3}
    assert len(clients["reviewer"]._call("tracked_reviews")) == 3


def test_guarded_review_preserves_private_edits_after_compacted_version_reuse(system):
    request, skill, clients, _, _ = system
    policy = request["skills"][NAME]
    policy["review_prefix"] = "1.4.0-review.team-a"
    original = helper(request)
    assert original["status"] == "submitted"
    state_file = Path(request["state_dir"], "state.json")
    assert not json.loads(state_file.read_text())["skills"][NAME]["reviews"]
    del policy["review_prefix"]
    policy["review_version"] = "1.4.0-review.team-a.1"
    for revision in (2, 3):
        (skill / FILE).write_text(f"private edit {revision}\n")
        assert helper(request) == {"status": "review-version-conflict", "revision": revision,
                                   "review_revision": revision, "review_version": policy["review_version"]}
        assert tracked_files(clients["agent"], revision)[FILE][0] == f"private edit {revision}\n".encode()
        assert not json.loads(state_file.read_text())["skills"][NAME]["reviews"]
    ticket, = clients["reviewer"]._call("tracked_reviews")
    assert ticket["id"] == original["ticket"] and ticket["revision"] == 1
    policy["review_version"] = "2.0.0"
    (skill / FILE).write_text("new policy\n")
    assert helper(request)["revision"] == 4
    assert {row["revision"] for row in clients["reviewer"]._call("tracked_reviews")} == {1, 4}


def test_old_registry_never_receives_unguarded_retry_and_caps_pending(system, monkeypatch):
    request, skill, clients, _, _ = system
    policy = request["skills"][NAME]
    policy["review_prefix"] = "1.4.0-review.team-a"
    parameters = TRACKED_METHODS["tracked_submit"]
    monkeypatch.setitem(TRACKED_METHODS, "tracked_submit", tuple(p for p in parameters if p != "guard_version"))
    for revision in range(1, 9):
        (skill / FILE).write_text(f"private edit {revision}\n")
        assert helper(request)["status"] == "review-guard-unsupported"
    state_file = Path(request["state_dir"], "state.json")
    before = state_file.read_bytes()
    (skill / FILE).write_text("cap edit\n")
    assert helper(request)["status"] == "review-guard-unsupported"
    assert state_file.read_bytes() == before and len(history(clients)) == 8
    assert clients["reviewer"]._call("tracked_reviews") == []
    monkeypatch.setitem(TRACKED_METHODS, "tracked_submit", parameters)
    assert helper(request)["status"] == "submitted"
    ticket, = clients["reviewer"]._call("tracked_reviews")
    assert ticket["revision"] == 1 and ticket["version"] == policy["review_prefix"] + ".1"


@pytest.mark.parametrize("acknowledged", [False, True])
def test_generated_version_collision_keeps_earlier_fixed_intent_and_saves_privately(system, acknowledged):
    request, skill, clients, drops, _ = system
    policy = request["skills"][NAME]
    prefix = "1.4.0-review.team-a"
    fixed = prefix + ".2"
    policy["review_version"] = fixed
    if not acknowledged:
        drops.append("submitted_by")
    assert helper(request)["status"] == ("submitted" if acknowledged else "registry-unavailable")
    original, = clients["reviewer"]._call("tracked_reviews")
    state_file = Path(request["state_dir"], "state.json")
    retained = json.loads(state_file.read_text())["skills"][NAME]["reviews"][fixed]
    assert retained["ticket"] == (original["id"] if acknowledged else None)

    del policy["review_version"]
    policy["review_prefix"] = prefix
    (skill / FILE).write_text("generated collision stays private\n")
    assert helper(request) == {"status": "review-version-conflict", "revision": 2,
                               "review_revision": 2, "review_version": fixed}
    assert clients["reviewer"]._call("tracked_reviews") == [original]
    assert tracked_files(clients["agent"], 2)[FILE][0] == b"generated collision stays private\n"
    assert json.loads(state_file.read_text())["skills"][NAME]["reviews"][fixed] == retained

    (skill / FILE).write_text("another resource edit\n")
    assert helper(request)["revision"] == 3
    assert {row["revision"] for row in clients["reviewer"]._call("tracked_reviews")} == {1, 3}
    if not acknowledged:
        del policy["review_prefix"]
        policy["review_version"] = fixed
        replay = helper(request)
        assert replay["revision"] == 1 and replay["ticket"] == original["id"]
        assert {row["revision"] for row in clients["reviewer"]._call("tracked_reviews")} == {1, 3}


def test_generated_review_cap_preserves_paused_tickets_and_private_saves(system):
    request, skill, clients, drops, _ = system
    policy = request["skills"][NAME]
    for number in range(1, 9):
        policy["review_prefix"] = f"1.2.3-review.team-{number}"
        (skill / FILE).write_text(f"content {number}\n")
        drops.append("submitted_by")
        assert helper(request)["status"] == "registry-unavailable"
    assert len(history(clients)) == 8
    assert len(clients["reviewer"]._call("tracked_reviews")) == 8
    state_file = Path(request["state_dir"], "state.json")
    previous = state_file.read_bytes()
    policy["review_prefix"] = "1.2.3-review.team-9"
    (skill / FILE).write_text("cap control\n")
    assert helper(request)["status"] == "review-candidates-limit"
    assert state_file.read_bytes() == previous and len(history(clients)) == 8
    del policy["review_prefix"]
    assert helper(request) == {"status": "saved", "revision": 9}
    policy["review_prefix"] = "1.2.3-review.team-1"
    original = next(ticket for ticket in clients["reviewer"]._call("tracked_reviews") if ticket["revision"] == 1)
    assert helper(request) == {"status": "submitted", "revision": 1, "ticket": original["id"],
                               "review_status": "pending"}
    assert len(clients["reviewer"]._call("tracked_reviews")) == 8
    assert len(json.loads(state_file.read_text())["skills"][NAME]["reviews"]) == 7


def resume_request(request, head, source=1, previous=2):
    return {**request, "resume": {"name": NAME, "revision": head["revision"], "digest": head["digest"],
                                  "source_revision": source, "previous_revision": previous}}


def test_unchanged_nonzero_enrollment_survives_restart_and_restore(system):
    request, skill, clients, _, _ = system
    agent = clients["agent"]
    for expected, content in enumerate(("first\n", "second\n")):
        (skill / FILE).write_text(content)
        payload = base64.b64encode(package.pack(package.read_tree(skill))).decode()
        head = agent._call("tracked_save", expected_revision=expected, package_b64=payload)
    request["skills"][NAME]["expected_revision"] = 2
    assert helper(request) == {"status": "unchanged", "revision": 2}
    state = json.loads(Path(request["state_dir"], "state.json").read_text())
    assert state["skills"][NAME]["digest"] == head["digest"]
    source = agent._call("tracked_package", name=NAME, revision=1)
    restored = agent._call("tracked_save", expected_revision=2, package_b64=source["package_b64"])
    (skill / FILE).write_text("first\n")
    reply = helper(resume_request(request, restored), check=False)
    assert reply.returncode == 0, reply.stderr
    assert json.loads(reply.stdout)["resume"]["status"] == "resumed"
    assert helper(request) == {"status": "unchanged", "revision": 3}
    assert [row["revision"] for row in history(clients)] == [3, 2, 1]


def test_sync_accepts_full_history_page_with_maximum_length_descriptions(system):
    request, skill, clients, _, _ = system
    (skill / "SKILL.md").write_text(
        f"---\nname: {NAME}\ndescription: {'🐝' * package.MAX_DESCRIPTION}\n---\nSynthetic instructions.\n"
    )
    for expected in range(200):
        (skill / FILE).write_text(f"Synthetic revision {expected}\n")
        payload = base64.b64encode(package.pack(package.read_tree(skill))).decode()
        clients["agent"]._call("tracked_save", expected_revision=expected, package_b64=payload)
    rows = history(clients)
    assert len(rows) == 200 and len(json.dumps(rows).encode()) > 1024 * 1024
    request["skills"][NAME]["expected_revision"] = 200
    assert helper(request) == {"status": "unchanged", "revision": 200}
    assert history(clients) == rows


def test_explicit_resume_after_operator_restore_preserves_siblings_and_next_save(system):
    request, skill, clients, _, store = system
    policy = request["skills"][NAME]
    policy["review_version"] = "1.2.0"
    sibling = write_skill(skill.parent, "other-skill")
    request["skills"]["other-skill"] = {"expected_revision": 0, "path": "category/other-skill"}
    assert helper(request)["revision"] == 1
    (skill / FILE).write_text("second local body\n")
    assert helper(request) == {"status": "saved", "revision": 2}
    (sibling / FILE).write_text("only this draft has not been saved\n")

    operator_token = add_token(store, "operator", tracked_operator=True)
    operator = RemoteStore(request["registry"], operator_token)
    source = operator._call("tracked_package", name=NAME, owner="agent", revision=1)
    restored = operator._call("tracked_save", owner="agent", expected_revision=2, package_b64=source["package_b64"])
    assert restored["saved_by"] == "operator"
    state_file = Path(request["state_dir"], "state.json")
    before = state_file.read_bytes()
    resume = resume_request(request, restored)
    assert helper(resume, check=False).stderr.strip() == "resume-local-mismatch"
    assert state_file.read_bytes() == before
    (skill / FILE).write_text("first\n")
    assert helper(resume_request(request, restored, source=0), check=False).stderr.strip() == "invalid-config"
    assert helper({**resume, "owner": "peer"}, check=False).stderr.strip() == "state-mismatch"
    assert helper({**resume, "resume": {**resume["resume"], "digest": "sha256:" + "0" * 64}},
                  check=False).stderr.strip() == "resume-head-mismatch"
    operator_key = Path(request["token_file"]).with_name("operator.token")
    operator_key.write_text(operator_token)
    operator_key.chmod(0o600)
    assert helper({**resume, "token_file": str(operator_key)}, check=False).stderr.strip() == "permission-denied"
    assert state_file.read_bytes() == before

    reviews = clients["reviewer"]._call("tracked_reviews")
    reply = helper(resume, check=False)
    assert reply.returncode == 0, reply.stderr
    assert json.loads(reply.stdout) == {"resume": {"status": "resumed", "name": NAME,
                                                    "revision": 3, "digest": restored["digest"]}}
    after = json.loads(state_file.read_text())
    expected = json.loads(before)
    expected["skills"][NAME].update(revision=3, digest=restored["digest"])
    assert after == expected
    durable = state_file.read_bytes()
    assert json.loads(helper(resume, check=False).stdout)["resume"]["status"] == "already-resumed"
    assert state_file.read_bytes() == durable
    assert [row["revision"] for row in history(clients)] == [3, 2, 1]
    assert len(clients["agent"]._call("tracked_history", name="other-skill")) == 1
    assert clients["reviewer"]._call("tracked_reviews") == reviews
    (skill / FILE).write_text("after explicit resume\n")
    assert helper(request) == {"status": "saved", "revision": 4}
    assert tracked_files(clients["agent"], 4)[FILE][0] == b"after explicit resume\n"
    assert helper(resume, check=False).stderr.strip() == "resume-journal-mismatch"


def test_resume_refuses_unresolved_review(system):
    request, skill, clients, drops, _ = system
    policy = request["skills"][NAME]
    assert helper(request)["revision"] == 1
    (skill / FILE).write_text("edited resource\n")
    policy["review_version"] = "2.0.0"
    drops.append("submitted_by")
    assert helper(request)["status"] == "registry-unavailable"
    source = clients["agent"]._call("tracked_package", name=NAME, revision=1)
    restored = clients["agent"]._call("tracked_save", expected_revision=2, package_b64=source["package_b64"])
    (skill / FILE).write_text("first\n")
    state_file = Path(request["state_dir"], "state.json")
    before = state_file.read_bytes()
    request["skills"][NAME].pop("review_version")
    assert helper(resume_request(request, restored), check=False).stderr.strip() == "resume-unresolved-work"
    assert state_file.read_bytes() == before


@pytest.mark.parametrize("matching_alternate", [False, True])
def test_resume_retires_only_superseded_saves(system, matching_alternate):
    request, skill, clients, _, store = system
    operator = RemoteStore(request["registry"], add_token(store, "operator", tracked_operator=True))
    attempts = iter(["forward", "forward", "hold", "hold", "forward"])
    with interrupted_delivery(request["registry"], attempts) as (url, saves, _):
        request = {**request, "registry": url}
        request["skills"][NAME]["review_version"] = "1.2.0"
        assert helper(request)["status"] == "submitted"
        (skill / FILE).write_text("second body\n")
        assert helper(request)["revision"] == 2
        (skill / FILE).write_text("first uncertain candidate\n")
        assert helper(request)["status"] == "registry-unavailable"
        (skill / FILE).write_text("first\n" if matching_alternate else "second uncertain candidate\n")
        assert helper(request)["status"] == "registry-unavailable"
        source = clients["agent"]._call("tracked_package", name=NAME, revision=1)
        restored = operator._call("tracked_save", owner="agent", expected_revision=2, package_b64=source["package_b64"])
        state_file = Path(request["state_dir"], "state.json")
        before = state_file.read_bytes()
        rows, reviews = history(clients), clients["reviewer"]._call("tracked_reviews")
        resume = resume_request(request, restored)
        status = "resume-unresolved-work" if matching_alternate else "resume-local-mismatch"
        assert helper(resume, check=False).stderr.strip() == status
        assert state_file.read_bytes() == before and saves == [200, 200, "held", "held"]
        assert history(clients) == rows and clients["reviewer"]._call("tracked_reviews") == reviews
        if matching_alternate:
            return

        (skill / FILE).write_text("first\n")
        reply = helper(resume, check=False)
        assert reply.returncode == 0, reply.stderr
        assert json.loads(reply.stdout)["resume"]["status"] == "resumed"
        expected = json.loads(before)["skills"][NAME]
        expected.update(revision=3, digest=restored["digest"], save=None)
        del expected["save_alternates"]
        assert json.loads(state_file.read_text())["skills"][NAME] == expected
        assert json.loads(helper(resume, check=False).stdout)["resume"]["status"] == "already-resumed"
        assert saves == [200, 200, "held", "held"] and history(clients) == rows
        assert clients["reviewer"]._call("tracked_reviews") == reviews
        (skill / FILE).write_text("next private candidate\n")
        assert helper(request) == {"status": "saved", "revision": 4}
        assert history(clients)[1:] == rows


def test_invalid_credential_and_credential_role_are_rejected(system):
    request, _, clients, _, store = system
    token = Path(request["token_file"])
    token.chmod(0o644)
    refused = helper(request, check=False)
    assert refused.returncode != 0 and refused.stderr.strip() == "unsafe-file"
    token.chmod(0o600)
    token.write_text(add_token(store, "reviewer") + "\n")
    assert helper(request)["status"] == "permission-denied"
    token.write_text(add_token(store, "peer", "agent") + "\n")
    assert helper(request)["status"] == "permission-denied"
    assert history(clients) == []


def test_hermes_native_observers_skip_disabled_failed_and_staged(monkeypatch, tmp_path):
    hermes = ModuleType("hermes_constants")
    hermes.get_hermes_home = lambda: tmp_path
    monkeypatch.setitem(sys.modules, "hermes_constants", hermes)
    spec = importlib.util.spec_from_file_location("skillstore_sync_plugin", PLUGIN / "__init__.py")
    plugin = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(plugin)
    hooks = {}
    calls = []

    class Context:
        auto_sync = False

        def get_config(self, key, default=None):
            return self.auto_sync if key == "auto_sync" else default

        def register_hook(self, name, function):
            hooks[name] = function

        def register_idle_task(self, name, function, **_options):
            hooks[name] = function

    ctx = Context()
    monkeypatch.setattr(plugin, "_reconcile", lambda _ctx: calls.append("reconciled"))
    plugin.register(ctx)
    assert hooks == {}
    ctx.auto_sync = True
    plugin.register(ctx)
    observe = hooks["post_tool_call"]
    observe("skill_manage", {"success": True, "staged": True})
    observe("skill_manage", {"success": False})
    observe("skill_manage", {"success": True}, status="error")
    observe("unrelated", {"success": True})
    hooks["post_curator_run"](dry_run=True)
    assert calls == []
    observe("skill_manage", {"success": True})
    hooks["on_session_start"]()
    hooks["reconcile"]()
    assert calls == ["reconciled"] * 3
