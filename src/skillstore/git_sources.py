"""Operator-selected, CLI-only names for explicit read-only Git sources."""

import os
import re
import stat
import tomllib
from dataclasses import dataclass

from .contribution import _directory, _file_identity, _parts, _read_file
from .errors import SkillstoreError, UsageError
from .git_source import https_source, validate_revision

_MAX_BYTES = 16 * 1024
_MAX_SOURCES = 32
_NAME = re.compile(r'[a-z][a-z0-9-]{0,31}\Z')
CONFIG_ENV = 'SKILLSTORE_GIT_SOURCES_FILE'


@dataclass(frozen=True)
class GitSource:
    url: str
    revision: str


def _snapshot(parts):
    with _directory(parts[:-1]) as (directory, chain):
        info = os.stat(parts[-1], dir_fd=directory, follow_symlinks=False)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid()
                or info.st_mode & 0o077 or info.st_nlink != 1 or info.st_size > _MAX_BYTES):
            raise UsageError('Git source configuration must be one small owner-only regular file')
        data, _ = _read_file(directory, parts[-1], 'Git source configuration', info, _MAX_BYTES)
        return chain, _file_identity(info), data


def load_sources():
    """Load a bounded configuration only after explicit local CLI selection."""
    file = os.environ.get(CONFIG_ENV)
    if not file:
        raise UsageError(f'set {CONFIG_ENV} to the absolute path to your Git source configuration')
    try:
        parts = _parts(file, absolute=True)
        snapshot = _snapshot(parts)
    except (OSError, SkillstoreError, ValueError):
        raise UsageError('cannot safely read the Git source configuration; use an absolute, owner-only regular file') from None
    try:
        config = tomllib.loads(snapshot[2].decode('utf-8'))
    except (UnicodeError, ValueError):
        raise UsageError('Git source configuration must be valid UTF-8 TOML') from None
    rows = config.get('sources')
    if config.keys() != {'sources'} or not isinstance(rows, dict) or len(rows) > _MAX_SOURCES:
        raise UsageError('Git source configuration must contain one sources table with at most 32 named sources')
    sources = {}
    for name, entry in sorted(rows.items()):
        if not _NAME.fullmatch(name):
            raise UsageError('Git source names must start with a lowercase letter and contain only lowercase letters, digits or hyphens')
        if (not isinstance(entry, dict) or entry.keys() - {'url', 'revision'}
                or not isinstance(entry.get('url'), str) or not isinstance(entry.get('revision', 'HEAD'), str)):
            raise UsageError('a Git source requires a URL and optionally a revision')
        url = https_source(entry['url'])
        revision = entry.get('revision', 'HEAD')
        validate_revision(revision, remote=True)
        sources[name] = GitSource(url, revision)
    try:
        if _snapshot(parts) != snapshot:
            raise UsageError('Git source configuration changed while reading')
    except (OSError, SkillstoreError, ValueError):
        raise UsageError('Git source configuration changed while reading') from None
    return sources


def select_source(name):
    if not _NAME.fullmatch(name):
        raise UsageError('invalid Git source name')
    source = load_sources().get(name)
    if source is None:
        raise UsageError('unknown Git source; use git-sources to list configured names')
    return source
