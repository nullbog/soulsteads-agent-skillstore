"""Directory-backed central skill store.

Layout (plain files, browsable without Skillstore)::

    <store>/store.json                                  identity and review policy
    <store>/skills/<name>/versions/<version>/release.json   provenance, validation, review
    <store>/skills/<name>/versions/<version>/package/       the ordinary Agent Skills package
    <store>/proposals/<id>/proposal.json + package/     improvement proposals (not releases)
    <store>/audit.jsonl                                 append-only, hash-chained history

Version states: ``pending`` (validated candidate, not authoritative),
``reviewed`` (authoritative), ``rejected``, ``withdrawn``. Only an explicit
review by an authorised reviewer who is not the submitter moves a version or
proposal to ``reviewed``; nothing in this module does that implicitly.
"""

from __future__ import annotations

import contextlib
import errno
import fcntl
import hashlib
import json
import os
import re
import secrets
import shutil
import stat
import tempfile
import threading
from datetime import datetime, timezone
from pathlib import Path

from . import __version__, package as pkg
from ._submit import AtomicPublishUnavailable, rename_noreplace
from .errors import Conflict, IntegrityError, NotFound, NotReviewed, PermissionDenied, UsageError, ValidationFailed

FORMAT = 1
STATUSES = ("pending", "reviewed", "rejected", "withdrawn")
_SUBMIT_JOURNAL_KIND = "skillstore.submit-intent"
_SUBMIT_JOURNAL_VERSION = 1
_SUBMIT_JOURNAL_NAME = ".transaction.json"
_SUBMIT_JOURNAL_MAX_BYTES = 4096
_EVENT_ID_RE = re.compile(r"^[0-9a-f]{32}$")


def now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def write_json(path: Path, data) -> None:
    """Atomically write JSON (temp file + rename)."""
    pkg.mkdir_durable(path.parent)
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=path.name + ".", suffix=".tmp")
    try:
        with os.fdopen(fd, "w") as fh:
            json.dump(data, fh, indent=2, sort_keys=True)
            fh.write("\n")
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, path)
        directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(tmp)
        raise


def read_json(path: Path):
    return json.loads(path.read_text())


def make_actor(actor: str | None = None, kind: str | None = None) -> dict:
    """Identity recorded in provenance. In directory mode this is declared, not authenticated."""
    name = actor or os.environ.get("SKILLSTORE_ACTOR") or os.environ.get("USER") or "unknown"
    return {"actor": name, "kind": kind or os.environ.get("SKILLSTORE_ACTOR_KIND") or "human", "authenticated": False}


def _entry_hash(entry: dict) -> str:
    body = {k: v for k, v in entry.items() if k != "hash"}
    return hashlib.sha256(json.dumps(body, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


class LocalStore:
    """A store in a local or shared directory."""

    def __init__(self, root: str | os.PathLike):
        self.root = Path(root).resolve()
        if not (self.root / "store.json").is_file():
            raise NotFound(f"no skill store at {self.root} (run 'skillstore store init {self.root}')")
        self.location = str(self.root)
        self._lock_state = threading.local()
        with self._lock():
            pass  # Finish any durable metadata transaction left by a failed process.

    # ------------------------------------------------------------ setup

    @classmethod
    def init(cls, root: str | os.PathLike, reviewers: list[str] | None = None, actor: dict | None = None) -> "LocalStore":
        root = Path(root).resolve()
        if (root / "store.json").exists():
            raise Conflict(f"a store already exists at {root}")
        if root.exists() and any(root.iterdir()):
            raise Conflict(f"{root} exists and is not empty")
        pkg.mkdir_durable(root / "skills")
        pkg.mkdir_durable(root / "proposals")
        pkg.sync_directory(root.parent)
        write_json(
            root / "store.json",
            {
                "format": FORMAT,
                "store_id": "store-" + secrets.token_hex(6),
                "created_at": now(),
                "policy": {"reviewers": sorted(set(reviewers or [])), "allow_self_review": False, "allow_agent_review": False},
            },
        )
        store = cls(root)
        with store._lock():
            store._audit(actor or make_actor(), "store.init", "store", {"reviewers": sorted(set(reviewers or []))})
        return store

    @contextlib.contextmanager
    def _lock(self):
        # A dashboard request can hold this same registry lock while delegating
        # to a native operation. Never inherit the lock across threads or stores.
        if getattr(self._lock_state, 'held', False):
            yield
            return
        with open(self.root / ".lock", "a+") as fh:
            fcntl.flock(fh, fcntl.LOCK_EX)
            try:
                self._recover()
                self._lock_state.held = True
                yield
            finally:
                self._lock_state.held = False
                fcntl.flock(fh, fcntl.LOCK_UN)

    def config(self) -> dict:
        return read_json(self.root / "store.json")

    def info(self) -> dict:
        cfg = self.config()
        names = self._skill_names()
        return {
            "store_id": cfg["store_id"],
            "format": cfg["format"],
            "location": self.location,
            "created_at": cfg["created_at"],
            "policy": cfg["policy"],
            "skills": len(names),
            "server_version": __version__,
        }

    def set_reviewers(self, actor: dict, add: list[str] = (), remove: list[str] = ()) -> dict:
        """Change who may review. Only possible with direct access to the store directory."""
        with self._lock():
            cfg = self.config()
            reviewers = (set(cfg["policy"]["reviewers"]) | set(add)) - set(remove)
            cfg["policy"]["reviewers"] = sorted(reviewers)
            write_json(self.root / "store.json", cfg)
            self._audit(actor, "store.reviewers", "store", {"reviewers": cfg["policy"]["reviewers"]})
        return cfg["policy"]

    # ------------------------------------------------------------ audit

    def _audit(self, actor: dict, action: str, subject: str, details: dict | None = None, event_id=None) -> dict:
        path = self.root / "audit.jsonl"
        prev, seq = "0" * 64, 0
        lines = []
        if path.exists():
            with path.open() as audit:
                lines = audit.read().splitlines()
                if event_id:
                    found = next((json.loads(line) for line in lines if json.loads(line).get("event_id") == event_id), None)
                    if found:
                        # A prior rename may be visible even though its directory
                        # sync failed. Do not publish metadata or clear the journal
                        # until the exact audit file and its directory are durable.
                        os.fsync(audit.fileno())
                        pkg.sync_directory(self.root)
                        return found
            if lines:
                last = json.loads(lines[-1])
                prev, seq = last["hash"], last["seq"] + 1
        entry = {
            "seq": seq,
            "at": now(),
            "actor": actor.get("actor"),
            "actor_kind": actor.get("kind"),
            "authenticated": bool(actor.get("authenticated")),
            "action": action,
            "subject": subject,
            "details": details or {},
            "prev": prev,
            "event_id": event_id,
        }
        entry["hash"] = _entry_hash(entry)
        fd, temporary = tempfile.mkstemp(dir=self.root, prefix=".audit-")
        try:
            with os.fdopen(fd, "w") as fh:
                fh.write("\n".join([*lines, json.dumps(entry, sort_keys=True)]) + "\n")
                fh.flush()
                os.fsync(fh.fileno())
            os.replace(temporary, path)
            self._sync_audit_directory()
        finally:
            with contextlib.suppress(FileNotFoundError): os.unlink(temporary)
        return entry

    def _sync_audit_directory(self, root_fd: int | None = None) -> None:
        """Durably publish an audit replacement (kept as a testable seam)."""
        if root_fd is None:
            pkg.sync_directory(self.root)
        else:
            os.fsync(root_fd)

    def _commit_records(self, records, events):
        """Write-ahead metadata journal. Audit receipts precede authoritative state.

        An interrupted call can have taken effect. Opening the store or taking
        its next write lock idempotently completes the recorded operation.
        """
        transaction = {"records": [{"path": str(path.relative_to(self.root)), "data": data} for path, data in records],
                       "events": [{**event, "event_id": secrets.token_hex(16)} for event in events]}
        write_json(self.root / ".transaction.json", transaction)
        self._recover()

    def _recover(self):
        """Complete legacy metadata journals and the closed submit-intent journal."""
        try:
            # Legacy records include full metadata and have no size limit.
            # Check the compact intent's bound only after identifying its kind.
            raw = self._read_root_regular(_SUBMIT_JOURNAL_NAME)
        except FileNotFoundError:
            return
        transaction = self._strict_json(raw, "transaction journal")
        if not isinstance(transaction, dict):
            raise IntegrityError("transaction journal must contain an object")
        if transaction.get("kind") == _SUBMIT_JOURNAL_KIND:
            if len(raw) > _SUBMIT_JOURNAL_MAX_BYTES:
                raise IntegrityError("submission intent exceeds its maximum size")
            self._recover_submission(transaction, raw)
            return
        if "kind" in transaction:
            raise IntegrityError("unknown transaction journal kind")
        # Keep the established metadata replay format exactly as it was. New
        # submit journals deliberately have neither of these top-level keys so
        # older Python implementations stop before mutating anything.
        for event in transaction["events"]:
            self._audit(**event)
        for record in transaction["records"]:
            pkg._check_relpath(record["path"])
            write_json(self.root / record["path"], record["data"])
        (self.root / _SUBMIT_JOURNAL_NAME).unlink()
        pkg.sync_directory(self.root)

    # ------------------------------------------------ durable submit intent

    @staticmethod
    def _json_bytes(data: dict) -> bytes:
        return (json.dumps(data, indent=2, sort_keys=True) + "\n").encode()

    @staticmethod
    def _strict_json(raw: bytes, what: str):
        def object_pairs(pairs):
            out = {}
            for key, value in pairs:
                if key in out:
                    raise ValueError(f"duplicate key {key!r}")
                out[key] = value
            return out

        try:
            return json.loads(raw.decode("utf-8"), object_pairs_hook=object_pairs)
        except (UnicodeDecodeError, ValueError, json.JSONDecodeError) as exc:
            raise IntegrityError(f"malformed {what}: {exc}") from exc

    @staticmethod
    def _same_file(left, right) -> bool:
        return (
            left.st_dev == right.st_dev
            and left.st_ino == right.st_ino
            and left.st_mode == right.st_mode
            and left.st_nlink == right.st_nlink
            and left.st_size == right.st_size
            and left.st_mtime_ns == right.st_mtime_ns
        )

    @staticmethod
    def _root_flags() -> int:
        return os.O_RDONLY | os.O_DIRECTORY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0)

    def _open_root_fd(self) -> int:
        return os.open(self.root, self._root_flags())

    def _open_dir_at(self, parent_fd: int, name: str) -> int:
        return os.open(name, self._root_flags(), dir_fd=parent_fd)

    @staticmethod
    def _lstat_at(parent_fd: int, name: str):
        return os.stat(name, dir_fd=parent_fd, follow_symlinks=False)

    @contextlib.contextmanager
    def _open_regular_at(self, parent_fd: int, name: str, maximum: int | None = None):
        before = self._lstat_at(parent_fd, name)
        if not stat.S_ISREG(before.st_mode) or before.st_nlink != 1:
            raise IntegrityError(f"{name} is not a private regular file")
        if maximum is not None and before.st_size > maximum:
            raise IntegrityError(f"{name} exceeds its maximum size")
        flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
        try:
            fd = os.open(name, flags, dir_fd=parent_fd)
        except FileNotFoundError as exc:
            raise IntegrityError(f"{name} disappeared while it was opened") from exc
        try:
            opened = os.fstat(fd)
            if not self._same_file(before, opened):
                raise IntegrityError(f"{name} changed while it was opened")
            yield fd, opened.st_size
            after = os.fstat(fd)
            try:
                rebound = self._lstat_at(parent_fd, name)
            except FileNotFoundError as exc:
                raise IntegrityError(f"{name} disappeared while it was read") from exc
            if not self._same_file(opened, after) or not self._same_file(opened, rebound):
                raise IntegrityError(f"{name} changed while it was read")
        finally:
            os.close(fd)

    def _read_regular_at(self, parent_fd: int, name: str, maximum: int | None = None) -> bytes:
        with self._open_regular_at(parent_fd, name, maximum) as (fd, size):
            with os.fdopen(fd, "rb", closefd=False) as stream:
                data = stream.read(size + 1)
            if len(data) != size:
                raise IntegrityError(f"{name} changed size while it was read")
            return data

    def _read_root_regular(self, name: str, maximum: int | None = None) -> bytes:
        root_fd = self._open_root_fd()
        try:
            return self._read_regular_at(root_fd, name, maximum)
        finally:
            os.close(root_fd)

    @staticmethod
    def _write_all(fd: int, data: bytes) -> None:
        view = memoryview(data)
        while view:
            written = os.write(fd, view)
            if written <= 0:
                raise OSError("short write while publishing submission state")
            view = view[written:]

    def _create_regular_at(self, parent_fd: int, name: str, data: bytes, mode: int = 0o600) -> None:
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0)
        fd = os.open(name, flags, mode, dir_fd=parent_fd)
        try:
            opened = os.fstat(fd)
            if not stat.S_ISREG(opened.st_mode) or opened.st_nlink != 1:
                raise IntegrityError(f"refusing to write non-regular {name}")
            os.fchmod(fd, mode)
            self._write_all(fd, data)
            os.fsync(fd)
        finally:
            os.close(fd)

    def _sync_submission_root(self, phase: str) -> None:
        """Fsync the root at a named submit durability boundary."""
        root_fd = self._open_root_fd()
        try:
            os.fsync(root_fd)
        finally:
            os.close(root_fd)

    @staticmethod
    def _submission_event(release: dict, event_id: str) -> dict:
        return {
            "event_id": event_id,
            "actor": release["provenance"]["submitted_by"],
            "action": "version.submitted",
            "subject": f"{release['name']}@{release['version']}",
            "details": {"digest": release["digest"], "source": release["provenance"]["source"]},
        }
    def _make_submit_journal(self, release: dict, metadata: bytes, event_id: str,
                             stage_identity: tuple[int, int]) -> tuple[dict, bytes]:
        journal = {
            "kind": _SUBMIT_JOURNAL_KIND,
            "journal_version": _SUBMIT_JOURNAL_VERSION,
            "name": release["name"],
            "release_version": release["version"],
            "stage": f".submit-{event_id}",
            "stage_identity": list(stage_identity),
            "metadata_sha256": hashlib.sha256(metadata).hexdigest(),
            "metadata_bytes": len(metadata),
            "event_id": event_id,
        }
        return journal, self._json_bytes(journal)

    def _validate_submit_journal(self, journal: dict) -> None:
        keys = {
            "kind", "journal_version", "name", "release_version", "stage", "metadata_sha256",
            "stage_identity", "metadata_bytes", "event_id",
        }
        if set(journal) != keys or journal["kind"] != _SUBMIT_JOURNAL_KIND:
            raise IntegrityError("malformed submission journal envelope")
        if type(journal["journal_version"]) is not int or journal["journal_version"] != _SUBMIT_JOURNAL_VERSION:
            raise IntegrityError("unsupported submission journal version")
        name, version = journal["name"], journal["release_version"]
        if not isinstance(name, str) or not pkg.NAME_RE.fullmatch(name):
            raise IntegrityError("submission journal has an invalid skill name")
        if not isinstance(version, str):
            raise IntegrityError("submission journal has an invalid version")
        try:
            pkg.parse_version(version, recorded=True)
        except UsageError as exc:
            raise IntegrityError("submission journal has an invalid version") from exc
        event_id = journal["event_id"]
        if not isinstance(event_id, str) or not _EVENT_ID_RE.fullmatch(event_id):
            raise IntegrityError("submission journal has an invalid event id")
        if journal["stage"] != f".submit-{event_id}":
            raise IntegrityError("submission journal stage does not match its event id")
        identity = journal["stage_identity"]
        if (not isinstance(identity, list) or len(identity) != 2
                or any(type(value) is not int for value in identity) or identity[0] < 0 or identity[1] <= 0):
            raise IntegrityError("submission journal has an invalid directory identity")
        if not isinstance(journal["metadata_sha256"], str) or not re.fullmatch(r"[0-9a-f]{64}", journal["metadata_sha256"]):
            raise IntegrityError("submission journal has an invalid metadata digest")
        if type(journal["metadata_bytes"]) is not int or journal["metadata_bytes"] <= 0:
            raise IntegrityError("submission journal has an invalid metadata size")

    def _write_submit_journal(self, journal: dict, raw: bytes) -> None:
        self._validate_submit_journal(journal)
        if len(raw) > _SUBMIT_JOURNAL_MAX_BYTES:
            raise IntegrityError("submission intent exceeds its maximum size")
        root_fd = self._open_root_fd()
        temporary = f".submit-journal-{journal['event_id']}.tmp"
        try:
            try:
                self._lstat_at(root_fd, _SUBMIT_JOURNAL_NAME)
            except FileNotFoundError:
                pass
            else:
                raise Conflict("a transaction journal is already present")
            self._create_regular_at(root_fd, temporary, raw)
            try:
                rename_noreplace(root_fd, temporary, root_fd, _SUBMIT_JOURNAL_NAME)
            except AtomicPublishUnavailable as exc:
                raise IntegrityError(str(exc)) from exc
        finally:
            os.close(root_fd)
        # A rename can be visible before this fsync. Recovery repeats the exact
        # file+directory durability confirmation before auditing or publishing.
        self._sync_submission_root("journal")

    def _confirm_submit_journal(self, expected_raw: bytes) -> None:
        root_fd = self._open_root_fd()
        try:
            with self._open_regular_at(root_fd, _SUBMIT_JOURNAL_NAME, _SUBMIT_JOURNAL_MAX_BYTES) as (fd, size):
                with os.fdopen(fd, "rb", closefd=False) as stream:
                    if stream.read(size + 1) != expected_raw:
                        raise IntegrityError("submission journal changed after it was admitted")
                os.fsync(fd)
        finally:
            os.close(root_fd)
        self._sync_submission_root("journal-replay")

    def _mkdir_open_at(self, parent_fd: int, name: str) -> int:
        try:
            os.mkdir(name, 0o777, dir_fd=parent_fd)
            os.fsync(parent_fd)
        except FileExistsError:
            pass
        return self._open_dir_at(parent_fd, name)

    def _stage_submission(self, stage: str, files: dict[str, tuple[bytes, bool]], metadata: bytes) -> tuple[int, int]:
        """Materialize a complete, fsynced hidden generation before its intent."""
        root_fd = self._open_root_fd()
        try:
            os.mkdir(stage, 0o777, dir_fd=root_fd)
            os.fsync(root_fd)
            stage_fd = self._open_dir_at(root_fd, stage)
            try:
                package_fd = self._mkdir_open_at(stage_fd, "package")
                try:
                    pkg.write_tree_at(files, package_fd)
                finally:
                    os.close(package_fd)
                self._create_regular_at(stage_fd, "release.json", metadata, 0o600)
                os.fsync(stage_fd)
                opened = os.fstat(stage_fd)
                identity = (opened.st_dev, opened.st_ino)
                os.fsync(root_fd)
                self._require_submission_identity(self._lstat_at(root_fd, stage), identity)
                return identity
            finally:
                os.close(stage_fd)
        finally:
            os.close(root_fd)

    def _read_staged_tree(self, package_fd: int, manifest: dict) -> dict[str, tuple[bytes, bool]]:
        # The exact registered paths bound the traversal, rather than imposing
        # new depth or directory-count limits on previously valid packages.
        if len(manifest) > pkg.MAX_FILES:
            raise IntegrityError("staged package exceeds the file limit")
        expected: dict[str, dict[str, bool]] = {"": {}}
        for rel in manifest:
            pkg._check_relpath(rel)
            components = rel.split("/")
            prefix = ""
            for index, name in enumerate(components):
                directory = index < len(components) - 1
                if expected.setdefault(prefix, {}).setdefault(name, directory) != directory:
                    raise IntegrityError("submission manifest has overlapping file and directory paths")
                prefix = f"{prefix}/{name}" if prefix else name
        files: dict[str, tuple[bytes, bool]] = {}
        total = 0

        def walk(directory_fd: int, prefix: str) -> None:
            nonlocal total
            children = expected[prefix]
            names = set()
            with os.scandir(directory_fd) as entries:
                for entry in entries:
                    if entry.name not in children:
                        raise IntegrityError("staged package has an unexpected entry")
                    names.add(entry.name)
            if names != children.keys():
                raise IntegrityError("staged package is missing an expected entry")
            for name, directory in children.items():
                rel = f"{prefix}/{name}" if prefix else name
                if directory:
                    child_fd = self._open_dir_at(directory_fd, name)
                    try:
                        walk(child_fd, rel)
                    finally:
                        os.close(child_fd)
                else:
                    entry = self._lstat_at(directory_fd, name)
                    remaining = min(pkg.MAX_FILE_BYTES, pkg.MAX_TOTAL_BYTES - total)
                    data = self._read_regular_at(directory_fd, name, remaining)
                    total += len(data)
                    files[rel] = (data, bool(entry.st_mode & 0o111))

        walk(package_fd, "")
        return files

    @staticmethod
    def _require_submission_identity(entry: os.stat_result, identity: tuple[int, int]) -> None:
        if not stat.S_ISDIR(entry.st_mode) or (entry.st_dev, entry.st_ino) != identity:
            raise IntegrityError("submission directory identity does not match the staged release")

    def _validate_submission_directory(self, directory_fd: int, journal: dict) -> dict:
        self._require_submission_identity(os.fstat(directory_fd), tuple(journal["stage_identity"]))
        if set(os.listdir(directory_fd)) != {"package", "release.json"}:
            raise IntegrityError("submission stage has an unexpected inventory")
        raw = self._read_regular_at(directory_fd, "release.json", journal["metadata_bytes"])
        if len(raw) != journal["metadata_bytes"] or hashlib.sha256(raw).hexdigest() != journal["metadata_sha256"]:
            raise IntegrityError("submission metadata does not match its journal")
        release = self._strict_json(raw, "submission metadata")
        if not isinstance(release, dict) or not isinstance(release.get("files"), dict):
            raise IntegrityError("submission metadata must contain a file inventory")
        if release.get("name") != journal["name"] or release.get("version") != journal["release_version"]:
            raise IntegrityError("submission metadata names a different release")
        if release.get("status") != "pending" or release.get("review") is not None or release.get("withdrawal") is not None:
            raise IntegrityError("submission metadata is not an unreviewed release")
        provenance = release.get("provenance")
        if not isinstance(provenance, dict) or provenance.get("store_id") != self.config()["store_id"]:
            raise IntegrityError("submission metadata belongs to a different store")
        if provenance.get("origin") != {"type": "submission"}:
            raise IntegrityError("submission metadata has an invalid origin")
        actor = provenance.get("submitted_by")
        if (not isinstance(actor, dict) or set(actor) != {"actor", "kind", "authenticated"}
                or type(actor["authenticated"]) is not bool or "source" not in provenance):
            raise IntegrityError("submission metadata has invalid audit provenance")
        package_fd = self._open_dir_at(directory_fd, "package")
        try:
            files = self._read_staged_tree(package_fd, release["files"])
        finally:
            os.close(package_fd)
        if pkg.manifest(files) != release["files"] or pkg.tree_digest(files) != release.get("digest"):
            raise IntegrityError("submission package does not match the recorded inventory and digest")
        pkg.require_valid(files, expected_name=journal["name"])
        return release

    def _open_version_parent(self, journal: dict, create: bool) -> int | None:
        root_fd = self._open_root_fd()
        try:
            skills_fd = self._open_dir_at(root_fd, "skills")
            try:
                try:
                    name_fd = self._open_dir_at(skills_fd, journal["name"])
                except FileNotFoundError:
                    if not create:
                        return None
                    os.mkdir(journal["name"], 0o777, dir_fd=skills_fd)
                    os.fsync(skills_fd)
                    # Preserve the store's first-use durability contract for
                    # callers that observe directory durability through pkg.
                    pkg.sync_directory(self.root / "skills" / journal["name"])
                    pkg.sync_directory(self.root / "skills")
                    name_fd = self._open_dir_at(skills_fd, journal["name"])
                try:
                    try:
                        return self._open_dir_at(name_fd, "versions")
                    except FileNotFoundError:
                        if not create:
                            return None
                        os.mkdir("versions", 0o777, dir_fd=name_fd)
                        os.fsync(name_fd)
                        pkg.sync_directory(self.root / "skills" / journal["name"] / "versions")
                        pkg.sync_directory(self.root / "skills" / journal["name"])
                        return self._open_dir_at(name_fd, "versions")
                finally:
                    os.close(name_fd)
            finally:
                os.close(skills_fd)
        finally:
            os.close(root_fd)

    def _submission_locations(self, journal: dict) -> tuple[bool, bool]:
        root_fd = self._open_root_fd()
        try:
            try:
                stage_st = self._lstat_at(root_fd, journal["stage"])
            except FileNotFoundError:
                stage_exists = False
            else:
                if not stat.S_ISDIR(stage_st.st_mode):
                    raise IntegrityError("submission stage is not a directory")
                stage_exists = True
        finally:
            os.close(root_fd)
        parent_fd = self._open_version_parent(journal, create=False)
        if parent_fd is None:
            return stage_exists, False
        try:
            try:
                destination = self._lstat_at(parent_fd, journal["release_version"])
            except FileNotFoundError:
                return stage_exists, False
            if not stat.S_ISDIR(destination.st_mode):
                raise IntegrityError("submission destination is not a directory")
            return stage_exists, True
        finally:
            os.close(parent_fd)

    def _validate_stage(self, journal: dict) -> dict:
        root_fd = self._open_root_fd()
        try:
            stage_fd = self._open_dir_at(root_fd, journal["stage"])
            try:
                return self._validate_submission_directory(stage_fd, journal)
            finally:
                os.close(stage_fd)
        finally:
            os.close(root_fd)

    def _validate_destination(self, journal: dict) -> dict:
        parent_fd = self._open_version_parent(journal, create=False)
        if parent_fd is None:
            raise IntegrityError("submission destination parent is missing")
        try:
            destination_fd = self._open_dir_at(parent_fd, journal["release_version"])
            try:
                return self._validate_submission_directory(destination_fd, journal)
            finally:
                os.close(destination_fd)
        finally:
            os.close(parent_fd)

    def _sync_version_parent(self, journal: dict) -> None:
        parent_fd = self._open_version_parent(journal, create=False)
        if parent_fd is None:
            raise IntegrityError("submission destination parent is missing")
        try:
            os.fsync(parent_fd)
        finally:
            os.close(parent_fd)

    def _sync_matching_submission_audit(self, expected: dict) -> bool:
        root_fd = self._open_root_fd()
        try:
            try:
                self._lstat_at(root_fd, "audit.jsonl")
            except FileNotFoundError:
                return False
            match = False
            with self._open_regular_at(root_fd, "audit.jsonl") as (fd, remaining):
                with os.fdopen(fd, "rb", closefd=False) as stream:
                    while remaining:
                        line = stream.readline(remaining + 1)
                        if not line or len(line) > remaining:
                            raise IntegrityError("audit log changed size while it was read")
                        remaining -= len(line)
                        if not line.strip():
                            continue
                        entry = self._strict_json(line, "audit entry")
                        if not isinstance(entry, dict):
                            raise IntegrityError("audit entry must contain an object")
                        if entry.get("event_id") != expected["event_id"]:
                            continue
                        if match:
                            raise IntegrityError("submission audit event id is not unique")
                        actual = {
                            "event_id": entry.get("event_id"),
                            "actor": {"actor": entry.get("actor"), "kind": entry.get("actor_kind"),
                                      "authenticated": entry.get("authenticated")},
                            "action": entry.get("action"),
                            "subject": entry.get("subject"),
                            "details": entry.get("details"),
                        }
                        if self._json_bytes(actual) != self._json_bytes(expected) or entry.get("hash") != _entry_hash(entry):
                            raise IntegrityError("submission audit event does not match its journal")
                        match = True
                if match:
                    os.fsync(fd)
            if match:
                self._sync_audit_directory(root_fd)
        finally:
            os.close(root_fd)
        return match

    def _ensure_submission_audit(self, event: dict, *, allow_append: bool) -> None:
        if not self._sync_matching_submission_audit(event):
            if not allow_append:
                raise IntegrityError("published submission has no durable matching audit event")
            self._audit(event["actor"], event["action"], event["subject"], event["details"], event["event_id"])
            if not self._sync_matching_submission_audit(event):
                raise IntegrityError("submission audit event was not durably published")

    def _clear_submission_journal(self, raw: bytes) -> None:
        root_fd = self._open_root_fd()
        try:
            if self._read_regular_at(root_fd, _SUBMIT_JOURNAL_NAME, _SUBMIT_JOURNAL_MAX_BYTES) != raw:
                raise IntegrityError("submission journal changed before completion")
            os.unlink(_SUBMIT_JOURNAL_NAME, dir_fd=root_fd)
        finally:
            os.close(root_fd)
        self._sync_submission_root("journal-cleared")

    def _recover_submission(self, journal: dict, raw: bytes) -> dict:
        self._validate_submit_journal(journal)
        # Never allow a merely visible rename to authorize the audit/publication
        # sequence. A failed confirmation leaves the closed intent untouched.
        self._confirm_submit_journal(raw)
        stage_exists, destination_exists = self._submission_locations(journal)
        if stage_exists and destination_exists:
            raise Conflict("submission recovery found both its stage and immutable destination")
        if not stage_exists and not destination_exists:
            raise IntegrityError("submission recovery found neither stage nor destination")
        if destination_exists:
            release = self._validate_destination(journal)
            # A post-rename replay must prove the earlier audit; it may not turn
            # an unaudited orphan into a valid publication.
            self._ensure_submission_audit(self._submission_event(release, journal["event_id"]), allow_append=False)
            self._sync_submission_root("publish-source-replay")
            self._sync_version_parent(journal)
            self._validate_destination(journal)
            self._clear_submission_journal(raw)
            return release
        release = self._validate_stage(journal)
        self._ensure_submission_audit(self._submission_event(release, journal["event_id"]), allow_append=True)
        stage_exists, destination_exists = self._submission_locations(journal)
        if not stage_exists or destination_exists:
            raise Conflict("submission stage or destination changed before publication")
        parent_fd = self._open_version_parent(journal, create=True)
        assert parent_fd is not None
        root_fd = self._open_root_fd()
        try:
            stage = journal["stage"]
            version = journal["release_version"]
            identity = tuple(journal["stage_identity"])
            stage_fd = self._open_dir_at(root_fd, stage)
            try:
                self._validate_submission_directory(stage_fd, journal)
                self._require_submission_identity(self._lstat_at(root_fd, stage), identity)
                try:
                    # A trailing slash requires a directory at the syscall,
                    # so even a late symlink substitution cannot be renamed.
                    rename_noreplace(root_fd, stage + "/", parent_fd, version)
                except FileExistsError as exc:
                    raise Conflict(f"{journal['name']}@{version} already exists; versions are immutable, choose a new version") from exc
                except OSError as exc:
                    if isinstance(exc, (AtomicPublishUnavailable, NotADirectoryError)) or exc.errno == errno.ELOOP:
                        raise IntegrityError("cannot atomically publish the staged submission directory") from exc
                    raise
                self._require_submission_identity(self._lstat_at(parent_fd, version), identity)
            finally:
                os.close(stage_fd)
        finally:
            os.close(root_fd)
            os.close(parent_fd)
        # Both changed parents must be durable before the intent can disappear.
        self._sync_submission_root("publish-source")
        self._sync_version_parent(journal)
        release = self._validate_destination(journal)
        self._clear_submission_journal(raw)
        return release

    def audit(self, limit: int = 50, subject: str | None = None) -> list[dict]:
        path = self.root / "audit.jsonl"
        entries = [json.loads(line) for line in path.read_text().splitlines() if line.strip()] if path.exists() else []
        if subject:
            entries = [e for e in entries if e["subject"] == subject or e["subject"].startswith(subject + "@")]
        return entries[-limit:] if limit else entries

    # ------------------------------------------------------------ helpers

    def _skill_names(self) -> list[str]:
        d = self.root / "skills"
        return sorted(p.name for p in d.iterdir() if p.is_dir() and not p.name.startswith(".")) if d.is_dir() else []

    def _version_dir(self, name: str, version: str) -> Path:
        if not pkg.NAME_RE.match(name or ""):
            raise UsageError(f"invalid skill name {name!r}")
        pkg.parse_version(version, recorded=True)
        return self.root / "skills" / name / "versions" / version

    def _releases(self, name: str, *, missing_ok: bool = False) -> list[dict]:
        d = self.root / "skills" / name / "versions"
        if not pkg.NAME_RE.match(name or ""):
            raise NotFound(f"no skill named {name!r} in the store")
        if missing_ok:
            # Only an absent skill entry is an empty comparison. An existing
            # entry with missing versions or invalid metadata is still an error.
            try:
                d.parent.lstat()
            except FileNotFoundError:
                return []
        if not d.is_dir():
            raise NotFound(f"no skill named {name!r} in the store")
        out = [read_json(p / "release.json") for p in d.iterdir() if not p.name.startswith(".") and (p / "release.json").is_file()]
        return sorted(out, key=lambda r: pkg.parse_version(r["version"], recorded=True))

    @staticmethod
    def _latest_reviewed(releases: list[dict]) -> dict | None:
        reviewed = [r for r in releases if r["status"] == "reviewed"]
        stable = [r for r in reviewed if not pkg.is_prerelease(r["version"], recorded=True)]
        pool = stable or reviewed
        return pool[-1] if pool else None

    @staticmethod
    def _summary(r: dict) -> dict:
        prov = r["provenance"]
        return {
            "version": r["version"],
            "status": r["status"],
            "digest": r["digest"],
            "submitted_by": prov["submitted_by"]["actor"],
            "submitted_at": prov["submitted_at"],
            "reviewed_by": (r.get("review") or {}).get("reviewer"),
            "changelog": r.get("changelog", ""),
        }

    def _is_reviewer(self, actor: dict) -> bool:
        return actor.get("actor") in self.config()["policy"]["reviewers"]

    def _require_reviewer(self, actor: dict, submitted_by: dict, what: str) -> None:
        policy = self.config()["policy"]
        who = actor.get("actor")
        if who not in policy["reviewers"]:
            raise PermissionDenied(f"{who!r} is not a reviewer for this store; {what} needs an authorised reviewer")
        if actor.get("kind") == "agent" and not policy.get("allow_agent_review"):
            raise PermissionDenied(f"agents may not review in this store; {what} needs a human reviewer")
        if who == submitted_by.get("actor") and not policy.get("allow_self_review"):
            raise PermissionDenied(f"{who!r} submitted this content and cannot also review it")

    # ------------------------------------------------------------ discovery

    def list_skills(self, query: str | None = None, include_unreviewed: bool = False) -> list[dict]:
        terms = (query or "").casefold().split()
        out = []
        for name in self._skill_names():
            releases = self._releases(name)
            latest = self._latest_reviewed(releases)
            if not latest and not include_unreviewed:
                continue
            shown = latest or releases[-1]
            haystack = f"{name} {shown.get('description', '')}".casefold()
            if any(t not in haystack for t in terms):
                continue
            out.append(
                {
                    "name": name,
                    "description": shown.get("description", ""),
                    "latest_reviewed": latest["version"] if latest else None,
                    "versions": [
                        {"version": r["version"], "status": r["status"]}
                        for r in releases
                        if include_unreviewed or r["status"] in ("reviewed", "withdrawn")
                    ],
                }
            )
        return out

    def skill_info(self, name: str) -> dict:
        releases = self._releases(name)
        latest = self._latest_reviewed(releases)
        shown = latest or releases[-1]
        return {
            "name": name,
            "description": shown.get("description", ""),
            "latest_reviewed": latest["version"] if latest else None,
            "versions": [self._summary(r) for r in releases],
            "open_proposals": [p["id"] for p in self.list_proposals(skill=name, status="open")],
        }

    def release(self, name: str, version: str | None = None) -> dict:
        """Full release record. Without a version: the latest reviewed release."""
        releases = self._releases(name)
        if version is None:
            latest = self._latest_reviewed(releases)
            if not latest:
                raise NotReviewed(f"skill {name!r} has no reviewed version yet")
            return latest
        for r in releases:
            if r["version"] == version:
                return r
        pkg.parse_version(version)
        raise NotFound(f"skill {name!r} has no version {version}")

    def _tree(self, name: str, version: str) -> dict:
        release = self.release(name, version)
        files = pkg.read_tree(self._version_dir(name, version) / "package")
        pkg.verify_digest(files, release["digest"], f"{name}@{version} in store {self.location}")
        return files

    def package(self, name: str, version: str) -> bytes:
        """The package archive, verified against the recorded digest first."""
        return pkg.pack(self._tree(name, version))

    def skill_instructions(self, name: str, version: str, digest: str) -> dict:
        if not isinstance(digest, str) or not pkg.DIGEST_RE.fullmatch(digest):
            raise UsageError("invalid instructions digest")
        if not isinstance(version, str):
            raise UsageError("an exact release version is required")
        release = self.release(name, version)
        if release["status"] != "reviewed":
            raise NotReviewed("instructions are available for reviewed catalog releases")
        if release["digest"] != digest:
            raise Conflict("the selected release digest differs")
        try:
            files = pkg.read_tree(self._version_dir(name, version) / "package")
            pkg.verify_digest(files, digest, "selected reviewed release")
            pkg.require_valid(files, expected_name=name)
        except (OSError, ValidationFailed, IntegrityError):
            raise IntegrityError("the selected release package failed verification") from None
        current = self.release(name, version)
        if current["status"] != "reviewed":
            raise NotReviewed("instructions are available for reviewed catalog releases")
        if current["digest"] != digest:
            raise Conflict("the selected release digest differs")
        return {"name": name, "version": version, "digest": digest, "text": files["SKILL.md"][0].decode("utf-8")}

    def diff(self, name: str, from_version: str, to_version: str) -> dict:
        old, new = self._tree(name, from_version), self._tree(name, to_version)
        result = pkg.diff_trees(old, new, f"{name}@{from_version}", f"{name}@{to_version}")
        return {"name": name, "from": from_version, "to": to_version, **result}

    # ------------------------------------------------------------ publishing

    def submit(
        self,
        package_bytes: bytes,
        version: str,
        actor: dict,
        source: dict | None = None,
        changelog: str = "",
    ) -> dict:
        """Validate a package and record it as a ``pending`` candidate.

        A candidate is never authoritative: it needs :meth:`review`.
        """
        pkg.parse_version(version)
        try:
            files = pkg.unpack(package_bytes)
            report = pkg.require_valid(files)
        except ValidationFailed as exc:
            with self._lock():
                self._audit(actor, "version.submit_rejected", f"?@{version}", {"errors": (exc.details.get("report") or {}).get("errors", [])})
            raise
        name = report["name"]
        with self._lock():
            vdir = self._version_dir(name, version)
            if os.path.lexists(vdir):
                raise Conflict(f"{name}@{version} already exists; versions are immutable, choose a new version")
            release = self._release_record(name, version, files, report, actor, source, changelog, origin={"type": "submission"})
            event_id = secrets.token_hex(16)
            metadata = self._json_bytes(release)
            # The hidden stage is complete and durable before its closed intent
            # can become visible. It is deliberately outside skills/ so readers
            # never observe an empty public skill during a failed submission.
            stage_identity = self._stage_submission(f".submit-{event_id}", files, metadata)
            journal, raw = self._make_submit_journal(release, metadata, event_id, stage_identity)
            # Do not make a staged tree authoritative until the replay reader
            # admits it under the same inventory and identity rules.
            self._validate_stage(journal)
            self._write_submit_journal(journal, raw)
            return self._recover_submission(journal, raw)

    def _release_record(self, name, version, files, report, actor, source, changelog, origin, status="pending", review=None) -> dict:
        return {
            "name": name,
            "version": version,
            "status": status,
            "description": report["description"],
            "digest": pkg.tree_digest(files),
            "files": pkg.manifest(files),
            "changelog": changelog or "",
            "provenance": {
                "store_id": self.config()["store_id"],
                "submitted_by": {"actor": actor.get("actor"), "kind": actor.get("kind"), "authenticated": bool(actor.get("authenticated"))},
                "submitted_at": now(),
                "source": source or {"type": "unspecified"},
                "origin": origin,
            },
            "validation": {**report, "validated_at": now(), "validator": f"skillstore {__version__}"},
            "review": review,
            "withdrawal": None,
        }

    def _write_release(self, name, version, files, report, actor, source, changelog, origin, status="pending", review=None) -> dict:
        vdir = self._version_dir(name, version)
        release = self._release_record(name, version, files, report, actor, source, changelog, origin, status, review)
        staging = vdir.parent / f".{version}.{secrets.token_hex(4)}.tmp"
        try:
            pkg.write_tree(files, staging / "package")
            write_json(staging / "release.json", release)
            os.replace(staging, vdir)
            pkg.sync_directory(vdir.parent)
            pkg.sync_directory(vdir.parent.parent)
        except BaseException:
            shutil.rmtree(staging, ignore_errors=True)
            raise
        return release

    def review(self, name: str, version: str, decision: str, actor: dict, note: str = "") -> dict:
        """Explicit review of a pending candidate: ``approve`` or ``reject``."""
        if decision not in ("approve", "reject"):
            raise UsageError("decision must be 'approve' or 'reject'")
        with self._lock():
            release = self.release(name, version)
            if release["status"] != "pending":
                raise Conflict(f"{name}@{version} is {release['status']}, not pending review")
            self._require_reviewer(actor, release["provenance"]["submitted_by"], f"reviewing {name}@{version}")
            if decision == "approve":
                files = self._tree(name, version)  # digest re-verified
                pkg.require_valid(files, expected_name=name)  # validation re-run at review time
            release["status"] = "reviewed" if decision == "approve" else "rejected"
            release["review"] = {
                "decision": decision,
                "reviewer": actor["actor"],
                "reviewer_kind": actor.get("kind"),
                "authenticated": bool(actor.get("authenticated")),
                "reviewed_at": now(),
                "note": note,
                "digest_reviewed": release["digest"],
            }
            self._commit_records([(self._version_dir(name, version) / "release.json", release)], [
                {"actor": actor, "action": f"version.{'approved' if decision == 'approve' else 'rejected'}", "subject": f"{name}@{version}", "details": {"digest": release["digest"], "note": note}}])
        return release

    def withdraw(self, name: str, version: str, actor: dict, reason: str) -> dict:
        """Mark a reviewed version as bad. It stays inspectable but is no longer offered."""
        if not reason:
            raise UsageError("a reason is required to withdraw a version")
        with self._lock():
            release = self.release(name, version)
            if release["status"] != "reviewed":
                raise Conflict(f"{name}@{version} is {release['status']}; only reviewed versions can be withdrawn")
            if not self._is_reviewer(actor):
                raise PermissionDenied(f"{actor.get('actor')!r} is not a reviewer for this store")
            release["status"] = "withdrawn"
            release["withdrawal"] = {"by": actor["actor"], "at": now(), "reason": reason}
            self._commit_records([(self._version_dir(name, version) / "release.json", release)], [
                {"actor": actor, "action": "version.withdrawn", "subject": f"{name}@{version}", "details": {"digest": release["digest"], "reason": reason}}])
        return release

    # ------------------------------------------------------------ proposals

    def _proposal_dir(self, proposal_id: str) -> Path:
        if not proposal_id or not proposal_id.replace("-", "").isalnum():
            raise UsageError(f"invalid proposal id {proposal_id!r}")
        d = self.root / "proposals" / proposal_id
        if not (d / "proposal.json").is_file():
            raise NotFound(f"no proposal {proposal_id!r}")
        return d

    def propose(
        self,
        package_bytes: bytes,
        skill: str,
        actor: dict,
        rationale: str,
        base_version: str | None = None,
        source: dict | None = None,
    ) -> dict:
        """Record an improvement proposal for an existing skill.

        A proposal is not a version and cannot be installed. It becomes a
        release only through :meth:`decide_proposal` by a reviewer.
        """
        if not rationale or not rationale.strip():
            raise UsageError("a rationale is required for a proposal")
        base = self.release(skill, base_version)
        if base["status"] not in ("reviewed", "withdrawn"):
            raise NotReviewed(f"proposals must build on a reviewed version; {skill}@{base['version']} is {base['status']}")
        try:
            files = pkg.unpack(package_bytes)
            report = pkg.require_valid(files, expected_name=skill)
        except ValidationFailed as exc:
            with self._lock():
                self._audit(actor, "proposal.submit_rejected", skill, {"errors": (exc.details.get("report") or {}).get("errors", [])})
            raise
        digest = pkg.tree_digest(files)
        if digest == base["digest"]:
            raise Conflict(f"proposal is identical to {skill}@{base['version']}; nothing to propose")
        with self._lock():
            existing = [p.name for p in (self.root / "proposals").iterdir() if p.is_dir() and not p.name.startswith(".")]
            pid = f"p{len(existing) + 1:04d}-{secrets.token_hex(2)}"
            proposal = {
                "id": pid,
                "skill": skill,
                "base_version": base["version"],
                "base_digest": base["digest"],
                "status": "open",
                "rationale": rationale.strip(),
                "digest": digest,
                "files": pkg.manifest(files),
                "submitted_by": {"actor": actor.get("actor"), "kind": actor.get("kind"), "authenticated": bool(actor.get("authenticated"))},
                "submitted_at": now(),
                "source": source or {"type": "unspecified"},
                "validation": {**report, "validated_at": now(), "validator": f"skillstore {__version__}"},
                "decision": None,
            }
            staging = self.root / "proposals" / f".{pid}.tmp"
            pkg.write_tree(files, staging / "package")
            write_json(staging / "proposal.json", proposal)
            os.replace(staging, self.root / "proposals" / pid)
            pkg.sync_directory(self.root / "proposals")
            self._audit(actor, "proposal.submitted", f"{skill}#{pid}", {"digest": digest, "base_version": base["version"]})
        return proposal

    def list_proposals(self, skill: str | None = None, status: str | None = None) -> list[dict]:
        d = self.root / "proposals"
        out = []
        for p in sorted(d.iterdir()) if d.is_dir() else []:
            if not (p / "proposal.json").is_file():
                continue
            rec = read_json(p / "proposal.json")
            if (skill and rec["skill"] != skill) or (status and rec["status"] != status):
                continue
            out.append({k: rec[k] for k in ("id", "skill", "base_version", "status", "rationale", "digest", "submitted_by", "submitted_at", "decision")})
        return out

    def proposal(self, proposal_id: str) -> dict:
        return read_json(self._proposal_dir(proposal_id) / "proposal.json")

    def _proposal_tree(self, proposal_id: str) -> dict:
        d = self._proposal_dir(proposal_id)
        rec = read_json(d / "proposal.json")
        files = pkg.read_tree(d / "package")
        pkg.verify_digest(files, rec["digest"], f"proposal {proposal_id}")
        return files

    def proposal_diff(self, proposal_id: str) -> dict:
        rec = self.proposal(proposal_id)
        base = self._tree(rec["skill"], rec["base_version"])
        result = pkg.diff_trees(base, self._proposal_tree(proposal_id), f"{rec['skill']}@{rec['base_version']}", f"proposal-{proposal_id}")
        return {"id": proposal_id, "skill": rec["skill"], "base_version": rec["base_version"], **result}

    def decide_proposal(
        self,
        proposal_id: str,
        decision: str,
        actor: dict,
        note: str = "",
        version: str | None = None,
        changelog: str | None = None,
    ) -> dict:
        """Reviewer decision on a proposal.

        ``accept`` re-validates the content and publishes it as a new reviewed
        version (``version`` required) whose provenance names the proposal,
        proposer and reviewer. ``reject`` records the reason; nothing is published.
        """
        if decision not in ("accept", "reject"):
            raise UsageError("decision must be 'accept' or 'reject'")
        with self._lock():
            d = self._proposal_dir(proposal_id)
            rec = read_json(d / "proposal.json")
            if rec["status"] != "open":
                raise Conflict(f"proposal {proposal_id} is already {rec['status']}")
            self._require_reviewer(actor, rec["submitted_by"], f"deciding proposal {proposal_id}")
            release = None
            events = []
            if decision == "accept":
                if not version:
                    raise UsageError("accepting a proposal requires the version to publish it as")
                pkg.parse_version(version)
                skill = rec["skill"]
                files = self._proposal_tree(proposal_id)  # digest verified
                report = pkg.require_valid(files, expected_name=skill)  # validation re-run
                review = {
                    "decision": "approve",
                    "reviewer": actor["actor"],
                    "reviewer_kind": actor.get("kind"),
                    "authenticated": bool(actor.get("authenticated")),
                    "reviewed_at": now(),
                    "note": note,
                    "digest_reviewed": rec["digest"],
                }
                if self._version_dir(skill, version).exists():
                    release = self.release(skill, version)
                    if release["status"] != "pending" or release["provenance"]["origin"].get("proposal_id") != proposal_id or release["digest"] != rec["digest"]:
                        raise Conflict(f"{skill}@{version} already exists; choose a new version")
                else:
                    release = self._write_release(
                        skill, version, files, report, rec["submitted_by"], rec["source"],
                        changelog or rec["rationale"],
                        origin={"type": "proposal", "proposal_id": proposal_id, "base_version": rec["base_version"]})
                release["status"], release["review"] = "reviewed", review
                events.append({"actor":actor,"action":"version.approved","subject":f"{skill}@{version}","details":{"digest":release["digest"],"note":note,"proposal_id":proposal_id}})
            rec["status"] = "accepted" if decision == "accept" else "rejected"
            rec["decision"] = {
                "decision": decision,
                "reviewer": actor["actor"],
                "decided_at": now(),
                "note": note,
                "released_version": version if decision == "accept" else None,
            }
            records = [(d / "proposal.json", rec)]
            if release:
                records.append((self._version_dir(rec["skill"], version) / "release.json", release))
            events.append({"actor":actor,"action":f"proposal.{rec['status']}","subject":f"{rec['skill']}#{proposal_id}","details":{"note":note,"released_version":rec["decision"]["released_version"]}})
            self._commit_records(records, events)
        return {"proposal": rec, "release": release}

    # ------------------------------------------------------------ integrity

    def verify(self) -> dict:
        """Check every stored package against its digest and the audit chain."""
        problems: list[str] = []
        checked = 0
        entries = self.audit(limit=0)
        prev = "0" * 64
        for i, e in enumerate(entries):
            if e.get("seq") != i or e.get("prev") != prev or _entry_hash(e) != e.get("hash"):
                problems.append(f"audit log entry {i} breaks the hash chain (edited, removed or reordered)")
                break
            prev = e["hash"]
        approved = {e["subject"]: e["details"].get("digest") for e in entries if e["action"] == "version.approved"}
        submitted = {e["subject"]: e["details"].get("digest") for e in entries if e["action"] == "version.submitted"}
        for name in self._skill_names():
            for r in self._releases(name):
                ref = f"{name}@{r['version']}"
                checked += 1
                try:
                    files = pkg.read_tree(self._version_dir(name, r["version"]) / "package")
                    pkg.verify_digest(files, r["digest"], ref)
                except (IntegrityError, ValidationFailed) as exc:
                    problems.append(exc.message)
                recorded = approved.get(ref) if r["status"] in ("reviewed", "withdrawn") else submitted.get(ref)
                if recorded is None:
                    problems.append(f"{ref} is {r['status']} but the audit log has no matching record")
                elif recorded != r["digest"]:
                    problems.append(f"{ref} digest {r['digest']} differs from the audited digest {recorded}")
        for p in self.list_proposals():
            checked += 1
            try:
                self._proposal_tree(p["id"])
            except (IntegrityError, ValidationFailed) as exc:
                problems.append(exc.message)
        return {"ok": not problems, "checked": checked, "audit_entries": len(entries), "problems": problems}
