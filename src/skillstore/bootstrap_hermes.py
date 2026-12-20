"""One-shot, read-verified initial private backup of a selected Hermes profile."""

from base64 import b64decode, b64encode
from collections import Counter
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
import hashlib
from http.client import HTTPException
import ipaddress
import json
import os
from pathlib import Path
import re
import signal
import ssl
import stat
import sys
from time import monotonic
from urllib.error import HTTPError, URLError
from urllib.parse import unquote_to_bytes, urlsplit
from urllib.request import HTTPRedirectHandler, HTTPSHandler, ProxyHandler, Request, build_opener

from . import package as pkg
from .agent_library import actor_id
from .backup import _open_absolute_directory, _same_object
from .errors import SkillstoreError, ValidationFailed


MAX_WIRE = 64 * 1024
# A 200-row receipt can include a maximum-size non-ASCII description per row.
MAX_METADATA = 3 * 1024 * 1024
MAX_BUNDLE_REPLY = 40 * 1024 * 1024
MAX_ACCEPTED_BYTES = 64 * 1024 * 1024
MAX_ENTRIES = 4096
MAX_ITEMS = 128
MAX_SELECTION = 32
MAX_DEPTH = 16
MAX_REVISION = (1 << 53) - 1
MAX_DISPLAY = 192
REGISTRY_PAGE = 200
SECONDS = 45
RPC_SECONDS = 3
DIRECTORY = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
REGULAR = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
HEX = re.compile(r"[a-f0-9]{64}")
STORE_ID = re.compile(r"store-[a-f0-9]{12}")
LABEL = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.+-]{0,63}")
DNS_LABEL = re.compile(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?")
NUMERIC_HOST_SUFFIX = re.compile(r"(?:[0-9]+|0x[0-9a-f]*)")
URI_SEGMENT = re.compile(r"[A-Za-z0-9._~!$&'()*+,;=:@%-]*")
PROBE_NAME = "skillstore-bootstrap-owner-probe"


class Refusal(Exception):
    """A fixed, sanitized protocol outcome."""


class BadPackage(Exception):
    """A local candidate was not suitable for initial backup."""


def constrained(pattern, value):
    return isinstance(value, str) and pattern.fullmatch(value) is not None


def valid_name(value):
    return constrained(pkg.NAME_RE, value) and len(value) <= pkg.MAX_NAME


def canonical_path(value):
    if (not isinstance(value, str) or not value.startswith("/") or len(value.encode()) > 4096
            or any(part in ("", ".", "..") for part in value[1:].split("/"))
            or any(ord(char) < 32 or ord(char) == 127 for char in value)):
        raise Refusal("invalid_request")
    return value


def registry_base(value):
    if (not isinstance(value, str) or len(value) > 2048 or
            any(not 33 <= ord(char) <= 126 for char in value) or any(char in value for char in "\\?#")):
        raise Refusal("invalid_request")
    url = urlsplit(value)
    if url.scheme not in ("https", "http") or not url.hostname or "%" in url.hostname or url.username is not None:
        raise Refusal("invalid_request")
    try:
        host_ip = ipaddress.ip_address(url.hostname)
    except ValueError:
        host_ip = None
    if host_ip is None:
        labels = url.hostname.split(".")
        if (url.scheme == "http" or len(url.hostname) > 253 or not all(DNS_LABEL.fullmatch(label) for label in labels)
                or NUMERIC_HOST_SUFFIX.fullmatch(labels[-1])):
            raise Refusal("invalid_request")
        host = url.hostname
    else:
        if url.scheme == "http" and not host_ip.is_loopback:
            raise Refusal("invalid_request")
        host = f"[{host_ip}]" if host_ip.version == 6 else str(host_ip)
    port = url.port
    authority = host if port is None else f"{host}:{port}"
    if port == 0 or not value.startswith(url.scheme + "://") or url.netloc != authority:
        raise Refusal("invalid_request")
    path = url.path.removesuffix("/")
    if "//" in url.path or re.search(r"%(?![a-fA-F0-9]{2})", path):
        raise Refusal("invalid_request")
    for part in path.split("/"):
        decoded = unquote_to_bytes(part)
        if (not URI_SEGMENT.fullmatch(part) or decoded in (b".", b"..")
                or any(char in b"/\\" or char < 32 or char == 127 for char in decoded)):
            raise Refusal("invalid_request")
    return url.scheme + "://" + authority + path


def strict_pairs(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON field")
        result[key] = value
    return result


def reject_constant(_value):
    raise ValueError("invalid JSON constant")


def decode(data):
    return json.loads(data.decode("utf-8"), object_pairs_hook=strict_pairs, parse_constant=reject_constant)


@dataclass(frozen=True)
class Selection:
    candidate_id: str
    name: str
    digest: str

    @classmethod
    def parse(cls, data):
        if (not isinstance(data, dict) or data.keys() != {"candidate_id", "name", "digest"}
                or not constrained(HEX, data["candidate_id"]) or not valid_name(data["name"])
                or not constrained(pkg.DIGEST_RE, data["digest"])):
            raise Refusal("invalid_request")
        return cls(**data)

    def receipt(self, status, initial=None, head=None):
        return {
            "candidate_id": self.candidate_id, "name": self.name, "digest": self.digest,
            "status": status, "initial_revision": initial, "head_revision": head,
        }


@dataclass(frozen=True)
class Input:
    operation: str
    profile: str
    registry: str
    store_id: str
    owner: str
    token_path: str
    scope_revision: str | None
    selection: tuple[Selection, ...]

    @classmethod
    def parse(cls, data):
        common = {"schema", "operation", "profile", "registry", "store_id", "owner", "credential"}
        if not isinstance(data, dict) or type(data.get("schema")) is not int or data["schema"] != 1:
            raise Refusal("invalid_request")
        operation = data.get("operation")
        extra = {"scope_revision", "selection"} if operation in ("confirm", "readback") else set()
        if operation not in ("preview", "confirm", "readback") or data.keys() != common | extra:
            raise Refusal("invalid_request")
        credential = data["credential"]
        if (not isinstance(credential, dict) or credential.keys() != {"kind", "path"}
                or credential["kind"] != "file" or not constrained(STORE_ID, data["store_id"])):
            raise Refusal("invalid_request")
        profile = canonical_path(data["profile"])
        token_path = canonical_path(credential["path"])
        if Path(token_path).is_relative_to(profile):
            raise Refusal("unsafe_credential")
        scope_revision = None
        selection = ()
        if extra:
            scope_revision = data["scope_revision"]
            raw = data["selection"]
            if (not constrained(HEX, scope_revision) or not isinstance(raw, list)
                    or not 1 <= len(raw) <= MAX_SELECTION):
                raise Refusal("invalid_request")
            selection = tuple(Selection.parse(item) for item in raw)
            if (len({item.candidate_id for item in selection}) != len(selection)
                    or len({item.name for item in selection}) != len(selection)):
                raise Refusal("invalid_request")
        return cls(operation, profile, registry_base(data["registry"]), data["store_id"],
                   actor_id(data["owner"]), token_path, scope_revision, selection)


@contextmanager
def at_directory(parent, name):
    fd = os.open(name, DIRECTORY, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


def identities(info):
    return info.st_dev, info.st_ino


def read_regular(parent, name, limit, *, private=False):
    before = os.stat(name, dir_fd=parent, follow_symlinks=False)
    if (not stat.S_ISREG(before.st_mode) or before.st_nlink != 1 or before.st_size > limit
            or (private and (before.st_uid != os.geteuid()
                or stat.S_IMODE(before.st_mode) not in (0o400, 0o600)))):
        raise BadPackage
    fd = os.open(name, REGULAR, dir_fd=parent)
    with os.fdopen(fd, "rb") as stream:
        if not _same_object(before, os.fstat(fd)):
            raise BadPackage
        data = stream.read(limit + 1)
        if (len(data) > limit or not _same_object(before, os.fstat(fd))
                or not _same_object(before, os.stat(name, dir_fd=parent, follow_symlinks=False))):
            raise BadPackage
    return data, bool(before.st_mode & 0o111)


def credential_bytes(path):
    parent, name = os.path.split(path)
    try:
        if parent == "/":
            directory = os.open("/", DIRECTORY)
        else:
            directory = _open_absolute_directory(parent, "credential")
        try:
            content, _ = read_regular(directory, name, 4096, private=True)
        finally:
            os.close(directory)
        token = content.removesuffix(b"\n")
        if not re.fullmatch(rb"[!-~]+", token):
            raise BadPackage
        return token
    except (OSError, BadPackage, ValueError):
        raise Refusal("unsafe_credential") from None


def framed_digest(domain, *values):
    result = hashlib.sha256(domain.encode("ascii") + b"\0")
    for value in values:
        field = str(value).encode("utf-8")
        result.update(len(field).to_bytes(4, "big"))
        result.update(field)
    return result.hexdigest()


@dataclass
class Source:
    config: Input
    profile_fd: int
    skills_fd: int | None

    @property
    def revision(self):
        return framed_digest(
            "skillstore-bootstrap-scope-v1", self.config.profile,
            *identities(os.fstat(self.profile_fd)),
            *(identities(os.fstat(self.skills_fd)) if self.skills_fd is not None else ("-", "-")),
            self.config.registry, self.config.store_id, self.config.owner,
        )

    def require_bound(self):
        try:
            with open_source(self.config) as current:
                if current.revision == self.revision:
                    return
        except Refusal as error:
            if str(error) != "unsafe_source":
                raise
        raise Refusal("scope_changed")

    def require_current(self, finding):
        self.require_bound()
        try:
            with ExitStack() as directories:
                directory = self.skills_fd
                for part in finding.source_path.split("/"):
                    directory = directories.enter_context(at_directory(directory, part))
                for path, expected in finding.stamps.items():
                    with ExitStack() as parents:
                        physical = directory
                        parts = path.split("/")
                        for part in parts[:-1]:
                            physical = parents.enter_context(at_directory(physical, part))
                        actual = (os.stat(parts[-1], dir_fd=physical, follow_symlinks=False)
                                  if parts[-1] else os.fstat(physical))
                        if not _same_object(expected, actual):
                            raise Refusal("source_changed")
        except OSError:
            raise Refusal("source_changed") from None
        self.require_bound()


@contextmanager
def open_source(config):
    with ExitStack() as opened:
        try:
            profile_fd = _open_absolute_directory(config.profile, "profile")
            opened.callback(os.close, profile_fd)
            try:
                skills_fd = opened.enter_context(at_directory(profile_fd, "skills"))
            except FileNotFoundError:
                skills_fd = None
        except OSError:
            raise Refusal("unsafe_source") from None
        yield Source(config, profile_fd, skills_fd)


@dataclass
class Finding:
    candidate_id: str
    relative_path: str | None
    source_path: str
    name: str | None = None
    digest: str | None = None
    file_count: int | None = None
    total_bytes: int | None = None
    status: str = "invalid_skill"
    files: dict | None = None
    stamps: dict | None = None

    def preview(self, status=None, initial=None, head=None):
        return {
            "candidate_id": self.candidate_id, "relative_path": self.relative_path,
            "name": self.name, "digest": self.digest, "file_count": self.file_count,
            "total_bytes": self.total_bytes, "status": status or self.status,
            "initial_revision": initial, "head_revision": head,
        }


class Inventory:
    def __init__(self, scope, token, retain):
        self.scope = scope
        self.token = token
        self.retain = retain
        self.entries = 0
        self.accepted = 0
        self.findings = []

    def scan(self, source):
        if source.skills_fd is not None:
            try:
                self.walk(source.skills_fd, (), 0)
            except (OSError, UnicodeError):
                raise Refusal("unsafe_source") from None
        names = Counter(item.name for item in self.findings if item.name is not None)
        for item in self.findings:
            if item.name is not None and names[item.name] > 1:
                item.status = "duplicate_name"
                item.files = None
                item.stamps = None
        return sorted(self.findings, key=lambda item: item.source_path.encode("utf-8"))

    def child_names(self, fd, depth):
        if depth > MAX_DEPTH:
            raise Refusal("inventory_limit")
        names = []
        with os.scandir(fd) as entries:
            for entry in entries:
                self.entries += 1
                if self.entries > MAX_ENTRIES:
                    raise Refusal("inventory_limit")
                entry.name.encode("utf-8")
                names.append(entry.name)
        return sorted(names, key=lambda name: name.encode("utf-8"))

    def finding(self, parts):
        if len(self.findings) >= MAX_ITEMS:
            raise Refusal("inventory_limit")
        relative = "/".join(parts)
        display = (relative if len(relative) <= MAX_DISPLAY and all(LABEL.fullmatch(part) for part in parts)
                   and self.token not in relative.encode("utf-8") else None)
        item = Finding(framed_digest("skillstore-bootstrap-candidate-v1", self.scope, relative), display, relative)
        self.findings.append(item)
        return item

    def walk(self, fd, relative, depth):
        before = os.fstat(fd)
        if relative:
            try:
                os.stat("SKILL.md", dir_fd=fd, follow_symlinks=False)
            except FileNotFoundError:
                pass
            else:
                self.package(fd, relative, depth)
                return
        for name in self.child_names(fd, depth):
            if name.startswith(".") or name == "__pycache__":
                continue
            parts = (*relative, name)
            info = os.stat(name, dir_fd=fd, follow_symlinks=False)
            if stat.S_ISDIR(info.st_mode):
                with at_directory(fd, name) as child:
                    if identities(info) != identities(os.fstat(child)):
                        raise Refusal("unsafe_source")
                    self.walk(child, parts, depth + 1)
                    if identities(info) != identities(os.stat(name, dir_fd=fd, follow_symlinks=False)):
                        raise Refusal("unsafe_source")
            elif not stat.S_ISREG(info.st_mode) or name.lower().endswith(".md"):
                self.finding(parts).status = "unsupported_entry"
        if not _same_object(before, os.fstat(fd)):
            raise Refusal("unsafe_source")

    def package(self, fd, relative, depth):
        item = self.finding(relative)
        if self.token in "/".join(relative).encode("utf-8"):
            return
        before = os.fstat(fd)
        try:
            manifest_stamp = os.stat("SKILL.md", dir_fd=fd, follow_symlinks=False)
            manifest = read_regular(fd, "SKILL.md", pkg.MAX_FILE_BYTES)
            if self.token in manifest[0]:
                item.relative_path = None
                return
            try:
                frontmatter, _ = pkg.parse_frontmatter(manifest[0])
                name = frontmatter.get("name")
            except (ValueError, RecursionError):
                return
            if not valid_name(name):
                return
            item.name = name
            files = {"SKILL.md": manifest}
            stamps = {"": before, "SKILL.md": manifest_stamp} if item.candidate_id in self.retain else None
            total = self.capture_files(fd, "", depth, files, len(manifest[0]), stamps)
            if any(self.token in body or self.token in path.encode("utf-8") for path, (body, _) in files.items()):
                item.relative_path = None
                item.name = None
                return
            if not _same_object(before, os.fstat(fd)) or not pkg.validate(files, expected_name=name)["ok"]:
                return
            self.accepted += total
            if self.accepted > MAX_ACCEPTED_BYTES:
                raise Refusal("inventory_limit")
            item.digest = pkg.tree_digest(files)
            item.file_count = len(files)
            item.total_bytes = total
            item.status = "eligible"
            if stamps is not None:
                item.files = files
                item.stamps = stamps
        except (OSError, BadPackage, ValidationFailed, ValueError, RecursionError):
            return

    def capture_files(self, fd, prefix, depth, files, total, stamps):
        before = os.fstat(fd)
        for name in self.child_names(fd, depth):
            if not prefix and name == "SKILL.md":
                continue
            info = os.stat(name, dir_fd=fd, follow_symlinks=False)
            path = prefix + name
            pkg._check_relpath(path)
            if stat.S_ISDIR(info.st_mode):
                if name == "__pycache__":
                    continue
                with at_directory(fd, name) as child:
                    if not _same_object(info, os.fstat(child)):
                        raise BadPackage
                    total = self.capture_files(child, path + "/", depth + 1, files, total, stamps)
                    if not _same_object(info, os.stat(name, dir_fd=fd, follow_symlinks=False)):
                        raise BadPackage
                    if stamps is not None:
                        stamps[path] = info
            elif stat.S_ISREG(info.st_mode) and info.st_nlink == 1:
                if name.endswith(".pyc"):
                    continue
                if len(files) >= pkg.MAX_FILES:
                    raise BadPackage
                body = read_regular(fd, name, min(pkg.MAX_FILE_BYTES, pkg.MAX_TOTAL_BYTES - total))
                files[path] = body
                total += len(body[0])
                if stamps is not None:
                    stamps[path] = info
            else:
                raise BadPackage
        if not _same_object(before, os.fstat(fd)):
            raise BadPackage
        return total


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class ConnectorTimeout(TimeoutError):
    pass


def expired(_signal, _frame):
    raise ConnectorTimeout


class Registry:
    def __init__(self, config, token, deadline):
        self.config = config
        self.headers = {"Content-Type": "application/json", "Authorization": "Bearer " + token.decode("ascii")}
        handlers = [ProxyHandler({}), NoRedirect()]
        if config.registry.startswith("https://"):
            # create_default_context() can write TLS key material to an
            # ambient SSLKEYLOGFILE. Build a verified client with explicit
            # system trust and no key logging instead.
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            context.load_default_certs(ssl.Purpose.SERVER_AUTH)
            handlers.append(HTTPSHandler(context=context))
        self.opener = build_opener(*handlers)
        self.deadline = deadline

    def call(self, method, limit=MAX_METADATA, **params):
        remaining = min(RPC_SECONDS, self.deadline - monotonic())
        if remaining <= 0:
            raise Refusal("registry_unavailable")
        req = Request(self.config.registry + "/v1/rpc",
                      json.dumps({"method": method, "params": params}, separators=(",", ":")).encode(),
                      self.headers)
        # Socket timeouts alone don't limit total time spent reading a slow
        # peer. The CLI uses a separate whole-operation POSIX deadline.
        signal.setitimer(signal.ITIMER_REAL, remaining)
        try:
            with self.opener.open(req, timeout=remaining) as response:
                body = response.read(limit + 1)
                if response.length and len(body) <= limit:
                    raise OSError("truncated registry response")
            if len(body) > limit:
                raise Refusal("invalid_receipt")
            try:
                envelope = decode(body)
            except (ValueError, RecursionError):
                raise Refusal("invalid_receipt") from None
            if not isinstance(envelope, dict) or envelope.get("ok") is not True or "result" not in envelope:
                raise Refusal("invalid_receipt")
            return envelope["result"]
        except HTTPError as error:
            with error:
                if error.code in (401, 403):
                    raise Refusal("permission_denied") from None
                if method == "tracked_save" and error.code == 409:
                    raise Refusal("conflict") from None
            raise Refusal("registry_unavailable") from None
        except (HTTPException, URLError, OSError, ValueError, RecursionError):
            raise Refusal("registry_unavailable") from None
        finally:
            signal.setitimer(signal.ITIMER_REAL, max(0.000001, self.deadline - monotonic()))

    def authenticate(self, *, bind_owner=False):
        access = self.call("tracked_access")
        expected = {"own": True, "operate": False, "review": False}
        if (not isinstance(access, dict) or access.keys() != expected.keys()
                or any(access[key] is not allowed for key, allowed in expected.items())):
            raise Refusal("permission_denied")
        info = self.call("info")
        if not isinstance(info, dict) or info.get("store_id") != self.config.store_id:
            raise Refusal("registry_identity_mismatch")
        if bind_owner:
            self.history(PROBE_NAME)

    def history(self, name, before=None):
        selector = {} if before is None else {"before_revision": before}
        rows = self.call("tracked_history", name=name, owner=self.config.owner, **selector)
        if not isinstance(rows, list) or len(rows) > REGISTRY_PAGE:
            raise Refusal("registry_unavailable")
        revision = before or MAX_REVISION + 1
        for item in rows:
            self.require_revision(item, name)
            if item["revision"] >= revision:
                raise Refusal("registry_unavailable")
            revision = item["revision"]
        return rows

    def preview_heads(self):
        rows = self.call("tracked_list", owner=self.config.owner)
        if not isinstance(rows, list) or len(rows) > REGISTRY_PAGE:
            raise Refusal("invalid_receipt")
        heads = {}
        previous = ""
        for item in rows:
            name = item.get("name") if isinstance(item, dict) else None
            if not valid_name(name) or name <= previous:
                raise Refusal("invalid_receipt")
            self.require_revision(item, name)
            heads[name] = item
            previous = name
        return heads, previous if len(rows) == REGISTRY_PAGE else None

    def require_revision(self, item, name, *, saved=None):
        if (not isinstance(item, dict) or item.get("owner") != self.config.owner or item.get("name") != name
                or type(item.get("revision")) is not int or not 1 <= item["revision"] <= MAX_REVISION
                or not constrained(pkg.DIGEST_RE, item.get("digest"))):
            raise Refusal("invalid_receipt")
        if saved is not None and (
                item["revision"] != 1 or item["digest"] != saved or item.get("saved_by") != self.config.owner):
            raise Refusal("invalid_receipt")

    def verify_archive(self, name, digest, local=None):
        reply = self.call("tracked_package", MAX_BUNDLE_REPLY, name=name, owner=self.config.owner, revision=1)
        try:
            if not isinstance(reply, dict) or not isinstance(reply.get("package_b64"), str):
                raise ValueError
            files = pkg.unpack(b64decode(reply["package_b64"], validate=True))
            pkg.require_valid(files, expected_name=name)
            if pkg.tree_digest(files) != digest or (local is not None and files != local):
                raise ValueError
        except (SkillstoreError, ValueError, OSError, RecursionError):
            raise Refusal("registry_unavailable") from None

    def observe(self, name, digest, local=None):
        rows = self.history(name)
        return self.observe_history(name, digest, rows, local)

    def observe_history(self, name, digest, rows, local=None):
        if not rows:
            return Observation("eligible", None, 0)
        head = rows[0]["revision"]
        first = next((row for row in rows if row["revision"] == 1), None)
        if first is None:
            try:
                older = self.history(name, before=2)
            except Refusal:
                return Observation("unconfirmed", None, head)
            first = older[0] if older else None
        if first is None:
            return Observation("unconfirmed", None, head)
        if first["digest"] != digest:
            return Observation("conflict", 1, head)
        try:
            self.verify_archive(name, digest, local)
        except Refusal:
            return Observation("unconfirmed", 1, head)
        return Observation("already_backed_up", 1, head)


@dataclass(frozen=True)
class Observation:
    status: str
    initial: int | None
    head: int | None

    def for_selection(self, selection):
        return selection.receipt(self.status, self.initial, self.head)


def encoded(value, token=b""):
    contents = json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if len(contents) + 1 > MAX_WIRE:
        raise Refusal("inventory_limit")
    if token and token in contents:
        raise Refusal("unsafe_credential")
    return contents


def preview(source, registry, inventory, listed, token):
    items = [item.preview() for item in inventory]
    result = {"schema": 1, "status": "ready" if items else "empty",
              "scope_revision": source.revision, "items": items}
    encoded(result, token)
    heads, last = listed
    for index, finding in enumerate(inventory):
        if finding.status != "eligible":
            continue
        if registry.deadline <= monotonic():
            items[index] = finding.preview("unconfirmed")
            continue
        try:
            if last is None or finding.name <= last:
                head = heads.get(finding.name)
                seen = registry.observe_history(finding.name, finding.digest, [head] if head else [])
            else:
                seen = registry.observe(finding.name, finding.digest)
            items[index] = finding.preview(seen.status, seen.initial, seen.head)
        except Refusal:
            items[index] = finding.preview("unconfirmed")
    source.require_bound()
    return result


def unknown(selection):
    return selection.receipt("unconfirmed")


def write_initial(source, registry, selection, finding):
    local = finding.files
    initial = registry.observe(selection.name, selection.digest, local)
    if initial.status != "eligible":
        return initial.for_selection(selection)
    payload = b64encode(pkg.pack(local)).decode("ascii")
    registry.authenticate()
    source.require_current(finding)
    accepted = malformed = False
    try:
        result = registry.call("tracked_save", owner=registry.config.owner,
                               expected_revision=0, package_b64=payload)
        registry.require_revision(result, selection.name, saved=selection.digest)
        accepted = True
    except Refusal as error:
        # A broken response does not establish whether CAS committed. Re-read
        # the exact private revision after a loss, conflict, or invalid receipt.
        malformed = str(error) == "invalid_receipt"
    registry.authenticate()
    latest = registry.observe(selection.name, selection.digest, local)
    if latest.status == "already_backed_up":
        status = "unconfirmed" if malformed else ("saved" if accepted else "confirmed")
        return selection.receipt(status, latest.initial, latest.head)
    if latest.status == "eligible":
        return selection.receipt("unconfirmed", None, 0)
    return latest.for_selection(selection)


def finish(config, source, registry, inventory, token, progress):
    pending = [unknown(selection) for selection in config.selection]
    output = {"schema": 1, "status": "complete", "scope_revision": config.scope_revision, "items": pending}
    # Validate the entire bounded selection before launching any write.
    encoded(output, token)
    progress.update(output)
    findings = {item.candidate_id: item for item in inventory}
    for index, selected in enumerate(config.selection):
        if registry.deadline <= monotonic():
            break
        try:
            if config.operation == "readback":
                seen = registry.observe(selected.name, selected.digest)
                if seen.status in ("eligible", "already_backed_up"):
                    status = "confirmed" if seen.status == "already_backed_up" else "unconfirmed"
                    pending[index] = selected.receipt(status, seen.initial, seen.head)
                else:
                    pending[index] = seen.for_selection(selected)
                continue
            found = findings.get(selected.candidate_id)
            if found is not None and found.status in ("duplicate_name", "invalid_skill"):
                pending[index] = selected.receipt(found.status)
            elif (found is None or found.name != selected.name or found.digest != selected.digest
                    or found.files is None):
                pending[index] = selected.receipt("source_changed")
            else:
                pending[index] = write_initial(source, registry, selected, found)
        except Refusal as error:
            if str(error) == "source_changed":
                pending[index] = selected.receipt("source_changed")
            if str(error) in ("registry_identity_mismatch", "permission_denied", "scope_changed", "unsafe_source"):
                # A mid-batch authority loss terminates writes; already verified
                # effects remain available in this point-in-time receipt.
                break
    return output


def run(config, token, deadline, progress):
    if any(token in value.encode() for value in (config.profile, config.registry, config.store_id, config.owner,
                                                 config.token_path)) or token in unquote_to_bytes(urlsplit(config.registry).path):
        raise Refusal("unsafe_credential")
    registry = Registry(config, token, deadline)
    encoded({"items": [unknown(item) for item in config.selection]}, token)
    registry.authenticate(bind_owner=config.operation != "preview")
    listed = registry.preview_heads() if config.operation == "preview" else None
    if config.operation == "readback":
        return finish(config, None, registry, (), token, progress)
    with open_source(config) as source:
        if config.operation == "confirm" and config.scope_revision != source.revision:
            raise Refusal("scope_changed")
        inventory = Inventory(source.revision, token, {item.candidate_id for item in config.selection}).scan(source)
        source.require_bound()
        if config.operation == "preview":
            return preview(source, registry, inventory, listed, token)
        return finish(config, source, registry, inventory, token, progress)


def main(argv):
    deadline = monotonic() + SECONDS
    previous = signal.signal(signal.SIGALRM, expired)
    signal.setitimer(signal.ITIMER_REAL, SECONDS)
    progress = {}
    token = b""
    try:
        if argv != ["tracked", "bootstrap-hermes"]:
            raise Refusal("invalid_request")
        data = sys.stdin.buffer.read(MAX_WIRE + 1)
        if len(data) > MAX_WIRE:
            raise Refusal("invalid_request")
        config = Input.parse(decode(data))
        token = credential_bytes(config.token_path)
        output = encoded(run(config, token, deadline, progress), token)
        status = 0
    except Refusal as error:
        code = "registry_unavailable" if str(error) == "invalid_receipt" else str(error)
        output, status = encoded({"schema": 1, "status": code}), 1
    except (ValueError, SkillstoreError, RecursionError, TypeError):
        output, status = encoded({"schema": 1, "status": "invalid_request"}), 1
    except ConnectorTimeout:
        signal.setitimer(signal.ITIMER_REAL, 0)
        if progress:
            output, status = encoded(progress, token), 0
        else:
            output, status = encoded({"schema": 1, "status": "registry_unavailable"}), 1
    except OSError:
        output, status = encoded({"schema": 1, "status": "registry_unavailable"}), 1
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)
    sys.stdout.buffer.write(output + b"\n")
    return status
