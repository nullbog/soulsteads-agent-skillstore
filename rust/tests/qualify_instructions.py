#!/usr/bin/env python3
"""Check exact instruction reads against an installed Skillstore registry."""
import argparse
import base64
from io import BytesIO
from pathlib import Path
import subprocess
import tarfile
import tempfile

from qualify_auto_sync import rpc, rpc_response, seed_registry, serve


def archive(name, body):
    source = f"---\r\nname: {name}\r\ndescription: Synthetic reviewed instructions\r\n---\r\n{body}\r\n".encode()
    buffer = BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as output:
        item = tarfile.TarInfo("SKILL.md")
        item.size = len(source)
        item.mode = 0o644
        output.addfile(item, BytesIO(source))
    return base64.b64encode(buffer.getvalue()).decode(), source


def qualify(binary, scratch):
    root, owner, reviewer = seed_registry(binary, scratch)
    reader = scratch / "reader.token"
    operator = scratch / "operator.token"
    for path, extra in ((reader, []), (operator, ["--tracked-operator"])):
        subprocess.run([binary, "--store", root, "token", path.stem, *extra, "--token-file", path],
                       stdout=subprocess.DEVNULL, check=True, timeout=10)
    public_name, private_name, version = "catalog-instructions", "private-instructions", "1.0.0"
    reviewed_bundle, reviewed_bytes = archive(public_name, "## Exact café\r\n\r\n- Keep the checked label.")
    pending_bundle, _ = archive(public_name, "# Unreleased marker")
    private_bundle, private_bytes = archive(private_name, "# First review ✓\r\n\r\n<b>Literal markup</b>")
    latest_bundle, _ = archive(private_name, "# Unsubmitted later change")
    with serve(binary, root) as port:
        def expect_error(token, method, status, code, **params):
            observed, body = rpc_response(port, token, method, **params)
            assert observed == status and body["error"] == code, (method, observed, body.get("error"))
            assert "result" not in body and "text" not in body
            return body

        rpc(port, owner, "submit", package_b64=reviewed_bundle, version=version)
        published = rpc(port, reviewer, "review", name=public_name, version=version, decision="approve", note="Fixture approval")
        draft = rpc(port, owner, "submit", package_b64=pending_bundle, version="2.0.0")
        rpc(port, owner, "tracked_save", package_b64=private_bundle, expected_revision=0)
        ticket = rpc(port, owner, "tracked_submit", name=private_name, revision=1, version=version)
        rpc(port, owner, "tracked_save", package_b64=latest_bundle, expected_revision=1)
        public = {key: published[key] for key in ("name", "version", "digest")}
        private = {key: ticket[key] for key in ("id", "digest")}
        assert rpc(port, reader, "skill_instructions", **public) == {**public, "text": reviewed_bytes.decode()}
        assert rpc(port, reviewer, "tracked_review_instructions", **private) == {
            **private, "name": private_name, "version": version, "revision": 1, "text": private_bytes.decode()}
        expect_error(None, "skill_instructions", 403, "permission_denied", **public)
        for token in (None, owner, reader, operator):
            expect_error(token, "tracked_review_instructions", 403, "permission_denied", id="invalid", digest="malformed")
            expect_error(token, "tracked_review_instructions", 403, "permission_denied", **private)
        expect_error(reader, "skill_instructions", 409, "not_reviewed",
                     **{key: draft[key] for key in ("name", "version", "digest")})
        expect_error(reader, "skill_instructions", 409, "conflict", **{**public, "digest": "sha256:" + "0" * 64})
        expect_error(reviewer, "tracked_review_instructions", 409, "conflict", **{**private, "digest": "sha256:" + "0" * 64})
        expect_error(reader, "skill_instructions", 400, "usage_error", **{**public, "digest": "sha256:" + "A" * 64})
        expect_error(reviewer, "tracked_review_instructions", 400, "usage_error", **{**private, "digest": None})
        release_path = root / "skills" / public_name / "versions" / version / "package" / "SKILL.md"
        release_path.write_bytes(reviewed_bytes + b"unexpected fixture bytes")
        error = expect_error(reader, "skill_instructions", 500, "integrity_error", **public)
        assert error["message"] == "the selected release package failed verification"
        release_path.write_bytes(reviewed_bytes)
        rpc(port, reviewer, "withdraw", name=public_name, version=version, reason="Fixture withdrawal")
        expect_error(reader, "skill_instructions", 409, "not_reviewed", **public)
        assert rpc(port, reviewer, "tracked_review_instructions", **private)["text"] == private_bytes.decode()
    print("PASS: reviewed and private instruction reads preserve exact UTF-8 bytes and enforce visibility and digest")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--skillstore", required=True, type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="skillstore-instructions-") as directory:
        qualify(args.skillstore.resolve(strict=True), Path(directory).resolve())


if __name__ == "__main__":
    main()
