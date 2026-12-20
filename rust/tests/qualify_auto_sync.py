#!/usr/bin/env python3
"""Qualify native and portable synchronizers on the same owner-bound journal."""
from argparse import ArgumentParser
import base64
from collections import Counter
from contextlib import contextmanager
import fcntl
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
import json
import os
from pathlib import Path
import selectors
import socket
import stat
import subprocess
import sys
import tarfile
import tempfile
from threading import Thread
from urllib.parse import urlsplit


ROOT = Path(__file__).resolve().parents[2]
PORTABLE = ROOT / "plugins/skillstore-sync/sync.py"
SKILL = "auto-sync-fixture"
RESOURCE = "references/helper.sh"


@contextmanager
def serve(binary, registry):
    with subprocess.Popen([binary, "--store", registry, "serve", "--port", "0", "--private-read"],
                          stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True) as service:
        try:
            with selectors.DefaultSelector() as ready:
                ready.register(service.stderr, selectors.EVENT_READ)
                assert ready.select(15), "registry listener timed out"
            address = service.stderr.readline().strip().split()[-1]
            assert address.startswith("http://127.0.0.1:")
            yield urlsplit(address).port
        finally:
            service.terminate()
            service.wait(timeout=8)


@contextmanager
def proxy(upstream):
    faults = {"drop": None, "offline": False, "commits": Counter(),
              "delay": None, "hold": False, "saves": 0, "codes": []}
    delayed = None

    class Relay(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def forward(self, payload, headers):
            connection = HTTPConnection("127.0.0.1", upstream, timeout=8)
            try:
                connection.request("POST", self.path, payload, headers)
                response = connection.getresponse()
                return response.status, response.read()
            finally:
                connection.close()

        def do_POST(self):
            nonlocal delayed
            if faults["offline"]:
                self.send_error(503)
                return
            payload = self.rfile.read(int(self.headers["Content-Length"]))
            method = json.loads(payload)["method"]
            headers = {"Content-Type": "application/json", "Authorization": self.headers["Authorization"]}
            if method == "tracked_save":
                faults["saves"] += 1
                if faults["hold"] or (faults["delay"] and delayed is None):
                    if not faults["hold"]:
                        delayed = payload, headers
                    self.connection.shutdown(socket.SHUT_RDWR)
                    return
                if delayed is not None:
                    if faults["delay"] == "deliver":
                        assert self.forward(*delayed)[0] == 200
                    faults["delay"] = None
                    delayed = None
            status, body = self.forward(payload, headers)
            if method == "tracked_save":
                faults["codes"].append(status)
            if status == 200 and method in ("tracked_save", "tracked_submit"):
                faults["commits"][method] += 1
                if faults["drop"] == method:
                    faults["drop"] = None
                    self.connection.shutdown(socket.SHUT_RDWR)
                    return
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", 0), Relay) as server:
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server.server_port, faults
        finally:
            server.shutdown()
            worker.join(timeout=8)


def rpc(upstream, token, method, **params):
    status, payload = rpc_response(upstream, token, method, **params)
    assert status == 200 and payload.get("ok") is True, (method, status)
    return payload["result"]


def rpc_response(upstream, token, method, **params):
    connection = HTTPConnection("127.0.0.1", upstream, timeout=8)
    try:
        headers = {"Content-Type": "application/json"}
        if token is not None:
            headers["Authorization"] = "Bearer " + token.read_text().strip()
        connection.request("POST", "/v1/rpc", json.dumps({"method": method, "params": params}), headers)
        response = connection.getresponse()
        payload = json.load(response)
        return response.status, payload
    finally:
        connection.close()


def seed_registry(binary, scratch):
    registry, token, reviewer = (scratch / name for name in ("registry", "author.token", "reviewer.token"))
    for args in (["init", registry, "--reviewer", "reviewer"],
                 ["--store", registry, "--kind", "agent", "token", "fixture-agent", "--token-file", token],
                 ["--store", registry, "token", "reviewer", "--token-file", reviewer]):
        subprocess.run([binary, *args], check=True, stdout=subprocess.DEVNULL, timeout=15)
    return registry, token, reviewer


def qualify(binary, scratch, scope):
    profile = scratch / "profile"
    workspace = scratch / "workspace" if scope == "openclaw-workspace" else profile
    target = workspace / "skills/documents" / SKILL
    resource = target / RESOURCE
    resource.parent.mkdir(parents=True, mode=0o700)
    profile.mkdir(mode=0o700, exist_ok=True)
    body = target / "SKILL.md"
    body.write_text(f"---\nname: {SKILL}\ndescription: Synthetic sync fixture\n---\nInitial body\n")
    resource.write_text("#!/bin/sh\nexit 0\n")
    resource.chmod(0o700)
    unlisted = workspace / "skills/unlisted"
    unlisted.mkdir()
    (unlisted / "SKILL.md").write_text("---\nname: unlisted\ndescription: Unlisted fixture\n---\nBody\n")
    registry, token, reviewer = seed_registry(binary, scratch)
    with serve(binary, registry) as upstream, proxy(upstream) as (port, faults):
        request = {"schema": 1, "profile": str(profile), "scope": scope, "root": str(workspace),
                   "state_dir": str(profile / "skillstore-sync"), "registry": f"http://127.0.0.1:{port}",
                   "owner": "fixture-agent", "token_file": str(token), "executable": str(binary),
                   "skills": {SKILL: {"expected_revision": 0, "review_version": "1.0.0", "path": f"documents/{SKILL}"}}}
        journal = profile / "skillstore-sync/state.json"
        portable = [sys.executable, "-B", PORTABLE]
        native = [binary, "auto-sync"]

        def sync(runtime, expected):
            result = subprocess.run(runtime, input=json.dumps(request), text=True, capture_output=True, timeout=30)
            assert result.returncode == 0, (runtime[0], result.stderr)
            assert not result.stderr
            outcome = json.loads(result.stdout)["skills"][SKILL]
            assert outcome["status"] == expected, (runtime[0], outcome)
            return outcome

        def readback(method, *, credential=token, **params):
            return rpc(upstream, credential, method, **params)

        def assert_files(revision, expected_resource=None):
            payload = readback("tracked_package", name=SKILL, revision=revision)
            with tarfile.open(fileobj=BytesIO(base64.b64decode(payload["package_b64"])), mode="r:gz") as archive:
                assert {member.name for member in archive.getmembers() if member.isfile()} == {"SKILL.md", RESOURCE}
                assert archive.extractfile("SKILL.md").read() == body.read_bytes()
                expected = resource.read_bytes() if expected_resource is None else expected_resource
                assert archive.extractfile(RESOURCE).read() == expected
                assert archive.getmember(RESOURCE).mode == 0o755

        request["token_file"] = str(reviewer)
        sync(native, "permission-denied")
        assert not journal.exists()
        request["token_file"] = str(token)
        request["skills"][SKILL]["path"] = f"../{SKILL}"
        refused = subprocess.run(native, input=json.dumps(request), text=True, capture_output=True, timeout=15)
        assert refused.returncode == 1 and not refused.stdout and refused.stderr.strip() == "invalid-config"
        assert not journal.exists()
        request["skills"][SKILL]["path"] = f"documents/{SKILL}"
        marker = target.parent / ".clawhub"
        marker.mkdir()
        sync(native, "managed-install")
        marker.rmdir()
        assert not journal.exists()
        if scope == "hermes-profile":
            hub = workspace / "skills/.hub"
            hub.mkdir()
            lock = hub / "lock.json"
            for entries in ({SKILL: {}}, {"parent": {"install_path": "documents"}}):
                lock.write_text(json.dumps({"installed": entries}))
                lock.chmod(0o644)  # Hermes writes ordinary provenance metadata.
                for runtime in (portable, native):
                    sync(runtime, "managed-install")
                assert not journal.exists()
            lock.write_text(json.dumps({"installed": {"other": {"install_path": "unrelated"}}}))
        private = os.open(journal.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            fcntl.flock(private, fcntl.LOCK_EX)
            for runtime in (portable, native):
                waiting = subprocess.run(runtime, input=json.dumps(request), text=True,
                                         capture_output=True, timeout=15, check=True)
                assert json.loads(waiting.stdout) == {"status": "busy"} and not waiting.stderr
        finally:
            os.close(private)

        faults["drop"] = "tracked_save"
        sync(portable, "registry-unavailable")
        state = json.loads(journal.read_text())
        assert state["skills"][SKILL]["save"]["revision"] == 1
        assert_files(1)
        faults["drop"] = "tracked_submit"
        sync(native, "registry-unavailable")
        review, = readback("tracked_reviews", credential=reviewer)
        assert review["revision"] == 1 and review["status"] == "pending"
        receipt = sync(portable, "submitted")
        assert receipt["ticket"] == review["id"] and receipt["review_status"] == "pending"
        assert readback("tracked_reviews", credential=reviewer) == [review]
        assert faults["commits"]["tracked_save"] == 1
        sync(native, "unchanged")

        resource.write_text("#!/bin/sh\nexit 1\n")
        faults["offline"] = True
        sync(native, "registry-unavailable")
        faults["offline"] = False
        faults["drop"] = "tracked_save"
        sync(native, "registry-unavailable")
        assert_files(2)
        sync(portable, "unchanged")
        sync(native, "unchanged")
        assert [item["revision"] for item in readback("tracked_history", name=SKILL)] == [2, 1]
        assert readback("tracked_history", name="unlisted") == []
        assert readback("tracked_reviews", credential=reviewer) == [review]
        assert faults["commits"]["tracked_save"] == 2
        assert stat.S_IMODE(journal.stat().st_mode) == 0o600 and journal.stat().st_nlink == 1
        state_text = journal.read_text()
        assert token.read_text().strip() not in state_text and body.read_text() not in state_text
        assert json.loads(state_text)["skills"][SKILL]["reviews"]["1.0.0"]["ticket"] == review["id"]
        first, second = (native, portable) if scope == "openclaw-profile" else (portable, native)
        accepted_first = scope != "openclaw-workspace"
        faults["delay"] = "deliver" if accepted_first else "discard"
        request["skills"][SKILL]["review_version"] = "3.0.0"
        first_body = b"#!/bin/sh\nexit 2\n"
        resource.write_bytes(first_body)
        sync(first, "registry-unavailable")
        previous = json.loads(journal.read_text())["skills"][SKILL]["save"]
        request["skills"][SKILL]["review_version"] = "4.0.0"
        resource.write_bytes(b"#!/bin/sh\nexit 3\n")
        if accepted_first:
            sync(second, "conflict")
            assert faults["codes"][-1] == 409
            retained = json.loads(journal.read_text())
            item = retained["skills"][SKILL]
            assert retained["schema"] == 2 and item["save"] == previous
            alternate, = item["save_alternates"]
            assert alternate["revision"] == 3 and alternate["version"] == "4.0.0"
            assert alternate["digest"] != previous["digest"]
            assert sync(first, "submitted")["revision"] == 4
            assert_files(3, first_body)
            assert_files(4)
            request["skills"][SKILL]["review_version"] = "3.0.0"
            assert sync(second, "submitted")["revision"] == 3
            expected_reviews = {(1, "1.0.0"), (3, "3.0.0"), (4, "4.0.0")}
        else:
            assert sync(second, "submitted")["revision"] == 3
            assert_files(3)
            expected_reviews = {(1, "1.0.0"), (3, "4.0.0")}
        revised = json.loads(journal.read_text())
        assert revised["schema"] == 1 and "save_alternates" not in revised["skills"][SKILL]
        assert {(row["revision"], row["version"]) for row in readback("tracked_reviews", credential=reviewer)} == expected_reviews
        sync(native, "unchanged")
        if scope == "hermes-profile":
            request["skills"][SKILL]["review_version"] = "5.0.0"
            faults["hold"] = True
            candidates = [f"#!/bin/sh\nexit {code}\n".encode() for code in range(40, 49)]
            for index, candidate in enumerate(candidates[:-1]):
                resource.write_bytes(candidate)
                sync((native, portable)[index % 2], "registry-unavailable")
            raw = journal.read_bytes()
            saved = json.loads(raw)["skills"][SKILL]
            assert len(saved["save_alternates"]) == 7
            writes = faults["saves"]
            resource.write_bytes(candidates[-1])
            for runtime in (native, portable):
                sync(runtime, "save-candidates-limit")
                assert journal.read_bytes() == raw and faults["saves"] == writes
            for mutate in (lambda state: state.update(schema=1),
                           lambda state: state["skills"][SKILL]["save_alternates"].append(saved["save"]),
                           lambda state: state["skills"][SKILL].pop("digest")):
                malformed = json.loads(raw)
                mutate(malformed)
                journal.write_text(json.dumps(malformed))
                for runtime in (native, portable):
                    result = subprocess.run(runtime, input=json.dumps(request), text=True,
                                            capture_output=True, timeout=15)
                    assert result.returncode == 1 and result.stderr.strip() == "state-mismatch"
                assert faults["saves"] == writes
            journal.write_bytes(raw)
            resource.write_bytes(candidates[0])
            faults["hold"] = False
            request["skills"][SKILL]["review_version"] = "6.0.0"
            assert sync(native, "saved")["revision"] == 5
            assert {(row["revision"], row["version"]) for row in readback("tracked_reviews", credential=reviewer)} == expected_reviews
            request["skills"][SKILL]["review_version"] = "5.0.0"
            assert sync(portable, "submitted")["revision"] == 5
            assert_files(5)

            policy = request["skills"][SKILL]
            policy["review_version"] = "1.5.0-review.named.7"
            resource.write_bytes(b"#!/bin/sh\nexit 51\n")
            assert sync(native, "submitted")["revision"] == 6
            policy.pop("review_version")
            policy["review_prefix"] = "1.5.0-review.named"
            resource.write_bytes(b"#!/bin/sh\nexit 52\n")
            before_collision = json.loads(journal.read_text())["skills"][SKILL]["reviews"]
            assert sync(native, "review-version-conflict") == {"status": "review-version-conflict",
                "revision": 7, "review_revision": 7, "review_version": "1.5.0-review.named.7"}
            assert json.loads(journal.read_text())["skills"][SKILL]["reviews"] == before_collision
            assert sync(portable, "unchanged")["revision"] == 7
            assert [item["revision"] for item in readback("tracked_history", name=SKILL)] == [7, 6, 5, 4, 3, 2, 1]
            policy["review_prefix"] = "1.5.0-review.authorized"
            resource.write_bytes(b"#!/bin/sh\nexit 53\n")
            faults["drop"] = "tracked_submit"
            sync(native, "registry-unavailable")
            pending = json.loads(journal.read_text())
            assert pending["schema"] == 3 and "discovery" not in pending
            assert sync(portable, "submitted")["revision"] == 8
            assert json.loads(journal.read_text())["schema"] == 1
            assert_files(8)

            policy.pop("review_prefix")
            policy["review_version"] = "1.6.0-review.lost.10"
            resource.write_bytes(b"#!/bin/sh\nexit 54\n")
            faults["drop"] = "tracked_submit"
            sync(native, "registry-unavailable")
            original = json.loads(journal.read_text())["skills"][SKILL]["reviews"][policy["review_version"]]
            assert original["revision"] == 9 and original["ticket"] is None
            policy.pop("review_version")
            policy["review_prefix"] = "1.6.0-review.lost"
            resource.write_bytes(b"#!/bin/sh\nexit 55\n")
            assert sync(native, "review-version-conflict")["revision"] == 10
            assert json.loads(journal.read_text())["skills"][SKILL]["reviews"]["1.6.0-review.lost.10"] == original
            resource.write_bytes(b"#!/bin/sh\nexit 56\n")
            assert sync(portable, "submitted")["revision"] == 11
            policy.pop("review_prefix")
            policy["review_version"] = "1.6.0-review.lost.10"
            receipt = sync(native, "submitted")
            ticket, = [item for item in readback("tracked_reviews", credential=reviewer)
                       if item["version"] == policy["review_version"]]
            assert ticket["revision"] == 9 and receipt["ticket"] == ticket["id"]
        print(f"PASS: {scope}: both executables recover lost receipts and reconcile delayed CAS bodies and versions")


def qualify_discovery(binary, scratch, scope):
    profile = scratch / "profile"
    profile.mkdir(mode=0o700)
    workspace = scratch / "workspace" if scope == "openclaw-workspace" else profile
    authored = workspace / "skills/authored"
    authored.mkdir(parents=True, mode=0o700)

    def write_skill(name, resource=None):
        directory = authored / name
        directory.mkdir(exist_ok=True)
        body = directory / "SKILL.md"
        text = f"---\nname: {name}\ndescription: Synthetic authored skill\n---\nFixture text\n"
        if not body.exists():
            body.write_text(text)
        if resource is not None:
            static = directory / RESOURCE
            static.parent.mkdir(exist_ok=True)
            static.write_bytes(resource)
            static.chmod(0o700)
        return text.encode()

    write_skill("preexisting")
    (authored / "baseline-file").touch()
    (authored / "baseline-link").symlink_to("preexisting", target_is_directory=True)
    registry, token, reviewer = seed_registry(binary, scratch)
    journal = profile / "skillstore-sync/state.json"
    portable, native = [sys.executable, "-B", PORTABLE], [binary, "auto-sync"]
    first, second = (native, portable) if scope != "openclaw-profile" else (portable, native)
    prefix = "1.4.0-review.fixture"
    name = "new-authored"
    with serve(binary, registry) as upstream, proxy(upstream) as (port, faults):
        request = {"schema": 1, "profile": str(profile), "scope": scope, "root": str(workspace),
                   "state_dir": str(journal.parent), "registry": f"http://127.0.0.1:{port}",
                   "owner": "fixture-agent", "token_file": str(scratch / "missing-token"),
                   "executable": str(binary), "skills": {}, "prepare": True,
                   "discovery": {"directory": "authored", "review_prefix": prefix}}

        def sync(runtime):
            result = subprocess.run(runtime, input=json.dumps(request), text=True, capture_output=True, timeout=30)
            assert result.returncode == 0 and not result.stderr, (runtime[0], result.stderr)
            return json.loads(result.stdout)

        assert sync(first) == {"discovery": {"status": "ready", "directory": "authored", "preexisting": 3, "enrolled": 0}}
        assert json.loads(journal.read_text())["schema"] == 3
        assert sync(second)["discovery"]["preexisting"] == 3
        assert faults["saves"] == 0
        request.pop("prepare")
        request["token_file"] = str(token)
        write_skill("managed")
        (authored / "managed/.clawhub").mkdir()
        (authored / "invalid").mkdir()
        assert "skills" in sync(first)
        assert json.loads(journal.read_text())["discovery"]["enrolled"] == []
        original = write_skill(name, b"#!/bin/sh\nexit 0\n")
        faults["drop"] = "tracked_save"
        assert sync(first)["skills"][name]["status"] == "registry-unavailable"
        retained = json.loads(journal.read_text())
        assert retained["skills"][name]["save"]["review_prefix"] == prefix
        assert retained["discovery"]["enrolled"] == [name]
        assert sync(second)["skills"][name]["revision"] == 1

        changed = b"#!/bin/sh\nexit 1\n"
        write_skill(name, changed)
        faults["drop"] = "tracked_submit"
        assert sync(second)["skills"][name]["status"] == "registry-unavailable"
        stuck = json.loads(journal.read_text())["skills"][name]["reviews"]
        assert stuck[f"{prefix}.2"]["review_prefix"] == prefix
        request["skills"][name] = {"expected_revision": 0, "review_version": f"{prefix}.2"}
        assert sync(first)["skills"][name]["status"] == "discovery-path-mismatch"
        request["skills"][name]["path"] = f"authored/{name}"
        assert sync(first)["skills"][name]["status"] == "unchanged"
        assert json.loads(journal.read_text())["skills"][name]["reviews"] == stuck
        request["skills"].clear()
        assert sync(first)["skills"][name]["revision"] == 2
        reviews = rpc(upstream, reviewer, "tracked_reviews")
        assert {(row["revision"], row["version"], row["status"]) for row in reviews} == {
            (1, f"{prefix}.1", "pending"), (2, f"{prefix}.2", "pending")}
        for revision, expected in [(1, b"#!/bin/sh\nexit 0\n"), (2, changed)]:
            bundle = rpc(upstream, token, "tracked_package", name=name, revision=revision)
            with tarfile.open(fileobj=BytesIO(base64.b64decode(bundle["package_b64"]))) as archive:
                assert archive.extractfile("SKILL.md").read() == original
                assert archive.extractfile(RESOURCE).read() == expected
                assert archive.getmember(RESOURCE).mode == 0o755
        for excluded in ("preexisting", "managed", "invalid"):
            assert rpc(upstream, token, "tracked_history", name=excluded) == []

        pinned = request.pop("discovery")
        request["skills"][name] = {"expected_revision": 0, "path": f"authored/{name}"}
        write_skill("appeared-during-pause")
        assert sync(second)["skills"][name]["status"] == "unchanged"
        assert rpc(upstream, token, "tracked_history", name="appeared-during-pause") == []
        request["discovery"] = pinned
        request["skills"].clear()
        assert sync(first)["skills"]["appeared-during-pause"]["revision"] == 1
        assert json.loads(journal.read_text())["skills"][name]["reviews"] == {}

        if scope == "hermes-profile":
            for index in range(8):
                pinned["review_prefix"] = f"1.4.0-review.cap-{index}"
                write_skill(name, f"#!/bin/sh\nexit {index + 20}\n".encode())
                faults["drop"] = "tracked_submit"
                assert sync((native, portable)[index % 2])["skills"][name]["status"] == "registry-unavailable"
            stable = journal.read_bytes()
            assert len(json.loads(stable)["skills"][name]["reviews"]) == 8
            pinned["review_prefix"] = "1.4.0-review.cap-next"
            write_skill(name, b"#!/bin/sh\nexit 37\n")
            saves = faults["saves"]
            for runtime in (native, portable):
                assert sync(runtime)["skills"][name]["status"] == "review-candidates-limit"
                assert journal.read_bytes() == stable and faults["saves"] == saves
            pinned["review_prefix"] = "1.4.0-review.cap-0"
            assert sync(native)["skills"][name]["revision"] == 3
            assert len(json.loads(journal.read_text())["skills"][name]["reviews"]) == 7
            pinned["review_prefix"] = "1.4.0-review.cap-next"
            assert sync(portable)["skills"][name]["revision"] == 11

            # An old schema tag must not hide a new policy ledger.
            stable = journal.read_bytes()
            malformed = json.loads(stable)
            malformed["schema"] = 2
            journal.write_text(json.dumps(malformed))
            for runtime in (native, portable):
                result = subprocess.run(runtime, input=json.dumps(request), text=True,
                                        capture_output=True, timeout=15)
                assert result.returncode == 1 and result.stderr.strip() == "state-mismatch"
            journal.write_bytes(stable)

            late = "late-generated"
            before_prefix, after_prefix = "1.6.0-review.before", "1.6.0-review.after"
            pinned["review_prefix"] = before_prefix
            write_skill(late, b"#!/bin/sh\nexit 61\n")
            faults["delay"] = "deliver"
            assert sync(portable)["skills"][late]["status"] == "registry-unavailable"
            pinned["review_prefix"] = after_prefix
            write_skill(late, b"#!/bin/sh\nexit 62\n")
            assert sync(native)["skills"][late]["status"] == "conflict"
            saved = json.loads(journal.read_text())["skills"][late]
            assert saved["save"]["version"] == f"{before_prefix}.1"
            assert [item["version"] for item in saved["save_alternates"]] == [f"{after_prefix}.1"]
            assert sync(native)["skills"][late]["revision"] == 2
            pinned["review_prefix"] = before_prefix
            assert sync(portable)["skills"][late]["revision"] == 1
            tickets = [row for row in rpc(upstream, reviewer, "tracked_reviews") if row["name"] == late]
            assert {(row["revision"], row["version"]) for row in tickets} == {
                (1, f"{before_prefix}.1"), (2, f"{after_prefix}.2")}

        for index in range(129):
            (authored / f".ignored-{index}").touch()
        stable = journal.read_bytes()
        assert sync(second)["discovery"]["status"] == "discovery-directory-limit"
        assert journal.read_bytes() == stable
        authored.rename(authored.with_name("moved"))
        authored.mkdir(mode=0o700)
        for runtime in (native, portable):
            assert sync(runtime)["discovery"]["status"] == "discovery-directory-changed"
            assert journal.read_bytes() == stable
        print(f"PASS: {scope}: native and portable discover only new authored names and reconcile exact per-revision reviews")


def qualify_review_guard(binary, scratch):
    registry, agent, reviewer = seed_registry(binary, scratch)
    profile = scratch / "profile"
    skill = profile / "skills" / SKILL
    skill.mkdir(parents=True)
    body = skill / "SKILL.md"
    body.write_text(f"---\nname: {SKILL}\ndescription: Guarded submission\n---\nInitial\n")
    support = skill / "resource.txt"
    native = [binary, "auto-sync"]
    portable = [sys.executable, "-B", PORTABLE]
    prefix = "1.4.0-review.guard"
    version = f"{prefix}.1"
    with serve(binary, registry) as port:
        policy = {"expected_revision": 0, "review_prefix": prefix}
        request = {"schema": 1, "profile": str(profile), "scope": "hermes-profile", "root": str(profile),
                   "state_dir": str(profile / "skillstore-sync"), "registry": f"http://127.0.0.1:{port}",
                   "owner": "fixture-agent", "token_file": str(agent), "executable": str(binary),
                   "skills": {SKILL: policy}}

        def sync(runtime):
            result = subprocess.run(runtime, input=json.dumps(request), text=True, capture_output=True,
                                    timeout=25, check=True)
            return json.loads(result.stdout)["skills"][SKILL]

        initial = sync(native)
        assert initial["status"] == "submitted" and initial["revision"] == 1
        journal = profile / "skillstore-sync/state.json"
        assert json.loads(journal.read_bytes())["skills"][SKILL]["reviews"] == {}
        policy.pop("review_prefix")
        policy["review_version"] = version
        for revision, runtime in [(2, portable), (3, native)]:
            support.write_text(f"Private resource {revision}\n")
            assert sync(runtime) == {"status": "review-version-conflict", "revision": revision,
                                     "review_revision": revision, "review_version": version}
            assert json.loads(journal.read_bytes())["skills"][SKILL]["reviews"] == {}
        assert sync(native) == {"status": "unchanged", "revision": 3}
        history = rpc(port, agent, "tracked_history", name=SKILL)
        assert [item["revision"] for item in history] == [3, 2, 1]
        queue, = rpc(port, reviewer, "tracked_reviews")
        assert queue["id"] == initial["ticket"] and queue["revision"] == 1
        for invalid in (None, "true", 1):
            conn = HTTPConnection("127.0.0.1", port, timeout=8)
            try:
                conn.request("POST", "/v1/rpc", json.dumps({"method": "tracked_submit", "params": {
                    "name": SKILL, "revision": 2, "version": version, "guard_version": invalid,
                }}), {"Content-Type": "application/json", "Authorization": "Bearer " + agent.read_text().strip()})
                response = conn.getresponse()
                assert response.status == 400 and json.load(response)["error"] == "usage_error"
            finally:
                conn.close()
        rejected = rpc(port, reviewer, "tracked_decide", id=queue["id"], decision="reject", note="Review fixture")
        assert rejected["status"] == "rejected"
        assert rpc(port, agent, "tracked_submit", name=SKILL, revision=1, version=version, guard_version=True) == rejected
        # A manual caller still uses the original exact-tuple semantics.
        manual = rpc(port, agent, "tracked_submit", name=SKILL, revision=2, version=version)
        assert manual["revision"] == 2 and manual["id"] != rejected["id"]
        assert rpc(port, agent, "tracked_submit", name=SKILL, revision=2, version=version, guard_version=True) == manual
    print("PASS: guarded review spans compaction and exact pending or decided retries while private saves continue")


def qualify_resume(binary, scratch, scope):
    registry, agent, reviewer = seed_registry(binary, scratch)
    operator = scratch / "operator.token"
    subprocess.run([binary, "--store", registry, "token", "operator", "--tracked-operator", "--token-file", operator],
                   stdout=subprocess.DEVNULL, check=True, timeout=10)
    profile = scratch / "profile"
    workspace = scratch / "workspace" if scope == "openclaw-workspace" else profile
    profile.mkdir()
    source = workspace / "skills" / SKILL
    source.mkdir(parents=True)
    (source / "SKILL.md").write_text(f"---\nname: {SKILL}\ndescription: Private restore fixture\n---\nContinue.\n")
    support = source / "guide.txt"
    journal = profile / "skillstore-sync/state.json"
    native, portable = [binary, "auto-sync"], [sys.executable, "-B", PORTABLE]
    first, second = (native, portable) if scope != "openclaw-profile" else (portable, native)
    with serve(binary, registry) as upstream, proxy(upstream) as (port, faults):
        request = {"schema": 1, "profile": str(profile), "scope": scope, "root": str(workspace),
                   "state_dir": str(journal.parent), "registry": f"http://127.0.0.1:{port}",
                   "owner": "fixture-agent", "token_file": str(agent), "executable": str(binary),
                   "skills": {SKILL: {"expected_revision": 0, "review_prefix": "2.3.0-review.resume"}}}

        def sync(runtime, error=None):
            result = subprocess.run(runtime, input=json.dumps(request), text=True, capture_output=True,
                                    timeout=25)
            if error is not None:
                assert result.returncode == 1 and result.stderr.strip() == error and not result.stdout, result
                return
            assert result.returncode == 0 and not result.stderr, result
            return json.loads(result.stdout)

        initial_resume = {"name": SKILL, "source_revision": 1, "previous_revision": 3, "revision": 4,
                          "digest": "sha256:" + "0" * 64}
        request["resume"] = initial_resume
        sync(native, "resume-not-enrolled")
        assert not journal.parent.exists()
        del request["resume"]
        for revision in (1, 2, 3):
            support.write_text(f"Resource {revision}\n")
            assert sync(first)["skills"][SKILL]["revision"] == revision
        faults["hold"] = True
        for label, runtime in (("first", first), ("alternate", second)):
            support.write_text(f"Unacknowledged {label} candidate\n")
            assert sync(runtime)["skills"][SKILL]["status"] == "registry-unavailable"
        faults["hold"] = False
        archived = rpc(upstream, agent, "tracked_package", name=SKILL, revision=1)
        restored = rpc(upstream, operator, "tracked_save", owner="fixture-agent", expected_revision=3,
                       package_b64=archived["package_b64"])
        assert restored["revision"] == 4 and restored["saved_by"] == "operator"
        initial_resume["digest"] = restored["digest"]
        history = rpc(upstream, agent, "tracked_history", name=SKILL)
        queue = rpc(upstream, reviewer, "tracked_reviews")
        old_data = journal.read_bytes()
        assert sync(second)["skills"][SKILL]["status"] == "remote-drift"
        request["resume"] = initial_resume
        sync(first, "resume-local-mismatch")
        assert journal.read_bytes() == old_data
        support.write_text("Resource 1\n")
        request["token_file"] = str(reviewer)
        sync(second, "permission-denied")
        request["token_file"] = str(agent)
        initial_resume["source_revision"] = 2
        sync(first, "resume-source-mismatch")
        initial_resume["source_revision"] = 1
        unresolved = json.loads(old_data)
        unresolved["skills"][SKILL]["reviews"]["9.0.0"] = {"revision": 3, "digest": history[1]["digest"], "ticket": None}
        journal.write_text(json.dumps(unresolved))
        sync(second, "resume-unresolved-work")
        assert json.loads(journal.read_bytes()) == unresolved
        journal.write_bytes(old_data)
        writes = faults["saves"]
        outcome = sync(first)["resume"]
        assert outcome == {"status": "resumed", "name": SKILL, "revision": 4, "digest": restored["digest"]}
        expected = json.loads(old_data)
        expected["skills"][SKILL].update(revision=4, digest=restored["digest"], save=None)
        del expected["skills"][SKILL]["save_alternates"]
        expected["schema"] = 1
        assert json.loads(journal.read_bytes()) == expected
        saved = journal.read_bytes()
        assert sync(second)["resume"]["status"] == "already-resumed" and journal.read_bytes() == saved
        assert faults["saves"] == writes
        assert rpc(upstream, agent, "tracked_history", name=SKILL) == history
        assert rpc(upstream, reviewer, "tracked_reviews") == queue
        del request["resume"]
        support.write_text("The next local edit\n")
        assert sync(second)["skills"][SKILL]["revision"] == 5
        request["resume"] = initial_resume
        sync(first, "resume-journal-mismatch")
        reviews = rpc(upstream, reviewer, "tracked_reviews")
        assert {(row["revision"], row["version"]) for row in reviews} == {
            (revision, f"2.3.0-review.resume.{revision}") for revision in (1, 2, 3, 5)}
    print(f"PASS: {scope}: exact private restore resumes one enrollment with no registry write, then the next edit submits")


def qualify_all(binary):
    assert PORTABLE.is_file(), "portable scope adapter is required for cross-journal qualification"
    with tempfile.TemporaryDirectory(prefix="skillstore-review-guard-") as folder:
        qualify_review_guard(binary, Path(folder).resolve())
    for scope in ("hermes-profile", "openclaw-profile", "openclaw-workspace"):
        with tempfile.TemporaryDirectory(prefix="skillstore-native-sync-") as folder:
            qualify(binary, Path(folder).resolve(), scope)
        with tempfile.TemporaryDirectory(prefix="skillstore-discovery-sync-") as folder:
            qualify_discovery(binary, Path(folder).resolve(), scope)
        with tempfile.TemporaryDirectory(prefix="skillstore-resume-sync-") as folder:
            qualify_resume(binary, Path(folder).resolve(), scope)


def main():
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("--skillstore", required=True, type=Path, help="Installed native Skillstore CLI")
    args = parser.parse_args()
    qualify_all(args.skillstore.resolve(strict=True))


if __name__ == "__main__":
    main()
