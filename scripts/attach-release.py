#!/usr/bin/env python3
"""Attach a verified asset collection to one exact GitHub draft."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import quote
from urllib.request import HTTPRedirectHandler, Request, build_opener

NAME = re.compile(r"[A-Za-z0-9_.+~-]+")
DIGEST = re.compile(r"[0-9a-f]{64}")


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def collection(directory):
    manifest = directory / "SHA256SUMS"
    require(manifest.is_file() and not manifest.is_symlink(), "checksum manifest is missing")
    assets = {}
    for line in manifest.read_text().splitlines():
        expected, separator, name = line.partition("  ")
        require(separator and NAME.fullmatch(name) and DIGEST.fullmatch(expected)
                and name not in assets and name != manifest.name, "invalid checksum manifest")
        path = directory / name
        require(path.is_file() and not path.is_symlink() and digest(path) == expected,
                f"local checksum mismatch: {name}")
        assets[name] = "sha256:" + expected
    require(bool(assets), "empty asset collection")
    assets[manifest.name] = "sha256:" + digest(manifest)
    require(set(assets) == {path.name for path in directory.iterdir()}, "unexpected local asset")
    return assets


def attach(api, directory, channel, tag):
    expected = collection(directory)
    release_id = api.lookup(tag)
    require(type(release_id) is int and release_id > 0, "invalid numeric release ID")

    def inventory():
        release = api.release(release_id)
        require(type(release.get("id")) is int and release["id"] == release_id
                and release.get("tag_name") == tag and release.get("draft") is True
                and release.get("prerelease") is (channel == "rust"), "release is not the selected draft")
        present = set()
        for asset in api.assets(release_id):
            name = asset.get("name")
            require(isinstance(name, str) and name in expected and name not in present
                    and asset.get("state") == "uploaded" and asset.get("digest") == expected[name],
                    "draft has an unexpected, incomplete or conflicting asset")
            present.add(name)
        return present

    # Check every existing asset before sending any bytes.
    present = inventory()
    for name, checksum in expected.items():
        if name in present:
            continue
        path = directory / name
        require(not path.is_symlink() and "sha256:" + digest(path) == checksum, "asset changed during attachment")
        try:
            api.upload(release_id, path)
        except (OSError, RuntimeError):
            # The request can fail after GitHub committed it. Reconcile before
            # deciding whether another job should retry; never overwrite.
            present = inventory()
            require(name in present, f"upload not confirmed for {name}; rerun after inspecting the draft")
        else:
            present = inventory()
            require(name in present, f"uploaded asset was not verified: {name}")
    require(inventory() == set(expected), "draft does not contain exactly the verified collection")


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, request, file, code, message, headers, url):
        return None


class GitHub:
    def __init__(self, repository):
        require(re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository), "invalid repository")
        self.releases = f"repos/{repository}/releases"

    @staticmethod
    def get(path, *options):
        return json.loads(subprocess.check_output(["gh", "api", *options, path]))

    def lookup(self, tag):
        pages = self.get(self.releases + "?per_page=100", "--paginate", "--slurp")
        matches = [release["id"] for page in pages for release in page if release.get("tag_name") == tag]
        require(len(matches) == 1, "expected exactly one release matching the tag")
        return matches[0]

    def release(self, release_id):
        return self.get(f"{self.releases}/{release_id}")

    def assets(self, release_id):
        pages = self.get(f"{self.releases}/{release_id}/assets?per_page=100", "--paginate", "--slurp")
        return [asset for page in pages for asset in page]

    def upload(self, release_id, path):
        url = f"https://uploads.github.com/{self.releases}/{release_id}/assets?name={quote(path.name, safe='')}"
        with path.open("rb") as stream:
            request = Request(url, data=stream, method="POST", headers={
                "Authorization": "Bearer " + os.environ["GH_TOKEN"],
                "Content-Type": "application/octet-stream",
                "Content-Length": str(path.stat().st_size),
                "User-Agent": "skillstore-release",
            })
            with build_opener(NoRedirect()).open(request, timeout=180) as response:
                require(response.status == 201, "unexpected asset upload status")


if __name__ == "__main__":
    channel, tag, directory = sys.argv[1:]
    pattern = {"stable": r"v\d+\.\d+\.\d+", "rust": r"rust-v\d+\.\d+\.\d+-beta\.\d+"}
    require(channel in pattern and re.fullmatch(pattern[channel], tag), "invalid channel tag")
    attach(GitHub(os.environ["GITHUB_REPOSITORY"]), Path(directory), channel, tag)
