#!/usr/bin/env python3
"""Exercise both native transports from the independent official Python MCP client."""
import argparse
import asyncio
import base64
from contextlib import contextmanager
from datetime import timedelta
import gzip
import json
import os
from pathlib import Path
import selectors
import subprocess
import sys
import tempfile

import httpx
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.client.streamable_http import streamable_http_client

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "src"))
from skillstore import package, mcp_skills
from skillstore.store import LocalStore, make_actor


MEDIA_FIXTURES = {
    "references/captions.vtt": ("text/vtt", b"WEBVTT\n\nFixture captions\n", "text"),
    "references/captions.srt": ("text/plain", b"1\n00:00:00,000 --> 00:00:01,000\nFixture\n", "text"),
    "references/captions.vtt.gz": ("text/vtt", gzip.compress(b"WEBVTT\n", mtime=0), "blob"),
    "assets/photo.HEIC": ("image/heic", b"\x00\xffsynthetic-image", "blob"),
    "assets/audio.aac": ("audio/aac", b"\xff\xf1synthetic-audio", "blob"),
}


@contextmanager
def serve_http(cli, root):
    command = [cli, "--store", str(root), "serve-mcp", "--port", "0", "--skills"]
    with subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                          text=True) as listener:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(listener.stderr, selectors.EVENT_READ)
                assert selector.select(10), "MCP listener did not start"
                line = listener.stderr.readline().strip()
            assert line.startswith("Skillstore Rust MCP listening on http://127.0.0.1:"), line
            yield line.split()[-1]
        finally:
            listener.terminate()
            try:
                listener.wait(timeout=5)
            except subprocess.TimeoutExpired:
                listener.kill()
                listener.wait(timeout=5)


async def stdio(cli, root, work, reviewed):
    # Reuse the real client's lifecycle and JSONL framing, not handwritten requests.
    config = StdioServerParameters(command=cli, args=["--store", str(root), "mcp", "--target", str(work)],
                                   env={"PATH": os.environ["PATH"], "HOME": str(work.parent)})
    async with stdio_client(config) as (read, write):
        async with ClientSession(read, write, read_timeout_seconds=timedelta(seconds=7)) as session:
            assert (await session.initialize()).capabilities.tools is not None
            listing = {item.name for item in (await session.list_tools()).tools}
            assert {"skillstore_install", "skillstore_preview", "skillstore_search", "skillstore_status"} <= listing
            found = await session.call_tool("skillstore_inspect", {"name": "mcp-fixture", "version": "1.0.0"})
            assert not found.isError and json.loads(found.content[0].text) == reviewed
            installed = await session.call_tool("skillstore_install", {"name": "mcp-fixture", "version": "1.0.0"})
            assert not installed.isError and (work / "mcp-fixture/SKILL.md").is_file()


async def http(url, token, store, reviewed):
    async with httpx.AsyncClient(timeout=7, trust_env=False) as client:
        response = await client.post(url, headers={"Accept": "application/json, text/event-stream"},
                                     json={"jsonrpc": "2.0", "method": "ping", "id": 1})
        assert response.status_code == 401 and response.headers["www-authenticate"] == "Bearer"
    async with httpx.AsyncClient(headers={"Authorization": "Bearer " + token}, timeout=7,
                                 trust_env=False) as client:
        async with streamable_http_client(url, http_client=client) as (read, write, _):
            async with ClientSession(read, write, read_timeout_seconds=timedelta(seconds=7)) as session:
                info = await session.initialize()
                assert info.capabilities.tools is not None
                tools = {item.name for item in (await session.list_tools()).tools}
                assert tools == {"skillstore_search", "skillstore_inspect"}
                report = await session.call_tool("skillstore_inspect", {"name": "mcp-fixture", "version": "1.0.0"})
                assert not report.isError and json.loads(report.content[0].text) == reviewed
        # Skills is a discovery-version extension. The currently pinned
        # Python SDK negotiates legacy 2025-11-25, so check the extension
        # separately using its standard modern request headers and metadata.
        protocol = "2026-07-28"

        async def modern(method, **params):
            metadata = {"io.modelcontextprotocol/protocolVersion": protocol,
                        "io.modelcontextprotocol/clientCapabilities": {},
                        "io.modelcontextprotocol/clientInfo": {"name": "skillstore-qualifier", "version": "1.0"}}
            headers = {"Mcp-Method": method, "MCP-Protocol-Version": protocol,
                       "Accept": "application/json, text/event-stream"}
            if "uri" in params:
                headers["Mcp-Name"] = params["uri"]
            r = await client.post(url, headers=headers,
                                  json={"jsonrpc": "2.0", "id": 1, "method": method,
                                        "params": {**params, "_meta": metadata}})
            r.raise_for_status()
            if r.headers.get("content-type", "").startswith("text/event-stream"):
                packet = json.loads(next(line[5:].strip() for line in r.text.splitlines()
                                         if line.startswith("data:")))
            else:
                packet = r.json()
            assert "result" in packet, packet
            return packet["result"]

        discovery = await modern("server/discover")
        assert mcp_skills.EXTENSION in discovery["capabilities"]["extensions"]
        uri = "skill://versions/1.0.0/mcp-fixture/SKILL.md"
        expected_skill = json.loads(json.dumps(mcp_skills.call(store, "skills/get", {"uri": uri})["skill"]))
        assert expected_skill["frontmatter"]["metadata"] == {
            "decimal": 1000,
            "negative": -1000,
            "hex": 255,
            "octal": 63,
            "unsigned_max": 18446744073709551615,
            "quoted_above": "18446744073709551616",
            "plain_separator": "1_000",
            "tagged_float": 1250.5,
            "tagged_duration": -12.5,
            "plain_duration": "0:12.5",
            "localized_count": 1234,
            "localized_float": 125.5,
            "plain_localized": "١٢٣",
            "ordered": [["first", 1], ["second", 2]],
            "pairs": [["mode", "quick"], ["mode", "full"], [7, True]],
        }
        assert (await modern("skills/get", uri=uri))["skill"] == expected_skill
        assert (await modern("skills/list"))["skills"] == json.loads(json.dumps(mcp_skills.call(store, "skills/list", {})["skills"]))
        expected = mcp_skills.call(store, "resources/list", {})["resources"]
        observed = (await modern("resources/list"))["resources"]
        assert observed == expected, (observed, expected)
        for path, (mime, content, representation) in MEDIA_FIXTURES.items():
            resource = next(item for item in observed if item["name"] == path)
            result = (await modern("resources/read", uri=resource["uri"]))["contents"][0]
            assert result == mcp_skills.call(store, "resources/read", {"uri": resource["uri"]})["contents"][0]
            assert resource["mimeType"] == result["mimeType"] == mime
            actual = result["text"].encode() if representation == "text" else base64.b64decode(result["blob"])
            assert actual == content
        for path, mime, content in (
            ("assets/.json", "application/octet-stream", b'{"fixture":true}'),
            ("assets/app.webmanifest", "application/manifest+json", b'{"name":"Fixture"}'),
        ):
            resource_uri = next(x["uri"] for x in observed if x["name"] == path)
            result = (await modern("resources/read", uri=resource_uri))["contents"][0]
            assert result == mcp_skills.call(store, "resources/read", {"uri": resource_uri})["contents"][0]
            assert result["mimeType"] == mime
            assert base64.b64decode(result["blob"]) == content
        blob_uri = next(resource["uri"] for resource in observed if resource["uri"].endswith("example.wasm"))
        resource = (await modern("resources/read", uri=blob_uri))["contents"][0]
        assert resource["mimeType"] == "application/wasm"
        assert base64.b64decode(resource["blob"]) == b"\x00asm\x01\x00\x00\x00"


def seed_native(cli, base, skill):
    """Prepare a fresh native registry exclusively through its public CLI."""
    root = base / "native-registry"
    source = base / "source"
    home = base / "home"
    home.mkdir()
    for path, (content, executable) in skill.items():
        target = source / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)
        if executable:
            target.chmod(0o755)
    env = {"HOME": str(home), "PATH": os.defpath, "TMPDIR": str(base)}

    def run(*args):
        p = subprocess.run([cli, *args], cwd=base, env=env, text=True,
                           capture_output=True, timeout=30, check=False)
        if p.returncode:
            raise RuntimeError(f"fixture command {args[-1]!r} failed: {p.stderr.strip()}")
        return json.loads(p.stdout)

    store = ("--store", str(root))
    run("init", str(root), "--reviewer", "reviewer")
    run(*store, "--actor", "author", "submit", str(source), "1.0.0",
        "--source", "https://example.invalid/fixture", "--revision", "fixture")
    reviewed = run(*store, "--actor", "reviewer", "review", "mcp-fixture", "1.0.0",
                   "approve", "--note", "Fixture approval")
    token_file = base / "native-token"
    run(*store, "--kind", "agent", "token", "mcp-reader", "--token-file", str(token_file))
    return root, reviewed, token_file.read_text(encoding="utf-8").strip()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--skillstore", required=True, type=Path)
    p.add_argument("--transport", choices=["stdio", "http", "both"], default="both")
    args = p.parse_args()
    native = str(args.skillstore.resolve(strict=True))
    with tempfile.TemporaryDirectory(prefix="skillstore-mcp-sdk-fixture-") as folder:
        base = Path(folder).resolve()
        # The Python oracle is independent; the native listener never opens its state.
        store = LocalStore.init(base / "python-oracle", ["reviewer"])
        skill = {"SKILL.md": (("---\nname: mcp-fixture\ndescription: Real client fixture.\n"
                            "metadata:\n"
                            "  decimal: !!int ' 1_000 '\n"
                            "  negative: !!int '-1_000'\n"
                            "  hex: !!int '0x_FF'\n"
                            "  octal: !!int '0o_77'\n"
                            "  unsigned_max: 18446744073709551615\n"
                            "  quoted_above: '18446744073709551616'\n"
                            "  plain_separator: 1_000\n"
                            "  tagged_float: !!float ' 1_250.5 '\n"
                            "  tagged_duration: !!float '-0:12.5'\n"
                            "  plain_duration: 0:12.5\n"
                            "  localized_count: !!int '١_٢٣٤'\n"
                            "  localized_float: !!float '١٢٥.٥'\n"
                            "  plain_localized: ١٢٣\n"
                            "  ordered: !!omap [{first: 1}, {second: 2}]\n"
                            "  pairs: !!pairs [{mode: quick}, {mode: full}, {7: true}]\n"
                            "---\nBody\n").encode("utf-8"), False),
                 "assets/.json": (b'{"fixture":true}', False),
                 "assets/app.webmanifest": (b'{"name":"Fixture"}', False),
                 "assets/example.wasm": (b"\x00asm\x01\x00\x00\x00", False)}
        skill.update({path: (content, False) for path, (_, content, _) in MEDIA_FIXTURES.items()})
        store.submit(package.pack(skill), "1.0.0", make_actor("author"))
        expected = store.review("mcp-fixture", "1.0.0", "approve", make_actor("reviewer"))
        root, reviewed, token = seed_native(native, base, skill)
        for field in ("name", "version", "status", "digest"):
            assert reviewed[field] == expected[field], field
        if args.transport in ("stdio", "both"):
            asyncio.run(stdio(native, root, base / "target", reviewed))
            print("PASS: official Python MCP client completed the native stdio lifecycle")
        if args.transport in ("http", "both"):
            with serve_http(native, root) as url:
                asyncio.run(http(url, token, store, reviewed))
            print("PASS: official Python MCP client negotiated authenticated native Streamable HTTP and read a binary resource")


if __name__ == "__main__":
    main()
