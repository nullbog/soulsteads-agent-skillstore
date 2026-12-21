"""Bearer-scoped, append-only skill revisions, separate from global releases."""
from __future__ import annotations

import base64
import os
import re
import secrets
import sqlite3
import stat
from contextlib import closing, contextmanager, nullcontext

from . import package as pkg
from .errors import Conflict, IntegrityError, NotFound, PermissionDenied, UsageError
from .store import now

_OWNER = re.compile(r'[a-zA-Z0-9][a-zA-Z0-9_.:@-]{0,127}')
_APP_ID = 0x534B414C  # SKAL
_MAX_ROWS = 200
_REVISION = '''CREATE TABLE revisions (
    owner TEXT NOT NULL, name TEXT NOT NULL, revision INTEGER NOT NULL CHECK (revision > 0),
    digest TEXT NOT NULL, description TEXT NOT NULL, saved_by TEXT NOT NULL,
    saved_at TEXT NOT NULL, bundle BLOB NOT NULL,
    PRIMARY KEY (owner, name, revision)
) WITHOUT ROWID'''
_COLUMNS = 'owner, name, revision, digest, description, saved_by, saved_at'
_TICKET = re.compile(r'[0-9a-f]{32}')
_SUBMISSIONS = '''CREATE TABLE submissions (
    id TEXT PRIMARY KEY, owner TEXT NOT NULL, name TEXT NOT NULL, revision INTEGER NOT NULL,
    version TEXT NOT NULL, digest TEXT NOT NULL, submitted_by TEXT NOT NULL, submitted_kind TEXT NOT NULL,
    submitted_at TEXT NOT NULL, status TEXT NOT NULL CHECK (status IN ('pending', 'reviewed', 'rejected')),
    reviewer TEXT, decided_at TEXT, note TEXT,
    UNIQUE (owner, name, revision, version),
    FOREIGN KEY (owner, name, revision) REFERENCES revisions(owner, name, revision)
) WITHOUT ROWID'''


def actor_id(value):
    if not isinstance(value, str) or not _OWNER.fullmatch(value):
        raise UsageError('agent/actor ID must be 1–128 letters, digits, or ._:@-')
    return value


def _name(value):
    if not isinstance(value, str) or not pkg.NAME_RE.fullmatch(value):
        raise UsageError('invalid skill name')
    return value


def _revision(value, *, allow_zero=False):
    if type(value) is not int or not (0 if allow_zero else 1) <= value < 2**63 - 1:
        raise UsageError('invalid revision number')
    return value


def _private(path, predicate):
    mode = path.lstat()
    if (not predicate(mode.st_mode) or mode.st_uid != os.geteuid() or mode.st_mode & 0o077
            or (stat.S_ISREG(mode.st_mode) and mode.st_nlink != 1)):
        raise IntegrityError('unsafe private agent-library storage')


class AgentLibrary:
    def __init__(self, store, actor, *, authority=None):
        if not actor or actor.get('authenticated') is not True:
            raise PermissionDenied('agent library requires a bearer token')
        self.store = store
        self.actor = actor
        self._authority = authority or nullcontext
        self.path = store.root / 'agent-library' / 'library.sqlite3'

    @property
    def operator(self):
        return self.actor['kind'] == 'human' and self.actor.get('tracked_operator') is True

    def _owner(self, owner):
        if self.operator and owner is not None:
            return actor_id(owner)
        if self.actor['kind'] == 'agent' and (owner is None or owner == self.actor['actor']):
            return actor_id(self.actor['actor'])
        raise PermissionDenied('agent library access denied; operators must select an agent')

    @contextmanager
    def _db(self, write=False):
        # The registry filesystem is administered by the service user, not exposed to clients.
        # Fixed names, a private directory and database, and no remote path inputs.
        parent = self.path.parent
        if write:
            try:
                parent.mkdir(mode=0o700)
            except FileExistsError:
                pass
            else:
                pkg.sync_directory(parent.parent)
        try:
            _private(parent, stat.S_ISDIR)
        except FileNotFoundError:
            if write:
                raise
            with self._authority():
                yield None
            return
        if write:
            try:
                fd = os.open(self.path, os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_WRONLY, 0o600)
            except FileExistsError:
                pass
            else:
                os.close(fd)
                pkg.sync_directory(parent)
        try:
            _private(self.path, stat.S_ISREG)
        except FileNotFoundError:
            if write:
                raise
            with self._authority():
                yield None
            return
        for suffix in ('-journal', '-wal', '-shm'):
            try:
                _private(self.path.with_name(self.path.name + suffix), stat.S_ISREG)
            except FileNotFoundError:
                pass
        # SQLite may need to recover a hot journal, but logical reads do not initialize data.
        with closing(sqlite3.connect(self.path.as_uri() + '?mode=rw', uri=True)) as db:
            db.row_factory = sqlite3.Row
            db.execute('PRAGMA foreign_keys=ON')
            db.execute('BEGIN IMMEDIATE' if write else 'BEGIN')
            # Keep SQLite-before-registry lock order and commit while the
            # browser lease still holds the registry authority guard.
            with self._authority(), db:
                ident = db.execute('PRAGMA application_id').fetchone()[0]
                version = db.execute('PRAGMA user_version').fetchone()[0]
                if (ident, version) == (0, 0) and not db.execute('SELECT 1 FROM sqlite_schema').fetchone():
                    if not write:
                        yield None
                        return
                    self._init_db(db)
                elif (ident, version) != (_APP_ID, 1):
                    raise IntegrityError('unrecognized private agent-library database')
                yield db

    @staticmethod
    def _init_db(db):
        db.execute(_REVISION)
        db.execute(_SUBMISSIONS)
        db.execute(f'PRAGMA application_id={_APP_ID}')
        db.execute('PRAGMA user_version=1')

    def tracked_owners(self, after_owner=None):
        if not self.operator:
            raise PermissionDenied('only the designated operator can list agent libraries')
        after = '' if after_owner is None else actor_id(after_owner)
        with self._db() as db:
            return [row[0] for row in db.execute(
                'SELECT DISTINCT owner FROM revisions WHERE owner>? ORDER BY owner LIMIT ?',
                (after, _MAX_ROWS))] if db else []

    def tracked_access(self):
        human = self.actor['kind'] == 'human'
        return {'own': self.actor['kind'] == 'agent', 'operate': self.operator,
                'review': human and self.store._is_reviewer(self.actor)}

    def tracked_list(self, owner=None, after_name=None):
        owner = self._owner(owner)
        after = '' if after_name is None else _name(after_name)
        with self._db() as db:
            if not db:
                return []
            return [dict(row) for row in db.execute(f'''
                SELECT {_COLUMNS} FROM revisions AS r WHERE owner=? AND name>? AND revision=(
                    SELECT MAX(revision) FROM revisions WHERE owner=r.owner AND name=r.name
                ) ORDER BY name LIMIT ?''', (owner, after, _MAX_ROWS))]

    def tracked_history(self, name, owner=None, before_revision=None):
        owner, name = self._owner(owner), _name(name)
        before = 2**63 - 1 if before_revision is None else _revision(before_revision)
        with self._db() as db:
            return [dict(row) for row in db.execute(f'''SELECT {_COLUMNS} FROM revisions
                WHERE owner=? AND name=? AND revision < ? ORDER BY revision DESC LIMIT ?''',
                (owner, name, before, _MAX_ROWS))] if db else []

    @staticmethod
    def _bundle(db, owner, name, revision):
        row = db.execute('SELECT digest, bundle FROM revisions WHERE owner=? AND name=? AND revision=?',
                         (owner, name, revision)).fetchone() if db else None
        if row is None:
            raise NotFound('no matching skill revision')
        files = pkg.unpack(row['bundle'])
        pkg.verify_digest(files, row['digest'], 'tracked skill revision')
        pkg.require_valid(files, expected_name=name)
        return row['digest'], row['bundle']

    def tracked_package(self, name, revision, owner=None):
        owner, name, revision = self._owner(owner), _name(name), _revision(revision)
        with self._db() as db:
            return self._bundle(db, owner, name, revision)[1]

    def tracked_save(self, package_b64, expected_revision, owner=None):
        owner = self._owner(owner)
        expected_revision = _revision(expected_revision, allow_zero=True)
        if not isinstance(package_b64, str):
            raise UsageError('package_b64 must be base64 text')
        try:
            files = pkg.unpack(base64.b64decode(package_b64, validate=True))
        except ValueError as exc:
            raise UsageError('package_b64 is not valid base64') from exc
        report = pkg.require_valid(files)
        name, digest = report['name'], pkg.tree_digest(files)
        bundle = pkg.pack(files)
        with self._db(write=True) as db:
            current = db.execute(f'''SELECT {_COLUMNS} FROM revisions WHERE owner=? AND name=?
                ORDER BY revision DESC LIMIT 1''', (owner, name)).fetchone()
            head = current['revision'] if current else 0
            if head != expected_revision:
                raise Conflict('skill has changed; reload the latest revision', current_revision=head)
            if current and current['digest'] == digest:
                return dict(current)
            values = (owner, name, head + 1, digest, report['description'], actor_id(self.actor['actor']), now())
            db.execute(f'INSERT INTO revisions ({_COLUMNS}, bundle) VALUES (?, ?, ?, ?, ?, ?, ?, ?)', (*values, bundle))
            return dict(zip(_COLUMNS.split(', '), values))

    def tracked_submit(self, name, revision, version, owner=None, *, guard_version=False):
        owner, name, revision = self._owner(owner), _name(name), _revision(revision)
        if type(guard_version) is not bool:
            raise UsageError('guard_version must be a boolean')
        if not isinstance(version, str) or len(version) > 128 or not pkg.SEMVER_RE.fullmatch(version):
            raise UsageError('invalid global release version')
        pkg.parse_version(version)
        with self._db(write=True) as db:
            existing = db.execute('''SELECT * FROM submissions
                WHERE owner=? AND name=? AND revision=? AND version=?''', (owner, name, revision, version)).fetchone()
            if existing:
                return dict(existing)
            digest, _ = self._bundle(db, owner, name, revision)
            if guard_version and db.execute('''SELECT 1 FROM submissions
                WHERE owner=? AND name=? AND version=? AND revision<>? LIMIT 1''',
                (owner, name, version, revision)).fetchone():
                raise Conflict('this owner already submitted that version for another revision',
                               reason='review-version-conflict')
            ticket = secrets.token_hex(16)
            db.execute('''INSERT INTO submissions (id, owner, name, revision, version, digest, submitted_by,
                submitted_kind, submitted_at, status) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending')''',
                (ticket, owner, name, revision, version, digest, actor_id(self.actor['actor']), self.actor['kind'], now()))
            return dict(self._submission(db, ticket))

    def _reviewer(self):
        if self.actor['kind'] != 'human' or not self.store._is_reviewer(self.actor):
            raise PermissionDenied('a designated human reviewer is required')

    @staticmethod
    def _submission(db, ticket):
        if not isinstance(ticket, str) or not _TICKET.fullmatch(ticket):
            raise UsageError('invalid review ID')
        row = db.execute('SELECT * FROM submissions WHERE id=?', (ticket,)).fetchone() if db else None
        if row is None:
            raise NotFound('no matching review submission')
        return row

    def tracked_reviews(self, after_id=None):
        self._reviewer()
        with self._db() as db:
            after = ('', '')
            if after_id is not None:
                # A decision can remove the cursor from the queue, but the submission is retained.
                row = self._submission(db, after_id)
                after = (row['submitted_at'], row['id'])
            return [dict(row) for row in db.execute('''SELECT * FROM submissions WHERE status='pending'
                AND (submitted_at, id) > (?, ?) ORDER BY submitted_at, id LIMIT ?''',
                (*after, _MAX_ROWS))] if db else []

    def tracked_review_package(self, id):
        self._reviewer()
        with self._db() as db:
            row = self._submission(db, id)
            return self._submitted_bundle(db, row)

    def tracked_review_instructions(self, id, digest):
        self._reviewer()
        if not isinstance(digest, str) or not pkg.DIGEST_RE.fullmatch(digest):
            raise UsageError("invalid instructions digest")
        with self._db() as db:
            row = self._submission(db, id)
            if row["digest"] != digest:
                raise Conflict("the selected submission digest differs")
            files = pkg.unpack(self._submitted_bundle(db, row))
            return {"id": id, "name": row["name"], "version": row["version"], "revision": row["revision"],
                    "digest": digest, "text": files["SKILL.md"][0].decode("utf-8")}

    def tracked_review_context(self, id):
        """Return a reviewer-only, verified summary and optional release diff.

        The private revision remains private: this response contains only its
        manifest, validation report, and a diff to the latest reviewed global
        release when one exists. Reviewers may still use ``tracked_review_package``
        to download the immutable submitted archive for deeper inspection.
        """
        self._reviewer()
        with self._db() as db:
            row = self._submission(db, id)
            files = pkg.unpack(self._submitted_bundle(db, row))
            validation = pkg.require_valid(files, expected_name=row['name'])
            latest = self.store._latest_reviewed(self.store._releases(row['name'], missing_ok=True))
            comparison = None
            if latest:
                base = self.store._tree(row['name'], latest['version'])
                comparison = {
                    'base': {'version': latest['version'], 'digest': latest['digest']},
                    'diff': pkg.diff_trees(base, files, f"{row['name']}@{latest['version']}",
                                           f"tracked-{row['id']}"),
                }
            return {
                'submission': dict(row),
                'package': {'digest': row['digest'], 'manifest': pkg.manifest(files), 'validation': validation},
                'comparison': comparison,
            }

    def _submitted_bundle(self, db, row):
        digest, bundle = self._bundle(db, row['owner'], row['name'], row['revision'])
        if digest != row['digest']:
            raise IntegrityError('submitted revision digest changed')
        return bundle

    def tracked_decide(self, id, decision, note=''):
        self._reviewer()
        if decision not in ('approve', 'reject') or not isinstance(note, str) or len(note) > 4000:
            raise UsageError('choose approve or reject and provide a note of at most 4000 characters')
        status = 'reviewed' if decision == 'approve' else 'rejected'
        with self._db(write=True) as db:
            row = self._submission(db, id)
            author = db.execute('''SELECT saved_by FROM revisions WHERE owner=? AND name=? AND revision=?''',
                                (row['owner'], row['name'], row['revision'])).fetchone()['saved_by']
            self.store._require_reviewer(self.actor, {'actor': row['submitted_by']}, 'tracked skill review')
            self.store._require_reviewer(self.actor, {'actor': author}, 'tracked skill review')
            if row['status'] != 'pending':
                if row['status'] == status and row['reviewer'] == self.actor['actor'] and row['note'] == note:
                    return dict(row)
                raise Conflict('this submission already has a decision')
            # Always take the private DB lock before the global registry lock.
            # If SQL commit fails after global publication, the global release records
            # the decision and exact ticket ID; retry reconciles it rather than republishing.
            with self.store._lock():
                self._reviewer()
                release = self._publish_or_reconcile(db, row, decision, note)
                if release:
                    self.store._audit(self.actor, 'version.approved', f"{row['name']}@{row['version']}",
                                      {'digest': row['digest'], 'note': note, 'source': 'tracked_submission'},
                                      event_id=f'tracked-approval-{id}')
            reviewer = release['review']['reviewer'] if release else self.actor['actor']
            decided_at = release['review']['reviewed_at'] if release else now()
            db.execute('UPDATE submissions SET status=?, reviewer=?, decided_at=?, note=? WHERE id=?',
                       (status, reviewer, decided_at, note, id))
            return dict(self._submission(db, id))

    def _publish_or_reconcile(self, db, row, decision, note):
        name, version = row['name'], row['version']
        origin = {'type': 'tracked_submission', 'id': row['id']}
        target = self.store._version_dir(name, version)
        if target.exists():
            existing = self.store.release(name, version)
            if existing['provenance']['origin'] == origin:
                review = existing['review']
                if (existing['status'] not in ('reviewed', 'withdrawn') or existing['digest'] != row['digest']
                        or review['digest_reviewed'] != row['digest']):
                    raise IntegrityError('global release does not match the tracked review')
                if decision != 'approve' or review['reviewer'] != self.actor['actor'] or review['note'] != note:
                    raise Conflict('the exact version was already published; retry the original approval')
                return existing
            if decision == 'approve':
                raise Conflict('that global version already exists; submit a new version number')
        if decision == 'reject':
            return None
        files = pkg.unpack(self._submitted_bundle(db, row))
        report = pkg.require_valid(files, expected_name=name)
        review = {'decision': 'approve', 'reviewer': self.actor['actor'], 'reviewer_kind': self.actor['kind'],
                  'authenticated': True, 'reviewed_at': now(), 'note': note, 'digest_reviewed': row['digest']}
        submitter = {'actor': row['submitted_by'], 'kind': row['submitted_kind'], 'authenticated': True}
        return self.store._write_release(name, version, files, report, submitter,
                                         {'type': 'tracked_submission'}, '', origin, 'reviewed', review)
