//! Read-only SQLite interoperability with Python's private tracked library.
//!
//! No authentication or authorization lives in this storage layer. A trusted
//! caller must enforce bearer owner/reviewer/operator policy before loading a
//! record. Both the registry root and its parent directories are administrator
//! controlled. Open one short-lived facade per request; it holds a read
//! snapshot. This slice refuses WAL/sidecar or recovery cases rather than
//! letting SQLite create artifacts or recover a hot journal on a read.

use crate::{package, validation};
use rusqlite::{limits::Limit, params, types::ValueRef, Connection, OpenFlags, Row};
use serde::Serialize;
use std::{
    error, fmt,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    time::Duration,
};

pub const APPLICATION_ID: i64 = 0x534b414c;
pub const USER_VERSION: i64 = 1;
pub const MAX_ROWS_PER_PAGE: i64 = 200;
const MAX_TEXT_BYTES: usize = 16 * 1024;
const MAX_BUNDLE_BYTES: usize = 40 * 1024 * 1024;
pub(crate) const SCHEMA_REVISIONS: &str = "CREATE TABLE revisions (
    owner TEXT NOT NULL, name TEXT NOT NULL, revision INTEGER NOT NULL CHECK (revision > 0),
    digest TEXT NOT NULL, description TEXT NOT NULL, saved_by TEXT NOT NULL,
    saved_at TEXT NOT NULL, bundle BLOB NOT NULL,
    PRIMARY KEY (owner, name, revision)
) WITHOUT ROWID";
pub(crate) const SCHEMA_SUBMISSIONS: &str = "CREATE TABLE submissions (
    id TEXT PRIMARY KEY, owner TEXT NOT NULL, name TEXT NOT NULL, revision INTEGER NOT NULL,
    version TEXT NOT NULL, digest TEXT NOT NULL, submitted_by TEXT NOT NULL, submitted_kind TEXT NOT NULL,
    submitted_at TEXT NOT NULL, status TEXT NOT NULL CHECK (status IN ('pending', 'reviewed', 'rejected')),
    reviewer TEXT, decided_at TEXT, note TEXT,
    UNIQUE (owner, name, revision, version),
    FOREIGN KEY (owner, name, revision) REFERENCES revisions(owner, name, revision)
) WITHOUT ROWID";

#[derive(Debug)]
pub enum TrackedReadError {
    Usage(&'static str),
    NotFound(&'static str),
    UnsafeStorage,
    NeedsRecovery,
    Schema,
    InvalidRow,
    Integrity(String),
    Io(io::Error),
    Sql(rusqlite::Error),
}

impl fmt::Display for TrackedReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) | Self::NotFound(msg) => f.write_str(msg),
            Self::UnsafeStorage => f.write_str("unsafe private agent-library storage"),
            Self::NeedsRecovery => {
                f.write_str("private agent-library requires a clean rollback-journal snapshot")
            }
            Self::Schema => f.write_str("unrecognized private agent-library database"),
            Self::InvalidRow => f.write_str("invalid private agent-library row"),
            Self::Integrity(msg) => f.write_str(msg),
            Self::Io(error) => write!(f, "{error}"),
            Self::Sql(error) => write!(f, "{error}"),
        }
    }
}

impl error::Error for TrackedReadError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sql(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for TrackedReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<rusqlite::Error> for TrackedReadError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Revision {
    pub owner: String,
    pub name: String,
    pub revision: i64,
    pub digest: String,
    pub description: String,
    pub saved_by: String,
    pub saved_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Submission {
    pub id: String,
    pub owner: String,
    pub name: String,
    pub revision: i64,
    pub version: String,
    pub digest: String,
    pub submitted_by: String,
    pub submitted_kind: String,
    pub submitted_at: String,
    pub status: String,
    pub reviewer: Option<String>,
    pub decided_at: Option<String>,
    pub note: Option<String>,
}

pub struct TrackedLibrary {
    db: Option<Connection>,
}

fn private(
    path: &Path,
    expected_uid: u32,
    dir: bool,
) -> Result<Option<Metadata>, TrackedReadError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if meta.uid() != expected_uid
        || meta.mode() & 0o077 != 0
        || (dir && !meta.is_dir())
        || (!dir && (!meta.is_file() || meta.nlink() != 1))
    {
        return Err(TrackedReadError::UnsafeStorage);
    }
    Ok(Some(meta))
}

fn same(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

pub(crate) fn clean_header(path: &Path, expected: &Metadata) -> Result<(), TrackedReadError> {
    use rustix::fs::{open, Mode, OFlags};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|error| io::Error::from_raw_os_error(error.raw_os_error()))?;
    let mut file = File::from(fd);
    let actual = file.metadata()?;
    if !same(expected, &actual) {
        return Err(TrackedReadError::UnsafeStorage);
    }
    if actual.len() > 0 {
        let mut head = [0; 20];
        file.read_exact(&mut head).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                TrackedReadError::Schema
            } else {
                error.into()
            }
        })?;
        if &head[..16] != b"SQLite format 3\0" {
            return Err(TrackedReadError::Schema);
        }
        if head[18] != 1 || head[19] != 1 {
            return Err(TrackedReadError::NeedsRecovery);
        }
    }
    Ok(())
}

fn no_sidecars(root: &Path, uid: u32) -> Result<(), TrackedReadError> {
    for name in [
        "library.sqlite3-journal",
        "library.sqlite3-wal",
        "library.sqlite3-shm",
    ] {
        if private(&root.join(name), uid, false)?.is_some() {
            return Err(TrackedReadError::NeedsRecovery);
        }
    }
    Ok(())
}

fn normalized(sql: &str) -> String {
    sql.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn validate_schema(db: &Connection) -> Result<bool, TrackedReadError> {
    let application: i64 = db.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    match (application, version) {
        (0, 0) => {
            let exists: i64 =
                db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
                    row.get(0)
                })?;
            if exists == 0 {
                return Ok(false);
            }
            return Err(TrackedReadError::Schema);
        }
        (APPLICATION_ID, USER_VERSION) => {}
        _ => return Err(TrackedReadError::Schema),
    }
    for (name, schema) in [
        ("revisions", SCHEMA_REVISIONS),
        ("submissions", SCHEMA_SUBMISSIONS),
    ] {
        let mut query =
            db.prepare("SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1")?;
        let mut rows = query.query([name])?;
        let row = rows.next()?.ok_or(TrackedReadError::Schema)?;
        let actual: String = row.get(0)?;
        if normalized(&actual) != normalized(schema) {
            return Err(TrackedReadError::Schema);
        }
    }
    Ok(true)
}

pub(crate) fn owner_id(s: &str) -> Result<&str, TrackedReadError> {
    let first = s.as_bytes().first().copied();
    if s.len() > 128
        || !first.is_some_and(|b| b.is_ascii_alphanumeric())
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'@' | b'-'))
    {
        return Err(TrackedReadError::Usage(
            "agent/actor ID must be 1–128 letters, digits, or ._:@-",
        ));
    }
    Ok(s)
}

pub(crate) fn skill_name(s: &str) -> Result<&str, TrackedReadError> {
    if s.len() > MAX_TEXT_BYTES
        || !s.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
    {
        return Err(TrackedReadError::Usage("invalid skill name"));
    }
    Ok(s)
}
pub(crate) fn revision_number(n: i64) -> Result<i64, TrackedReadError> {
    if n > 0 && n < i64::MAX {
        Ok(n)
    } else {
        Err(TrackedReadError::Usage("invalid revision number"))
    }
}
fn ticket(s: &str) -> Result<&str, TrackedReadError> {
    if s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(s)
    } else {
        Err(TrackedReadError::Usage("invalid review ID"))
    }
}

fn text(row: &Row<'_>, column: usize) -> Result<String, TrackedReadError> {
    let ValueRef::Text(bytes) = row.get_ref(column)? else {
        return Err(TrackedReadError::InvalidRow);
    };
    if bytes.len() > MAX_TEXT_BYTES {
        return Err(TrackedReadError::InvalidRow);
    }
    Ok(std::str::from_utf8(bytes)
        .map_err(|_| TrackedReadError::InvalidRow)?
        .to_owned())
}

fn nullable(row: &Row<'_>, column: usize) -> Result<Option<String>, TrackedReadError> {
    if matches!(row.get_ref(column)?, ValueRef::Null) {
        Ok(None)
    } else {
        text(row, column).map(Some)
    }
}

pub(crate) fn read_revision(row: &Row<'_>) -> Result<Revision, TrackedReadError> {
    let revision: i64 = row.get(2)?;
    if revision <= 0 {
        return Err(TrackedReadError::InvalidRow);
    }
    Ok(Revision {
        owner: text(row, 0)?,
        name: text(row, 1)?,
        revision,
        digest: text(row, 3)?,
        description: text(row, 4)?,
        saved_by: text(row, 5)?,
        saved_at: text(row, 6)?,
    })
}

pub(crate) fn read_submission(row: &Row<'_>) -> Result<Submission, TrackedReadError> {
    let revision: i64 = row.get(3)?;
    if revision <= 0 {
        return Err(TrackedReadError::InvalidRow);
    }
    Ok(Submission {
        id: text(row, 0)?,
        owner: text(row, 1)?,
        name: text(row, 2)?,
        revision,
        version: text(row, 4)?,
        digest: text(row, 5)?,
        submitted_by: text(row, 6)?,
        submitted_kind: text(row, 7)?,
        submitted_at: text(row, 8)?,
        status: text(row, 9)?,
        reviewer: nullable(row, 10)?,
        decided_at: nullable(row, 11)?,
        note: nullable(row, 12)?,
    })
}

pub(crate) fn bundle(
    db: &Connection,
    owner: &str,
    name: &str,
    revision: i64,
    ticket_digest: Option<&str>,
) -> Result<Vec<u8>, TrackedReadError> {
    verify_bundle(db, owner, name, revision, ticket_digest, |archive, _| {
        archive.to_vec()
    })
}

fn verify_bundle<T>(
    db: &Connection,
    owner: &str,
    name: &str,
    revision: i64,
    ticket_digest: Option<&str>,
    verified: impl FnOnce(&[u8], package::Tree) -> T,
) -> Result<T, TrackedReadError> {
    let mut query =
        db.prepare(r#"SELECT "digest", "bundle" FROM "revisions" WHERE "owner"=?1 AND "name"=?2 AND "revision"=?3"#)?;
    let mut rows = query.query(params![owner, name, revision])?;
    let row = rows
        .next()?
        .ok_or(TrackedReadError::NotFound("no matching skill revision"))?;
    let digest = text(row, 0)?;
    let ValueRef::Blob(data) = row.get_ref(1)? else {
        return Err(TrackedReadError::InvalidRow);
    };
    if data.len() > MAX_BUNDLE_BYTES {
        return Err(TrackedReadError::InvalidRow);
    }
    let (tree, order) = package::unpack_ordered(data)
        .map_err(|err| TrackedReadError::Integrity(err.to_string()))?;
    package::verify_digest(&tree, &digest, "tracked skill revision")
        .map_err(|err| TrackedReadError::Integrity(err.to_string()))?;
    let report = validation::validate(
        order.iter().map(|path| (path.as_str(), &tree[path])),
        Some(name),
    );
    if !report.ok {
        return Err(TrackedReadError::Integrity(format!(
            "package failed validation: {}",
            report.errors.join("; ")
        )));
    }
    if ticket_digest.is_some_and(|expected| digest != expected) {
        return Err(TrackedReadError::Integrity(
            "submitted revision digest changed".into(),
        ));
    }
    Ok(verified(data, tree))
}

impl TrackedLibrary {
    /// Open the fixed private SQLite path, never creating the DB or replaying
    /// sidecars. The caller is responsible for authorizing each read.
    pub fn open(registry_root: impl AsRef<Path>) -> Result<Self, TrackedReadError> {
        let root = registry_root.as_ref().canonicalize()?.join("agent-library");
        let uid = rustix::process::geteuid().as_raw();
        let Some(before_root) = private(&root, uid, true)? else {
            return Ok(Self { db: None });
        };
        let path = root.join("library.sqlite3");
        let Some(before_file) = private(&path, uid, false)? else {
            return Ok(Self { db: None });
        };
        no_sidecars(&root, uid)?;
        clean_header(&path, &before_file)?;
        let db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let after_root = private(&root, uid, true)?.ok_or(TrackedReadError::UnsafeStorage)?;
        let after_file = private(&path, uid, false)?.ok_or(TrackedReadError::UnsafeStorage)?;
        if !same(&before_root, &after_root) || !same(&before_file, &after_file) {
            return Err(TrackedReadError::UnsafeStorage);
        }
        no_sidecars(&root, uid)?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.set_limit(
            Limit::SQLITE_LIMIT_LENGTH,
            (MAX_BUNDLE_BYTES + 128 * 1024) as i32,
        )?;
        db.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=ON; BEGIN")?;
        let exists = validate_schema(&db)?;
        Ok(Self {
            db: exists.then_some(db),
        })
    }

    /// Caller must verify designated operator access before using.
    pub fn owners(&self, after_owner: Option<&str>) -> Result<Vec<String>, TrackedReadError> {
        let after = after_owner.map(owner_id).transpose()?.unwrap_or("");
        let Some(db) = &self.db else {
            return Ok(Vec::new());
        };
        let mut query = db.prepare(r#"SELECT DISTINCT "owner" FROM "revisions" WHERE "owner">?1 ORDER BY "owner" LIMIT ?2"#)?;
        let mut rows = query.query(params![after, MAX_ROWS_PER_PAGE])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            result.push(text(row, 0)?);
        }
        Ok(result)
    }

    /// Latest saved revision per skill for one already-authorized owner.
    pub fn list(
        &self,
        owner: &str,
        after_name: Option<&str>,
    ) -> Result<Vec<Revision>, TrackedReadError> {
        let owner = owner_id(owner)?;
        let after = after_name.map(skill_name).transpose()?.unwrap_or("");
        let Some(db) = &self.db else {
            return Ok(Vec::new());
        };
        let mut query = db.prepare(
            r#"SELECT "owner","name","revision","digest","description","saved_by","saved_at"
            FROM "revisions" AS r WHERE r."owner"=?1 AND r."name">?2 AND r."revision"=(
                SELECT MAX("revision") FROM "revisions" WHERE "owner"=r."owner" AND "name"=r."name"
            ) ORDER BY r."name" LIMIT ?3"#,
        )?;
        let mut rows = query.query(params![owner, after, MAX_ROWS_PER_PAGE])?;
        let mut output = Vec::new();
        while let Some(row) = rows.next()? {
            output.push(read_revision(row)?);
        }
        Ok(output)
    }

    pub fn history(
        &self,
        owner: &str,
        name: &str,
        before: Option<i64>,
    ) -> Result<Vec<Revision>, TrackedReadError> {
        let owner = owner_id(owner)?;
        let name = skill_name(name)?;
        let before = before.map(revision_number).transpose()?.unwrap_or(i64::MAX);
        let Some(db) = &self.db else {
            return Ok(Vec::new());
        };
        let mut query = db.prepare(r#"SELECT "owner","name","revision","digest","description","saved_by","saved_at"
            FROM "revisions" WHERE "owner"=?1 AND "name"=?2 AND "revision"<?3 ORDER BY "revision" DESC LIMIT ?4"#)?;
        let mut rows = query.query(params![owner, name, before, MAX_ROWS_PER_PAGE])?;
        let mut output = Vec::new();
        while let Some(row) = rows.next()? {
            output.push(read_revision(row)?);
        }
        Ok(output)
    }

    pub fn package(
        &self,
        owner: &str,
        name: &str,
        revision: i64,
    ) -> Result<Vec<u8>, TrackedReadError> {
        let (owner, name, revision) = (
            owner_id(owner)?,
            skill_name(name)?,
            revision_number(revision)?,
        );
        let db = self
            .db
            .as_ref()
            .ok_or(TrackedReadError::NotFound("no matching skill revision"))?;
        bundle(db, owner, name, revision, None)
    }

    /// Caller must verify designated human reviewer access before calling.
    pub fn submission(&self, id: &str) -> Result<Submission, TrackedReadError> {
        let id = ticket(id)?;
        let db = self
            .db
            .as_ref()
            .ok_or(TrackedReadError::NotFound("no matching review submission"))?;
        let mut query = db.prepare(
            r#"SELECT "id","owner","name","revision","version","digest",
            "submitted_by","submitted_kind","submitted_at","status","reviewer","decided_at","note"
            FROM "submissions" WHERE "id" = ?1"#,
        )?;
        let mut rows = query.query([id])?;
        read_submission(
            rows.next()?
                .ok_or(TrackedReadError::NotFound("no matching review submission"))?,
        )
    }

    pub fn reviews(&self, after_id: Option<&str>) -> Result<Vec<Submission>, TrackedReadError> {
        let after = after_id.map(|id| self.submission(id)).transpose()?;
        let (at, id) = after
            .as_ref()
            .map_or(("", ""), |r| (r.submitted_at.as_str(), r.id.as_str()));
        let Some(db) = &self.db else {
            return Ok(Vec::new());
        };
        let mut query = db.prepare(
            r#"SELECT "id","owner","name","revision","version","digest",
            "submitted_by","submitted_kind","submitted_at","status","reviewer","decided_at","note"
            FROM "submissions" WHERE "status"='pending' AND ("submitted_at","id")>(?1,?2)
            ORDER BY "submitted_at","id" LIMIT ?3"#,
        )?;
        let mut rows = query.query(params![at, id, MAX_ROWS_PER_PAGE])?;
        let mut output = Vec::new();
        while let Some(row) = rows.next()? {
            output.push(read_submission(row)?);
        }
        Ok(output)
    }

    pub fn review_package(&self, id: &str) -> Result<(String, Vec<u8>), TrackedReadError> {
        let row = self.submission(id)?;
        let data = bundle(
            self.db.as_ref().expect("submission requires a database"),
            &row.owner,
            &row.name,
            row.revision,
            Some(&row.digest),
        )?;
        Ok((row.digest, data))
    }

    pub(crate) fn submitted_tree(
        &self,
        ticket: &Submission,
    ) -> Result<package::Tree, TrackedReadError> {
        verify_bundle(
            self.db.as_ref().expect("submission requires a database"),
            &ticket.owner,
            &ticket.name,
            ticket.revision,
            Some(&ticket.digest),
            |_, tree| tree,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt};

    fn fixture(root: &Path) -> (Connection, Vec<u8>) {
        let dir = root.join("agent-library");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("library.sqlite3");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let db = Connection::open(&path).unwrap();
        db.execute_batch(&format!("{SCHEMA_REVISIONS}; {SCHEMA_SUBMISSIONS}; PRAGMA application_id={APPLICATION_ID}; PRAGMA user_version={USER_VERSION};")).unwrap();
        let tree: package::Tree = [(
            "SKILL.md".into(),
            package::File {
                content: b"---\nname: demo\ndescription: Example\n---\nExample body\n".to_vec(),
                executable: false,
            },
        )]
        .into();
        let tarball = package::pack(&tree).unwrap();
        let digest = package::tree_digest(&tree);
        for (owner, rev) in [("worker:One", 1), ("worker:One", 2), ("worker:Two", 1)] {
            db.execute("INSERT INTO revisions VALUES (?1,'demo',?2,?3,'Example',?1,'2026-01-01T00:00:00Z',?4)",
                params![owner, rev, &digest, &tarball]).unwrap();
        }
        for (id, version, status) in [
            ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "1.0.0", "reviewed"),
            ("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "2.0.0", "pending"),
        ] {
            db.execute("INSERT INTO submissions VALUES (?1,'worker:One','demo',2,?2,?3,'worker:One','agent','2026-01-03T00:00:00Z',?4,NULL,NULL,NULL)",
                params![id, version, &digest, status]).unwrap();
        }
        (db, tarball)
    }

    #[test]
    fn read_contract_owner_revisions_and_decided_cursor() {
        let tmp = tempfile::tempdir().unwrap();
        let (db, tarball) = fixture(tmp.path());
        drop(db);
        let library = TrackedLibrary::open(tmp.path()).unwrap();
        assert_eq!(library.owners(Some("worker:One")).unwrap(), ["worker:Two"]);
        assert_eq!(library.list("worker:One", None).unwrap()[0].revision, 2);
        assert!(library.list("worker:One", Some("demo")).unwrap().is_empty());
        assert_eq!(
            library.history("worker:One", "demo", Some(2)).unwrap()[0].revision,
            1
        );
        assert!(matches!(
            library.package("worker:Two", "demo", 2),
            Err(TrackedReadError::NotFound(_))
        ));
        assert_eq!(library.package("worker:One", "demo", 2).unwrap(), tarball);
        let reviews = library
            .reviews(Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"))
            .unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].status, "pending");
        assert_eq!(library.review_package(&reviews[0].id).unwrap().1, tarball);
    }

    #[test]
    fn missing_schema_and_dirty_layout_never_create_data() {
        let tmp = tempfile::tempdir().unwrap();
        let library = TrackedLibrary::open(tmp.path()).unwrap();
        assert!(library.list("worker", None).unwrap().is_empty());
        assert!(!tmp.path().join("agent-library").exists());
        let (db, _) = fixture(tmp.path());
        let root = tmp.path().join("agent-library");
        db.pragma_update(None, "user_version", 38).unwrap();
        drop(db);
        assert!(matches!(
            TrackedLibrary::open(tmp.path()),
            Err(TrackedReadError::Schema)
        ));
        symlink("library.sqlite3", root.join("library.sqlite3-wal")).unwrap();
        assert!(matches!(
            TrackedLibrary::open(tmp.path()),
            Err(TrackedReadError::UnsafeStorage)
        ));
    }
}
