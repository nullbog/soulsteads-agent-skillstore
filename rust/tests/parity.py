#!/usr/bin/env python3
"""Use the Python implementation as an oracle for the first Rust port slice."""
from __future__ import annotations

import base64
import fcntl
import hashlib
import json
import os
import re
import stat
from pathlib import Path
import random
import select
import subprocess
import sys
import tempfile
from unittest.mock import patch
import unicodedata
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "src"))

from skillstore import package
from skillstore.errors import Conflict, IntegrityError, PermissionDenied, UsageError, ValidationFailed
from skillstore.install import Installation
from skillstore.store import LocalStore, _entry_hash, make_actor

DEFAULT_DRIVER = ROOT / "rust/target/debug/parity-driver"


def call(driver: Path, *args: str, input_text: str | None = None) -> str:
    return subprocess.run(
        [str(driver), *args],
        input=input_text,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=True,
        timeout=30,
    ).stdout


def package_round_trip(driver: Path) -> None:
    files = {
        "SKILL.md": (("---\nname: demo\ndescription: Café\n---\n# Demo\n").encode(), False),
        "scripts/tool.sh": (b"#!/bin/sh\necho ok\n", True),
        "references/résumé.txt": ("Sample text.\n".encode(), False),
        "assets/empty.bin": (b"", False),
        "references/" + "long-" * 25 + "path.txt": (b"Long portable pathname.\n", False),
    }
    assert package.validate(files)["ok"]
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-parity-") as temp:
        source = Path(temp) / "python.tar.gz"
        target = Path(temp) / "rust.tar.gz"
        source.write_bytes(package.pack(files))

        # Python -> Rust: compare installed identity, not compressor bytes.
        expected = {"manifest": package.manifest(files), "tree_digest": package.tree_digest(files)}
        assert json.loads(call(driver, "inspect-package", str(source))) == expected

        # Rust -> Python: the same bytes, file paths and executable markers.
        call(driver, "repack", str(source), str(target))
        recovered = package.unpack(target.read_bytes())
        assert recovered == files
        assert package.tree_digest(recovered) == expected["tree_digest"]
        assert package.validate(recovered)["ok"]

        # A real Python registry must accept the Rust-produced archive and
        # deliver the reviewed bytes and executable markers to an empty target.
        registry = LocalStore.init(Path(temp) / "registry", ["reviewer"])
        registry.submit(target.read_bytes(), "1.0.0", make_actor("author"), {
            "uri": "https://example.org/skills.git", "revision": "synthetic-fixture",
        })
        registry.review("demo", "1.0.0", "approve", make_actor("reviewer"), "Fixture")
        destination = Path(temp) / "skills"
        Installation(destination).install(registry, "demo", "1.0.0")
        assert package.read_tree(destination / "demo") == files
        assert registry.verify()["ok"]


        other = Path(temp) / "rust-again.tar.gz"
        call(driver, "repack", str(source), str(other))
        assert other.read_bytes() == target.read_bytes(), "Rust output must be deterministic"


def registry_read_parity(driver: Path) -> None:
    fixture = {
        "SKILL.md": (("---\nname: demo\ndescription: Café\n---\n# Demo\n").encode(), False),
    }
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-registry-") as temp:
        root = Path(temp) / "registry"
        registry = LocalStore.init(root, ["reviewer"])
        registry.submit(package.pack(fixture), "1.0.0", make_actor("author"), {
            "uri": "https://example.org/skills.git", "revision": "synthetic-fixture",
        })

        def snapshot():
            return {
                str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
                for p in root.rglob("*") if p.is_file()
            }

        def assert_same_release():
            before = snapshot()
            native = json.loads(call(driver, "read-release", str(root), "demo", "1.0.0"))
            assert native == registry.release("demo", "1.0.0")
            assert snapshot() == before, "read-only path changed a registry file"

        assert_same_release()
        registry.review("demo", "1.0.0", "approve", make_actor("reviewer"), "Reviewed café fixture")
        assert_same_release()
        registry.withdraw("demo", "1.0.0", make_actor("reviewer"), "Withdrawn fixture")
        assert_same_release()


def native_transports_parity(driver: Path) -> None:
    from skillstore import mcp
    from skillstore.agent_library import AgentLibrary
    from skillstore.remote import RemoteStore
    from skillstore.server import add_token

    cli = driver.with_name("skillstore-rust")
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-transports-") as temp:
        base = Path(temp)
        root = base / "registry"
        local = LocalStore.init(root, ["reviewer"])
        old_agent = add_token(root, "fixture-agent", "agent")
        reviewer = add_token(root, "reviewer")
        operator = add_token(root, "operator", tracked_operator=True)
        token_file = base / "native-token"
        token_run = subprocess.run(
            [str(cli), "--store", str(root), "token", "foreign-agent", "--token-file", str(token_file)],
            capture_output=True, text=True, check=True, timeout=30,
        )
        assert json.loads(token_run.stdout) == {"token_file": str(token_file), "actor": "foreign-agent"}
        native_token = token_file.read_text().strip()
        assert native_token not in token_run.stdout and not token_run.stderr
        assert native_token not in (root / "access/tokens.json").read_text()
        assert stat.S_IMODE(token_file.stat().st_mode) == 0o600
        files = {"SKILL.md": (b"---\nname: fixture\ndescription: Transport fixture\n---\nBody\n", False)}
        packed = package.pack(files)
        private = AgentLibrary(local, {"actor": "fixture-agent", "kind": "agent", "authenticated": True})
        revision = private.tracked_save(base64.b64encode(packed).decode(), 0)
        ticket = private.tracked_submit("fixture", 1, "1.1.0")
        with subprocess.Popen(
            [str(cli), "--store", str(root), "serve", "--port", "0", "--private-read"],
            text=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        ) as listener:
            try:
                assert select.select([listener.stderr], [], [], 10)[0], "native HTTP did not start"
                line = listener.stderr.readline().strip()
                assert line.startswith("Skillstore Rust listening on http://127.0.0.1:"), line
                url = line.split()[-1]
                with urllib.request.urlopen(url + "/v1/health", timeout=5) as response:
                    assert response.headers["Cache-Control"] == "no-store"
                    assert json.load(response)["store_id"] == local.config()["store_id"]
                for route, name in (("/", "index.html"), ("/ui/app.css", "app.css"),
                                    ("/ui/app.js", "app.js"), ("/ui/favicon.svg", "favicon.svg")):
                    with urllib.request.urlopen(url + route, timeout=5) as response:
                        assert response.headers["X-Content-Type-Options"] == "nosniff"
                        assert response.read() == (ROOT / "src/skillstore/web_assets" / name).read_bytes(), name

                def denied(op):
                    try:
                        op()
                    except PermissionDenied:
                        return
                    raise AssertionError("native HTTP unexpectedly allowed the scoped operation")

                denied(lambda: RemoteStore(url).list_skills())
                agent = RemoteStore(url, old_agent)
                other = RemoteStore(url, native_token)
                review = RemoteStore(url, reviewer)
                admin = RemoteStore(url, operator)
                assert agent._call("tracked_list") == [revision]
                assert agent._call("tracked_history", name="fixture") == [revision]
                assert agent._call("tracked_access") == {"own": True, "operate": False, "review": False}
                denied(lambda: other._call("tracked_list", owner="fixture-agent"))
                denied(lambda: agent._call("tracked_reviews"))
                denied(lambda: review._call("tracked_owners"))
                assert admin._call("tracked_owners") == ["fixture-agent"]
                assert admin._call("tracked_list", owner="fixture-agent") == [revision]
                assert review._call("tracked_reviews") == [ticket]
                assert review._call("tracked_review_context", id=ticket["id"])["comparison"] is None
                assert agent._call("tracked_save", expected_revision=1, package_b64=base64.b64encode(packed).decode()) == revision
                changed_files = {"SKILL.md": (files["SKILL.md"][0] + b"Changed\n", False)}
                encoded_new = base64.b64encode(package.pack(changed_files)).decode()
                try:
                    agent._call("tracked_save", expected_revision=0, package_b64=encoded_new)
                except Conflict as exc:
                    assert exc.details["current_revision"] == 1
                else:
                    raise AssertionError("stale revision unexpectedly succeeded")
                rev2 = agent._call("tracked_save", expected_revision=1, package_b64=encoded_new)
                assert rev2["revision"] == 2 and private.tracked_history("fixture")[0] == rev2
                denied(lambda: other._call("tracked_save", owner="fixture-agent", expected_revision=2, package_b64=encoded_new))
                ticket2 = agent._call("tracked_submit", name="fixture", revision=2, version="1.2.0")
                assert private.tracked_submit("fixture", 2, "1.2.0") == ticket2
                assert agent._call("tracked_submit", name="fixture", revision=2, version="1.2.0") == ticket2
                submitted = agent.submit(packed, "1.0.0", source={"type": "source", "uri": "https://example.org/fixture", "revision": "native"})
                assert submitted["provenance"]["submitted_by"] == {"actor": "fixture-agent", "kind": "agent", "authenticated": True}
                denied(lambda: agent.review("fixture", "1.0.0", "approve", note="forbidden"))
                approved = review.review("fixture", "1.0.0", "approve", note="Reviewed")
                assert approved["review"]["authenticated"] is True and approved["review"]["reviewer"] == "reviewer"
                assert agent.list_skills() == local.list_skills()
                assert package.unpack(agent.package("fixture", "1.0.0")) == files
                assert review._call("tracked_review_context", id=ticket["id"])["comparison"]["base"]["version"] == "1.0.0"
                denied(lambda: agent._call("tracked_decide", id=ticket2["id"], decision="approve", note="not allowed"))
                tracked_approved = review._call("tracked_decide", id=ticket2["id"], decision="approve", note="tracked fixture")
                assert tracked_approved["status"] == "reviewed"
                assert review._call("tracked_decide", id=ticket2["id"], decision="approve", note="tracked fixture") == tracked_approved
                py_reviewer = AgentLibrary(local, {"actor": "reviewer", "kind": "human", "authenticated": True})
                assert py_reviewer.tracked_decide(ticket2["id"], "approve", "tracked fixture") == tracked_approved
                tracked_release = local.release("fixture", "1.2.0")
                assert tracked_release["provenance"]["origin"] == {"type":"tracked_submission","id":ticket2["id"]}
                assert package.unpack(local.package("fixture", "1.2.0")) == changed_files
                assert sum(e["event_id"] == "tracked-approval-" + ticket2["id"] for e in local.audit(limit=0)) == 1
                py_reviewer.tracked_decide(ticket["id"], "reject", "Python fixture")
                assert review._call("tracked_decide", id=ticket["id"], decision="reject", note="Python fixture")["status"] == "rejected"
                assert local.verify()["ok"]
                assert other.info()["store_id"] == local.config()["store_id"]
                native_remote = [str(cli), "--store", url]
                remote_env = {**os.environ, "SKILLSTORE_TOKEN": old_agent}
                out = subprocess.run([*native_remote, "search", "transport"], env=remote_env,
                    capture_output=True, check=True, text=True, timeout=30)
                assert json.loads(out.stdout) == local.list_skills("transport") and old_agent not in out.stdout
                remote_mcp = [*native_remote, "mcp", "--target", str(base / "remote-mcp")]
                request = {"jsonrpc": "2.0", "id": "search", "method": "tools/call", "params": {
                    "name": "skillstore_search", "arguments": {"query": "transport"},
                }}
                ok = native_stdio_session(remote_mcp, [request], remote_env)[0]["result"]
                assert not ok["isError"] and json.loads(ok["content"][0]["text"]) == local.list_skills("transport")
                missing_auth = {key: value for key, value in remote_env.items() if key != "SKILLSTORE_TOKEN"}
                denied_result = native_stdio_session(remote_mcp, [request], missing_auth)[0]["result"]
                assert denied_result["isError"] and old_agent not in json.dumps(denied_result)
                remote_target = base / "remote-install"
                out = subprocess.run([*native_remote, "install", "--target", str(remote_target), "fixture"], env=remote_env,
                    capture_output=True, check=True, text=True, timeout=30)
                assert json.loads(out.stdout)["store"] == url
                assert package.read_tree(remote_target / "fixture") == changed_files
                tracked_cli = [*native_remote, "tracked"]
                local_source = base / "stale-save-source"
                local_source.mkdir()
                (local_source / "SKILL.md").write_bytes(changed_files["SKILL.md"][0])
                stale_args = ["--store", url, "tracked", "save", str(local_source),
                              "--expected-revision", "1"]
                stale_results = [
                    subprocess.run([*entry, *stale_args], env={**remote_env, "PYTHONPATH": str(ROOT / "src")}, capture_output=True,
                                   text=True, timeout=30)
                    for entry in ([sys.executable, "-B", "-m", "skillstore"], [str(cli)])
                ]
                assert all(result.returncode == 3 and not result.stdout for result in stale_results)
                diagnostics = [json.loads(result.stderr) for result in stale_results]
                assert diagnostics[0]["current_revision"] == 2
                assert diagnostics[0] == diagnostics[1], diagnostics
                assert all(old_agent not in result.stderr for result in stale_results)
                assert private.tracked_history("fixture")[0] == rev2
                history = subprocess.run([*tracked_cli, "history", "fixture"], env=remote_env,
                    capture_output=True, check=True, text=True, timeout=30)
                assert json.loads(history.stdout)[0] == rev2
                output_archive = base / "downloaded-private.tar.gz"
                subprocess.run([*tracked_cli, "get", "fixture", "2", str(output_archive)], env=remote_env,
                    capture_output=True, check=True, text=True, timeout=30)
                assert stat.S_IMODE(output_archive.stat().st_mode) == 0o600
                assert package.unpack(output_archive.read_bytes()) == changed_files
                subprocess.run(
                    [str(cli), "--store", str(root), "revoke", "foreign-agent"],
                    capture_output=True, text=True, check=True, timeout=30,
                )
                denied(other.info)
            finally:
                listener.terminate()
                listener.wait(timeout=10)

        with subprocess.Popen(
            [str(cli), "--store", str(root), "serve-mcp", "--port", "0", "--skills"],
            text=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        ) as listener:
            try:
                assert select.select([listener.stderr], [], [], 10)[0], "native MCP HTTP did not start"
                line = listener.stderr.readline().strip()
                assert line.startswith("Skillstore Rust MCP listening on http://127.0.0.1:"), line
                mcp_url = line.split()[-1]
                def rpc(method, params=None, token=reviewer, protocol=None):
                    headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
                    if protocol is not None:
                        headers["MCP-Protocol-Version"] = protocol
                        headers["Mcp-Method"] = method
                        params = {**(params or {}), "_meta": {
                            "io.modelcontextprotocol/protocolVersion": protocol,
                            "io.modelcontextprotocol/clientCapabilities": {},
                            "io.modelcontextprotocol/clientInfo": {"name": "parity", "version": "1"},
                        }}
                        if method == "resources/read":
                            headers["Mcp-Name"] = params["uri"]
                        if method == "tools/call":
                            headers["Mcp-Name"] = params["name"]
                    if token is not None:
                        headers["Authorization"] = "Bearer " + token
                    request = urllib.request.Request(mcp_url, headers=headers, data=json.dumps(
                        {"jsonrpc": "2.0", "id": 1, "method": method, "params": params or {}},
                    ).encode())
                    try:
                        response = urllib.request.urlopen(request, timeout=5)
                    except urllib.error.HTTPError as error:
                        if error.code == 401:
                            raise
                        response = error
                    with response:
                        assert response.headers["Cache-Control"] == "no-store"
                        if response.headers.get("Content-Type", "").startswith("text/event-stream"):
                            return json.loads(next(line[5:].strip() for line in response.read().decode().splitlines()
                                                   if line.startswith("data:")))
                        return json.load(response)
                try:
                    rpc("initialize", token=None)
                except urllib.error.HTTPError as error:
                    assert error.code == 401 and error.headers["WWW-Authenticate"] == "Bearer"
                else:
                    raise AssertionError("unauthenticated Streamable MCP request succeeded")
                assert rpc("initialize", {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "parity", "version": "1"}})["result"]["protocolVersion"] == "2025-11-25"
                names = {tool["name"] for tool in rpc("tools/list")["result"]["tools"]}
                assert names == {"skillstore_search", "skillstore_inspect"}
                tool = rpc("tools/call", {"name": "skillstore_inspect", "arguments": {"name": "fixture"}})["result"]
                assert not tool["isError"] and json.loads(tool["content"][0]["text"]) == local.release("fixture")
                from skillstore import mcp_skills
                protocol = "2026-07-28"
                projected = rpc("skills/list", protocol=protocol)["result"]
                assert projected["skills"] == mcp_skills.call(local, "skills/list", {})["skills"]
                uri = projected["skills"][0]["uri"]
                item = rpc("resources/read", {"uri": uri}, protocol=protocol)["result"]
                assert item["contents"] == mcp_skills.call(local, "resources/read", {"uri": uri})["contents"]
                vanished = rpc("resources/read", {"uri": uri.rsplit("/", 1)[0] + "/../private"}, protocol=protocol)
                assert "error" in vanished and "contents" not in vanished
            finally:
                listener.terminate()
                listener.wait(timeout=10)

        target = base / "mcp-target"
        requests = [
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "skillstore_search", "arguments": {"query": "fixture"}}},
            {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "skillstore_install", "arguments": {"name": "fixture", "version": "1.0.0"}}},
            {"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "skillstore_status", "arguments": {}}},
        ]
        rows = native_stdio_session([str(cli), "--store", str(root), "mcp", "--target", str(target)], requests)
        assert [row["id"] for row in rows] == [2, 3, 4, 5]
        assert rows[0]["result"]["tools"] == mcp.available_tools(None)
        def content(index):
            result = rows[index]["result"]
            assert result["isError"] is False, result
            return json.loads(result["content"][0]["text"])
        assert content(1) == local.list_skills("fixture")
        assert content(2)["version"] == "1.0.0"
        assert content(3) == Installation(target).status(recover=False)
        assert package.read_tree(target / "fixture") == files


def cli_diagnostics_parity(driver: Path) -> None:
    native = driver.with_name("skillstore-rust")
    python = [sys.executable, "-B", "-m", "skillstore"]
    env = {**os.environ, "PYTHONPATH": str(ROOT / "src")}
    with tempfile.TemporaryDirectory(prefix="skillstore-cli-diagnostics-") as temp:
        base = Path(temp)
        root = base / "registry"
        local = LocalStore.init(root, ["reviewer"])
        fixture_files = {"SKILL.md": (b"---\nname: known\ndescription: Lookup fixture\n---\nBody\n", False)}
        local.submit(package.pack(fixture_files), "1.0.0", make_actor("author"))
        store = ["--store", str(root)]
        for args in (
            [*store, "inspect", "missing"],
            [*store, "inspect", "missing", "--version", "1.0.0"],
            [*store, "inspect", "Bad Name"],
            [*store, "inspect", "known", "--version", "2.0.0"],
            [*store, "diff", "known", "1.0.0", "2.0.0"],
            [*store, "preview", "missing", "--target", str(base / "target")],
            [*store, "proposal-diff", "missing-proposal"],
            ["validate", str(base / "missing-directory")],
            [*store, "review", "missing", "1.0.0", "approve", "--note", "Fixture"],
            [*store, "withdraw", "missing", "1.0.0", "--reason", "Fixture"],
        ):
            results = [subprocess.run([*entry, *args], env=env, capture_output=True,
                                      text=True, timeout=10) for entry in (python, [str(native)])]
            old, port = results
            assert old.returncode == port.returncode and not old.stdout and not port.stdout
            assert json.loads(old.stderr) == json.loads(port.stderr)
        for args in (
            [],
            ["--store"],
            ["--kind", "unknown", "search"],
            [*store, "serve", "--port", "not-a-port"],
            [*store, "serve-mcp", "--port", "not-a-port"],
            ["init", str(base / "not-created")],
            [*store, "search", "--bogus"],
        ):
            for entry in (python, [str(native)]):
                result = subprocess.run([*entry, *args], env=env, capture_output=True,
                                        text=True, timeout=10)
                assert result.returncode == 2 and not result.stdout
                assert "error:" in result.stderr and "soulsteads-skillstore" in result.stderr
        assert not (base / "not-created").exists()
        fixture = base / "source"
        fixture.mkdir()
        (fixture / "SKILL.md").write_text("---\nname: order-fixture\ndescription: Test order\n---\nBody\n")
        for relative in ("z", "a/last", "a/nested/check", "a-/early"):
            path = fixture / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("plain text")
            path.chmod(0o700)
        old = subprocess.run([*python, "validate", str(fixture)], env=env, capture_output=True,
                             text=True, check=True, timeout=10)
        assert json.loads(call(native, "validate", str(fixture))) == json.loads(old.stdout)


def private_listener_parity(driver: Path) -> None:
    from skillstore.errors import PermissionDenied
    from skillstore.remote import RemoteStore
    from skillstore.server import add_token

    cli = driver.with_name("skillstore-rust")
    with tempfile.TemporaryDirectory(prefix="skillstore-private-listener-") as temp:
        root = Path(temp) / "empty-registry"
        LocalStore.init(root, ["fixture-reviewer"])
        token = add_token(root, "fixture-agent", "agent")
        command = [str(cli), "--store", str(root), "serve", "--port", "0"]
        no_flag = subprocess.run([*command, "--host", "0.0.0.0"], capture_output=True, timeout=5)
        assert no_flag.returncode == 64 and not no_flag.stdout
        assert b"requires --private-read" in no_flag.stderr
        for bind, announced in (("localhost", "127.0.0.1"), ("0.0.0.0", "0.0.0.0")):
            with subprocess.Popen([*command, "--host", bind, "--private-read"],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True) as listener:
                try:
                    assert select.select([listener.stderr], [], [], 10)[0]
                    line = listener.stderr.readline().strip()
                    assert line.startswith(f"Skillstore Rust listening on http://{announced}:"), line
                    address = "http://127.0.0.1:" + line.rsplit(":", 1)[1]
                    try:
                        RemoteStore(address).list_skills()
                    except PermissionDenied:
                        pass
                    else:
                        raise AssertionError("private listener exposed the catalog without a token")
                    assert RemoteStore(address, token).list_skills() == []
                finally:
                    listener.terminate()
                    listener.wait(timeout=5)
        assert json.loads(call(cli, "--store", str(root), "search", "--", "--help")) == []


def private_registry_tls_parity(cli: Path) -> None:
    import shutil
    import ssl
    from threading import Thread
    from unittest.mock import patch
    from skillstore.errors import SkillstoreError
    from skillstore.remote import RemoteStore
    from skillstore.server import add_token, make_server, revoke_tokens

    openssl = shutil.which("openssl")
    assert openssl, "loopback HTTPS qualification requires openssl"
    with tempfile.TemporaryDirectory(prefix="skillstore-registry-tls-parity-") as folder:
        root = Path(folder).resolve()
        ca, ca_key = root / "ca.pem", root / "ca-key.pem"
        cert, key = root / "registry.pem", root / "registry-key.pem"
        config = root / "openssl.cnf"
        config.write_text("[req]\nprompt=no\ndistinguished_name=dn\n[dn]\nCN=localhost\n"
                          "[ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign\n"
                          "[server]\nbasicConstraints=critical,CA:FALSE\nsubjectAltName=IP:127.0.0.1\n"
                          "keyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n")

        def certificate(*args):
            subprocess.run([openssl, *args], check=True, capture_output=True, timeout=15)

        # Distinct subjects keep the leaf from appearing self-issued on toolchains
        # that omit key identifiers by default.
        certificate("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                    "-config", str(config), "-subj", "/CN=Skillstore parity CA", "-extensions", "ca",
                    "-keyout", str(ca_key), "-out", str(ca))
        request = root / "registry.csr"
        certificate("req", "-new", "-newkey", "rsa:2048", "-nodes", "-config", str(config),
                    "-keyout", str(key), "-out", str(request))
        certificate("x509", "-req", "-in", str(request), "-CA", str(ca), "-CAkey", str(ca_key),
                    "-set_serial", "2", "-out", str(cert), "-days", "1", "-extfile", str(config), "-extensions", "server")
        store = LocalStore.init(root / "registry", ["reviewer"])
        token = add_token(store.root, "tls-agent", "agent")
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        requests = []
        with make_server(str(store.root), quiet=True, require_token_for_read=True) as server:
            handler = server.RequestHandlerClass
            post = handler.do_POST

            def receive(request):
                requests.append(request.path)
                post(request)

            with patch.object(handler, "do_POST", receive):
                server.socket = tls.wrap_socket(server.socket, server_side=True)
                worker = Thread(target=server.serve_forever, daemon=True)
                worker.start()
                port = server.server_port
                try:
                    def search(host, ca):
                        env = dict(os.environ, SKILLSTORE_TOKEN=token)
                        env.pop("SSL_CERT_FILE", None)
                        if ca is not None:
                            env["SSL_CERT_FILE"] = str(ca)
                        return subprocess.run([str(cli), "--store", f"https://{host}:{port}", "search"],
                                              env=env, capture_output=True, text=True, timeout=15)

                    keylog = root / "must-not-log-tls-keys"
                    with patch.dict(os.environ, {"SSL_CERT_FILE": str(ca), "no_proxy": "*",
                                                 "SSLKEYLOGFILE": str(keylog)}):
                        mismatched = RemoteStore(f"https://localhost:{port}", token)
                        try:
                            mismatched.list_skills()
                        except SkillstoreError:
                            pass
                        else:
                            raise AssertionError("Python accepted a hostname missing from the certificate SAN")
                        assert not requests
                        assert RemoteStore(f"https://127.0.0.1:{port}", token).list_skills() == []
                        assert not keylog.exists()
                    trusted = search("127.0.0.1", ca)
                    assert trusted.returncode == 0, trusted.returncode
                    assert json.loads(trusted.stdout) == []
                    assert requests == ["/v1/rpc", "/v1/rpc"]
                    invalid = root / "invalid.pem"
                    invalid.write_text("invalid PEM file\n")
                    for host, trust in (("127.0.0.1", None), ("localhost", ca),
                                        ("127.0.0.1", invalid), ("127.0.0.1", ca.name)):
                        refused = search(host, trust)
                        assert refused.returncode and not refused.stdout
                        assert token not in refused.stderr
                        assert requests == ["/v1/rpc", "/v1/rpc"]
                    assert revoke_tokens(store.root, "tls-agent") == 1
                    revoked = search("127.0.0.1", ca)
                    assert revoked.returncode == 6 and not revoked.stdout
                    assert token not in revoked.stderr and requests == ["/v1/rpc"] * 3
                finally:
                    server.shutdown()
                    worker.join(timeout=5)


def native_backup_parity(driver: Path) -> None:
    from skillstore.backup import backup_hermes
    from skillstore.restore import restore_hermes
    from skillstore import tracking

    cli = driver.with_name("skillstore-rust")
    with tempfile.TemporaryDirectory(prefix="skillstore-backup-parity-") as temp:
        base = Path(temp)
        profile = base / "profile"
        profile.mkdir(mode=0o700)
        skills = profile / "skills"
        skills.mkdir(mode=0o700)
        tool = skills / "demo"
        tool.mkdir(mode=0o700)
        (tool / "SKILL.md").write_text("Fixture instructions.\n")
        executable = tool / "run.sh"
        executable.write_text("#!/bin/sh\necho fixture\n")
        executable.chmod(0o700)
        (profile / "unrelated-secret").write_text("synthetic excluded secret")
        snapshots = base / "snapshots"
        snapshots.mkdir(mode=0o700)
        def cmd(*args):
            result = subprocess.run([str(cli), *args], capture_output=True, text=True, check=True, timeout=30)
            return json.loads(result.stdout)
        def verify(root):
            assert (root / "skills/demo/SKILL.md").read_text() == "Fixture instructions.\n"
            mode = stat.S_IMODE((root / "skills/demo/run.sh").stat().st_mode)
            assert mode & 0o100 and mode & 0o077 == 0
            assert not (root / "unrelated-secret").exists()

        rust = cmd("backup-hermes", "--profile-root", str(profile), "--output", str(base / "rust.tar.gz"))
        assert rust["files"] == 2 and stat.S_IMODE(Path(rust["archive"]).stat().st_mode) == 0o600
        out = base / "python-restore"
        restore_hermes(rust["archive"], rust["sha256"], str(out))
        verify(out)
        py = backup_hermes(str(profile), str(base / "python.tar.gz"))
        out = base / "rust-restore"
        cmd("restore-hermes", py["archive"], "--sha256", py["sha256"], "--output", str(out))
        verify(out)
        pwd = ("tracking", "--directory", str(snapshots))
        native = cmd(*pwd, "backup", "--skills-root", str(skills))
        assert cmd(*pwd, "list") == tracking.list_snapshots(str(snapshots))
        out = base / "python-track-restore"
        tracking.restore_snapshot(str(snapshots), native["snapshot"], str(out))
        verify(out)
        (tool / "SKILL.md").write_text("Fixture instructions.\n")  # Python creates a second compatible snapshot
        peer = tracking.create_snapshot(str(snapshots), str(skills))
        out = base / "rust-track-restore"
        cmd(*pwd, "restore", peer["snapshot"], "--output", str(out))
        verify(out)


def automatic_hermes_backup_parity(driver: Path) -> None:
    from concurrent.futures import ThreadPoolExecutor
    from skillstore.backup import backup_hermes_if_changed
    from skillstore.restore import restore_hermes

    cli = driver.with_name("skillstore-rust")
    with tempfile.TemporaryDirectory(prefix="skillstore-auto-backup-parity-") as folder:
        root = Path(folder).resolve()
        profile = root / "profile"
        backups = root / "backups"
        skills = profile / "skills"
        skill = skills / "automatic"
        references = skill / "references"
        references.mkdir(parents=True)
        backups.mkdir(mode=0o700)
        instructions = skill / "SKILL.md"
        instructions.write_bytes(b"Read the supporting resource.\n")
        support = references / "run.sh"
        support.write_bytes(b"#!/bin/sh\nexit 0\n")
        support.chmod(0o755)
        (skills / ".hermes-metadata").write_bytes(b"excluded profile metadata")
        (skill / ".fixture").write_bytes(b"nested supporting file")
        long_reference = references / ("é" * 70 + ".txt")
        long_reference.write_bytes(b"same logical path across tar formats")
        (references / "empty").mkdir()
        (profile / "unrelated").write_bytes(b"excluded profile file")
        args = [str(cli), "backup-hermes", "--profile-root", str(profile), "--if-changed-to", str(backups)]

        def native(ok=True):
            result = subprocess.run(args, capture_output=True, text=True, timeout=30)
            if ok:
                assert result.returncode == 0, result.stderr
                return json.loads(result.stdout)
            assert result.returncode and not result.stdout
            return json.loads(result.stderr)["message"]

        def check(restore):
            staged = Path(restore["output"])
            expected = {path.relative_to(profile): path.read_bytes()
                        for path in (instructions, support, skill / ".fixture", long_reference) if path.exists()}
            assert {path.relative_to(staged): path.read_bytes() for path in staged.rglob("*") if path.is_file()} == expected
            assert (staged / references.relative_to(profile) / "empty").is_dir()
            if support.exists():
                assert stat.S_IMODE((staged / support.relative_to(profile)).stat().st_mode) == 0o700

        for outs in ([], ["--output", str(backups / "manual"), "--if-changed-to", str(backups)]):
            invalid = subprocess.run([*args[:-2], *outs], capture_output=True, text=True, timeout=30)
            assert invalid.returncode == 2 and not invalid.stdout
        assert list(backups.iterdir()) == []

        python = backup_hermes_if_changed(str(profile), str(backups))
        assert python["created"] is True and python["files"] == 4
        original = {**python, "created": False}
        check(json.loads(call(cli, "restore-hermes", python["archive"], "--sha256", python["sha256"],
                              "--output", str(root / "native-restoration"))))
        with ThreadPoolExecutor(2) as workers:
            results = list(workers.map(lambda _: native(), range(2)))
        assert results == [original, original]
        assert len(list(backups.iterdir())) == 1

        # Rewriting identical bytes and Hermes root metadata must not create history.
        instructions.write_bytes(instructions.read_bytes())
        (skills / ".hermes-metadata").write_bytes(b"changed ignored value")
        assert native() == original
        support.chmod(0o750)
        with ThreadPoolExecutor(2) as workers:
            results = list(workers.map(lambda _: native(), range(2)))
        new, = [result for result in results if result["created"]]
        reused, = [result for result in results if not result["created"]]
        assert reused == {**new, "created": False} and new["files"] == 4
        archive = Path(new["archive"])
        assert stat.S_IMODE(archive.stat().st_mode) == 0o600 and archive.stat().st_nlink == 1
        assert archive.name == f"hermes-auto-{new['sha256']}.tar.gz"
        assert hashlib.sha256(archive.read_bytes()).hexdigest() == new["sha256"]
        check(restore_hermes(new["archive"], new["sha256"], str(root / "python-restoration")))
        assert backup_hermes_if_changed(str(profile), str(backups)) == reused
        assert len(list(backups.glob("hermes-auto-*.tar.gz"))) == 2

        # Damage the old digest-named archive without shortening it.
        raw = archive.read_bytes()
        damaged = bytes([raw[0] ^ 1]) + raw[1:]
        archive.write_bytes(damaged)
        assert "failed verification" in native(ok=False)
        assert archive.read_bytes() == damaged
        archive.write_bytes(raw)

        alias = backups / "staged-alias"
        os.link(archive, alias)
        try:
            assert "failed verification" in native(ok=False)
            assert os.path.samefile(archive, alias) and archive.stat().st_nlink == 2
        finally:
            alias.unlink()

        support_bytes = support.read_bytes()
        support.unlink()
        removed = backup_hermes_if_changed(str(profile), str(backups))
        assert removed["created"] and removed["files"] == 3
        assert native() == {**removed, "created": False}
        check(json.loads(call(cli, "restore-hermes", removed["archive"], "--sha256", removed["sha256"],
                              "--output", str(root / "removed-restoration"))))
        support.write_bytes(support_bytes)
        support.chmod(0o755)
        assert backup_hermes_if_changed(str(profile), str(backups)) == original
        assert native() == original
        assert len(list(backups.glob("hermes-auto-*.tar.gz"))) == 3

        # Running out of alternate comparison time still publishes the current
        # verified archive, and the next exact match skips the budgeted scan.
        budgeted = root / "budgeted"
        budgeted.mkdir(mode=0o700)
        moved = budgeted / archive.name
        moved.write_bytes(archive.read_bytes())
        moved.chmod(0o600)
        support.chmod(0o750)
        with patch("skillstore.backup._AUTO_COMPARE_SECONDS", 0):
            fallback = backup_hermes_if_changed(str(profile), str(budgeted))
            assert fallback["created"] and fallback["sha256"] != new["sha256"]
            assert backup_hermes_if_changed(str(profile), str(budgeted)) == {**fallback, "created": False}
        assert moved.read_bytes() == raw
        check(restore_hermes(fallback["archive"], fallback["sha256"], str(root / "fallback-restoration")))

        for i in range(3):
            (backups / f".skillstore-auto-backup-retained-{i}.partial").touch(mode=0o600)
        assert "inspect retained automatic backup partials" in native(ok=False)
        assert len(list(backups.glob("*.partial"))) == 3
        assert not any(path.name.startswith(".skillstore-backup-") for path in backups.iterdir())


def native_stdio_session(argv, requests, env=None):
    initialize = {"jsonrpc": "2.0", "id": "init", "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "parity", "version": "1"},
    }}
    initialized = {"jsonrpc": "2.0", "method": "notifications/initialized"}
    with subprocess.Popen(
        argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1, env=env,
    ) as child:
        try:
            rows = []
            for request in (initialize, initialized, *requests):
                child.stdin.write(json.dumps(request) + "\n")
                child.stdin.flush()
                if "id" in request:
                    assert select.select([child.stdout], [], [], 10)[0], request["method"]
                    rows.append(json.loads(child.stdout.readline()))
            child.stdin.close()
            assert child.wait(timeout=10) == 0
            assert not child.stderr.read()
        finally:
            if child.poll() is None:
                child.kill()
    assert rows[0]["id"] == "init" and rows[0]["result"]["protocolVersion"] == "2025-11-25"
    return rows[1:]


def mcp_contribution_and_service_parity(driver: Path) -> None:
    from skillstore import mcp

    cli = driver.with_name("skillstore-rust")
    with tempfile.TemporaryDirectory(prefix="skillstore-contribution-") as temp:
        base = Path(temp)
        root = base / "registry"
        local = LocalStore.init(root, ["reviewer"])
        profile = base / "hermes"
        skills = profile / "skills"
        skills.mkdir(parents=True, mode=0o700)
        backups = base / "backups"
        backups.mkdir(mode=0o700)
        source = base / "staging"
        source.mkdir(mode=0o700)
        fixture = {"SKILL.md": (b"---\nname: demo\ndescription: Contribution fixture\n---\nBody\n", False)}
        package.write_tree(fixture, source / "demo")
        package.write_tree(fixture, skills / "demo")
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "tools/list"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "skillstore_submit",
                "arguments": {"name": "demo", "path": "demo", "version": "1.0.0",
                              "source_uri": "https://example.invalid/source", "revision": "v1"}}},
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "skillstore_backup_hermes", "arguments": {}}},
        ]
        rows = native_stdio_session(
            [str(cli), "--store", str(root), "mcp", "--harness", "hermes", "--scope", "profile",
             "--root", str(profile), "--source-root", str(source), "--backup-dir", str(backups)],
            requests,
        )
        assert len(rows) == 3
        assert rows[0]["result"]["tools"] == mcp.available_tools(True, True)
        submission = json.loads(rows[1]["result"]["content"][0]["text"])
        assert not rows[1]["result"]["isError"] and submission == local.release("demo", "1.0.0")
        assert submission["provenance"]["submitted_by"] == {"actor":"mcp-contributor","kind":"agent","authenticated":False}
        assert package.unpack(local.package("demo", "1.0.0")) == fixture
        backed_up = json.loads(rows[2]["result"]["content"][0]["text"])
        assert not rows[2]["result"]["isError"] and backed_up["files"] == 1
        assert Path(backed_up["archive"]).parent == backups

        config = base / "config"
        config.mkdir(mode=0o700)
        hosted_home = base / "home"
        hosted_home.mkdir(mode=0o700)
        service = subprocess.run(
            [str(cli), "--store", str(root), "service", "install", "--user", "--dry-run"],
            env={**os.environ, "XDG_CONFIG_HOME":str(config), "HOME":str(hosted_home)},
            text=True, capture_output=True, check=True, timeout=15,
        )
        plan = json.loads(service.stdout)
        assert "--private-read" in plan["unit"] and "127.0.0.1" in plan["unit"]
        assert plan["dry_run"] is True and plan["manager_activated"] is False and not Path(plan["path"]).exists()
        from skillstore import service as py_service
        import pwd
        user = pwd.getpwuid(os.getuid()).pw_name
        environment = {**os.environ, "XDG_CONFIG_HOME": str(config), "HOME": str(hosted_home)}
        command = [str(cli), "--store", str(root), "service", "install"]

        for mode, options, account in (("user", ["--user"], None), ("system", ["--system", "--run-as", user], user)):
            with patch.dict(os.environ, environment):
                expected = py_service.plan_install(str(root), mode, account, str(cli), str(config))
            checked = subprocess.run(command + options + ["--dry-run"], env=environment,
                                     capture_output=True, text=True, check=True, timeout=15)
            report = json.loads(checked.stdout)
            assert report == {"path": str(expected.path), "unit": expected.unit, "scope": mode,
                              "dry_run": True, "manager_activated": False}
        # Write only to a disposable user location and never start a manager.
        created = subprocess.run(command + ["--user"], env=environment,
                                 capture_output=True, text=True, check=True, timeout=15)
        report = json.loads(created.stdout)
        definition = Path(report["path"])
        assert definition.is_relative_to(base) and definition.read_text() == report["unit"]
        assert stat.S_IMODE(definition.stat().st_mode) == 0o600
        assert not report["dry_run"] and not report["manager_activated"]
        duplicate = subprocess.run(command + ["--user"], env=environment, capture_output=True, timeout=15)
        assert duplicate.returncode and definition.read_text() == report["unit"]


def candidate_cli_workflow(driver: Path) -> None:
    cli = driver.with_name("skillstore-rust")
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-cli-") as temp:
        base = Path(temp)
        root = base / "registry"
        def cmd(*args):
            result = subprocess.run(
                [str(cli), "--store", str(root), *args], text=True,
                capture_output=True, check=True, timeout=30,
            )
            return json.loads(result.stdout)
        result = cmd("--actor", "Scott", "init", str(root), "--reviewer", "reviewer")
        assert result["policy"]["reviewers"] == ["reviewer"] and result["skills"] == 0
        sources = []
        for version in ("1.0.0", "2.0.0"):
            source = base / version
            files = {"SKILL.md": (f"---\nname: demo\ndescription: CLI fixture\n---\nVersion {version}\n".encode(), False)}
            package.write_tree(files, source)
            sources.append(files)
            assert cmd("validate", str(source)) == package.validate(files)
            submitted = cmd("--actor", "author", "--kind", "agent", "submit", str(source), version,
                            "--source", "https://example.org/demo", "--revision", version, "--changelog", f"Change {version}")
            assert submitted["status"] == "pending"
            assert submitted["provenance"]["submitted_by"] == {"actor": "author", "kind": "agent", "authenticated": False}
            assert submitted["provenance"]["source"]["revision"] == version
            assert submitted["changelog"] == f"Change {version}"
            reviewed = cmd("--actor", "reviewer", "review", "demo", version, "approve", "--note", "Fixture")
            assert reviewed["review"]["decision"] == "approve"
        py = LocalStore(root)
        assert cmd("search", "CLI") == py.list_skills("CLI")
        assert cmd("inspect", "demo") == py.skill_info("demo")
        assert cmd("inspect", "demo", "--version", "1.0.0") == py.release("demo", "1.0.0")
        assert cmd("diff", "demo", "1.0.0", "2.0.0") == py.diff("demo", "1.0.0", "2.0.0")
        assert cmd("audit") == py.audit()
        assert cmd("verify") == py.verify()
        proposal_files = {"SKILL.md": (b"---\nname: demo\ndescription: Proposal fixture\n---\nProposed\n", False)}
        pending = py.propose(package.pack(proposal_files), "demo", make_actor("author"), "Fixture", "2.0.0")
        assert cmd("proposals", "--name", "demo") == py.list_proposals(skill="demo")
        assert cmd("proposal-diff", pending["id"]) == py.proposal_diff(pending["id"])
        assert cmd("verify") == py.verify()
        target = base / "target"
        first = cmd("install", "--target", str(target), "demo", "--version", "1.0.0")
        assert first["version"] == "1.0.0"
        second = cmd("install", "--target", str(target), "demo")
        assert second["version"] == "2.0.0"
        assert cmd("status", "--target", str(target), "--no-recover") == Installation(target).status(recover=False)
        assert cmd("rollback", "--target", str(target), "demo", "1.0.0")["version"] == "1.0.0"
        assert package.read_tree(target / "demo") == sources[0]
        assert cmd("uninstall", "--target", str(target), "demo")["version"] == "1.0.0"
        assert not (target / "demo").exists()
        assert cmd("verify") == py.verify()
        own = root / "skills/demo/versions/1.0.0/package/SKILL.md"
        original = own.read_bytes()
        own.write_bytes(original + b"Tampered\n")
        failed = subprocess.run([str(cli), "--store", str(root), "verify"], text=True, capture_output=True, timeout=30)
        assert failed.returncode == 64 and not failed.stdout
        error = json.loads(failed.stderr)
        assert error["error"] == "usage_error" and error["report"] == py.verify()
        own.write_bytes(original)
        assert py.verify()["ok"]

        rust_source = base / "rust-proposal"
        rust_proposed_files = {"SKILL.md": (b"---\nname: demo\ndescription: Rust proposal fixture\n---\nNative proposal\n", False)}
        package.write_tree(rust_proposed_files, rust_source)
        proposal = cmd("--actor", "author", "propose", "demo", str(rust_source), "--base-version", "2.0.0", "--rationale", "Native fixture")
        assert proposal == py.proposal(proposal["id"])
        self_review = subprocess.run([str(cli), "--store", str(root), "--actor", "author", "decide", proposal["id"], "accept",
                                      "--version", "3.0.0", "--note", "Not allowed"], capture_output=True, text=True, timeout=30)
        assert self_review.returncode == 6 and not self_review.stdout
        decided = cmd("--actor", "reviewer", "decide", proposal["id"], "accept", "--version", "3.0.0", "--note", "Approved")
        assert decided["proposal"] == py.proposal(proposal["id"])
        assert decided["release"] == py.release("demo", "3.0.0")
        assert package.unpack(py.package("demo", "3.0.0")) == rust_proposed_files
        assert cmd("--actor", "reviewer", "decide", pending["id"], "reject", "--note", "Not applicable")["release"] is None

        original_recover = LocalStore._recover
        files = {"SKILL.md": (b"---\nname: demo\ndescription: Interrupted proposal fixture\n---\nBody\n", False)}
        staged = py.propose(package.pack(files), "demo", make_actor("author"), "Python staged", "3.0.0")
        def interrupt(store):
            if (root / ".transaction.json").exists():
                raise OSError("fixture interrupted at proposal decision journal")
            return original_recover(store)
        try:
            with patch.object(LocalStore, "_recover", interrupt):
                py.decide_proposal(staged["id"], "accept", make_actor("reviewer"), "Fixture", "4.0.0")
        except OSError as exc:
            assert "fixture interrupted" in str(exc)
        else:
            raise AssertionError("Python did not stop at the proposal journal")
        events = json.loads((root / ".transaction.json").read_text())["events"]
        recovered = cmd("inspect", "demo", "--version", "4.0.0")
        assert recovered == py.release("demo", "4.0.0")
        assert py.proposal(staged["id"])["status"] == "accepted"
        assert not (root / ".transaction.json").exists()
        for event in events:
            assert sum(row["event_id"] == event["event_id"] for row in py.audit(limit=0)) == 1
        assert cmd("verify") == py.verify()

        # Git's commit, not a dirty checkout, is the submission source.
        git = base / "git"
        git.mkdir()
        subprocess.run(["git","-C",str(git),"init","-q"], capture_output=True, check=True, timeout=15)
        skill = git / "fixture"
        skill.mkdir()
        staged = skill / "SKILL.md"
        valid = "---\nname: git-fixture\ndescription: Git fixture\n---\nCommitted instructions.\n"
        staged.write_text(valid)
        subprocess.run(["git","-C",str(git),"add","--","fixture/SKILL.md"], capture_output=True, check=True, timeout=15)
        subprocess.run(["git","-C",str(git),"-c","user.name=Fixture","-c","user.email=fixture@example.invalid",
                        "commit","-qm","Add fixture"], capture_output=True, check=True, timeout=15)
        staged.write_text("uncommitted changes must not enter the package")
        from skillstore.git_source import git_files
        source_label = "https://example.invalid/repo"
        expected_tree, provenance = git_files(str(git), "fixture", "HEAD", source_label)
        imported=cmd("--actor","author","submit-git","fixture","1.0.0","--repo",str(git),"--source",source_label)
        assert imported["provenance"]["source"] == provenance
        assert package.unpack(py.package("git-fixture","1.0.0")) == expected_tree
        git_status=cmd("git-status","git-fixture","--version","1.0.0","--repo",str(git))
        assert not git_status["content_changed"] and git_status["revision"] == provenance["revision"]
        assert cmd("verify") == py.verify()
        from skillstore.targets import plan_target
        assert cmd("target", "--harness", "codex", "--scope", "project", "--root", str(base)) == plan_target("codex", "project", str(base))


def native_reopen_and_migration(driver: Path) -> None:
    native = driver.with_name("skillstore-rust")
    with tempfile.TemporaryDirectory(prefix="skillstore-native-reopen-") as temp:
        base = Path(temp)
        root = base / "new" / "parents" / "registry"
        empty = base / "existing"
        empty.mkdir(mode=0o750)
        initial_inode = empty.stat().st_ino
        for location in (empty, root):
            info = json.loads(call(native, "init", str(location), "--reviewer", "reviewer"))
            assert info["location"] == str(location)
            assert LocalStore(location).verify()["ok"]
        assert empty.stat().st_ino == initial_inode and stat.S_IMODE(empty.stat().st_mode) == 0o750
        files = {"SKILL.md": (b"---\nname: demo\ndescription: Recovery regression\n---\nExample\n", False)}
        archive = package.pack(files)
        local = LocalStore(root)
        path = root / ".transaction.json"
        original_sync = LocalStore._sync_submission_root

        def stop_submit(store, phase):
            if phase == "journal":
                raise OSError("fixture interrupted submission")
            return original_sync(store, phase)

        with patch.object(LocalStore, "_sync_submission_root", stop_submit):
            try:
                local.submit(archive, "1.0.0", make_actor("author"))
            except OSError as exc:
                assert "fixture interrupted" in str(exc)
            else:
                raise AssertionError("fixture did not interrupt submission")
        event = json.loads(path.read_bytes())["event_id"]
        cmd = lambda *args: json.loads(call(native, "--store", str(root), *args))
        assert cmd("inspect", "demo", "--version", "1.0.0")["status"] == "pending"
        assert not path.exists()
        assert sum(row["event_id"] == event for row in local.audit(limit=0)) == 1

        original_recover = LocalStore._recover

        def stop_review(store):
            if path.exists():
                raise OSError("fixture interrupted review")
            return original_recover(store)

        with patch.object(LocalStore, "_recover", stop_review):
            try:
                local.review("demo", "1.0.0", "approve", make_actor("reviewer"), "Fixture")
            except OSError as exc:
                assert "fixture interrupted" in str(exc)
            else:
                raise AssertionError("fixture did not interrupt review")
        event = json.loads(path.read_bytes())["events"][0]["event_id"]
        assert cmd("inspect", "demo", "--version", "1.0.0")["status"] == "reviewed"
        assert not path.exists()
        assert sum(row["event_id"] == event for row in local.audit(limit=0)) == 1
        assert cmd("verify") == local.verify()

        # The CLI never silently drops or overwrites an unknown journal.
        path.write_bytes(b'{"foreign_format":true}')
        path.chmod(0o600)
        before = (root / "audit.jsonl").read_bytes()
        refusal = subprocess.run([str(native), "--store", str(root), "verify"],
                                 capture_output=True, timeout=30)
        assert refusal.returncode and not refusal.stdout
        assert path.read_bytes() == b'{"foreign_format":true}'
        assert (root / "audit.jsonl").read_bytes() == before
        path.unlink()

        target = base / "skills"
        installation = Installation(target)
        installation.install(local, "demo", "1.0.0")
        installation.external.rename(installation.legacy)
        inode = (installation.legacy / "lock").stat().st_ino
        durable = (installation.legacy / "state.json").read_bytes()
        expected = {"target": str(target), "state": str(installation.external)}
        assert cmd("migrate-state", "--target", str(target)) == expected
        assert cmd("migrate-state", "--target", str(target)) == expected
        assert not installation.legacy.exists()
        assert (installation.external / "lock").stat().st_ino == inode
        assert (installation.external / "state.json").read_bytes() == durable
        assert cmd("status", "--target", str(target)) == Installation(target).status()
        assert package.read_tree(target / "demo") == files


def managed_install_parity(driver: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-managed-target-") as temp:
        base = Path(temp)
        registry = LocalStore.init(base / "registry", ["reviewer"])
        trees = {}
        for version in ("1.0.0", "2.0.0"):
            trees[version] = {"SKILL.md": (
                f"---\nname: demo\ndescription: Install fixture\n---\nVersion {version}\n".encode(), False,
            ), "scripts/check.sh": (f"#!/bin/sh\necho {version}\n".encode(), True)}
            registry.submit(package.pack(trees[version]), version, make_actor("author"))
            registry.review("demo", version, "approve", make_actor("reviewer"), "Fixture")

        def install(target, version):
            return json.loads(call(driver, "managed-install-fixture", str(target), str(registry.root), "demo", version))

        def rollback(target, version):
            return json.loads(call(driver, "managed-rollback-fixture", str(target), "demo", version))

        target = base / "rust-target"
        preview = json.loads(call(driver, "managed-preview-fixture", str(target), str(registry.root), "demo", "1.0.0"))
        assert preview == Installation(target).preview(registry, "demo", "1.0.0", recover=False)
        assert not target.exists() and not (base / ".skillstore-rust-target").exists()
        installed = install(target, "1.0.0")
        assert Installation(target).status()["installed"] == [{**installed, "local": "clean"}]
        assert package.read_tree(target / "demo") == trees["1.0.0"]
        preview = json.loads(call(driver, "managed-preview-fixture", str(target), str(registry.root), "demo", "2.0.0"))
        assert preview == Installation(target).preview(registry, "demo", "2.0.0", recover=False)
        assert install(target, "1.0.0") == installed
        installed2 = install(target, "2.0.0")
        assert Installation(target).status()["installed"] == [{**installed2, "local": "clean"}]
        assert package.read_tree(target / "demo") == trees["2.0.0"]
        py_rolled = Installation(target).rollback("demo", "1.0.0")
        assert py_rolled["version"] == "1.0.0" and package.read_tree(target / "demo") == trees["1.0.0"]
        rust_rolled = rollback(target, "2.0.0")
        assert rust_rolled["version"] == "2.0.0" and package.read_tree(target / "demo") == trees["2.0.0"]

        guarded = Installation(target)
        session = guarded.session_begin("fixture hold")["session"]
        blocked = subprocess.run(
            [str(driver), "managed-rollback-fixture", str(target), "demo", "1.0.0"],
            text=True, capture_output=True, timeout=30,
        )
        assert blocked.returncode != 0 and not blocked.stdout and "active registered sessions" in blocked.stderr
        assert json.loads(call(driver, "managed-session-end-fixture", str(target), session)) == {"ended": session}
        rust_session = json.loads(call(driver, "managed-session-begin-fixture", str(target), "Rust fixture hold"))
        assert guarded.status()["sessions"][rust_session["session"]]["versions"]["demo"]["version"] == "2.0.0"
        guarded.session_end(rust_session["session"])
        local = target / "demo/SKILL.md"
        saved = local.read_bytes()
        local.write_bytes(saved + b"Local changes\n")
        blocked = subprocess.run(
            [str(driver), "managed-rollback-fixture", str(target), "demo", "1.0.0"],
            text=True, capture_output=True, timeout=30,
        )
        assert blocked.returncode != 0 and "has local changes" in blocked.stderr
        assert local.read_bytes() == saved + b"Local changes\n"
        local.write_bytes(saved)

        # Reverse direction: Python upgrade snapshot is readable offline in Rust.
        py_target = base / "python-target"
        existing = Installation(py_target)
        existing.install(registry, "demo", "1.0.0")
        existing.install(registry, "demo", "2.0.0")
        moved = base / "unavailable-registry"
        registry.root.rename(moved)
        try:
            result = rollback(py_target, "1.0.0")
            assert result["version"] == "1.0.0" and package.read_tree(py_target / "demo") == trees["1.0.0"]
        finally:
            moved.rename(registry.root)

        retry_target = base / "interrupted"
        retry = Installation(retry_target)
        retry.install(registry, "demo", "1.0.0")
        original = Installation._recover
        def interrupt(install_target):
            if (install_target.meta / "transaction.json").exists():
                raise OSError("interrupted before applying the tested upgrade")
            return original(install_target)
        try:
            with patch.object(Installation, "_recover", interrupt):
                retry.install(registry, "demo", "2.0.0")
        except OSError as exc:
            assert "interrupted" in str(exc)
        else:
            raise AssertionError("Python unexpectedly finished the interrupted installation")
        replay = json.loads(call(driver, "managed-recover-fixture", str(retry_target)))
        assert replay["version"] == "2.0.0" and package.read_tree(retry_target / "demo") == trees["2.0.0"]
        assert json.loads(call(driver, "managed-recover-fixture", str(retry_target))) is None
        assert Installation(retry_target).status()["installed"] == [{**replay, "local": "clean"}]

        removed = json.loads(call(driver, "managed-uninstall-fixture", str(target), "demo"))
        assert not (target / "demo").exists()
        assert json.loads(call(driver, "managed-status-fixture", str(target))) == guarded.status(recover=False)
        assert guarded.status()["removed"] == [removed]
        assert json.loads(call(driver, "managed-uninstall-fixture", str(target), "demo")) == removed
        assert guarded.rollback("demo", "2.0.0")["version"] == "2.0.0"

        # Python's uninstall can stop after intent creation. Rust must finish
        # the move and record a tombstone that Python can roll back offline.
        try:
            with patch.object(Installation, "_recover", interrupt):
                retry.uninstall("demo")
        except OSError as exc:
            assert "interrupted" in str(exc)
        else:
            raise AssertionError("Python unexpectedly finished its interrupted uninstall")
        tombstone = json.loads(call(driver, "managed-recover-fixture", str(retry_target)))
        assert tombstone["version"] == "2.0.0" and not (retry_target / "demo").exists()
        assert retry.status()["removed"] == [tombstone]
        assert rollback(retry_target, "2.0.0")["version"] == "2.0.0"



def metadata_journal_codec_parity(driver: Path) -> None:
    files = {"SKILL.md": (b"---\nname: demo\ndescription: Review fixture\n---\nBody\n", False)}
    with tempfile.TemporaryDirectory(prefix="skillstore-review-journal-") as temp:
        base = Path(temp)
        original_recover = LocalStore._recover
        for decision in ("approve", "reject", "withdraw"):
            root = base / decision
            registry = LocalStore.init(root, ["Zoë"])
            registry.submit(package.pack(files), "1.0.0", make_actor("author"))
            reviewer = make_actor("Zoë")
            if decision == "withdraw":
                registry.review("demo", "1.0.0", "approve", reviewer, "Already reviewed")
            journal = root / ".transaction.json"

            def stop_here(store):
                if journal.exists():
                    raise OSError("fixture interrupted after writing review journal")
                return original_recover(store)

            try:
                with patch.object(LocalStore, "_recover", stop_here):
                    if decision == "withdraw":
                        registry.withdraw("demo", "1.0.0", reviewer, "Retired café fixture")
                    else:
                        registry.review("demo", "1.0.0", decision, reviewer, "Café fixture")
            except OSError as exc:
                assert "fixture interrupted" in str(exc)
            else:
                raise AssertionError("review unexpectedly advanced past the journal boundary")

            raw = journal.read_bytes()
            actual = json.loads(call(driver, "inspect-metadata-journal", str(journal)))
            assert actual == json.loads(raw) and journal.read_bytes() == raw
            replayed = json.loads(call(driver, "recover-decision-fixture", str(root)))
            assert replayed == actual["records"][0]["data"]
            assert json.loads(call(driver, "recover-decision-fixture", str(root))) is None
            recovered = LocalStore(root)
            assert recovered.release("demo", "1.0.0") == replayed
            event_id = actual["events"][0]["event_id"]
            assert sum(entry["event_id"] == event_id for entry in recovered.audit(limit=0)) == 1
            assert recovered.verify()["ok"] and not journal.exists()


def rust_review_workflow(driver: Path) -> None:
    files = {"SKILL.md": (b"---\nname: demo\ndescription: Review fixture\n---\nRun me\n", False)}
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-review-") as temp:
        base = Path(temp)
        root = base / "registry"
        registry = LocalStore.init(root, ["reviewer", "author", "agent-reviewer"])
        registry.submit(package.pack(files), "1.0.0", make_actor("author"))
        registry.submit(package.pack(files), "1.1.0", make_actor("author"))
        prefix = [str(driver), "apply-decision-fixture", str(root), "demo"]
        before = (root / "audit.jsonl").read_bytes()
        for who, kind, text in (
            ("author", "human", "cannot also review"),
            ("outsider", "human", "is not a reviewer"),
            ("agent-reviewer", "agent", "agents may not review"),
        ):
            declined = subprocess.run(
                [*prefix, "1.0.0", who, kind, "approve", "Example"], text=True,
                capture_output=True, timeout=30,
            )
            assert declined.returncode != 0 and not declined.stdout and text in declined.stderr
        assert before == (root / "audit.jsonl").read_bytes()
        assert not (root / ".transaction.json").exists()

        approved = json.loads(call(driver, *prefix[1:], "1.0.0", "reviewer", "human", "approve", "Approved café"))
        assert registry.release("demo", "1.0.0") == approved == registry.release("demo")
        assert approved["status"] == "reviewed" and approved["review"]["authenticated"] is False
        target = base / "installed"
        Installation(target).install(registry, "demo", "1.0.0")
        assert package.read_tree(target / "demo") == files
        rejected = json.loads(call(driver, *prefix[1:], "1.1.0", "reviewer", "human", "reject", "Reject fixture"))
        assert registry.release("demo", "1.1.0") == rejected and rejected["status"] == "rejected"
        withdrawn = json.loads(call(driver, *prefix[1:], "1.0.0", "agent-reviewer", "agent", "withdraw", "Retired"))
        assert registry.release("demo", "1.0.0") == withdrawn and withdrawn["status"] == "withdrawn"
        audit = [entry["action"] for entry in registry.audit(limit=0)]
        assert audit == ["store.init", "version.submitted", "version.submitted",
                         "version.approved", "version.rejected", "version.withdrawn"]
        assert registry.verify()["ok"] and not (root / ".transaction.json").exists()


def rust_submit_recovery_parity(driver: Path) -> None:
    files = {"SKILL.md": (b"---\nname: demo\ndescription: Native recovery fixture\n---\nBody\n", False)}
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-replay-") as temp:
        base = Path(temp)
        archive = base / "archive.tar.gz"
        archive.write_bytes(package.pack(files))
        original_sync = LocalStore._sync_submission_root
        original_open_parent = LocalStore._open_version_parent

        for boundary in ("journal", "receipt", "publish-source", "rust-admission"):
            root = base / boundary
            registry = LocalStore.init(root, ["reviewer"])

            def intercept_sync(store, phase):
                if boundary == phase:
                    raise OSError("fixture interrupted before parent sync")
                return original_sync(store, phase)

            def intercept_parent(store, journal, create):
                if boundary == "receipt" and create:
                    raise OSError("fixture interrupted after the durable audit receipt")
                return original_open_parent(store, journal, create)

            if boundary == "rust-admission":
                call(driver, "prepare-submit-fixture", str(root), str(archive), "1.0.0", "Zoë")
            else:
                try:
                    with patch.object(LocalStore, "_sync_submission_root", intercept_sync), patch.object(
                        LocalStore, "_open_version_parent", intercept_parent,
                    ):
                        registry.submit(archive.read_bytes(), "1.0.0", make_actor("Zoë"), {
                            "uri": "https://example.org/skills.git", "revision": "synthetic-fixture",
                        })
                except OSError as error:
                    assert "fixture interrupted" in str(error)
                else:
                    raise AssertionError(f"submission did not stop at {boundary}")
            journal_path = root / ".transaction.json"
            event = json.loads(journal_path.read_bytes())["event_id"]
            record = json.loads(call(driver, "recover-submit-fixture", str(root)))
            assert record["status"] == "pending"
            assert not journal_path.exists() and not list(root.glob(".submit-*"))
            assert json.loads(call(driver, "recover-submit-fixture", str(root))) is None
            py = LocalStore(root)
            assert py.release("demo", "1.0.0") == record and py.verify()["ok"]
            audit = py.audit(limit=0)
            assert sum(item["event_id"] == event for item in audit) == 1
            py.review("demo", "1.0.0", "approve", make_actor("reviewer"), "Fixture")
            target = base / f"installed-{boundary}"
            Installation(target).install(py, "demo", "1.0.0")
            assert package.read_tree(target / "demo") == files

        # A mere destination without the receipt is not evidence of a commit.
        root = base / "no-receipt"
        LocalStore.init(root, ["reviewer"])
        call(driver, "prepare-submit-fixture", str(root), str(archive), "1.0.0", "Zoë")
        journal = root / ".transaction.json"
        raw = journal.read_bytes()
        receipt = root / "audit.jsonl"
        before_audit = receipt.read_bytes()
        stage = root / json.loads(raw)["stage"]
        versions = root / "skills/demo/versions"
        versions.mkdir(parents=True)
        stage.rename(versions / "1.0.0")
        failed = subprocess.run(
            [str(driver), "recover-submit-fixture", str(root)], text=True,
            capture_output=True, timeout=30,
        )
        assert failed.returncode != 0 and not failed.stdout
        assert "published submission has no durable matching audit event" in failed.stderr
        assert receipt.read_bytes() == before_audit and journal.read_bytes() == raw


def rust_prepared_python_recovery(driver: Path) -> None:
    files = {
        "SKILL.md": (b"---\nname: demo\ndescription: Handoff fixture\n---\nBody\n", False),
        "scripts/run.sh": (b"#!/bin/sh\necho fixture\n", True),
    }
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-python-handoff-") as temp:
        base = Path(temp)
        root = base / "registry"
        registry = LocalStore.init(root, ["reviewer"])
        archive = base / "archive.tar.gz"
        archive.write_bytes(package.pack(files))
        invalid = base / "invalid.tar.gz"
        invalid.write_bytes(package.pack({"README": (b"No SKILL.md", False)}))

        def refuse(source, version, boundary):
            failed = subprocess.run(
                [str(driver), "prepare-submit-fixture", str(root), str(source), version, "Zoë"],
                text=True, capture_output=True, timeout=30,
            )
            assert failed.returncode != 0 and not failed.stdout and boundary in failed.stderr

        refuse(invalid, "1.0.0", "missing SKILL.md")
        assert not list(root.glob(".submit-*"))
        with (root / ".lock").open("r+b") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            refuse(archive, "1.0.0", "registry write lock")
        assert not list(root.glob(".submit-*"))

        prepared = json.loads(call(driver, "prepare-submit-fixture", str(root), str(archive), "1.0.0", "Zoë"))
        metadata = (root / ".transaction.json").read_bytes()
        journal = json.loads(metadata)
        stage = root / journal["stage"]
        assert len(list(root.glob(".submit-*"))) == 1
        assert stat.S_IMODE((stage / "release.json").stat().st_mode) == 0o600
        assert stat.S_IMODE((root / ".transaction.json").stat().st_mode) == 0o600
        assert not (root / "skills/demo").exists()
        assert (root / "audit.jsonl").read_text().count("\n") == 1
        refuse(archive, "1.0.1", "registry transaction pending")
        assert (root / ".transaction.json").read_bytes() == metadata
        assert len(list(root.glob(".submit-*"))) == 1

        recovered = LocalStore(root)
        assert recovered.release("demo", "1.0.0") == prepared
        assert not stage.exists() and not (root / ".transaction.json").exists()
        audit = recovered.audit(limit=0)
        receipts = [entry for entry in audit if entry["event_id"] == journal["event_id"]]
        assert len(receipts) == 1 and receipts[0]["action"] == "version.submitted"
        assert receipts[0]["actor"] == "Zoë" and receipts[0]["authenticated"] is False
        assert LocalStore(root).audit(limit=0) == audit, "Python reopen must not append a second receipt"
        refuse(archive, "1.0.0", "versions are immutable")
        recovered.review("demo", "1.0.0", "approve", make_actor("reviewer"), "Fixture")
        destination = base / "installed"
        Installation(destination).install(recovered, "demo", "1.0.0")
        assert package.read_tree(destination / "demo") == files
        assert recovered.verify()["ok"]


def package_stage_parity(driver: Path) -> None:
    files = {
        "SKILL.md": (b"---\nname: demo\ndescription: Stage fixture\n---\nBody\n", False),
        "scripts/check.sh": (b"#!/bin/sh\necho staged\n", True),
        "/".join(["component" * 9] * 52 + ["deep.txt"]): (b"Deep tree.\n", False),
    }
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-stage-") as temp:
        root = Path(temp)
        source = root / "input.tar.gz"
        source.write_bytes(package.pack(files))
        call(driver, "stage-package-fixture", str(source), str(root), ".private-stage")
        stage = root / ".private-stage"
        assert stat.S_IMODE(stage.stat().st_mode) == 0o700
        assert stat.S_IMODE((stage / "SKILL.md").stat().st_mode) == 0o644
        assert stat.S_IMODE((stage / "scripts/check.sh").stat().st_mode) == 0o755
        assert package.read_tree(stage) == files
        assert package.tree_digest(package.read_tree(stage)) == package.tree_digest(files)
        link = root / "old"
        link.symlink_to(stage, target_is_directory=True)
        for name in (stage.name, link.name):
            failed = subprocess.run(
                [str(driver), "stage-package-fixture", str(source), str(root), name],
                capture_output=True, timeout=30,
            )
            assert failed.returncode != 0 and not failed.stdout
        assert link.is_symlink() and package.read_tree(stage) == files


def pending_submit_intent_parity(driver: Path) -> None:
    files = {"SKILL.md": (b"---\nname: demo\ndescription: Journal fixture\n---\nBody\n", False)}
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-intent-") as temp:
        root = Path(temp) / "registry"
        registry = LocalStore.init(root, ["reviewer"])
        original_sync = LocalStore._sync_submission_root

        def interrupt_after_journal(store, phase):
            if phase == "journal":
                raise OSError("fixture interruption at the submit journal boundary")
            original_sync(store, phase)

        try:
            with patch.object(LocalStore, "_sync_submission_root", interrupt_after_journal):
                registry.submit(package.pack(files), "1.0.0-rc.1", make_actor("author"), {
                    "uri": "https://example.org/skills.git", "revision": "synthetic-fixture",
                })
        except OSError as error:
            assert "fixture interruption" in str(error)
        else:
            raise AssertionError("the Python submit unexpectedly passed the simulated interruption")

        intent_path = root / ".transaction.json"
        exact = intent_path.read_bytes()
        envelope = json.loads(exact)
        stage = root / envelope["stage"]
        metadata = stage / "release.json"
        assert not (root / "skills/demo").exists()
        original_metadata = metadata.read_bytes()
        assert call(driver, "inspect-submit-intent", str(intent_path), str(metadata)).encode() == exact
        identity = stage.stat()
        made = call(
            driver, "make-submit-intent", "demo", "1.0.0-rc.1", envelope["event_id"],
            str(identity.st_dev), str(identity.st_ino), str(metadata),
        ).encode()
        assert made == exact
        registry._validate_submit_journal(registry._strict_json(made, "transaction journal"))

        corrupt = Path(temp) / "changed-resolution.json"
        corrupt.write_bytes(original_metadata.replace(b"Journal fixture", b"Altered fixture"))
        assert corrupt.stat().st_size == len(original_metadata)
        failed = subprocess.run(
            [str(driver), "inspect-submit-intent", str(intent_path), str(corrupt)],
            text=True, capture_output=True, timeout=30,
        )
        assert failed.returncode != 0 and not failed.stdout and "MetadataMismatch" in failed.stderr
        blocked = subprocess.run(
            [str(driver), "read-release", str(root), "demo", "1.0.0-rc.1"],
            text=True, capture_output=True, timeout=30,
        )
        assert blocked.returncode != 0 and not blocked.stdout and "PendingTransaction" in blocked.stderr
        assert intent_path.read_bytes() == exact and metadata.read_bytes() == original_metadata

        # Only Python recovers this genuine, disposable interrupted submission.
        recovered = LocalStore(root)
        record = recovered.release("demo", "1.0.0-rc.1")
        assert record["status"] == "pending" and recovered.verify()["ok"]
        assert not intent_path.exists() and not stage.exists()
        assert json.loads(call(driver, "read-release", str(root), "demo", "1.0.0-rc.1")) == record


def package_validation_parity(driver: Path) -> None:
    fixed = b"---\nname: demo\ndescription: Fixture\n---\n# Instructions\n"
    fixtures = [
        ({"SKILL.md": (fixed, False)}, None),
        ({"SKILL.md": (fixed, False)}, "some-other"),
        ({"guide.md": (b"Not a Skillstore package.", True)}, None),
        ({"SKILL.md": (b"Plain markdown", False)}, None),
        ({"SKILL.md": (b"---\nname: demo\n", False)}, None),
        ({"SKILL.md": (b"\xffnot utf8", False)}, None),
        ({"SKILL.md": (b"---\n- foo\n---\nbody", False)}, None),
        ({"SKILL.md": ("\ufeff---\r\nname: demo\r\ndescription: Café\r\n---\r\nStart.\r\n".encode(), False)}, None),
        ({"SKILL.md": (b"---\nname: demo\ndescription: No\nlicense: 1\ncompatibility: false\nmetadata: []\nallowed-tools: {}\nextra-two: null\nextra-one: null\n---\n", False)}, None),
        ({"SKILL.md": (b"---\nname: demo\ndescription: 'No'\nlicense: !!str false\nmetadata: {flag: true}\nallowed-tools: [one, 2, false]\n---\nSee [found](./notes//guide.md) and [missing](missing.md).\n[external](https://example.org/x) [mail](mailto:qa@example.org) [absolute](/root).", False),
          "notes/guide.md": (b"Guide", False)},
         None),
        ({"SKILL.md": (fixed, False),
          ".git/info": (b"reserved", False),
          "aws-synthetic.txt": (b"AKIA" + b"0" * 16, False),
          "key-synthetic.txt": (b" ".join((b"-----BEGIN", b"SYNTHETIC PRIVATE KEY-----")), False),
          "ordinary-script": (b"no shebang", True)},
         None),
        ({"SKILL.md": (b"---\nfirst: &a {name: a, description: first}\nsecond: &b {name: b, description: second}\n<<: [*a, *b]\nname: first-definition\nname: demo\nmetadata: &m {self: *m}\n1: number\ntrue: overwrite-number\n---\nBody\n", False)}, None),
        ({"SKILL.md": (b"---\nname: demo\ndescription: 1e3\nlicense: 012\ncompatibility: 2026-01-02\n---\nBody\n", False)}, None),
        ({"SKILL.md": (b"---\nname: demo\ndescription: Fixture\nmetadata: {encoded: !!binary YQ==}\n!!binary Yic=: value\n!!binary AP8K: second\n!!binary '=YR= =ignored': ignored characters\n---\nBody\n", False)}, None),
        ({"SKILL.md": (b"---\nname: demo\ndescription: !!binary Wmk=\nmetadata:\n  value: !!binary |\n    YWJj\n    ZGVm\n---\nBody\n", False)}, None),
        ({"SKILL.md": (b"---\nname: demo\ndescription: Fixture\nmetadata: {precise: -340282366920938463463374607431768211456}\n340282366920938463463374607431768211456: decimal\n0x100000000000000000000000000000000: hexadecimal\n3.402823669209385e+38: float-overwrites-int\n---\nBody\n", False)}, None),
        ({"SKILL.md": (fixed + b"x\n" * 501, False)}, None),
    ]
    with tempfile.TemporaryDirectory(prefix="skillstore-validation-parity-") as temp:
        archive = Path(temp) / "package.tar.gz"
        for tree, expected_name in fixtures:
            archive.write_bytes(package.pack(tree))
            # Archive order is observable in per-file warnings and errors.
            expected = package.validate(package.unpack(archive.read_bytes()), expected_name)
            flags = [expected_name] if expected_name is not None else []
            actual = json.loads(call(driver, "validate-package", str(archive), *flags))
            assert actual == expected, (tree.keys(), actual, expected)

        for frontmatter in (
            b"name: demo\ndescription: !unsafe fixture",
            b"name: demo\ndescription: [unclosed",
            b"name: demo\ndescription: fixture\na: &same one\nb: &same two",
        ):
            tree = {"SKILL.md": (b"---\n" + frontmatter + b"\n---\nBody", False)}
            archive.write_bytes(package.pack(tree))
            expected = package.validate(tree)
            actual = json.loads(call(driver, "validate-package", str(archive)))
            for report in (actual, expected):
                assert not report["ok"] and report["name"] is None and "files" not in report
                assert report["errors"][0].startswith("SKILL.md frontmatter is not valid YAML:")


def package_diff_parity(driver: Path) -> None:
    rand = random.Random(834917)
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-diff-") as temp:
        root = Path(temp) / "registry"
        registry = LocalStore.init(root, ["reviewer"])
        skill = b"---\nname: demo\ndescription: Diff fixture\n---\nDemo\n"
        names = ("bin", "empty-added", "empty-gone", "notes/café.txt", "scripts/tool")
        old = {
            "SKILL.md": (skill, False),
            "bin": (b"\x00before", False),
            "empty-gone": (b"", False),
            "notes/café.txt": (b"one\r\ntwo\r\nthree", False),
            "scripts/tool": (b"#!/bin/sh\necho ok\n", False),
        }
        new = {
            "SKILL.md": (skill, False),
            "bin": (b"\xffafter", False),
            "empty-added": (b"", False),
            "notes/café.txt": (b"one\r\nchanged\r\nthree\n", False),
            "scripts/tool": (old["scripts/tool"][0], True),
        }
        for version, files in (("1.0.0", old), ("1.1.0", new)):
            registry.submit(package.pack(files), version, make_actor("author"), {
                "uri": "https://example.org/skills.git", "revision": "synthetic-fixture",
            })
            registry.review("demo", version, "approve", make_actor("reviewer"), "Fixture")
        args = ["diff-releases", str(root), "demo", "1.0.0", "1.1.0"]
        actual = json.loads(call(driver, *args))
        assert actual == registry.diff("demo", "1.0.0", "1.1.0")
        assert actual["modified"] == ["bin", "notes/café.txt", "scripts/tool"]
        assert "No newline at end of file" in actual["diff"]
        changed = root / "skills/demo/versions/1.1.0/package/notes/café.txt"
        changed.write_bytes(b"corrupted")
        refused = subprocess.run([str(driver), *args], capture_output=True, timeout=30)
        assert refused.returncode != 0 and not refused.stdout and b"digest mismatch" in refused.stderr

        before = Path(temp) / "before.tar.gz"
        after = Path(temp) / "after.tar.gz"

        def check(a, b):
            before.write_bytes(package.pack(a))
            after.write_bytes(package.pack(b))
            expected = package.diff_trees(a, b)
            assert json.loads(call(driver, "diff-archives", str(before), str(after))) == expected

        check(old, new)
        check(old, old)
        check({}, new)
        check(old, {})
        check({"text": (b"same\n" * 202 + b"a\n" + b"same\n" * 10 + b"z\n", False)},
              {"text": (b"same\n" * 201 + b"b\n" + b"same\n" * 11 + b"z\n", False)})
        shared = [f"line {i}\n".encode() for i in range(20)]
        disjoint = shared.copy()
        disjoint[2] = b"first changed\n"
        disjoint[16] = b"second changed\n"
        check({"text": (b"".join(shared), False)}, {"text": (b"".join(disjoint), False)})
        for _ in range(64):
            original = {}
            revised = {}
            for name in names:
                lines = [rand.choice([b"a\n", b"b\r\n", b"\n", b"repeat\n"]) for _ in range(rand.randrange(19))]
                modified = lines.copy()
                if rand.randrange(2):
                    modified.insert(rand.randrange(len(modified) + 1), b"new\n")
                if modified and rand.randrange(2):
                    modified.pop(rand.randrange(len(modified)))
                if rand.randrange(5):
                    original[name] = (b"".join(lines) + rand.choice([b"", b"tail"]), bool(rand.randrange(2)))
                if rand.randrange(5):
                    revised[name] = (b"".join(modified) + rand.choice([b"", b"tail"]), bool(rand.randrange(2)))
            check(original, revised)


def directory_and_download_parity(driver: Path) -> None:
    files = {
        "SKILL.md": (b"---\nname: demo\ndescription: Directory fixture\n---\nDemo\n", False),
        "scripts/run.sh": (b"#!/bin/sh\nprintf 'hello\\n'\n", True),
        "notes/café.txt": ("Fixture.\n".encode(), False),
        "assets/empty": (b"", False),
        "/".join(["component" * 9] * 52 + ["deep.txt"]): (b"Deep tree.\n", False),
    }
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-tree-") as temp:
        base = Path(temp)
        source = base / "tree"
        package.write_tree(files, source)
        cache = source / "notes" / "__pycache__"
        cache.mkdir()
        (cache / "irrelevant").write_bytes(b"excluded cache")
        (source / "notes" / "ignored.pyc").write_bytes(b"excluded bytecode")
        expected = package.read_tree(source)
        assert expected == files
        parsed = json.loads(call(driver, "inspect-tree", str(source)))
        assert parsed == {"manifest": package.manifest(expected), "tree_digest": package.tree_digest(expected)}

        def refuses_tree(path, label):
            failed = subprocess.run(
                [str(driver), "inspect-tree", str(path)], capture_output=True, timeout=30,
            )
            assert failed.returncode != 0 and not failed.stdout and label in failed.stderr
            try:
                package.read_tree(path)
            except ValidationFailed:
                pass
            else:
                raise AssertionError("Python unexpectedly accepted the unsupported entry")

        unsafe = base / "unsafe"
        unsafe.mkdir()
        (unsafe / "outside.pyc").symlink_to(source / "SKILL.md")
        refuses_tree(unsafe, b"symlink")
        (unsafe / "outside.pyc").unlink()
        os.mkfifo(unsafe / "pipe")
        refuses_tree(unsafe, b"special file")
        (unsafe / "pipe").unlink()
        with (unsafe / "oversized").open("wb") as oversized:
            oversized.truncate(package.MAX_FILE_BYTES + 1)
        refuses_tree(unsafe, b"file too large")
        (unsafe / "oversized").unlink()
        for index in range(package.MAX_FILES + 1):
            (unsafe / f"file-{index:03d}").touch()
        refuses_tree(unsafe, b"file count or total size")
        root_link = base / "linked-root"
        root_link.symlink_to(source, target_is_directory=True)
        failed = subprocess.run([str(driver), "inspect-tree", str(root_link)], capture_output=True, timeout=30)
        assert failed.returncode != 0 and not failed.stdout

        root = base / "registry"
        registry = LocalStore.init(root, ["reviewer"])
        registry.submit(package.pack(files), "1.0.0", make_actor("author"), {
            "uri": "https://example.org/skills.git", "revision": "synthetic-fixture",
        })
        registry.review("demo", "1.0.0", "approve", make_actor("reviewer"), "Fixture")
        args = [str(driver), "read-package", str(root), "demo", "1.0.0"]
        archive = subprocess.run(args, capture_output=True, check=True, timeout=30).stdout
        assert package.unpack(archive) == package.unpack(registry.package("demo", "1.0.0")) == files

        stored = root / "skills" / "demo" / "versions" / "1.0.0" / "package" / "SKILL.md"
        saved = stored.read_bytes()
        stored.write_bytes(saved + b"Changed.\n")
        failed = subprocess.run(args, capture_output=True, timeout=30)
        assert failed.returncode != 0 and not failed.stdout and b"digest mismatch" in failed.stderr
        try:
            registry.package("demo", "1.0.0")
        except IntegrityError:
            pass
        else:
            raise AssertionError("Python unexpectedly accepted altered bytes")
        assert stored.read_bytes() == saved + b"Changed.\n", "Rust must not repair or overwrite state"
        stored.write_bytes(saved)
        assert registry.verify()["ok"]


def catalog_registry_parity(driver: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="skillstore-catalog-") as temp:
        root = Path(temp) / "registry"
        registry = LocalStore.init(root, ["reviewer"])
        author, reviewer = make_actor("author"), make_actor("reviewer")
        files = {
            "SKILL.md": ("---\nname: demo\ndescription: Straße and Σ résumé\n---\nHello\n".encode(), False),
        }
        for version in ("1.0.0", "2.0.0", "3.0.0-rc.2", "3.0.0-rc.10", "4.0.0", "5.0.0"):
            registry.submit(package.pack(files), version, author)
        for version in ("1.0.0", "2.0.0", "3.0.0-rc.2", "3.0.0-rc.10"):
            registry.review("demo", version, "approve", reviewer, "Fixture")
        registry.withdraw("demo", "2.0.0", reviewer, "Fixture")
        registry.review("demo", "5.0.0", "reject", reviewer, "Fixture")
        only_pending = {"SKILL.md": (b"---\nname: new-skill\ndescription: Pending fixture\n---\nBody\n", False)}
        registry.submit(package.pack(only_pending), "0.1.0", author)
        for query in ("", "SS σ", "STRASSE\x1fRÉSUMÉ", "résumé missing", "pending fixture"):
            for include in (False, True):
                native = json.loads(call(driver, "list-skills", str(root), query, str(include).lower()))
                assert native == registry.list_skills(query, include), (query, include, native)
        latest = json.loads(call(driver, "latest-reviewed", str(root), "demo"))
        assert latest == registry.release("demo") and latest["version"] == "1.0.0"

        # Simulate a recorded release from the old version syntax, not a new
        # submission. The original spelling must remain the exact on-disk key.
        versions = root / "skills/demo/versions"
        old_dir = versions / "1.0.0"
        legacy = "1٢.0.0"
        prior = registry.release("demo", "1.0.0")
        prior["version"] = legacy
        (old_dir / "release.json").write_text(json.dumps(prior))
        old_dir.rename(versions / legacy)
        assert json.loads(call(driver, "read-release", str(root), "demo", legacy)) == registry.release("demo", legacy)
        assert json.loads(call(driver, "latest-reviewed", str(root), "demo")) == registry.release("demo")
        native = json.loads(call(driver, "list-skills", str(root), "", "true"))
        assert native == registry.list_skills(None, True)


def latest_registry_parity(driver: Path) -> None:
    fixture = {"SKILL.md": (b"---\nname: demo\ndescription: Review fixture\n---\nDemo\n", False)}
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-latest-") as temp:
        root = Path(temp) / "registry"
        registry = LocalStore.init(root, ["reviewer"])
        author, reviewer = make_actor("author"), make_actor("reviewer")
        for version in ("3.0.0-rc.2", "3.0.0-rc.10", "1.0.0", "2.0.0", "4.0.0"):
            registry.submit(package.pack(fixture), version, author, {
                "uri": "https://example.org/skills.git", "revision": "synthetic-fixture",
            })

        def assert_latest(version):
            current = json.loads(call(driver, "latest-reviewed", str(root), "demo"))
            assert current == registry.release("demo") and current["version"] == version

        declined = subprocess.run(
            [str(driver), "latest-reviewed", str(root), "demo"], text=True,
            capture_output=True, timeout=30,
        )
        assert declined.returncode != 0 and not declined.stdout and "NoReviewedRelease" in declined.stderr
        for version in ("3.0.0-rc.2", "3.0.0-rc.10"):
            registry.review("demo", version, "approve", reviewer, "Fixture")
        assert_latest("3.0.0-rc.10")
        registry.review("demo", "1.0.0", "approve", reviewer, "Fixture")
        assert_latest("1.0.0")
        registry.review("demo", "2.0.0", "approve", reviewer, "Fixture")
        assert_latest("2.0.0")
        registry.withdraw("demo", "2.0.0", reviewer, "Fixture")
        assert_latest("1.0.0")
        registry.withdraw("demo", "1.0.0", reviewer, "Fixture")
        assert_latest("3.0.0-rc.10")


def fresh_registry_parity(driver: Path) -> None:
    fixture = {
        "SKILL.md": (b"---\nname: demo\ndescription: Registry fixture\n---\n# Demo\n", False),
    }
    with tempfile.TemporaryDirectory(prefix="skillstore-rust-init-") as temp:
        root = Path(temp) / "registry"
        native = json.loads(call(driver, "init-fixture", str(root), "Zoë", "human", "Zoë", "Amy", "Zoë"))
        assert native == json.loads((root / "store.json").read_text())
        assert native["format"] == 1 and re.fullmatch(r"store-[0-9a-f]{12}", native["store_id"])
        assert native["policy"] == {
            "reviewers": ["Amy", "Zoë"], "allow_self_review": False, "allow_agent_review": False,
        }
        assert {p.name for p in root.iterdir()} == {"store.json", "audit.jsonl", ".lock", "skills", "proposals"}
        for name in ("store.json", "audit.jsonl", ".lock"):
            assert stat.S_IMODE((root / name).stat().st_mode) == 0o600
        assert (root / ".lock").read_bytes() == b""
        entry = json.loads((root / "audit.jsonl").read_text())
        assert entry["actor"] == "Zoë" and entry["actor_kind"] == "human"
        assert entry["authenticated"] is False
        assert entry["details"] == {"reviewers": ["Amy", "Zoë"]}
        assert entry["event_id"] is None and entry["hash"] == _entry_hash(entry)
        registry = LocalStore(root)
        assert registry.verify()["ok"]
        before = {p.name: p.read_bytes() for p in root.iterdir() if p.is_file()}
        occupied = Path(temp) / "occupied"
        occupied.mkdir()
        (occupied / "keep").write_bytes(b"unrelated")
        for path in (root, occupied):
            declined = subprocess.run(
                [str(driver), "init-fixture", str(path), "other", "human"],
                text=True, capture_output=True, timeout=30,
            )
            assert declined.returncode != 0 and not declined.stdout
            assert "nothing was replaced" in declined.stderr or "AlreadyExists" in declined.stderr
        assert {p.name: p.read_bytes() for p in root.iterdir() if p.is_file()} == before
        assert (occupied / "keep").read_bytes() == b"unrelated"

        registry.submit(package.pack(fixture), "1.0.0", make_actor("author"), {
            "uri": "https://example.org/skills.git", "revision": "synthetic-fixture",
        })
        registry.review("demo", "1.0.0", "approve", make_actor("Amy"), "Fixture")
        destination = Path(temp) / "installed"
        Installation(destination).install(registry, "demo", "1.0.0")
        assert package.read_tree(destination / "demo") == fixture
        assert registry.verify()["ok"]
        reread = json.loads(call(driver, "read-release", str(root), "demo", "1.0.0"))
        assert reread == registry.release("demo", "1.0.0")


def recorded_version_parity(driver: Path) -> None:
    suffixes = ["1" + chr(c) + ".0.0" for c in range(128, 0x110000)
                if unicodedata.category(chr(c)) == "Nd"]
    inputs = ["2.0.0", "1.0.0\n", "1.0.0-rc.10", "1.0.0-rc.2", "1.0.0",
              "٠.0.0", "1.0.٠", "1.0.0-١", "1.0.0-01", "1.0.0\r\n",
              "01.0.0", "1.0.0+build", "10.0.0", *suffixes]
    accepted, rejected = [], []
    for version in inputs:
        try:
            key = package.parse_version(version, recorded=True)
        except UsageError:
            rejected.append(version)
        else:
            accepted.append((key, version))
    accepted.sort(key=lambda result: result[0])
    expected = {
        "accepted": [[version, package.is_prerelease(version, recorded=True)] for _, version in accepted],
        "rejected": rejected,
    }
    actual = json.loads(call(driver, "recorded-versions", input_text=json.dumps(inputs)))
    assert actual == expected, "recorded syntax or semantic ordering differs"


def strict_version_parity(driver: Path) -> None:
    versions = [
        "2.0.0", "1.0.0", "1.0.0-rc.10", "1.0.0-alpha", "1.0.0-rc.2",
        "1.0.0-1", "1.0.0-alpha.1", "1.0.0-alpha.0", "1.0.0-0",
        "1.0.0--", "9999999999999999999999999999999999999.0.0",
        "1.0.0-9999999999999999999999999999999999999", "1.0.0-rc.2",
        "01.0.0", "1.0", "v1.0.0", "1.0.0-01", "1.0.0-.rc",
        "1.0.0+", "1.0.0+build", "1.0.0\n", "1٢.0.0", "1.0.0-ré",
    ]
    accepted, rejected = [], []
    for version in versions:
        try:
            key = package.parse_version(version)
        except UsageError:
            rejected.append(version)
        else:
            accepted.append((key, version))
    accepted.sort(key=lambda result: result[0])
    expected = {
        "accepted": [[version, package.is_prerelease(version)] for _, version in accepted],
        "rejected": rejected,
    }
    actual = json.loads(call(driver, "versions", input_text=json.dumps(versions)))
    assert actual == expected, (actual, expected)


def audit_hash_parity(driver: Path) -> None:
    entries = [
        {
            "seq": 0, "actor": "Renée", "prev": "0" * 64,
            "details": {"message": "中文 😀"}, "hash": "ignored",
        },
        {
            "prev": "a" * 64, "seq": 42, "actor": {"name": "synthetic", "verified": False},
            "details": {
                "line": "a\n\t\r\b\f\x7f", "café": ["a", 1, None],
                "hash": "retained within details", "quote": '\"er',
            },
            "hash": "ignored",
        },
        {},
    ]
    for entry in entries:
        actual = call(driver, "audit-hash", input_text=json.dumps(entry, ensure_ascii=False))
        assert actual.strip() == _entry_hash(entry)
    declined = subprocess.run(
        [str(driver), "audit-hash"], input='{"weight":1.2}', text=True,
        capture_output=True, timeout=30,
    )
    assert declined.returncode != 0 and not declined.stdout


def main() -> None:
    driver = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else DEFAULT_DRIVER
    package_round_trip(driver)
    print("PASS: Python and Rust package trees, modes, digests, and Rust repeatability")
    recorded_version_parity(driver)
    print("PASS: Rust recorded-version ordering matches the Python Unicode decimal oracle")
    strict_version_parity(driver)
    print("PASS: Python and Rust strict version acceptance, rejection, and ordering")
    audit_hash_parity(driver)
    print("PASS: Python and Rust integer audit hashes, including Unicode and nested fields")
    if (sys.platform.startswith("linux") or sys.platform == "darwin") and os.geteuid() != 0:
        if driver.with_name("skillstore-rust").is_file():
            native_backup_parity(driver)
            print("PASS: Hermes and tracking backups restore across Python and Rust")
            automatic_hermes_backup_parity(driver)
            print("PASS: automatic Hermes backups deduplicate, protect retained history, and restore with either CLI")
            from qualify_auto_sync import qualify_all
            qualify_all(driver.with_name("skillstore-rust"))
            from qualify_instructions import qualify as qualify_instructions
            with tempfile.TemporaryDirectory(prefix="skillstore-instructions-parity-") as folder:
                qualify_instructions(driver.with_name("skillstore-rust"), Path(folder).resolve())
            native_transports_parity(driver)
            print("PASS: native private HTTP and MCP stdio interoperate with the Python client and state")
            private_listener_parity(driver)
            print("PASS: private container listener denies anonymous reads and accepts bearer auth")
            private_registry_tls_parity(driver.with_name("skillstore-rust"))
            print("PASS: private registry HTTPS verifies an explicit CA, host identity, and scoped bearer access")
            mcp_contribution_and_service_parity(driver)
            print("PASS: opt-in MCP contribution and backup work, and the service dry-run is private and loopback-only")
            candidate_cli_workflow(driver)
            print("PASS: native candidate CLI lifecycle with Python verification")
            cli_diagnostics_parity(driver)
            print("PASS: common CLI usage and missing-package/skill diagnostics match Python")
            native_reopen_and_migration(driver)
            print("PASS: CLI replays authentic interrupted journals, adopts safe roots, and migrates legacy targets")
        managed_install_parity(driver)
        print("PASS: Rust and Python share managed installs and can roll back each other’s updates offline")
        rust_review_workflow(driver)
        print("PASS: Native Rust review policy and decisions work with Python install and verification")
        metadata_journal_codec_parity(driver)
        print("PASS: Rust reads authentic interrupted approve, reject, and withdrawal journals")
        rust_submit_recovery_parity(driver)
        print("PASS: Rust replays closed Python and Rust submit intents without duplicate audit receipts")
        rust_prepared_python_recovery(driver)
        print("PASS: Python replays, approves, and installs a real Rust-prepared submission")
        package_stage_parity(driver)
        print("PASS: Python reads the descriptor-staged Rust package with exact contents and modes")
        fresh_registry_parity(driver)
        print("PASS: Python verifies, reviews, and installs from a Rust-initialized registry")
    pending_submit_intent_parity(driver)
    print('PASS: Rust matches Python’s real interrupted submit intent and rejects altered metadata')
    package_validation_parity(driver)
    print("PASS: Rust matches the Python package validation reports on tested fixtures")
    package_diff_parity(driver)
    print("PASS: Rust diff matches the Python registry and 70 archive comparisons")
    directory_and_download_parity(driver)
    print("PASS: Rust reads Python skill trees and only exports digest-verified registry archives")
    catalog_registry_parity(driver)
    print("PASS: Rust catalog preserves Python visibility, Unicode search, and recorded legacy versions")
    latest_registry_parity(driver)
    print("PASS: Rust and Python choose the same latest reviewed release")
    registry_read_parity(driver)
    print("PASS: Rust reads unchanged Python release records at all three review states")


if __name__ == "__main__":
    main()
