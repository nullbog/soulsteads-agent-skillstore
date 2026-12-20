"""One-shot, stdlib-only client of Skillstore's private tracked registry API."""

from __future__ import annotations

import base64
from contextlib import contextmanager, suppress
import fcntl
import hashlib
from http.client import HTTPException
import io
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import ssl
import stat
import subprocess
import sys
import tarfile
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit, urlunsplit
from urllib.request import HTTPRedirectHandler, HTTPSHandler, ProxyHandler, Request, build_opener


NAME = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*")
CATEGORY = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}")
OWNER = re.compile(r"[A-Za-z0-9._:@-]{1,128}")
VERSION = re.compile(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}(?:-([A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*))?")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
TICKET = re.compile(r"[0-9a-f]{32}")
FILE_ID = re.compile(r"(?:0|[1-9][0-9]{0,19})")
DIRECTORY = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
READ_FILE = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
MAX_METADATA = 1024 * 1024
# The registry may return 200 descriptions of 1024 characters, up to 12 JSON bytes per character.
MAX_HISTORY_RESPONSE = 3 * 1024 * 1024
MAX_FILE = 5 * 1024 * 1024
MAX_PACKAGE = 20 * 1024 * 1024
MAX_ENTRIES = 500
MAX_REVISION = 2**53 - 2
MAX_SAVE_CANDIDATES = 8
MAX_SKILLS = 32
MAX_DISCOVERY_ENTRIES = 128
MAX_GENERATED_REVIEWS = 8
STATE_FILENAME = "state.json"


class SyncError(Exception):
    """A sanitized operator-facing status, never external or package text."""


class JournalWriteError(SyncError):
    """Stop the entire pass when a journal write could not be confirmed."""


def text_matches(pattern, value):
    return isinstance(value, str) and pattern.fullmatch(value) is not None


def valid_version(value):
    if not isinstance(value, str) or len(value) > 128:
        return False
    match = VERSION.fullmatch(value)
    if not match:
        return False
    return not any(part.isdigit() and len(part) > 1 and part.startswith("0")
                   for part in (match[1] or "").split("."))


def valid_revision(value):
    return type(value) is int and 0 <= value <= MAX_REVISION


def valid_name(value):
    return isinstance(value, str) and len(value) <= 64 and text_matches(NAME, value)


def valid_relative(value, depth):
    if not isinstance(value, str):
        return False
    parts = value.split("/")
    return len(parts) <= depth and all(text_matches(CATEGORY, part) for part in parts)


def valid_review_prefix(value):
    return (isinstance(value, str) and len(value) <= 111 and "-" in value and
            valid_version(value + "." + str(MAX_REVISION)))


def absolute(value):
    if (not isinstance(value, str) or not value.startswith("/") or
            any(not part or part in (".", "..") for part in value[1:].split("/")) or
            any(ord(character) < 32 for character in value)):
        raise SyncError("invalid-config")
    return Path(value)


def registry_url(value):
    if not isinstance(value, str) or any(ord(character) <= 32 for character in value):
        raise SyncError("invalid-config")
    url = urlsplit(value)
    if (url.scheme not in ("http", "https") or not url.hostname or url.username is not None or
            url.password is not None or "?" in value or "#" in value or "\\" in value):
        raise SyncError("invalid-config")
    port = url.port
    if url.scheme == "http":
        try:
            loopback = ipaddress.ip_address(url.hostname).is_loopback
        except ValueError:
            loopback = url.hostname == "localhost"
        if not loopback:
            raise SyncError("invalid-config")
    host = f"[{url.hostname}]" if ":" in url.hostname else url.hostname
    authority = host if port is None else f"{host}:{port}"
    return urlunsplit((url.scheme, authority, url.path.rstrip("/"), "", ""))


def parse_config(data):
    required = {"schema", "profile", "scope", "root", "state_dir", "registry", "owner",
                "token_file", "executable", "skills"}
    if (not isinstance(data, dict) or not required <= data.keys() <= required | {"discovery", "prepare", "resume"} or
            type(data["schema"]) is not int or data["schema"] != 1):
        raise SyncError("invalid-config")
    profile, root, state, token, executable = (
        absolute(data[key]) for key in ("profile", "root", "state_dir", "token_file", "executable")
    )
    scope = data["scope"]
    if (scope not in ("hermes-profile", "openclaw-profile", "openclaw-workspace") or
            (scope != "openclaw-workspace" and root != profile) or
            state != profile / "skillstore-sync" or state.is_relative_to(root / "skills") or
            token.is_relative_to(root / "skills") or token.is_relative_to(state) or
            executable.is_relative_to(root / "skills") or executable.is_relative_to(state) or
            not text_matches(OWNER, data["owner"])):
        raise SyncError("invalid-config")
    discovery = data.get("discovery")
    prepare = data.get("prepare", False)
    if (type(prepare) is not bool or (prepare and discovery is None) or
            ("discovery" in data and (not isinstance(discovery, dict) or
             not {"directory"} <= discovery.keys() <= {"directory", "review_prefix"} or
             not valid_relative(discovery["directory"], 7) or
             ("review_prefix" in discovery and not valid_review_prefix(discovery["review_prefix"]))))):
        raise SyncError("invalid-config")
    if "resume" in data:
        resume = data["resume"]
        if (prepare or not isinstance(resume, dict) or
                resume.keys() != {"name", "previous_revision", "source_revision", "revision", "digest"} or
                not valid_name(resume["name"]) or not text_matches(DIGEST, resume["digest"]) or
                not all(valid_revision(resume[key]) for key in ("previous_revision", "source_revision", "revision")) or
                not 0 < resume["source_revision"] < resume["previous_revision"] == resume["revision"] - 1):
            raise SyncError("invalid-config")
    skills = data["skills"]
    if not isinstance(skills, dict) or len(skills) > MAX_SKILLS or (not skills and discovery is None):
        raise SyncError("invalid-config")
    for name, policy in skills.items():
        if not valid_name(name) or not isinstance(policy, dict):
            raise SyncError("invalid-config")
        location = policy.get("path", name)
        if (set(policy) - {"expected_revision", "review_version", "review_prefix", "path"} or
                not valid_revision(policy.get("expected_revision")) or
                not valid_relative(location, 8) or location.rsplit("/", 1)[-1] != name or
                ("review_version" in policy and not valid_version(policy["review_version"])) or
                ("review_prefix" in policy and ("review_version" in policy or
                                                not valid_review_prefix(policy["review_prefix"])))):
            raise SyncError("invalid-config")
    return {**data, "profile": profile, "root": root, "state_dir": state,
            "token_file": token, "executable": executable, "registry": registry_url(data["registry"])}


@contextmanager
def open_directory(path):
    fd = os.open("/", DIRECTORY)
    try:
        for part in path.parts[1:]:
            child = os.open(part, DIRECTORY, dir_fd=fd)
            os.close(fd)
            fd = child
        yield fd
    finally:
        os.close(fd)


def short_read(directory, name, limit, *, private=False):
    fd = os.open(name, READ_FILE, dir_fd=directory)
    with os.fdopen(fd, "rb") as stream:
        before = os.fstat(fd)
        if (not stat.S_ISREG(before.st_mode) or before.st_nlink != 1 or before.st_size > limit or
                (private and (before.st_uid != os.geteuid() or stat.S_IMODE(before.st_mode) not in (0o400, 0o600)))):
            raise SyncError("unsafe-file")
        data = stream.read(limit + 1)
        after = os.fstat(fd)
        if len(data) > limit or file_stamp(before) != file_stamp(after):
            raise SyncError("unstable-file")
        return data, bool(before.st_mode & 0o111)


def file_stamp(info):
    return (info.st_dev, info.st_ino, info.st_mode, info.st_nlink, info.st_size,
            info.st_mtime_ns, info.st_ctime_ns)


@contextmanager
def locked_state(path, *, create=True):
    with open_directory(path.parent) as parent:
        if create:
            try:
                os.mkdir(path.name, mode=0o700, dir_fd=parent)
            except FileExistsError:
                pass
            else:
                os.fsync(parent)
        try:
            fd = os.open(path.name, DIRECTORY, dir_fd=parent)
        except FileNotFoundError:
            raise SyncError("resume-not-enrolled") from None
        try:
            info = os.fstat(fd)
            if info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700:
                raise SyncError("unsafe-state")
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise SyncError("busy") from None
            yield fd
        finally:
            os.close(fd)


def persist(directory, state):
    content = json.dumps(state, sort_keys=True, separators=(",", ":")).encode()
    if len(content) > MAX_METADATA:
        raise SyncError("state-limit")
    temporary = "state-" + secrets.token_hex(12)
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                 0o600, dir_fd=directory)
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, STATE_FILENAME, src_dir_fd=directory, dst_dir_fd=directory)
        os.fsync(directory)
    finally:
        with suppress(FileNotFoundError):
            os.unlink(temporary, dir_fd=directory)


def valid_intent(value, revision):
    required = {"revision", "digest", "version"}
    if (not isinstance(value, dict) or not required <= value.keys() <= required | {"review_prefix"} or
            not valid_revision(value.get("revision")) or
            value["revision"] != revision or not text_matches(DIGEST, value.get("digest"))):
        return False
    version = value.get("version")
    if "review_prefix" in value:
        prefix = value["review_prefix"]
        return valid_review_prefix(prefix) and version == f"{prefix}.{revision}"
    return version is None or valid_version(version)


def valid_review(version, review, revision):
    required = {"revision", "digest", "ticket"}
    return (valid_version(version) and isinstance(review, dict) and
            required <= review.keys() <= required | {"review_prefix"} and
            valid_revision(review.get("revision")) and 0 < review["revision"] <= revision and
            text_matches(DIGEST, review.get("digest")) and
            (review["ticket"] is None or text_matches(TICKET, review["ticket"])) and
            ("review_prefix" not in review or (review["ticket"] is None and
                valid_review_prefix(review["review_prefix"]) and version == f"{review['review_prefix']}.{review['revision']}")))


def valid_entry(entry):
    required = {"initial_revision", "revision", "digest", "save", "reviews"}
    if (not isinstance(entry, dict) or not required <= entry.keys() <= required | {"save_alternates"} or
            not valid_revision(entry.get("initial_revision"))):
        return False
    revision, digest = entry.get("revision"), entry.get("digest")
    if not valid_revision(revision) or revision < entry["initial_revision"]:
        return False
    if digest is None and revision != entry["initial_revision"]:
        return False
    if digest is not None and (not revision or not text_matches(DIGEST, digest)):
        return False
    save, reviews = entry["save"], entry["reviews"]
    alternates = entry.get("save_alternates", [])
    if (not isinstance(reviews, dict) or not isinstance(alternates, list) or
            ("save_alternates" in entry and (save is None or not 1 <= len(alternates) < MAX_SAVE_CANDIDATES)) or
            not all(valid_review(version, review, revision) for version, review in reviews.items()) or
            sum("review_prefix" in review for review in reviews.values()) > MAX_GENERATED_REVIEWS):
        return False
    candidates = ([] if save is None else [save]) + alternates
    return (all(valid_intent(candidate, revision + 1) and candidate["version"] not in reviews
                for candidate in candidates) and
            len({candidate["digest"] for candidate in candidates}) == len(candidates))


def valid_discovery(ledger, skills):
    if (not isinstance(ledger, dict) or ledger.keys() != {"directory", "identity", "baseline", "enrolled"} or
            not valid_relative(ledger["directory"], 7) or not isinstance(ledger["identity"], list) or
            len(ledger["identity"]) != 2 or
            not all(text_matches(FILE_ID, part) for part in ledger["identity"])):
        return False
    baseline, enrolled = ledger["baseline"], ledger["enrolled"]
    for names, limit in ((baseline, MAX_DISCOVERY_ENTRIES), (enrolled, MAX_SKILLS)):
        if (not isinstance(names, list) or len(names) > limit or
                not all(valid_name(name) for name in names) or sorted(set(names)) != names):
            return False
    return (not set(enrolled).intersection(baseline) and set(enrolled) <= skills.keys() and
            all(skills[name]["initial_revision"] == 0 for name in enrolled))


def journal_schema(state):
    entries = state["skills"].values()
    if "discovery" in state:
        return 3
    for entry in entries:
        intents = (entry["save"], *entry.get("save_alternates", ()), *entry["reviews"].values())
        if any(intent is not None and "review_prefix" in intent for intent in intents):
            return 3
    return 2 if any("save_alternates" in entry for entry in entries) else 1


def load_state(fd, config):
    binding = {key: str(config[key]) for key in ("profile", "scope", "root", "registry", "owner")}
    try:
        content, _ = short_read(fd, STATE_FILENAME, MAX_METADATA, private=True)
    except FileNotFoundError:
        return {"schema": 1, "binding": binding, "skills": {}}
    state = json.loads(content)
    required = {"schema", "binding", "skills"}
    if (not isinstance(state, dict) or not required <= state.keys() <= required | {"discovery"} or
            type(state["schema"]) is not int or
            state.get("binding") != binding or
            not isinstance(state.get("skills"), dict) or
            any(not valid_name(name) or not valid_entry(entry) for name, entry in state["skills"].items()) or
            ("discovery" in state and not valid_discovery(state["discovery"], state["skills"])) or
            state["schema"] != journal_schema(state)):
        raise SyncError("state-mismatch")
    return state


def discovery_directory(config, ledger=None):
    discovery = config.get("discovery")
    selector = ledger["directory"] if discovery is None else discovery["directory"]
    if ledger is not None and selector != ledger["directory"]:
        raise SyncError("discovery-directory-changed")
    return config["root"] / "skills" / selector


def discovery_identity(fd, ledger):
    info = os.fstat(fd)
    if info.st_uid != os.geteuid() or info.st_mode & 0o022:
        raise SyncError("discovery-directory-unavailable")
    identity = [str(info.st_dev), str(info.st_ino)]
    if ledger is not None and identity != ledger["identity"]:
        raise SyncError("discovery-directory-changed")
    return identity


def verify_discovery_directory(config, ledger):
    try:
        with open_directory(discovery_directory(config, ledger)) as fd:
            discovery_identity(fd, ledger)
    except OSError:
        raise SyncError("discovery-directory-unavailable") from None


def discover(config, state, commit, *, prepare=False):
    ledger = state.get("discovery")
    names = []
    try:
        with open_directory(discovery_directory(config, ledger)) as fd:
            identity = discovery_identity(fd, ledger)
            if not prepare or ledger is None:
                before = file_stamp(os.fstat(fd))
                with os.scandir(fd) as listing:
                    for count, item in enumerate(listing, start=1):
                        if count > MAX_DISCOVERY_ENTRIES:
                            raise SyncError("discovery-directory-limit")
                        if valid_name(item.name) and (ledger is None or item.is_dir(follow_symlinks=False)):
                            names.append(item.name)
                if file_stamp(os.fstat(fd)) != before:
                    raise SyncError("unstable-file")
    except OSError:
        raise SyncError("discovery-directory-unavailable") from None
    selector = config["discovery"]["directory"]
    if ledger is None:
        ledger = {"directory": selector, "identity": identity, "baseline": sorted(names), "enrolled": []}
        state["discovery"] = ledger
        commit()
        names = []
    receipt = {"status": "ready", "directory": selector, "preexisting": len(ledger["baseline"]),
               "enrolled": len(ledger["enrolled"])}
    if prepare:
        return receipt, []
    # Entries already assigned by a named policy keep their original ownership.
    reserved = set(ledger["baseline"]) | (state["skills"].keys() - set(ledger["enrolled"]))
    selected = set(ledger["enrolled"]) | (set(names) - reserved)
    return receipt, sorted(selected - config["skills"].keys())


def clear_interrupted_files(fd):
    # A killed helper may leave owner-only staging files while holding the lock.
    for name in os.listdir(fd):
        if re.fullmatch(r"validate-[0-9a-f]{24}", name):
            info = os.stat(name, dir_fd=fd, follow_symlinks=False)
            if stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid() and stat.S_IMODE(info.st_mode) == 0o700:
                shutil.rmtree(name, dir_fd=fd)
        elif re.fullmatch(r"state-[0-9a-f]{24}", name):
            info = os.stat(name, dir_fd=fd, follow_symlinks=False)
            if (stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid() and
                    stat.S_IMODE(info.st_mode) == 0o600 and info.st_nlink == 1):
                os.unlink(name, dir_fd=fd)


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, request, fp, code, message, headers, new_url):
        return None


class Registry:
    def __init__(self, config):
        path = config["token_file"]
        with open_directory(path.parent) as directory:
            value, _ = short_read(directory, path.name, 4096, private=True)
        token = value.rstrip(b"\n")
        if value not in (token, token + b"\n") or re.fullmatch(rb"[!-~]+", token) is None:
            raise SyncError("invalid-credential")
        self.url = config["registry"] + "/v1/rpc"
        self.owner = config["owner"]
        self.headers = {"Content-Type": "application/json", "Authorization": "Bearer " + token.decode("ascii")}
        handlers = [ProxyHandler({}), NoRedirect()]
        if self.url.startswith("https://"):
            # Use the same trust policy as the installed registry client without requiring its package.
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            context.hostname_checks_common_name = False
            try:
                if bundle := os.environ.get("SSL_CERT_FILE"):
                    if not Path(bundle).is_absolute():
                        raise SyncError("registry-unavailable")
                    context.load_verify_locations(cafile=bundle)
                else:
                    context.load_default_certs(ssl.Purpose.SERVER_AUTH)
            except (OSError, ValueError):
                raise SyncError("registry-unavailable") from None
            handlers.append(HTTPSHandler(context=context))
        self.opener = build_opener(*handlers)

    def call(self, method, **params):
        body = json.dumps({"method": "tracked_" + method, "params": params}).encode()
        request = Request(self.url, body, self.headers)
        limit = MAX_HISTORY_RESPONSE if method == "history" else MAX_METADATA
        try:
            with self.opener.open(request, timeout=4) as response:
                data = response.read(limit + 1)
            if len(data) > limit:
                raise SyncError("invalid-registry-receipt")
            receipt = json.loads(data)
        except HTTPError as exc:
            status = {
                400: "invalid-registry-request", 401: "permission-denied", 403: "permission-denied",
                409: "conflict", 422: "validation-rejected",
            }.get(exc.code, "registry-unavailable")
            with exc:
                if method == "submit" and params.get("guard_version") is True and exc.code in (400, 409):
                    try:
                        error = json.loads(exc.read(4097))
                    except (HTTPException, OSError, ValueError):
                        error = None
                    if isinstance(error, dict) and error.get("ok") is False:
                        if (exc.code == 409 and error.get("error") == "conflict" and
                                error.get("reason") == "review-version-conflict"):
                            status = "review-version-conflict"
                        if (exc.code == 400 and error.get("error") == "usage_error" and error.get("message") in (
                                "unknown parameters for tracked_submit",
                                'unknown parameters for tracked_submit: ["guard_version"]')):
                            status = "review-guard-unsupported"
            raise SyncError(status) from None
        except (HTTPException, URLError, OSError, ValueError):
            raise SyncError("registry-unavailable") from None
        if not isinstance(receipt, dict) or receipt.get("ok") is not True or "result" not in receipt:
            raise SyncError("invalid-registry-receipt")
        return receipt["result"]

    def history(self, name, *, before_revision=None):
        selector = {} if before_revision is None else {"before_revision": before_revision}
        rows = self.call("history", owner=self.owner, name=name, **selector)
        previous = before_revision if before_revision is not None else MAX_REVISION + 1
        if not isinstance(rows, list) or len(rows) > 200:
            raise SyncError("invalid-registry-receipt")
        for row in rows:
            if (not isinstance(row, dict) or row.get("owner") != self.owner or row.get("name") != name or
                    not valid_revision(row.get("revision")) or not 0 < row["revision"] < previous or
                    not text_matches(DIGEST, row.get("digest"))):
                raise SyncError("invalid-registry-receipt")
            previous = row["revision"]
        return rows

    def require_agent(self):
        if self.call("access") != {"own": True, "operate": False, "review": False}:
            raise SyncError("permission-denied")


def cli(config, operation, *args):
    # This is a local validation/status call. The registry token stays in this process.
    env = {key: os.environ[key] for key in ("PATH", "HOME", "LANG", "LC_ALL") if key in os.environ}
    try:
        result = subprocess.run([config["executable"], operation, *args], env=env,
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, timeout=5, check=False)
        if result.returncode:
            raise SyncError("invalid-skill" if operation == "validate" and result.returncode == 2
                            else "local-check-failed")
        return json.loads(result.stdout)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        raise SyncError("local-check-failed") from None


def managed_install(config, target, name):
    status = cli(config, "status", "--target", str(target), "--no-recover")
    if (not isinstance(status, dict) or status.get("target") != str(target) or
            not isinstance(status.get("installed"), list) or
            any(not isinstance(item, dict) or not isinstance(item.get("name"), str)
                for item in status["installed"])):
        raise SyncError("local-check-failed")
    return any(item["name"] == name for item in status["installed"])


def hermes_hub_install(config, relative):
    if config["scope"] != "hermes-profile":
        return False
    skills = config["root"] / "skills"
    try:
        with open_directory(skills / ".hub") as fd:
            raw, _ = short_read(fd, "lock.json", MAX_METADATA)
    except FileNotFoundError:
        return False
    try:
        lock = json.loads(raw)
    except ValueError:
        raise SyncError("local-check-failed") from None
    if not isinstance(lock, dict) or not isinstance(lock.get("installed"), dict):
        raise SyncError("local-check-failed")
    selected = skills / relative
    for key, entry in lock["installed"].items():
        if not isinstance(entry, dict):
            raise SyncError("local-check-failed")
        if key == selected.name:
            return True
        source = entry.get("install_path")
        if isinstance(source, str) and source and ".." not in Path(source).parts:
            if selected.is_relative_to(skills / source):
                return True
    return False


def skill_parent(config, relative):
    if hermes_hub_install(config, relative):
        raise SyncError("managed-install")
    directory = config["root"] / "skills"
    for part in relative.split("/"):
        if managed_install(config, directory, part):
            raise SyncError("managed-install")
        directory /= part
        try:
            with open_directory(directory) as fd:
                try:
                    os.stat(".clawhub", dir_fd=fd, follow_symlinks=False)
                except FileNotFoundError:
                    pass
                else:
                    raise SyncError("managed-install")
        except FileNotFoundError:
            raise SyncError("missing") from None
    return directory.parent


def capture(target, name):
    files = {}
    total = entries = 0

    def collect(directory, prefix, depth):
        nonlocal total, entries
        before = file_stamp(os.fstat(directory))
        if depth > 32:
            raise SyncError("invalid-skill")
        with os.scandir(directory) as listing:
            for item in listing:
                entries += 1
                if (entries > MAX_ENTRIES or item.name.startswith(".") or "\\" in item.name or
                        any(ord(character) < 32 for character in item.name)):
                    raise SyncError("invalid-skill")
                relative = prefix + item.name
                if item.is_dir(follow_symlinks=False):
                    if item.name == "__pycache__":
                        continue
                    child = os.open(item.name, DIRECTORY, dir_fd=directory)
                    try:
                        collect(child, relative + "/", depth + 1)
                    finally:
                        os.close(child)
                else:
                    content, executable = short_read(directory, item.name, MAX_FILE)
                    if item.name.endswith(".pyc"):
                        continue
                    total += len(content)
                    if total > MAX_PACKAGE:
                        raise SyncError("invalid-skill")
                    files[relative] = content, executable
        if file_stamp(os.fstat(directory)) != before:
            raise SyncError("unstable-file")

    try:
        with open_directory(target / name) as directory:
            collect(directory, "", 0)
    except FileNotFoundError:
        raise SyncError("missing") from None
    if "SKILL.md" not in files:
        raise SyncError("invalid-skill")
    return files


def digest_files(files):
    digest = hashlib.sha256()
    for name, (content, executable) in sorted(files.items()):
        mode = "755" if executable else "644"
        digest.update(f"{mode} {hashlib.sha256(content).hexdigest()} {name}\n".encode())
    return "sha256:" + digest.hexdigest()


def validate_snapshot(config, name, files, state_fd):
    # Validate immutable bytes. The CLI cannot read from the live tree.
    stage_name = "validate-" + secrets.token_hex(12)
    os.mkdir(stage_name, mode=0o700, dir_fd=state_fd)
    directory = config["state_dir"] / stage_name
    try:
        with open_directory(directory) as stage_fd:
            if not os.path.samestat(os.fstat(stage_fd),
                                    os.stat(stage_name, dir_fd=state_fd, follow_symlinks=False)):
                raise SyncError("unsafe-state")
        for relative, (content, executable) in files.items():
            output = directory / relative
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_bytes(content)
            if executable:
                output.chmod(0o700)
        report = cli(config, "validate", directory)
    finally:
        shutil.rmtree(stage_name, dir_fd=state_fd)
    if not isinstance(report, dict) or report.get("ok") is not True or report.get("name") != name:
        raise SyncError("invalid-skill")


def validate_and_pack(config, name, files, state_fd):
    validate_snapshot(config, name, files, state_fd)
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w:gz") as bundle:
        for relative, (content, executable) in sorted(files.items()):
            info = tarfile.TarInfo(relative)
            info.size = len(content)
            info.mode = 0o755 if executable else 0o644
            bundle.addfile(info, io.BytesIO(content))
    return base64.b64encode(data.getvalue()).decode("ascii")


def matching_revision(row, intent, registry, name):
    return (isinstance(row, dict) and row.get("owner") == registry.owner and
            row.get("name") == name and row.get("saved_by") == registry.owner and
            row.get("revision") == intent["revision"] and row.get("digest") == intent["digest"])


def acknowledge_save(entry, intent):
    entry.update(revision=intent["revision"], digest=intent["digest"], save=None)
    entry.pop("save_alternates", None)
    if intent["version"] is not None:
        receipt = {"revision": intent["revision"], "digest": intent["digest"], "ticket": None}
        if "review_prefix" in intent:
            receipt["review_prefix"] = intent["review_prefix"]
        entry["reviews"][intent["version"]] = receipt


def reconcile_review(entry, policy, registry, name, commit):
    reviews = entry["reviews"]
    prefix = policy.get("review_prefix")
    if prefix is None:
        version = policy.get("review_version")
        intent = reviews.get(version)
        if intent is not None and "review_prefix" in intent:
            return None
    else:
        version, intent = min(((version, review) for version, review in reviews.items()
                               if review.get("review_prefix") == prefix),
                              key=lambda pair: pair[1]["revision"], default=(None, None))
    if intent is None or intent["ticket"] is not None:
        return None
    return submit_review(entry, registry, name, commit, version, intent)


def submit_review(entry, registry, name, commit, version, intent):
    history = registry.history(name, before_revision=intent["revision"] + 1)
    if not history or not matching_revision(history[0], intent, registry, name):
        raise SyncError("invalid-registry-receipt")
    # This tuple is the native API's idempotency key. The registry returns the same
    # receipt whether it needs to create a pending ticket or already decided it.
    try:
        ticket = registry.call("submit", owner=registry.owner, name=name, guard_version=True,
                               revision=intent["revision"], version=version)
    except SyncError as error:
        status = str(error)
        if status not in ("review-version-conflict", "review-guard-unsupported"):
            raise
        if status == "review-version-conflict":
            # Exact tuple lookup precedes this permanent conflict. No ticket
            # exists for this intent, and the other binding cannot be removed.
            del entry["reviews"][version]
            commit()
        return {"status": status, "review_revision": intent["revision"], "review_version": version}
    if (not isinstance(ticket, dict) or ticket.get("owner") != registry.owner or ticket.get("name") != name or
            ticket.get("revision") != intent["revision"] or ticket.get("digest") != intent["digest"] or
            ticket.get("version") != version or ticket.get("submitted_by") != registry.owner or
            ticket.get("submitted_kind") != "agent" or not text_matches(TICKET, ticket.get("id")) or
            ticket.get("status") not in ("pending", "reviewed", "rejected")):
        raise SyncError("invalid-registry-receipt")
    if "review_prefix" not in intent:
        intent["ticket"] = ticket["id"]
    else:
        # An acknowledged generated version is unique to an already saved
        # revision. Only unresolved generated intents need durable retention.
        del entry["reviews"][version]
    commit()
    return {"status": "submitted", "revision": intent["revision"], "ticket": ticket["id"],
            "review_status": ticket["status"]}


def reconcile_skill(config, registry, name, policy, entry, commit, state_fd, discovery=None):
    if policy["expected_revision"] != entry["initial_revision"]:
        raise SyncError("baseline-changed")
    reviewed = reconcile_review(entry, policy, registry, name, commit)
    if reviewed is not None and reviewed["status"] == "submitted":
        return reviewed
    history = registry.history(name)
    head = history[0] if history else None
    head_revision = head["revision"] if head else 0
    pending = entry["save"]
    candidates = [] if pending is None else [pending, *entry.get("save_alternates", [])]
    if pending is not None and head_revision >= pending["revision"]:
        saved = next((row for row in history if row["revision"] == pending["revision"]), None)
        if saved is None:
            rows = registry.history(name, before_revision=pending["revision"] + 1)
            saved = rows[0] if rows else None
        winner = next((intent for intent in candidates if matching_revision(saved, intent, registry, name)), None)
        if winner is None:
            raise SyncError("remote-drift")
        acknowledge_save(entry, winner)
        candidates = []
        commit()
        if reviewed is None:
            reviewed = reconcile_review(entry, policy, registry, name, commit)
        if reviewed is not None and reviewed["status"] == "submitted":
            return reviewed
    if (head_revision != entry["revision"] or
            (head and entry["digest"] is not None and head["digest"] != entry["digest"])):
        raise SyncError("remote-drift")
    relative = policy.get("path", name)
    target = skill_parent(config, relative)
    files = capture(target, name)
    digest = digest_files(files)
    if head and digest == head["digest"]:
        if entry["digest"] is None:
            entry["digest"] = digest
            commit()
        return {**(reviewed or {"status": "unchanged"}), "revision": head_revision}
    if head_revision == MAX_REVISION:
        raise SyncError("revision-limit")
    intent = next((candidate for candidate in candidates if candidate["digest"] == digest), None)
    if intent is None and len(candidates) >= MAX_SAVE_CANDIDATES:
        raise SyncError("save-candidates-limit")
    bundle = validate_and_pack(config, name, files, state_fd)
    skill_parent(config, relative)
    if discovery is not None:
        verify_discovery_directory(config, discovery)
    if intent is None:
        version = policy.get("review_version")
        intent = {"revision": head_revision + 1, "digest": digest,
                  "version": None if version in entry["reviews"] else version}
        prefix = policy.get("review_prefix")
        if prefix is not None:
            generated = f"{prefix}.{intent['revision']}"
            if generated in entry["reviews"]:
                # An earlier fixed intent already owns this version in this
                # journal, even when its registry response is still unknown.
                reviewed = reviewed or {"status": "review-version-conflict", "review_revision": intent["revision"],
                                        "review_version": generated}
            else:
                full = sum("review_prefix" in review for review in entry["reviews"].values()) >= MAX_GENERATED_REVIEWS
                unsupported = reviewed is not None and reviewed["status"] == "review-guard-unsupported"
                if full:
                    if unsupported:
                        return {**reviewed, "revision": head_revision}
                    raise SyncError("review-candidates-limit")
                intent.update(version=generated, review_prefix=prefix)
        # History at the old head doesn't prove a previous request was discarded.
        # Keep all prior intents until CAS readback identifies the exact winner.
        if candidates:
            entry.setdefault("save_alternates", []).append(intent)
        else:
            entry["save"] = intent
        commit()
    saved = registry.call("save", owner=registry.owner, expected_revision=head_revision, package_b64=bundle)
    if not matching_revision(saved, intent, registry, name):
        raise SyncError("invalid-registry-receipt")
    acknowledge_save(entry, intent)
    commit()
    if reviewed is None:
        result = reconcile_review(entry, policy, registry, name, commit)
        if result is not None and result["status"] == "submitted":
            return result
        reviewed = result or reviewed
    return {**(reviewed or {"status": "saved"}), "revision": intent["revision"]}


def resume_skill(config, state, commit, state_fd):
    requested = config["resume"]
    name, digest = requested["name"], requested["digest"]
    source_revision, previous = requested["source_revision"], requested["previous_revision"]
    revision = requested["revision"]
    entry = state["skills"].get(name)
    if entry is None:
        raise SyncError("resume-not-enrolled")
    ledger = state.get("discovery")
    discovered = ledger is not None and name in ledger["enrolled"]
    policy = config["skills"].get(name)
    if policy is None:
        if not discovered or "discovery" not in config:
            raise SyncError("resume-not-enrolled")
        policy = {"expected_revision": 0, "path": f"{ledger['directory']}/{name}"}
    relative = policy.get("path", name)
    if discovered:
        if relative != f"{ledger['directory']}/{name}":
            raise SyncError("discovery-path-mismatch")
        verify_discovery_directory(config, ledger)
    if policy["expected_revision"] != entry["initial_revision"]:
        raise SyncError("baseline-changed")
    if any(receipt["ticket"] is None for receipt in entry["reviews"].values()):
        raise SyncError("resume-unresolved-work")
    already_resumed = entry["revision"] == revision and entry["digest"] == digest
    if not already_resumed and (entry["revision"] != previous or entry["digest"] is None):
        raise SyncError("resume-journal-mismatch")
    registry = Registry(config)
    registry.require_agent()
    history = registry.history(name)
    if not history or history[0]["revision"] != revision or history[0]["digest"] != digest:
        raise SyncError("resume-head-mismatch")
    if not already_resumed and (len(history) < 2 or history[1]["revision"] != previous or
                                history[1]["digest"] != entry["digest"]):
        raise SyncError("resume-journal-mismatch")
    source = next((row for row in history if row["revision"] == source_revision), None)
    if source is None:
        older = registry.history(name, before_revision=source_revision + 1)
        source = older[0] if older else None
    if source is None or source["revision"] != source_revision or source["digest"] != digest:
        raise SyncError("resume-source-mismatch")
    if entry["save"] is not None:
        candidates = [entry["save"], *entry.get("save_alternates", [])]
        if any(intent["revision"] != revision or intent["digest"] == digest for intent in candidates):
            raise SyncError("resume-unresolved-work")
    target = skill_parent(config, relative)
    files = capture(target, name)
    if digest_files(files) != digest:
        raise SyncError("resume-local-mismatch")
    validate_snapshot(config, name, files, state_fd)
    head = registry.history(name)
    if not head or head[0] != history[0]:
        raise SyncError("resume-head-mismatch")
    if discovered:
        verify_discovery_directory(config, ledger)
    if digest_files(capture(skill_parent(config, relative), name)) != digest:
        raise SyncError("resume-local-mismatch")
    if not already_resumed:
        # The verified restore now occupies the CAS revision of every pending save.
        entry.update(revision=revision, digest=digest, save=None)
        entry.pop("save_alternates", None)
        commit()
    return {"resume": {"status": "already-resumed" if already_resumed else "resumed",
                       "name": name, "revision": revision, "digest": digest}}


def run(config):
    with locked_state(config["state_dir"], create="resume" not in config) as state_fd:
        state = load_state(state_fd, config)

        def commit():
            state["schema"] = journal_schema(state)
            try:
                persist(state_fd, state)
            except (OSError, SyncError) as error:
                status = str(error) if isinstance(error, SyncError) else "local-check-failed"
                raise JournalWriteError(status) from None

        if "resume" in config:
            return resume_skill(config, state, commit, state_fd)
        clear_interrupted_files(state_fd)
        result = {}
        discovered_names = []
        if "discovery" in config:
            try:
                result["discovery"], discovered_names = discover(config, state, commit, prepare=config.get("prepare", False))
            except JournalWriteError:
                raise
            except SyncError as error:
                result["discovery"] = {"status": str(error)}
        if config.get("prepare"):
            return result

        named = config["skills"]
        ledger = state.get("discovery")
        enrolled = set(ledger["enrolled"]) if ledger else set()
        if discovered_names and len(named.keys() | enrolled) > MAX_SKILLS:
            result["discovery"]["status"] = "discovery-skill-limit"
            discovered_names = []
        policies = dict(named)
        for name in discovered_names:
            policy = {"expected_revision": 0, "path": f"{ledger['directory']}/{name}"}
            if "review_prefix" in config["discovery"]:
                policy["review_prefix"] = config["discovery"]["review_prefix"]
            policies[name] = policy

        statuses = result["skills"] = {}
        registry = Registry(config)
        try:
            registry.require_agent()
        except SyncError as error:
            statuses.update({name: {"status": str(error)} for name in policies})
            return result

        for name, policy in sorted(policies.items()):
            initial = policy["expected_revision"]
            entry = state["skills"].get(name, {"initial_revision": initial, "revision": initial,
                                              "digest": None, "save": None, "reviews": {}})
            scoped = name not in named or name in enrolled
            if scoped and policy.get("path", name) != f"{ledger['directory']}/{name}":
                statuses[name] = {"status": "discovery-path-mismatch"}
                continue
            if name not in named and name not in enrolled and len(named.keys() | enrolled) >= MAX_SKILLS:
                result["discovery"]["status"] = "discovery-skill-limit"
                continue

            def commit_skill():
                state["skills"][name] = entry
                if scoped and name not in enrolled:
                    enrolled.add(name)
                    ledger["enrolled"] = sorted(enrolled)
                    result["discovery"]["enrolled"] = len(enrolled)
                commit()

            try:
                if scoped:
                    verify_discovery_directory(config, ledger)
                statuses[name] = reconcile_skill(config, registry, name, policy, entry, commit_skill,
                                                 state_fd, ledger if scoped else None)
            except JournalWriteError:
                raise
            except SyncError as error:
                statuses[name] = {"status": str(error)}
            except (OSError, UnicodeError):
                statuses[name] = {"status": "local-check-failed"}
        return result


def main():
    try:
        source = sys.stdin.buffer.read(MAX_METADATA + 1)
        if len(sys.argv) != 1 or len(source) > MAX_METADATA:
            raise SyncError("invalid-config")
        print(json.dumps(run(parse_config(json.loads(source)))))
    except SyncError as error:
        if str(error) == "busy":
            print(json.dumps({"status": "busy"}))
            return 0
        print(str(error), file=sys.stderr)
        return 1
    except (OSError, RecursionError, TypeError, ValueError):
        print("invalid-config-or-state", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
