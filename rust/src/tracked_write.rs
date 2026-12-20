//! Native tracked-library writes under the authenticated operator's registry.
//!
//! The caller must authenticate the bearer and authorize the exact `owner`
//! and `actor`; this module deliberately has no wildcard or auth defaults.
//! It never approves a ticket or writes a global release. All reads/writes
//! share the Python private SQLite database. Use a trusted, administrator-
//! controlled Linux registry; not a directory another user may replace.

use crate::{
    package,
    tracked_schema::{
        bundle, clean_header, owner_id, read_revision, read_submission, revision_number,
        skill_name, validate_schema, Revision, Submission, TrackedReadError, APPLICATION_ID,
        SCHEMA_REVISIONS, SCHEMA_SUBMISSIONS, USER_VERSION,
    },
    validation::{self, Report},
    version::{Version, VersionError},
};
use rusqlite::{limits::Limit, params, Connection, OpenFlags, Transaction, TransactionBehavior};
use rustix::{
    fs::{fsync, mkdirat, open, openat, Mode, OFlags},
    io::Errno,
};
use std::{
    error, fmt,
    fs::{self, File, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    time::Duration,
};

const MAX_INPUT_BYTES: usize = 40 * 1024 * 1024;
const DB_FILE: &str = "library.sqlite3";
const ROW_COLUMNS: &str =
    r#""owner","name","revision","digest","description","saved_by","saved_at""#;
const SUBMISSION_COLUMNS: &str = r#""id","owner","name","revision","version","digest","submitted_by","submitted_kind","submitted_at","status","reviewer","decided_at","note""#;

pub struct SaveRequest<'a> {
    pub owner: &'a str,
    pub actor: &'a str,
    pub expected_revision: i64,
    /// Already strict-base64-decoded by the wire adapter.
    pub archive: &'a [u8],
    /// UTC timestamp supplied by the caller's clock.
    pub now: &'a str,
}

pub struct SubmitRequest<'a> {
    pub owner: &'a str,
    pub actor: &'a str,
    pub actor_kind: &'a str,
    pub name: &'a str,
    pub revision: i64,
    pub version: &'a str,
    pub guard_version: bool,
    pub now: &'a str,
}

#[derive(Debug)]
pub enum TrackedWriteError {
    Usage(&'static str),
    Version(VersionError),
    Conflict { current_revision: i64 },
    ReviewVersionConflict,
    UnsafeStorage,
    NeedsRecovery,
    Validation(Report),
    Package(String),
    Random,
    Read(TrackedReadError),
    Io(io::Error),
    Sql(rusqlite::Error),
}

impl fmt::Display for TrackedWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) => f.write_str(msg),
            Self::Version(error) => write!(f, "{error}"),
            Self::Conflict { .. } => f.write_str("skill has changed; reload the latest revision"),
            Self::ReviewVersionConflict => {
                f.write_str("this owner already submitted that version for another revision")
            }
            Self::UnsafeStorage => f.write_str("unsafe private agent-library storage"),
            Self::NeedsRecovery => {
                f.write_str("private agent-library requires a clean rollback-journal snapshot")
            }
            Self::Validation(report) => {
                write!(f, "package failed validation: {}", report.errors.join("; "))
            }
            Self::Package(msg) => f.write_str(msg),
            Self::Random => f.write_str("could not generate a private tracked review ID"),
            Self::Read(error) => write!(f, "{error}"),
            Self::Io(error) => write!(f, "{error}"),
            Self::Sql(error) => write!(f, "{error}"),
        }
    }
}

impl error::Error for TrackedWriteError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Version(error) => Some(error),
            Self::Read(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Sql(error) => Some(error),
            _ => None,
        }
    }
}

impl From<TrackedReadError> for TrackedWriteError {
    fn from(error: TrackedReadError) -> Self {
        Self::Read(error)
    }
}
impl From<io::Error> for TrackedWriteError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<rusqlite::Error> for TrackedWriteError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}
impl From<Errno> for TrackedWriteError {
    fn from(error: Errno) -> Self {
        Self::Io(io::Error::from_raw_os_error(error.raw_os_error()))
    }
}

fn private(meta: &Metadata, uid: u32, directory: bool) -> Result<(), TrackedWriteError> {
    if meta.uid() != uid
        || meta.mode() & 0o077 != 0
        || (directory && !meta.is_dir())
        || (!directory && (!meta.is_file() || meta.nlink() != 1))
    {
        return Err(TrackedWriteError::UnsafeStorage);
    }
    Ok(())
}

fn same(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

fn check_sidecars(dir: &Path, uid: u32) -> Result<(), TrackedWriteError> {
    // A Python-compatible rollback journal can be present while a cooperative
    // writer holds its lock. Check ownership/mode and let SQLite arbitrate or
    // recover it. This slice rejects WAL, which the read facade does not use.
    for name in [
        "library.sqlite3-journal",
        "library.sqlite3-wal",
        "library.sqlite3-shm",
    ] {
        match fs::symlink_metadata(dir.join(name)) {
            Ok(meta) => {
                private(&meta, uid, false)?;
                if name != "library.sqlite3-journal" {
                    return Err(TrackedWriteError::NeedsRecovery);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn open_writer(registry: &Path) -> Result<Connection, TrackedWriteError> {
    let real_root = registry.canonicalize()?;
    let dir_flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY;
    let root_fd = open(&real_root, dir_flags, Mode::empty())?;
    let uid = rustix::process::geteuid().as_raw();
    match mkdirat(&root_fd, "agent-library", Mode::from_bits_truncate(0o700)) {
        Ok(()) => fsync(&root_fd)?,
        Err(Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let parent = File::from(openat(&root_fd, "agent-library", dir_flags, Mode::empty())?);
    let parent_meta = parent.metadata()?;
    private(&parent_meta, uid, true)?;
    let dir = real_root.join("agent-library");
    let path = dir.join(DB_FILE);
    check_sidecars(&dir, uid)?;
    let create_flags =
        OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL;
    match openat(
        &parent,
        DB_FILE,
        create_flags,
        Mode::from_bits_truncate(0o600),
    ) {
        Ok(file) => {
            let file = File::from(file);
            private(&file.metadata()?, uid, false)?;
            file.sync_all()?;
            parent.sync_all()?;
        }
        Err(Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let db_meta = fs::symlink_metadata(&path)?;
    private(&db_meta, uid, false)?;
    clean_header(&path, &db_meta)?;
    let db = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let after_parent = fs::symlink_metadata(&dir)?;
    let after_db = fs::symlink_metadata(&path)?;
    private(&after_parent, uid, true)?;
    private(&after_db, uid, false)?;
    if !same(&parent_meta, &after_parent) || !same(&db_meta, &after_db) {
        return Err(TrackedWriteError::UnsafeStorage);
    }
    check_sidecars(&dir, uid)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.set_limit(
        Limit::SQLITE_LIMIT_LENGTH,
        (MAX_INPUT_BYTES + 128 * 1024) as i32,
    )?;
    db.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=ON",
    )?;
    Ok(db)
}

pub(crate) fn transaction(db: &mut Connection) -> Result<Transaction<'_>, TrackedWriteError> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !validate_schema(&tx)? {
        tx.execute_batch(SCHEMA_REVISIONS)?;
        tx.execute_batch(SCHEMA_SUBMISSIONS)?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", USER_VERSION)?;
    }
    Ok(tx)
}

/// Save an immutable private revision. Identical content at the expected head
/// is a no-op and preserves the previous author and timestamp.
pub fn save(root: impl AsRef<Path>, req: SaveRequest<'_>) -> Result<Revision, TrackedWriteError> {
    let owner = owner_id(req.owner)?;
    let actor = owner_id(req.actor)?;
    if req.expected_revision != 0 {
        revision_number(req.expected_revision)?;
    }
    if req.archive.len() > MAX_INPUT_BYTES {
        return Err(TrackedWriteError::Usage(
            "tracked package exceeds the private library size limit",
        ));
    }
    let (files, order) = package::unpack_ordered(req.archive)
        .map_err(|error| TrackedWriteError::Package(error.to_string()))?;
    let report = validation::validate(order.iter().map(|path| (path.as_str(), &files[path])), None);
    if !report.ok {
        return Err(TrackedWriteError::Validation(report));
    }
    let name = report.name.ok_or(TrackedWriteError::Usage(
        "validated package is missing its skill name",
    ))?;
    let description = report.description.ok_or(TrackedWriteError::Usage(
        "validated package is missing its description",
    ))?;
    let digest = package::tree_digest(&files);
    let mut db = open_writer(root.as_ref())?;
    let tx = transaction(&mut db)?;
    let current = {
        let mut statement = tx.prepare(&format!(
            r#"SELECT {ROW_COLUMNS} FROM "revisions" WHERE "owner"=?1 AND "name"=?2 ORDER BY "revision" DESC LIMIT 1"#
        ))?;
        let mut rows = statement.query(params![owner, &name])?;
        rows.next()?.map(read_revision).transpose()?
    };
    let head = current.as_ref().map_or(0, |row| row.revision);
    if head != req.expected_revision {
        return Err(TrackedWriteError::Conflict {
            current_revision: head,
        });
    }
    if let Some(row) = current.filter(|row| row.digest == digest) {
        tx.commit()?;
        return Ok(row);
    }
    let revision = head
        .checked_add(1)
        .ok_or(TrackedWriteError::Usage("invalid revision number"))?;
    // A browser restores by sending back the exact previously downloaded
    // revision. Preserve those bytes across a Python-to-Rust migration; the
    // compressors are not byte-compatible. Only reuse a validated package
    // that already exists in this owner's history for this exact skill.
    // New and repackaged uploads still go through native canonical packing.
    let historical: bool = tx.query_row(
        r#"SELECT EXISTS(SELECT 1 FROM "revisions"
            WHERE "owner"=?1 AND "name"=?2 AND "digest"=?3 AND "bundle"=?4)"#,
        params![owner, &name, &digest, req.archive],
        |row| row.get(0),
    )?;
    let canonical;
    let packed = if historical {
        req.archive
    } else {
        canonical =
            package::pack(&files).map_err(|error| TrackedWriteError::Package(error.to_string()))?;
        &canonical
    };
    tx.execute(
        r#"INSERT INTO "revisions" ("owner","name","revision","digest","description","saved_by","saved_at","bundle")
           VALUES (?1,?2,?3,?4,?5,?6,?7,?8)"#,
        params![owner, &name, revision, &digest, &description, actor, req.now, packed],
    )?;
    tx.commit()?;
    Ok(Revision {
        owner: owner.into(),
        name,
        revision,
        digest,
        description,
        saved_by: actor.into(),
        saved_at: req.now.into(),
    })
}

fn new_ticket() -> Result<String, TrackedWriteError> {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|_| TrackedWriteError::Random)?;
    const HEX: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for b in random {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 15)]));
    }
    Ok(out)
}

/// Submit an exact immutable private revision for review. The unique tuple
/// identifies an idempotent retry; it reuses the ticket even after decision.
pub fn submit(
    root: impl AsRef<Path>,
    req: SubmitRequest<'_>,
) -> Result<Submission, TrackedWriteError> {
    let owner = owner_id(req.owner)?;
    let actor = owner_id(req.actor)?;
    let name = skill_name(req.name)?;
    let revision = revision_number(req.revision)?;
    if !matches!(req.actor_kind, "agent" | "human" | "service") {
        return Err(TrackedWriteError::Usage("invalid submitting actor kind"));
    }
    if req.version.len() > 128 {
        return Err(TrackedWriteError::Usage("invalid global release version"));
    }
    match Version::parse(req.version) {
        Ok(_) => {}
        Err(VersionError::Syntax) => {
            return Err(TrackedWriteError::Usage("invalid global release version"))
        }
        Err(error) => return Err(TrackedWriteError::Version(error)),
    }
    let mut db = open_writer(root.as_ref())?;
    let tx = transaction(&mut db)?;
    let existing = {
        let mut statement = tx.prepare(&format!(
            r#"SELECT {SUBMISSION_COLUMNS} FROM "submissions"
               WHERE "owner"=?1 AND "name"=?2 AND "revision"=?3 AND "version"=?4"#
        ))?;
        let mut rows = statement.query(params![owner, name, revision, req.version])?;
        rows.next()?.map(read_submission).transpose()?
    };
    if let Some(ticket) = existing {
        tx.commit()?;
        return Ok(ticket);
    }
    // Verify original BLOB and digest using the same immutable revision read
    // as extraction. The digest remains pinned under this transaction.
    bundle(&tx, owner, name, revision, None)?;
    let digest: String = tx.query_row(
        r#"SELECT "digest" FROM "revisions" WHERE "owner"=?1 AND "name"=?2 AND "revision"=?3"#,
        params![owner, name, revision],
        |row| row.get(0),
    )?;
    if req.guard_version {
        let bound_elsewhere: bool = tx.query_row(
            r#"SELECT EXISTS(SELECT 1 FROM "submissions"
               WHERE "owner"=?1 AND "name"=?2 AND "version"=?3 AND "revision"<>?4)"#,
            params![owner, name, req.version, revision],
            |row| row.get(0),
        )?;
        if bound_elsewhere {
            return Err(TrackedWriteError::ReviewVersionConflict);
        }
    }
    let id = new_ticket()?;
    tx.execute(
        r#"INSERT INTO "submissions" ("id","owner","name","revision","version","digest","submitted_by",
            "submitted_kind","submitted_at","status") VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'pending')"#,
        params![&id, owner, name, revision, req.version, &digest, actor, req.actor_kind, req.now],
    )?;
    tx.commit()?;
    Ok(Submission {
        id,
        owner: owner.into(),
        name: name.into(),
        revision,
        version: req.version.into(),
        digest,
        submitted_by: actor.into(),
        submitted_kind: req.actor_kind.into(),
        submitted_at: req.now.into(),
        status: "pending".into(),
        reviewer: None,
        decided_at: None,
        note: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracked_schema::TrackedLibrary;
    use std::os::unix::fs::symlink;

    fn skill(body: &str) -> Vec<u8> {
        let tree: package::Tree = [(
            "SKILL.md".into(),
            package::File {
                content: format!("---\nname: sample\ndescription: Example\n---\n{body}\n")
                    .into_bytes(),
                executable: false,
            },
        )]
        .into();
        package::pack(&tree).unwrap()
    }

    #[test]
    fn saves_and_submits_with_python_compare_and_swap_semantics() {
        let root = tempfile::tempdir().unwrap();
        let first = skill("old");
        let next = skill("new");
        let put = |expected_revision, archive: &[u8]| {
            save(
                root.path(),
                SaveRequest {
                    owner: "worker:One",
                    actor: "operator",
                    expected_revision,
                    archive,
                    now: "2026-02-03T00:00:00Z",
                },
            )
        };
        assert!(put(0, b"not an archive").is_err());
        assert!(!root.path().join("agent-library").exists());
        let original = put(0, &first).unwrap();
        assert_eq!(original.revision, 1);
        assert_eq!(put(1, &first).unwrap(), original);
        assert!(matches!(
            put(0, &next),
            Err(TrackedWriteError::Conflict {
                current_revision: 1
            })
        ));
        assert_eq!(put(1, &next).unwrap().revision, 2);
        let request = |owner: &'static str, version: &'static str| SubmitRequest {
            owner,
            actor: "worker:One",
            actor_kind: "agent",
            name: "sample",
            revision: 1,
            version,
            guard_version: false,
            now: "2026-02-04T00:00:00Z",
        };
        let submitted = submit(root.path(), request("worker:One", "1.0.0")).unwrap();
        assert_eq!(submitted.status, "pending");
        assert_eq!(
            submit(root.path(), request("worker:One", "1.0.0")).unwrap(),
            submitted
        );
        assert!(matches!(
            submit(root.path(), request("worker:One", "1.0.0\n")),
            Err(TrackedWriteError::Usage(_))
        ));
        assert!(matches!(
            submit(root.path(), request("worker:Two", "1.0.0")),
            Err(TrackedWriteError::Read(TrackedReadError::NotFound(_)))
        ));
        // A decided request still maps to its original ticket.
        let writer = open_writer(root.path()).unwrap();
        writer
            .execute(
                r#"UPDATE "submissions" SET "status"='rejected' WHERE "id"=?1"#,
                [&submitted.id],
            )
            .unwrap();
        drop(writer);
        let retry = submit(root.path(), request("worker:One", "1.0.0")).unwrap();
        assert_eq!(retry.id, submitted.id);
        assert_eq!(retry.status, "rejected");
        let library = TrackedLibrary::open(root.path()).unwrap();
        assert_eq!(
            library.review_package(&submitted.id).unwrap().0,
            original.digest
        );
        assert_eq!(library.list("worker:One", None).unwrap()[0].revision, 2);
    }

    #[test]
    fn refuses_untrusted_layout_without_writing_through_it() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        symlink(other.path(), root.path().join("agent-library")).unwrap();
        let result = save(
            root.path(),
            SaveRequest {
                owner: "worker",
                actor: "worker",
                expected_revision: 0,
                archive: &skill("valid"),
                now: "2026-02-03T00:00:00Z",
            },
        );
        assert!(result.is_err());
        assert!(!other.path().join(DB_FILE).exists());
    }
}
