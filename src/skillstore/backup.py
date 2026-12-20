"""Private, local-only backups of explicitly selected skill trees.

The caller supplies a quiescent skill tree, directly or via a Hermes profile.
This module binds source and destination directories through file descriptors and
archives only regular files and directories in the selected tree. It is not a
cross-machine snapshot protocol and does not attempt to make a hostile,
same-UID source tree atomic.
"""

from __future__ import annotations

import errno
import fcntl
import gzip
import hashlib
import io
import os
import re
import stat
import tarfile
from time import monotonic
import uuid
import zlib
from dataclasses import dataclass
from datetime import datetime, timezone

from ._submit import rename_noreplace


_MAX_FILES = 10_000
_MAX_ENTRIES = 20_000
_MAX_DEPTH = 32
_MAX_FILE_BYTES = 64 * 1024 * 1024
_MAX_TOTAL_BYTES = 512 * 1024 * 1024
_DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
_FILE_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
_OUTPUT_FLAGS = os.O_RDWR | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
_AUTO_PARTIAL_PREFIX = ".skillstore-auto-backup-"
_AUTO_ARCHIVE_NAME = re.compile(r"hermes-auto-([a-f0-9]{64})\.tar\.gz")
_AUTO_COMPARE_SECONDS = 15
_MAX_AUTO_PARTIALS = 3


@dataclass
class _ArchiveBudget:
    files: int = 0
    entries: int = 0
    total_bytes: int = 0


def _absolute_components(path: str, label: str) -> tuple[str, tuple[str, ...]]:
    """Return a strict absolute spelling suitable for descriptor walking."""
    if not isinstance(path, str) or not path or not path.startswith("/"):
        raise ValueError(f"{label} must be an absolute path")
    if path == "/" or path.endswith("/") or "//" in path:
        raise ValueError(f"{label} must use a canonical absolute path")
    components = tuple(path[1:].split("/"))
    if any(component in ("", ".", "..") for component in components):
        raise ValueError(f"{label} must use a canonical absolute path")
    return path, components


def _open_absolute_directory(path: str, label: str) -> int:
    """Open every component of *path* without following an ancestor symlink."""
    _, components = _absolute_components(path, label)
    current = os.open("/", _DIR_FLAGS)
    try:
        for component in components:
            child = os.open(component, _DIR_FLAGS, dir_fd=current)
            os.close(current)
            current = child
        return current
    except BaseException:
        os.close(current)
        raise


def _same_object(left: os.stat_result, right: os.stat_result) -> bool:
    return (
        left.st_dev,
        left.st_ino,
        left.st_mode,
        left.st_nlink,
        left.st_size,
        left.st_mtime_ns,
        left.st_ctime_ns,
    ) == (
        right.st_dev,
        right.st_ino,
        right.st_mode,
        right.st_nlink,
        right.st_size,
        right.st_mtime_ns,
        right.st_ctime_ns,
    )


def _tar_info(name: str, source: os.stat_result, kind: bytes, *, stable=False) -> tarfile.TarInfo:
    info = tarfile.TarInfo(name)
    info.type = kind
    info.mode = source.st_mode & 0o777
    info.mtime = 0 if stable else int(source.st_mtime)
    info.uid = 0
    info.gid = 0
    if kind == tarfile.REGTYPE:
        info.size = source.st_size
    return info


def _add_tree(
    archive: tarfile.TarFile,
    directory_fd: int,
    archive_name: str,
    budget: _ArchiveBudget,
    depth: int = 0,
    *, stable: bool = False,
) -> None:
    """Copy a descriptor-held directory recursively, rejecting unsafe entries."""
    names = []
    with os.scandir(directory_fd) as entries:
        for entry in entries:
            # Legacy metadata is excluded in all backups. Automatic snapshots
            # also ignore Hermes' root metadata (e.g. usage, locks, archives).
            if depth == 0 and (entry.name == ".skillstore" or (stable and entry.name.startswith("."))):
                continue
            budget.entries += 1
            if budget.entries > _MAX_ENTRIES or depth >= _MAX_DEPTH:
                raise ValueError("skills tree exceeds archive safety limit")
            names.append(entry.name)
    for name in sorted(names):
        if any(c in "\\:" or ord(c) < 32 or 0x7f <= ord(c) <= 0x9f or 0xd800 <= ord(c) <= 0xdfff for c in name):
            raise ValueError("unsafe archive member name")
        before = os.stat(name, dir_fd=directory_fd, follow_symlinks=False)
        child_name = f"{archive_name}/{name}"
        mode = before.st_mode
        if stat.S_ISDIR(mode):
            child_fd = os.open(name, _DIR_FLAGS, dir_fd=directory_fd)
            try:
                opened = os.fstat(child_fd)
                if not stat.S_ISDIR(opened.st_mode) or not _same_object(before, opened):
                    raise ValueError(f"source entry changed while archiving: {child_name}")
                archive.addfile(_tar_info(child_name, opened, tarfile.DIRTYPE, stable=stable))
                _add_tree(archive, child_fd, child_name, budget, depth + 1, stable=stable)
                if not _same_object(opened, os.stat(name, dir_fd=directory_fd, follow_symlinks=False)):
                    raise ValueError(f"source entry changed while archiving: {child_name}")
            finally:
                os.close(child_fd)
            continue
        if not stat.S_ISREG(mode) or before.st_nlink != 1:
            raise ValueError(f"unsupported source entry: {child_name}")
        if before.st_size > _MAX_FILE_BYTES:
            raise ValueError(f"source file exceeds size limit: {child_name}")
        if budget.files >= _MAX_FILES or budget.total_bytes + before.st_size > _MAX_TOTAL_BYTES:
            raise ValueError("skills tree exceeds archive safety limit")

        child_fd = os.open(name, _FILE_FLAGS, dir_fd=directory_fd)
        try:
            opened = os.fstat(child_fd)
            if not stat.S_ISREG(opened.st_mode) or opened.st_nlink != 1 or not _same_object(before, opened):
                raise ValueError(f"source entry changed while archiving: {child_name}")
            reader = io.FileIO(child_fd, mode="rb", closefd=False)
            try:
                archive.addfile(_tar_info(child_name, opened, tarfile.REGTYPE, stable=stable), reader)
            finally:
                reader.close()
            if (not _same_object(opened, os.fstat(child_fd)) or
                    not _same_object(opened, os.stat(name, dir_fd=directory_fd, follow_symlinks=False))):
                raise ValueError(f"source entry changed while archiving: {child_name}")
            budget.files += 1
            budget.total_bytes += opened.st_size
        finally:
            os.close(child_fd)


def _sha256_from_fd(fd: int, deadline: float | None = None) -> str:
    digest = hashlib.sha256()
    os.lseek(fd, 0, os.SEEK_SET)
    while chunk := os.read(fd, 1024 * 1024):
        if deadline is not None:
            _check_comparison_time(deadline)
        digest.update(chunk)
    return digest.hexdigest()


def _directory_key(fd):
    st = os.fstat(fd)
    return st.st_dev, st.st_ino


def _require_current_directory(path, fd):
    current = _open_absolute_directory(path, "backup directory binding")
    try:
        if _directory_key(current) != _directory_key(fd):
            raise ValueError("backup directory binding changed while archiving")
    finally:
        os.close(current)


def _private_directory(fd):
    st = os.fstat(fd)
    if st.st_uid != os.geteuid() or stat.S_IMODE(st.st_mode) & 0o077:
        raise ValueError("output parent must be an operator-owned private directory")


class HermesBackup:
    """Bind the operator's configured directories, not MCP caller paths."""

    def __init__(self, profile_root, destination):
        self.profile, _ = _absolute_components(profile_root, "profile_root")
        self.destination, _ = _absolute_components(destination, "backup directory")
        if self.destination == self.profile or self.destination.startswith(self.profile + "/"):
            raise ValueError("output must not be within profile_root")
        source_fd = _open_absolute_directory(self.profile, "profile_root")
        try:
            destination_fd = _open_absolute_directory(self.destination, "backup directory")
            try:
                _private_directory(destination_fd)
                skills_fd = os.open("skills", _DIR_FLAGS, dir_fd=source_fd)
                try:
                    self._keys = (_directory_key(source_fd), _directory_key(destination_fd), _directory_key(skills_fd))
                finally:
                    os.close(skills_fd)
            finally:
                os.close(destination_fd)
        finally:
            os.close(source_fd)

    def create(self):
        date = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        output = f"{self.destination}/hermes-skills-{date}-{uuid.uuid4().hex}.tar.gz"
        return _backup_hermes(self.profile, output, keys=self._keys)


def backup_hermes(profile_root: str, output: str) -> dict:
    """Create an owner-private gzip tar containing exactly ``profile_root/skills``.

    Both arguments must be strict absolute paths.  ``profile_root`` and the
    destination parent are opened through no-follow descriptor walks; the
    destination must already exist, belong to the effective user, and have no
    group or other permissions.  Source files must be regular and singly
    linked. Existing outputs are never overwritten. Both trees are trusted
    local directories; concurrent modification by the same OS user is outside
    the trust boundary. Failed writes may leave a hidden owner-private partial.

    The source is assumed quiescent while this function runs.  Descriptor
    checks reject link/special-file entries and observed replacements, but this
    is deliberately not represented as a hostile-same-UID atomic snapshot.
    """
    return _backup_hermes(profile_root, output)


def _backup_hermes(profile_root: str, output: str, *, keys=None) -> dict:
    source_path, _ = _absolute_components(profile_root, "profile_root")
    output_path, _ = _absolute_components(output, "output")
    if output_path.startswith(source_path + "/") or output_path == source_path:
        raise ValueError("output must not be within profile_root")

    destination_path, output_name = output_path.rsplit("/", 1)
    return _archive_skills(source_path, destination_path, output_name=output_name, subtree="skills", keys=keys)


def backup_hermes_if_changed(profile_root: str, directory: str) -> dict:
    """Keep at most one verified local archive for each distinct automatic snapshot."""
    source, _ = _absolute_components(profile_root, "profile_root")
    destination, _ = _absolute_components(directory, "output parent")
    if destination == source or destination.startswith(source + "/"):
        raise ValueError("output must not be within profile_root")
    return _archive_skills(source, destination, subtree="skills", deduplicate=True,
                           name_for_digest=lambda sha: f"hermes-auto-{sha}.tar.gz")


def _private_digest_file(info):
    return (stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_uid == os.geteuid()
            and stat.S_IMODE(info.st_mode) == 0o600)


def _verify_existing_auto_archive(directory_fd, name, size, digest):
    fd = os.open(name, _FILE_FLAGS, dir_fd=directory_fd)
    try:
        before = os.fstat(fd)
        if (not _private_digest_file(before) or before.st_size != size
                or _sha256_from_fd(fd) != digest or not _same_object(before, os.fstat(fd))
                or not _same_object(before, os.stat(name, dir_fd=directory_fd, follow_symlinks=False))):
            raise ValueError("existing automatic backup failed verification")
        return before
    finally:
        os.close(fd)


def _scratch_file(directory_fd):
    name = f".skillstore-expanded-{uuid.uuid4().hex}.partial"
    fd = os.open(name, _OUTPUT_FLAGS, 0o600, dir_fd=directory_fd)
    try:
        os.unlink(name, dir_fd=directory_fd)
        return os.fdopen(fd, "w+b")
    except BaseException:
        os.close(fd)
        raise


def _backup_inventory(raw, scratch):
    from .restore import _TarReader, _expand_tar, _inventory, _require_tar_end

    scratch.seek(0)
    scratch.truncate()
    expanded = _expand_tar(raw, scratch)
    with tarfile.open(fileobj=_TarReader(scratch), mode="r:", errorlevel=2) as archive:
        members, _ = _inventory(archive, expanded)
        _require_tar_end(scratch, archive.offset, expanded)
    return [(parts, member.isdir(), member.mode & 0o777, member.size, member.offset_data)
            for parts, member in sorted(members.items())]


def _same_snapshot(left_members, left_tar, right_members, right_tar):
    if len(left_members) != len(right_members) or any(
            a[:-1] != b[:-1] for a, b in zip(left_members, right_members)):
        return False
    for a, b in zip(left_members, right_members):
        remaining = a[-2]
        left_tar.seek(a[-1])
        right_tar.seek(b[-1])
        while remaining:
            length = min(remaining, 64 * 1024)
            data = left_tar.read(length)
            if len(data) != length or data != right_tar.read(length):
                return False
            remaining -= length
    return True


def _find_auto_archive(directory_fd, output_fd, name, written, digest, deadline):
    try:
        existing = _verify_existing_auto_archive(directory_fd, name, written.st_size, digest)
    except FileNotFoundError:
        pass
    else:
        return name, digest, existing
    try:
        return _find_alternate_archive(directory_fd, output_fd, deadline)
    except _ComparisonExpired:
        return None
    except OSError as error:
        if error.errno not in (errno.ENOSPC, errno.EDQUOT):
            raise
        # The compressed snapshot is already staged and its digest computed.
        # Expanding archives for cross-encoder deduplication is optional.
        return None


def _find_alternate_archive(directory_fd, output_fd, deadline):
    from .errors import ValidationFailed
    from .restore import _MAX_ARCHIVE_BYTES

    alternatives = []
    with os.scandir(directory_fd) as entries:
        for entry in entries:
            _check_comparison_time(deadline)
            match = _AUTO_ARCHIVE_NAME.fullmatch(entry.name)
            if match:
                info = entry.stat(follow_symlinks=False)
                if _private_digest_file(info) and info.st_size <= _MAX_ARCHIVE_BYTES:
                    alternatives.append((-info.st_mtime_ns, entry.name, match[1]))
    if not alternatives:
        return None
    # A recent alternate encoding is the common match after a backend switch.
    with (io.FileIO(output_fd, closefd=False) as staged_file,
          _scratch_file(directory_fd) as new_scratch, _scratch_file(directory_fd) as old_scratch):
        staged = _ComparisonFile(staged_file, deadline)
        new_tar = _ComparisonFile(new_scratch, deadline)
        old_tar = _ComparisonFile(old_scratch, deadline)
        new_members = _backup_inventory(staged, new_tar)
        for _, old_name, old_digest in sorted(alternatives):
            _check_comparison_time(deadline)
            fd = os.open(old_name, _FILE_FLAGS, dir_fd=directory_fd)
            with os.fdopen(fd, "rb") as old:
                original = os.fstat(fd)
                if (not _private_digest_file(original) or original.st_size > _MAX_ARCHIVE_BYTES
                        or _sha256_from_fd(fd, deadline) != old_digest):
                    continue
                try:
                    old_members = _backup_inventory(_ComparisonFile(old, deadline), old_tar)
                except (EOFError, gzip.BadGzipFile, tarfile.TarError, ValidationFailed, zlib.error):
                    continue
                if (_same_snapshot(new_members, new_tar, old_members, old_tar)
                        and _same_object(original, os.fstat(fd))
                        and _same_object(original, os.stat(old_name, dir_fd=directory_fd, follow_symlinks=False))):
                    return old_name, old_digest, original
    return None


class _ComparisonExpired(Exception):
    pass


def _check_comparison_time(deadline):
    if monotonic() >= deadline:
        raise _ComparisonExpired


class _ComparisonFile:
    def __init__(self, raw, deadline):
        self.raw = raw
        self.deadline = deadline
        self.tell = raw.tell
        self.truncate = raw.truncate
        self.close = raw.close

    def read(self, size):
        _check_comparison_time(self.deadline)
        return self.raw.read(size)

    def write(self, data):
        _check_comparison_time(self.deadline)
        return self.raw.write(data)

    def seek(self, *args):
        _check_comparison_time(self.deadline)
        return self.raw.seek(*args)


def _write_skills_archive(writer, skills_fd, skills_opened, *, stable):
    def add_files(archive):
        archive.addfile(_tar_info("skills", skills_opened, tarfile.DIRTYPE, stable=stable))
        budget = _ArchiveBudget()
        _add_tree(archive, skills_fd, "skills", budget, stable=stable)
        return budget

    if stable:
        # No wall clock, gzip filename, or file mtime in automatic snapshots.
        with gzip.GzipFile(filename="", fileobj=writer, mode="wb", mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w|") as archive:
                return add_files(archive)
    with tarfile.open(fileobj=writer, mode="w:gz") as archive:
        return add_files(archive)


def _archive_skills(source_path, destination_path, *, output_name=None, name_for_digest=None, subtree=None,
                    keys=None, deduplicate=False):
    """Publish once, with either a fixed basename or an internal digest-based name."""
    comparison_deadline = monotonic() + _AUTO_COMPARE_SECONDS if deduplicate else None
    source_fd = _open_absolute_directory(source_path, "profile_root" if subtree else "skills root")
    destination_fd = -1
    skills_fd = -1
    output_fd = -1
    try:
        destination_fd = _open_absolute_directory(destination_path, "output parent")
        _private_directory(destination_fd)
        if deduplicate:
            # Serialize automatic writers, including two Hermes processes racing
            # the same profile. Manual backups use a separate namespace.
            fcntl.flock(destination_fd, fcntl.LOCK_EX)
            _require_current_directory(destination_path, destination_fd)
            _private_directory(destination_fd)
            with os.scandir(destination_fd) as entries:
                partials = 0
                for entry in entries:
                    if entry.name.startswith(_AUTO_PARTIAL_PREFIX) and entry.name.endswith(".partial"):
                        partials += 1
                        if partials >= _MAX_AUTO_PARTIALS:
                            raise ValueError("inspect retained automatic backup partials before retrying")

        def source_stat():
            return os.stat(subtree, dir_fd=source_fd, follow_symlinks=False) if subtree else os.fstat(source_fd)

        skills_before = source_stat()
        if not stat.S_ISDIR(skills_before.st_mode):
            raise ValueError("skills root must be an existing directory")
        skills_fd = os.open(subtree, _DIR_FLAGS, dir_fd=source_fd) if subtree else os.dup(source_fd)
        skills_opened = os.fstat(skills_fd)
        if not _same_object(skills_before, skills_opened):
            raise ValueError("skills root changed while opening")
        if keys is not None and keys != (_directory_key(source_fd), _directory_key(destination_fd), _directory_key(skills_fd)):
            raise ValueError("configured backup directories changed; check them before restarting MCP")

        if output_name is not None:
            try:
                os.stat(output_name, dir_fd=destination_fd, follow_symlinks=False)
            except FileNotFoundError:
                pass
            else:
                raise FileExistsError("backup output already exists")

        prefix = _AUTO_PARTIAL_PREFIX if deduplicate else ".skillstore-backup-"
        partial = f"{prefix}{uuid.uuid4().hex}.partial"
        output_fd = os.open(partial, _OUTPUT_FLAGS, 0o600, dir_fd=destination_fd)
        created = os.fstat(output_fd)
        if not stat.S_ISREG(created.st_mode) or created.st_nlink != 1:
            raise ValueError("created output is not a private regular file")
        os.fchmod(output_fd, 0o600)
        writer = io.FileIO(output_fd, mode="w+b", closefd=False)
        try:
            budget = _write_skills_archive(writer, skills_fd, skills_opened, stable=deduplicate)
        finally:
            writer.close()
        os.fsync(output_fd)
        written = os.fstat(output_fd)
        archive_sha256 = _sha256_from_fd(output_fd)
        if name_for_digest is not None:
            output_name = name_for_digest(archive_sha256)
        assert output_name is not None
        _require_current_directory(source_path, source_fd)
        if not _same_object(skills_opened, source_stat()):
            raise ValueError("skills root changed while archiving")
        _require_current_directory(destination_path, destination_fd)
        _private_directory(destination_fd)
        if (written.st_nlink != 1 or stat.S_IMODE(written.st_mode) != 0o600 or
                not _same_object(written, os.stat(partial, dir_fd=destination_fd, follow_symlinks=False))):
            raise ValueError("backup staging file changed while archiving")
        # Automatic archives must never have a published name plus a staging
        # hard link after interruption. The exclusive rename consumes the
        # staging name atomically; do not fall back to link-plus-unlink.
        if deduplicate:
            matching = _find_auto_archive(
                destination_fd, output_fd, output_name, written, archive_sha256, comparison_deadline)
            _require_current_directory(source_path, source_fd)
            if not _same_object(skills_opened, source_stat()):
                raise ValueError("skills root changed while archiving")
            _require_current_directory(destination_path, destination_fd)
            _private_directory(destination_fd)
            if not _same_object(written, os.stat(partial, dir_fd=destination_fd, follow_symlinks=False)):
                raise ValueError("backup staging file changed while archiving")
            if matching is None:
                try:
                    rename_noreplace(destination_fd, partial, destination_fd, output_name)
                except FileExistsError:
                    existing = _verify_existing_auto_archive(
                        destination_fd, output_name, written.st_size, archive_sha256)
                    matching = output_name, archive_sha256, existing
            if matching is not None:
                output_name, archive_sha256, existing = matching
                os.unlink(partial, dir_fd=destination_fd)
                os.fsync(destination_fd)
                _require_current_directory(destination_path, destination_fd)
                _private_directory(destination_fd)
                if not _same_object(existing, os.stat(output_name, dir_fd=destination_fd, follow_symlinks=False)):
                    raise ValueError("existing automatic backup changed while verifying")
                return {"archive": f"{destination_path}/{output_name}", "sha256": archive_sha256,
                        "files": budget.files, "created": False}
        else:
            os.link(partial, output_name, src_dir_fd=destination_fd, dst_dir_fd=destination_fd,
                    follow_symlinks=False)
            named_output = os.stat(output_name, dir_fd=destination_fd, follow_symlinks=False)
            if named_output.st_nlink != 2 or not _same_object(os.fstat(output_fd), named_output):
                raise ValueError("output changed while publishing backup")
            # Preserve the existing manual and tracking publication protocol.
            os.unlink(partial, dir_fd=destination_fd)
        os.fsync(destination_fd)
        _require_current_directory(destination_path, destination_fd)
        _private_directory(destination_fd)
        named_output = os.stat(output_name, dir_fd=destination_fd, follow_symlinks=False)
        if (
            not stat.S_ISREG(named_output.st_mode)
            or named_output.st_nlink != 1
            or stat.S_IMODE(named_output.st_mode) != 0o600
            or (created.st_dev, created.st_ino) != (named_output.st_dev, named_output.st_ino)
            or (written.st_size, written.st_mtime_ns) != (named_output.st_size, named_output.st_mtime_ns)
        ):
            raise ValueError("output changed while archiving")
        receipt = {"archive": f"{destination_path}/{output_name}", "sha256": archive_sha256, "files": budget.files}
        return {**receipt, "created": True} if deduplicate else receipt
    finally:
        if output_fd >= 0:
            os.close(output_fd)
        if skills_fd >= 0:
            os.close(skills_fd)
        if destination_fd >= 0:
            os.close(destination_fd)
        os.close(source_fd)
