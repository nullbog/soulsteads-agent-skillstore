"""Scope and exact readback for both implementations of the bootstrap connector."""

import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import socket
import ssl
import subprocess
import sys
from threading import Thread
import time

import pytest

from skillstore import package
from skillstore.remote import RemoteStore
from skillstore.server import add_token, make_server
from skillstore.store import LocalStore


ROOT = Path(__file__).resolve().parents[1]
INSTALLED_CLIENT = os.environ.get("SKILLSTORE_BOOTSTRAP_CLIENT")
INSTALLED_SERVICE = os.environ.get("SKILLSTORE_BOOTSTRAP_SERVER")
CLIENT = [INSTALLED_CLIENT] if INSTALLED_CLIENT else [sys.executable, "-B", "-m", "skillstore"]
SUPPORT = "references/nested/note.txt"
PROFILE_OWNER = "test-agent"


def tree_snapshot(path):
    return {str(file.relative_to(path)): (file.lstat().st_mode,
             os.readlink(file) if file.is_symlink() else None if file.is_dir() else file.read_bytes())
            for file in (path, *path.rglob("*"))}


def add_skill(root, relative, name, body="Initial instructions.\r\n"):
    folder = root / relative
    (folder / "references/nested").mkdir(parents=True)
    (folder / "SKILL.md").write_bytes(f"---\r\nname: {name}\r\ndescription: Synthetic skill.\r\n---\r\n{body}".encode())
    (folder / SUPPORT).write_bytes("Exact supporting bytes ✓\r\n".encode())
    (folder / "scripts").mkdir()
    (folder / "scripts/check.sh").write_text("#!/bin/sh\nexit 19\n")
    (folder / "scripts/check.sh").chmod(0o700)
    return folder


@contextmanager
def service(registry):
    if not INSTALLED_SERVICE:
        with make_server(str(registry), require_token_for_read=True, quiet=True) as server:
            thread = Thread(target=server.serve_forever)
            thread.start()
            try:
                yield f"http://127.0.0.1:{server.server_port}"
            finally:
                server.shutdown()
                thread.join(5)
        return

    with closing(socket.socket()) as reserve:
        reserve.bind(("127.0.0.1", 0))
        port = reserve.getsockname()[1]
    child = subprocess.Popen([INSTALLED_SERVICE, "--store", str(registry), "serve", "--host",
                              "127.0.0.1", "--port", str(port), "--private-read"],
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(150):
            assert child.poll() is None
            try:
                socket.create_connection(("127.0.0.1", port), timeout=0.1).close()
                break
            except OSError:
                time.sleep(0.02)
        else:
            raise AssertionError("private service did not listen")
        yield f"http://127.0.0.1:{port}"
    finally:
        child.terminate()
        child.wait(timeout=6)


@pytest.fixture
def scenario(tmp_path):
    registry = tmp_path / "registry"
    LocalStore.init(registry, ["reviewer"])
    keys = {}
    paths = {}
    for name, kind, operator in ((PROFILE_OWNER, "agent", False), ("peer", "agent", False),
                                 ("operator", "human", True), ("reviewer", "human", False)):
        key = add_token(registry, name, kind, tracked_operator=operator)
        token = tmp_path / f"{name}.token"
        token.write_text(key + "\n")
        token.chmod(0o600)
        keys[name] = key
        paths[name] = token

    profile = tmp_path / "approved-profile"
    profile.mkdir()
    (profile / "config.yaml").write_bytes(b"# User profile is a read-only boundary.\n")
    with service(registry) as base:
        clients = {name: RemoteStore(base, key) for name, key in keys.items()}
        request = {
            "schema": 1, "operation": "preview", "profile": str(profile), "registry": base,
            "store_id": clients[PROFILE_OWNER].info()["store_id"], "owner": PROFILE_OWNER,
            "credential": {"kind": "file", "path": str(paths[PROFILE_OWNER])},
        }
        yield request, profile, clients, keys, paths


def connector(data, *, expect=0, raw=None, args=(), additions=None):
    env = {key: os.environ[key] for key in ("PATH", "HOME", "TMPDIR", "SSL_CERT_FILE", "SSL_CERT_DIR")
           if key in os.environ}
    env.update({"PYTHONPATH": str(ROOT / "src"), "PYTHONDONTWRITEBYTECODE": "1"})
    env.update(additions or {})
    body = json.dumps(data).encode() if raw is None else raw
    result = subprocess.run([*CLIENT, "tracked", "bootstrap-hermes", *args], input=body, env=env,
                            capture_output=True, timeout=48)
    if (result.returncode == 0) != (expect == 0) or result.stderr:
        pytest.fail("unexpected connector exit or stderr", pytrace=False)
    output = json.loads(result.stdout)
    assert output["schema"] == 1 and len(result.stdout) <= 64 * 1024
    if isinstance(data, dict) and isinstance(data.get("profile"), str):
        assert data["profile"].encode() not in result.stdout
    return output


def choose(request, preview, *names, operation="confirm"):
    items = []
    for name in names:
        row, = [row for row in preview["items"] if row["name"] == name]
        items.append({key: row[key] for key in ("candidate_id", "name", "digest")})
    return {**request, "operation": operation, "scope_revision": preview["scope_revision"], "selection": items}


def history(client, name):
    return client._call("tracked_history", owner=PROFILE_OWNER, name=name)


def archive(client, name, revision):
    response = client._call("tracked_package", owner=PROFILE_OWNER, name=name, revision=revision)
    return package.unpack(base64.b64decode(response["package_b64"], validate=True))


def save(client, skill, expected=0):
    packed = package.pack(package.read_tree(skill))
    return client._call("tracked_save", owner=PROFILE_OWNER, expected_revision=expected,
                        package_b64=base64.b64encode(packed).decode())


def test_selected_private_backup_keeps_valid_nested_resources_and_skips_bad_siblings(scenario):
    request, profile, clients, keys, _ = scenario
    skills = profile / "skills"
    selected = add_skill(skills, "tools/automation/selected-skill", "selected-skill")
    add_skill(skills, "other/second-skill", "second-skill")
    add_skill(skills, "legacy/namespaced", "namespace:invalid")
    add_skill(skills, "a/duplicate", "ambiguous")
    broken_duplicate = add_skill(skills, "b/duplicate", "ambiguous")
    (broken_duplicate / "linked").symlink_to(profile / "config.yaml")
    (skills / "flat.md").write_text("Synthetic flat legacy skill.")
    (skills / "alias").symlink_to(selected, target_is_directory=True)
    (selected / "references" / "SKILL.md").write_text("This is a support file, not a package root.")
    marker = profile.parent / "should-not-be-executed"
    (selected / "scripts/check.sh").write_text(f"#!/bin/sh\ntouch '{marker}'\n")
    (selected / "scripts/check.sh").chmod(0o700)
    tainted = add_skill(skills, "private/tainted", "tainted-skill")
    (tainted / SUPPORT).write_text(keys[PROFILE_OWNER])
    snapshot = tree_snapshot(profile)
    prepared = connector(request)
    assert prepared["status"] == "ready"
    rows = prepared["items"]
    assert len(rows) == 8, rows
    assert {row["relative_path"]: row["status"] for row in rows} == {
        "a/duplicate": "duplicate_name", "alias": "unsupported_entry", "b/duplicate": "duplicate_name",
        "flat.md": "unsupported_entry", "legacy/namespaced": "invalid_skill", "other/second-skill": "eligible",
        "tools/automation/selected-skill": "eligible", None: "invalid_skill",
    }
    tainted_row, = [row for row in rows if row["relative_path"] is None]
    assert tainted_row["name"] is None and tainted_row["digest"] is None
    if keys[PROFILE_OWNER] in json.dumps(prepared):
        pytest.fail("connector returned credential material", pytrace=False)
    agent = clients[PROFILE_OWNER]
    assert agent._call("tracked_list", owner=PROFILE_OWNER) == []
    assert tree_snapshot(profile) == snapshot

    selected_request = choose(request, prepared, "selected-skill")
    confirmed = connector(selected_request)
    row, = confirmed["items"]
    files = package.read_tree(selected)
    assert row["status"] == "saved" and row["initial_revision"] == row["head_revision"] == 1
    assert row["digest"] == package.tree_digest(files)
    assert files == archive(agent, "selected-skill", 1)
    assert archive(agent, "selected-skill", 1)["scripts/check.sh"][1]
    assert history(agent, "second-skill") == []
    assert history(agent, "ambiguous") == []
    assert connector(selected_request)["items"][0]["status"] == "already_backed_up"
    assert len(history(agent, "selected-skill")) == 1
    assert clients["reviewer"]._call("tracked_reviews") == []
    assert tree_snapshot(profile) == snapshot
    assert not marker.exists()

    prepared_again = connector(request)
    assert prepared_again["scope_revision"] == prepared["scope_revision"]
    assert connector(choose(request, prepared_again, "second-skill"))["items"][0]["status"] == "saved"
    assert len(agent._call("tracked_list", owner=PROFILE_OWNER)) == 2


def test_changed_source_separate_profile_and_historical_readback(scenario):
    request, profile, clients, _, _ = scenario
    skill = add_skill(profile / "skills", "candidate", "candidate")
    initial_bytes = package.read_tree(skill)
    original = connector(request)
    selected = choose(request, original, "candidate")
    agent = clients[PROFILE_OWNER]
    (skill / SUPPORT).write_text("changed after preview\n")
    assert connector(selected)["items"][0]["status"] == "source_changed"
    assert history(agent, "candidate") == []
    assert connector(choose(request, connector(request), "candidate"))["items"][0]["status"] == "saved"
    with (skill / SUPPORT).open("wb") as stream:
        stream.write(initial_bytes[SUPPORT][0])
    assert save(agent, skill, expected=1)["revision"] == 2
    assert connector(selected)["items"][0]["status"] == "conflict"
    moved = profile.with_name("prior-approved-profile")
    profile.rename(moved)
    profile.mkdir()
    add_skill(profile / "skills", "candidate", "candidate")
    assert connector(selected, expect=1)["status"] == "scope_changed"
    assert connector({**selected, "operation": "readback"})["items"][0]["status"] == "conflict"
    matching = {**selected, "operation": "readback", "selection": [
        {**selected["selection"][0], "digest": history(agent, "candidate")[-1]["digest"]}
    ]}
    assert connector(matching)["items"][0] == {
        **matching["selection"][0], "status": "confirmed", "initial_revision": 1, "head_revision": 2,
    }
    assert [row["revision"] for row in history(agent, "candidate")] == [2, 1]


def test_empty_wrong_role_stale_destination_and_unsafe_credential_refuse_without_effect(scenario):
    request, profile, clients, keys, paths = scenario
    before = tree_snapshot(profile)
    empty = connector(request)
    assert empty == {"schema": 1, "status": "empty", "scope_revision": empty["scope_revision"], "items": []}
    assert tree_snapshot(profile) == before
    (profile / "skills").mkdir()
    assert connector(request)["status"] == "empty"
    owner = clients[PROFILE_OWNER]
    for identity in ("operator", "reviewer", "peer"):
        bad = {**request, "credential": {"kind": "file", "path": str(paths[identity])}}
        assert connector(bad, expect=1)["status"] == "permission_denied"
    assert connector({**request, "store_id": "store-" + "0"*12}, expect=1)["status"] == "registry_identity_mismatch"
    link = profile.parent / "alias.token"
    link.symlink_to(paths[PROFILE_OWNER])
    token_in_profile = profile / "never-read.token"
    token_in_profile.write_text(keys[PROFILE_OWNER])
    token_in_profile.chmod(0o600)
    for location in (link, token_in_profile):
        bad = {**request, "credential": {"kind": "file", "path": str(location)}}
        assert connector(bad, expect=1)["status"] == "unsafe_credential"
    paths[PROFILE_OWNER].chmod(0o644)
    assert connector(request, expect=1)["status"] == "unsafe_credential"
    paths[PROFILE_OWNER].chmod(0o400)
    assert connector(request)["status"] == "empty"
    for data in ({**request, "alias": "wrong"}, {**request, "registry": "http://localhost:8765"},
                 {**request, "registry": "https://example.invalid/%2e%2e"},
                 {**request, "credential": {"kind": "raw", "token": keys[PROFILE_OWNER]}}):
        result = connector(data, expect=1)
        if keys[PROFILE_OWNER] in json.dumps(result):
            pytest.fail("connector returned credential material", pytrace=False)
        assert result["status"] == "invalid_request"
    assert connector(request, expect=1, raw=b'{"schema":1,"schema":1}')["status"] == "invalid_request"
    assert connector(request, expect=1, raw=b" " * (64 * 1024 + 1))["status"] == "invalid_request"
    assert connector(request, expect=1, args=("--extra-argument",))["status"] == "invalid_request"
    assert owner._call("tracked_list", owner=PROFILE_OWNER) == []


@contextmanager
def relay(registry, action, calls, redirect=None, tls=None, observe=None):
    upstream = int(registry.rsplit(":", 1)[1])

    class Relay(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            payload = self.rfile.read(int(self.headers["Content-Length"]))
            rpc = json.loads(payload)
            method = rpc["method"]
            calls.append(method)
            if observe is not None:
                observe(method)
            if method == "tracked_save":
                assert rpc["params"]["expected_revision"] == 0
            if redirect is not None:
                self.send_response(307)
                self.send_header("Location", redirect + "/v1/rpc")
                self.end_headers()
                return
            if method == "tracked_save" and action == "discard":
                self.connection.shutdown(socket.SHUT_RDWR)
                return
            if method == "tracked_list" and action == "list-unavailable":
                self.send_response(503)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            with closing(http.client.HTTPConnection("127.0.0.1", upstream, timeout=4)) as target:
                target.request("POST", "/v1/rpc", payload,
                               {"Content-Type": "application/json", "Authorization": self.headers["Authorization"]})
                response = target.getresponse()
                status = response.status
                body = response.read()
            if method == "tracked_save":
                if action == "lose":
                    self.connection.shutdown(socket.SHUT_RDWR)
                    return
                if action == "malform":
                    receipt = json.loads(body)
                    receipt["result"]["saved_by"] = "someone-else"
                    body = json.dumps(receipt).encode()
            if method == "tracked_package" and action == "invalid-archive":
                receipt = json.loads(body)
                receipt["result"]["package_b64"] = "!"
                body = json.dumps(receipt).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", 0), Relay) as listener:
        protocol = "http"
        if tls is not None:
            listener.socket = tls.wrap_socket(listener.socket, server_side=True)
            protocol = "https"
        thread = Thread(target=listener.serve_forever)
        thread.start()
        try:
            yield f"{protocol}://127.0.0.1:{listener.server_port}"
        finally:
            listener.shutdown()
            thread.join(5)


@pytest.mark.parametrize(("action", "status"), [("discard", "unconfirmed"), ("lose", "confirmed"),
                                                ("malform", "unconfirmed")])
def test_unknown_delivery_readback_has_no_save_and_malformed_ack_is_not_success(scenario, action, status):
    request, profile, clients, _, _ = scenario
    candidate = add_skill(profile / "skills", "category/candidate", "candidate")
    original = package.read_tree(candidate)
    calls = []
    with relay(request["registry"], action, calls) as address:
        routed = {**request, "registry": address}
        selected = choose(routed, connector(routed), "candidate")
        assert connector(selected)["items"][0]["status"] == status
        assert calls.count("tracked_save") == 1
        saved = history(clients[PROFILE_OWNER], "candidate")
        assert len(saved) == (0 if action == "discard" else 1)
        profile.rename(profile.with_name("previous-profile"))
        calls.clear()
        after = connector({**selected, "operation": "readback"})
        assert after["items"][0]["status"] == ("unconfirmed" if action == "discard" else "confirmed")
        assert "tracked_save" not in calls and "tracked_submit" not in calls
        if saved:
            assert archive(clients[PROFILE_OWNER], "candidate", 1) == original


def test_registry_redirect_and_ambient_proxy_never_receive_authorization(scenario):
    request, profile, clients, keys, _ = scenario
    add_skill(profile / "skills", "approved", "approved")
    reached = []
    with relay(request["registry"], None, reached) as receiver:
        initial = []
        with relay(request["registry"], None, initial, redirect=receiver) as redirect:
            failure = connector({**request, "registry": redirect}, expect=1)
            assert failure["status"] == "registry_unavailable"
            assert initial == ["tracked_access"] and reached == []
        disguised = "".join(f"%{ord(char):02X}" for char in keys[PROFILE_OWNER])
        unsafe = connector({**request, "registry": receiver + "/" + disguised}, expect=1)
        assert unsafe["status"] == "unsafe_credential" and reached == []
        result = connector(request, additions={"http_proxy": receiver, "https_proxy": receiver, "no_proxy": "",
                                              "SKILLSTORE_TOKEN": keys["operator"]})
        assert result["status"] == "ready" and result["items"][0]["status"] == "eligible"
        assert reached == []
    assert history(clients[PROFILE_OWNER], "approved") == []


def test_large_inventory_supports_separate_meaningful_choices_and_refuses_incomplete_scan(scenario):
    request, profile, clients, _, _ = scenario
    skills = profile / "skills"
    for number in range(36):
        add_skill(skills, f"category/example-{number:02}", f"example-{number:02}")
    planned = connector(request)
    assert planned["status"] == "ready" and len(planned["items"]) == 36
    over_selection = choose(request, planned, *(f"example-{n:02}" for n in range(33)))
    assert connector(over_selection, expect=1)["status"] == "invalid_request"
    agent = clients[PROFILE_OWNER]
    assert agent._call("tracked_list", owner=PROFILE_OWNER) == []
    chosen = choose(request, planned, "example-00", "example-35")
    assert [row["name"] for row in connector(chosen)["items"]] == ["example-00", "example-35"]
    assert {row["name"] for row in agent._call("tracked_list", owner=PROFILE_OWNER)} == {"example-00", "example-35"}
    for number in range(93):
        (skills / f"extra-{number:03}.md").touch()
    assert connector(request, expect=1)["status"] == "inventory_limit"
    assert connector(chosen, expect=1)["status"] == "inventory_limit"
    assert len(agent._call("tracked_list", owner=PROFILE_OWNER)) == 2


def test_concurrent_confirm_creates_one_revision_and_retains_it_at_later_head(scenario):
    request, profile, clients, _, _ = scenario
    candidate = add_skill(profile / "skills", "candidate", "candidate")
    original = package.read_tree(candidate)
    selected = choose(request, connector(request), "candidate")
    with ThreadPoolExecutor(max_workers=2) as pool:
        receipts = list(pool.map(connector, (selected, selected)))
    assert all(row["items"][0]["status"] in ("saved", "confirmed", "already_backed_up") for row in receipts)
    agent = clients[PROFILE_OWNER]
    assert len(history(agent, "candidate")) == 1 and archive(agent, "candidate", 1) == original
    (candidate / SUPPORT).write_text("newer private head\n")
    advanced = save(agent, candidate, expected=1)
    assert advanced["revision"] == 2
    (candidate / SUPPORT).write_bytes(original[SUPPORT][0])
    repeated = connector(selected)["items"][0]
    assert repeated["status"] == "already_backed_up"
    assert repeated["initial_revision"] == 1 and repeated["head_revision"] == 2
    assert history(agent, "candidate")[0] == advanced


def test_candidate_changed_while_authorizing_confirm_remains_unmodified(scenario):
    request, profile, clients, _, _ = scenario
    suspect = add_skill(profile / "skills", "changed", "changed")
    good = add_skill(profile / "skills", "good", "good")
    calls = []
    armed = False
    accesses = 0

    def observe(method):
        nonlocal accesses
        if armed and method == "tracked_access":
            accesses += 1
            if accesses == 2:
                (suspect / SUPPORT).write_text("changed while checking the registry\n")

    with relay(request["registry"], None, calls, observe=observe) as address:
        routed = {**request, "registry": address}
        selected = choose(routed, connector(routed), "changed", "good")
        armed = True
        result = connector(selected)
    assert [row["status"] for row in result["items"]] == ["source_changed", "saved"]
    agent = clients[PROFILE_OWNER]
    assert history(agent, "changed") == []
    assert archive(agent, "good", 1) == package.read_tree(good)


@pytest.mark.parametrize("entry", ["empty\\legacy", "ignored\\legacy.pyc"])
def test_nonportable_resource_is_invalid_even_when_empty_or_ignored(scenario, entry):
    request, profile, clients, _, _ = scenario
    suspect = add_skill(profile / "skills", "suspect", "suspect")
    control = add_skill(profile / "skills", "control", "control")
    (control / "references" / "資料").mkdir()
    approved = choose(request, connector(request), "suspect", "control")
    resource = suspect / "references" / entry
    if entry.endswith(".pyc"):
        resource.touch()
    else:
        resource.mkdir()
    preview = connector(request)
    assert {row["name"]: row["status"] for row in preview["items"]} == {
        "suspect": "invalid_skill", "control": "eligible",
    }
    assert [row["status"] for row in connector(approved)["items"]] == ["invalid_skill", "saved"]
    agent = clients[PROFILE_OWNER]
    assert history(agent, "suspect") == []
    assert archive(agent, "control", 1) == package.read_tree(control)


@pytest.mark.parametrize("populated", [False, True])
def test_preview_requires_owner_list_even_when_history_is_available(scenario, populated):
    request, profile, clients, _, _ = scenario
    if populated:
        add_skill(profile / "skills", "candidate", "candidate")
    calls = []
    with relay(request["registry"], "list-unavailable", calls) as address:
        assert connector({**request, "registry": address}, expect=1) == {
            "schema": 1, "status": "registry_unavailable",
        }
    assert calls == ["tracked_access", "info", "tracked_list"]
    assert history(clients[PROFILE_OWNER], "candidate") == []


def test_preview_opens_source_after_required_owner_list(scenario):
    request, profile, clients, _, _ = scenario
    add_skill(profile / "skills", "previous", "previous")
    replacement = profile.with_name("replacement")
    add_skill(replacement / "skills", "current", "current")
    calls = []

    def observe(method):
        if method == "tracked_list" and replacement.exists():
            profile.rename(profile.with_name("old-profile"))
            replacement.rename(profile)

    with relay(request["registry"], None, calls, observe=observe) as address:
        routed = {**request, "registry": address}
        during_rebind = connector(routed)
        assert during_rebind == connector(routed)
    assert [row["name"] for row in during_rebind["items"]] == ["current"]
    assert calls == ["tracked_access", "info", "tracked_list"] * 2
    assert clients[PROFILE_OWNER]._call("tracked_list", owner=PROFILE_OWNER) == []


@pytest.mark.parametrize("rebind", ["replace-skills", "remove-profile"])
def test_preview_rechecks_source_after_archive_proof(scenario, rebind):
    request, profile, clients, _, _ = scenario
    candidate = add_skill(profile / "skills", "candidate", "candidate")
    agent = clients[PROFILE_OWNER]
    first = save(agent, candidate)
    calls = []

    def observe(method):
        if method == "tracked_package":
            if rebind == "replace-skills":
                (profile / "skills").rename(profile / "old-skills")
                add_skill(profile / "skills", "replacement", "replacement")
            else:
                profile.rename(profile.with_name("old-profile"))

    with relay(request["registry"], None, calls, observe=observe) as address:
        assert connector({**request, "registry": address}, expect=1) == {
            "schema": 1, "status": "scope_changed",
        }
    assert calls == ["tracked_access", "info", "tracked_list", "tracked_package"]
    assert history(agent, "candidate") == [first]


def test_unverified_archive_preserves_authoritative_revision_metadata(scenario):
    request, profile, clients, _, _ = scenario
    candidate = add_skill(profile / "skills", "candidate", "candidate")
    original = (candidate / SUPPORT).read_bytes()
    agent = clients[PROFILE_OWNER]
    first = save(agent, candidate)
    (candidate / SUPPORT).write_bytes(b"Later private head")
    second = save(agent, candidate, expected=1)
    (candidate / SUPPORT).write_bytes(original)
    calls = []

    with relay(request["registry"], "invalid-archive", calls) as address:
        routed = {**request, "registry": address}
        preview = connector(routed)
        selected = choose(routed, preview, "candidate")
        operation_receipt = connector(selected)
        profile.rename(profile.with_name("old-profile"))
        readback_receipt = connector({**selected, "operation": "readback"})
    for receipt in (preview, operation_receipt, readback_receipt):
        row, = receipt["items"]
        assert (row["status"], row["initial_revision"], row["head_revision"]) == ("unconfirmed", 1, 2)
    assert calls.count("tracked_package") == 3
    assert "tracked_save" not in calls
    assert history(agent, "candidate") == [second, first]


def test_https_custom_trust_and_host_identity_before_bearer(scenario):
    openssl = shutil.which("openssl")
    if not openssl:
        pytest.skip("private TLS fixture requires OpenSSL")
    request, profile, clients, _, _ = scenario
    certs = profile.parent / "tls"
    certs.mkdir()
    add_skill(profile / "skills", "reviewed", "reviewed")
    ca_key, leaf_key = certs / "ca.key", certs / "leaf.key"
    ca, leaf, csr = certs / "ca.pem", certs / "leaf.pem", certs / "leaf.csr"
    extensions = certs / "leaf.ext"
    extensions.write_text("basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\n"
                          "extendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.1\n")

    def command(*args):
        subprocess.run([openssl, *map(str, args)], check=True, capture_output=True, timeout=10)

    command("req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", 1, "-sha256",
            "-subj", "/CN=Synthetic connector test CA", "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-keyout", ca_key, "-out", ca)
    command("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
            "-keyout", leaf_key, "-out", csr)
    command("x509", "-req", "-in", csr, "-CA", ca, "-CAkey", ca_key, "-set_serial", 1,
            "-days", 1, "-sha256", "-extfile", extensions, "-out", leaf)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(leaf, leaf_key)
    witnessed = []
    with relay(request["registry"], None, witnessed, tls=context) as address:
        routed = {**request, "registry": address}
        assert connector(routed, expect=1)["status"] == "registry_unavailable"
        alternate = address.replace("127.0.0.1", "localhost")
        keylog = certs / "must-not-log-tls-keys"
        trust = {"SSL_CERT_FILE": str(ca), "SSLKEYLOGFILE": str(keylog)}
        assert connector({**routed, "registry": alternate}, expect=1, additions=trust)["status"] == "registry_unavailable"
        invalid = certs / "invalid.pem"
        invalid.write_text("This is not a PEM certificate.\n")
        bad_trust = {**trust, "SSL_CERT_FILE": str(invalid)}
        assert connector(routed, expect=1, additions=bad_trust)["status"] == "registry_unavailable"
        assert witnessed == []
        previewed = connector(routed, additions=trust)
        confirmed = connector(choose(routed, previewed, "reviewed"), additions=trust)
        assert confirmed["items"][0]["status"] == "saved"
        assert witnessed.count("tracked_save") == 1
        assert not keylog.exists()
    assert len(history(clients[PROFILE_OWNER], "reviewed")) == 1
