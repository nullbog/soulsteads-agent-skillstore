//! The experimental Linux submit admission path. It durably stages a pending
//! Rust release and its Python-compatible submit intent. It does not append
//! an audit event, publish a release, or replay a previous intent.

use crate::{
    package::{manifest, tree_digest, unpack_ordered},
    package_stage::stage_package,
    package_tree::read_exact_tree_at,
    submit_intent::SubmissionIntent,
    validation,
    version::Version,
};
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags},
    io::Errno,
};
use serde_json::{json, Value};
use std::{
    error::Error,
    fmt,
    fs::File,
    io::{Read, Write},
    path::Path,
};

const JOURNAL: &str = ".transaction.json";
const MAX_CONFIG: usize = 64 * 1024;
const MAX_METADATA: usize = 4 * 1024 * 1024;
const PRIVATE_DIR: Mode = Mode::from_bits_retain(0o700);
const PRIVATE_FILE: Mode = Mode::from_bits_retain(0o600);

#[derive(Debug)]
pub enum PrepareError {
    Refused(&'static str),
    NotFound(String),
    Io(&'static str, std::io::Error),
    PublishedButNotSynced(std::io::Error),
    BadPackage(crate::package::PackageError),
    InvalidPackage(Box<validation::Report>),
    Stage(crate::package_stage::StageError),
    ReadStage(crate::package_tree::TreeError),
    Intent(crate::submit_intent::IntentError),
    Audit(crate::audit_log::AuditLogError),
    Metadata(crate::metadata_journal::JournalError),
    Review(Box<crate::review_policy::ReviewError>),
    Proposal(Box<crate::proposal_policy::ProposalError>),
    Json(serde_json::Error),
}

impl fmt::Display for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => f.write_str(reason),
            Self::NotFound(reason) => f.write_str(reason),
            Self::Io(phase, err) => write!(f, "could not {phase}: {err}"),
            Self::PublishedButNotSynced(err) => write!(f, "submit intent is visible but durability could not be confirmed: {err}; inspect and recover before retrying"),
            Self::BadPackage(err) => fmt::Display::fmt(err, f),
            Self::InvalidPackage(report) => write!(f, "package failed validation: {}", report.errors.join("; ")),
            Self::Stage(err) => fmt::Display::fmt(err, f),
            Self::ReadStage(err) => fmt::Display::fmt(err, f),
            Self::Intent(err) => fmt::Display::fmt(err, f),
            Self::Audit(err) => fmt::Display::fmt(err, f),
            Self::Metadata(err) => fmt::Display::fmt(err, f),
            Self::Review(err) => fmt::Display::fmt(err, f),
            Self::Proposal(err) => fmt::Display::fmt(err, f),
            Self::Json(err) => fmt::Display::fmt(err, f),
        }
    }
}
impl Error for PrepareError {}

pub(crate) fn phase(phase: &'static str) -> impl FnOnce(Errno) -> PrepareError {
    move |err| PrepareError::Io(phase, err.into())
}

pub(crate) fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW
}

pub(crate) fn open_dir(parent: &impl AsFd, name: &str) -> Result<OwnedFd, Errno> {
    fs::openat(parent, name, directory_flags(), Mode::empty())
}

pub(crate) fn private_regular(parent: &impl AsFd, name: &str) -> Result<OwnedFd, PrepareError> {
    let fd = fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(phase("open registry file"))?;
    let st = fs::fstat(&fd).map_err(phase("inspect registry file"))?;
    let current = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(phase("confirm registry file identity"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile
        || st.st_nlink != 1
        || st.st_dev != current.st_dev
        || st.st_ino != current.st_ino
    {
        return Err(PrepareError::Refused(
            "registry file is not a private regular file",
        ));
    }
    Ok(fd)
}

pub(crate) fn read_bounded(fd: OwnedFd, maximum: usize) -> Result<Vec<u8>, PrepareError> {
    let mut bytes = Vec::new();
    File::from(fd)
        .take((maximum + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| PrepareError::Io("read bounded registry file", e))?;
    if bytes.len() > maximum {
        return Err(PrepareError::Refused(
            "registry file exceeds the provisional size limit",
        ));
    }
    Ok(bytes)
}

pub(crate) fn write_new(parent: &impl AsFd, name: &str, bytes: &[u8]) -> Result<(), PrepareError> {
    let fd = fs::openat(
        parent,
        name,
        OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL,
        PRIVATE_FILE,
    )
    .map_err(phase("exclusively create staged registry file"))?;
    let mut file = File::from(fd);
    fs::fchmod(&file, PRIVATE_FILE).map_err(phase("set exact registry file permissions"))?;
    file.write_all(bytes)
        .map_err(|e| PrepareError::Io("write staged registry file", e))?;
    file.sync_all()
        .map_err(|e| PrepareError::Io("sync staged registry file", e))
}

pub(crate) fn reject_existing(
    parent: &impl AsFd,
    name: &str,
    reason: &'static str,
) -> Result<(), PrepareError> {
    match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Err(PrepareError::Refused(reason)),
        Err(Errno::NOENT) => Ok(()),
        Err(err) => Err(phase("check registry destination")(err)),
    }
}

fn incoming_release_must_be_absent(
    root: &impl AsFd,
    name: &str,
    version: &str,
) -> Result<(), PrepareError> {
    let skills = open_dir(root, "skills").map_err(phase("open registry skills directory"))?;
    let skill = match open_dir(&skills, name) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(()),
        Err(err) => return Err(phase("open registry skill directory")(err)),
    };
    let versions = match open_dir(&skill, "versions") {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(()),
        Err(err) => return Err(phase("open registry versions directory")(err)),
    };
    reject_existing(
        &versions,
        version,
        "release already exists; versions are immutable",
    )
}

pub(crate) fn random_event_id() -> Result<String, PrepareError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| PrepareError::Refused("could not obtain an event id"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(crate) fn timestamp() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

/// Prepare one local, unauthenticated submission and leave it for Python to
/// recover. This is an internal qualification step, not a public submit API:
/// success means the intent is durable, not that the release is published.
pub fn prepare(
    root_path: impl AsRef<Path>,
    archive: &[u8],
    version: &str,
    actor: &str,
) -> Result<Value, PrepareError> {
    prepare_inner(
        root_path,
        archive,
        version,
        actor,
        "human",
        false,
        json!({"type": "unspecified"}),
        "",
    )
}

fn prepare_inner(
    root_path: impl AsRef<Path>,
    archive: &[u8],
    version: &str,
    actor: &str,
    actor_kind: &str,
    authenticated: bool,
    source: Value,
    changelog: &str,
) -> Result<Value, PrepareError> {
    Version::parse(version).map_err(|_| PrepareError::Refused("invalid new release version"))?;
    if version.len() > 255
        || actor.is_empty()
        || actor.len() > 1024
        || !matches!(actor_kind, "human" | "agent" | "service")
        || !source.is_object()
    {
        return Err(PrepareError::Refused(
            "actor or release version exceeds the admission limits",
        ));
    }
    let (files, order) = unpack_ordered(archive).map_err(PrepareError::BadPackage)?;
    let report = validation::validate(order.iter().map(|path| (path.as_str(), &files[path])), None);
    if !report.ok {
        return Err(PrepareError::InvalidPackage(Box::new(report)));
    }
    let name = report
        .name
        .clone()
        .filter(|name| !name.ends_with('\n'))
        .ok_or(PrepareError::Refused("invalid stage skill name"))?;

    let root = fs::open(root_path.as_ref(), directory_flags(), Mode::empty())
        .map_err(phase("open registry root"))?;
    let uid = rustix::process::geteuid().as_raw();
    let rstat = fs::fstat(&root).map_err(phase("inspect registry root"))?;
    if uid == 0 || rstat.st_uid != uid || rstat.st_mode & 0o022 != 0 {
        return Err(PrepareError::Refused(
            "registry root must be owned by the non-root caller and not writable by others",
        ));
    }
    let lock = private_regular(&root, ".lock")?;
    let _lock =
        crate::platform::FlockGuard::acquire(lock, FlockOperation::NonBlockingLockExclusive)
            .map_err(phase("acquire the registry write lock"))?;
    let config: Value = serde_json::from_slice(&read_bounded(
        private_regular(&root, "store.json")?,
        MAX_CONFIG,
    )?)
    .map_err(PrepareError::Json)?;
    let store_id = config
        .get("store_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or(PrepareError::Refused("registry metadata has no store id"))?;
    if config.get("format").and_then(Value::as_u64) != Some(1) {
        return Err(PrepareError::Refused(
            "unsupported registry configuration format",
        ));
    }
    reject_existing(
        &root,
        JOURNAL,
        "registry transaction pending; recover it in Python before retrying",
    )?;
    incoming_release_must_be_absent(&root, &name, version)?;

    let time = timestamp();
    let mut validation = serde_json::to_value(report).map_err(PrepareError::Json)?;
    validation["validated_at"] = json!(time);
    validation["validator"] = json!("skillstore-rust-port");
    let release = json!({
        "name": name, "version": version, "status": "pending",
        "description": validation["description"], "digest": tree_digest(&files),
        "files": manifest(&files), "changelog": changelog,
        "provenance": {
            "store_id": store_id,
            "submitted_by": {"actor": actor, "kind": actor_kind, "authenticated": authenticated},
            "submitted_at": time, "source": source, "origin": {"type": "submission"},
        },
        "validation": validation, "review": null, "withdrawal": null,
    });
    let mut metadata = serde_json::to_vec_pretty(&release).map_err(PrepareError::Json)?;
    metadata.push(b'\n');
    if metadata.len() > MAX_METADATA {
        return Err(PrepareError::Refused(
            "release metadata exceeds the provisional size limit",
        ));
    }

    let event_id = random_event_id()?;
    let stage_name = format!(".submit-{event_id}");
    fs::mkdirat(&root, stage_name.as_str(), PRIVATE_DIR)
        .map_err(phase("create new release stage"))?;
    let stage = open_dir(&root, &stage_name).map_err(phase("open new release stage"))?;
    fs::fchmod(&stage, PRIVATE_DIR).map_err(phase("set exact stage permissions"))?;
    let package = stage_package(&stage, "package", &files).map_err(PrepareError::Stage)?;
    write_new(&stage, "release.json", &metadata)?;
    fs::fsync(&stage).map_err(phase("sync release stage"))?;
    fs::fsync(&root).map_err(phase("sync staged release name"))?;

    let exact = read_exact_tree_at(&package).map_err(PrepareError::ReadStage)?;
    if exact != files
        || read_bounded(private_regular(&stage, "release.json")?, MAX_METADATA)? != metadata
    {
        return Err(PrepareError::Refused(
            "staged release no longer matches its verified input",
        ));
    }
    let actual = fs::fstat(&stage).map_err(phase("inspect release stage"))?;
    let bound = fs::statat(&root, stage_name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
        .map_err(phase("confirm release stage identity"))?;
    if actual.st_dev != bound.st_dev || actual.st_ino != bound.st_ino {
        return Err(PrepareError::Refused("release staging identity changed"));
    }
    let intent = SubmissionIntent::new(
        &name,
        version,
        &event_id,
        [actual.st_dev as u64, actual.st_ino as u64],
        &metadata,
    )
    .map_err(PrepareError::Intent)?;
    let intent = intent.encode().map_err(PrepareError::Intent)?;
    let staged_intent = format!(".submit-journal-{event_id}.tmp");
    write_new(&root, &staged_intent, &intent)?;
    crate::platform::rename_noreplace(&root, staged_intent.as_str(), &root, JOURNAL)
        .map_err(phase("admit the submission intent without replacement"))?;
    fs::fsync(&root).map_err(|e| PrepareError::PublishedButNotSynced(e.into()))?;
    Ok(release)
}

fn require_stage_at(
    parent: &impl AsFd,
    name: &str,
    identity: [u64; 2],
) -> Result<(), PrepareError> {
    let st = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(phase("check publication directory identity"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory
        || [st.st_dev as u64, st.st_ino as u64] != identity
    {
        return Err(PrepareError::Refused(
            "submission directory identity does not match the journal",
        ));
    }
    Ok(())
}

fn validate_recovery_directory(
    parent: &impl AsFd,
    name: &str,
    intent: &SubmissionIntent,
    store_id: &str,
) -> Result<Value, PrepareError> {
    require_stage_at(parent, name, intent.identity())?;
    let dir =
        open_dir(parent, name).map_err(phase("open submission directory for verification"))?;
    let stat = fs::fstat(&dir).map_err(phase("inspect open submission directory"))?;
    if [stat.st_dev as u64, stat.st_ino as u64] != intent.identity() {
        return Err(PrepareError::Refused(
            "open submission directory does not match its journal",
        ));
    }
    let mut count = 0;
    for entry in fs::Dir::read_from(&dir).map_err(phase("list submission directory"))? {
        let entry = entry.map_err(phase("read submission entry"))?;
        match entry.file_name().to_bytes() {
            b"." | b".." => {}
            b"package" | b"release.json" => count += 1,
            _ => {
                return Err(PrepareError::Refused(
                    "submission stage has an unexpected inventory",
                ))
            }
        }
    }
    if count != 2 {
        return Err(PrepareError::Refused(
            "submission stage is missing metadata or its package",
        ));
    }
    let raw = read_bounded(private_regular(&dir, "release.json")?, MAX_METADATA)?;
    intent.verify_metadata(&raw).map_err(PrepareError::Intent)?;
    let record = crate::audit_log::strict_json(&raw).map_err(PrepareError::Json)?;
    if record["name"].as_str() != Some(intent.name())
        || record["version"].as_str() != Some(intent.version())
        || record["status"] != "pending"
        || !record["review"].is_null()
        || !record["withdrawal"].is_null()
        || record["provenance"]["store_id"].as_str() != Some(store_id)
        || record["provenance"]["origin"] != json!({"type": "submission"})
        || record["provenance"].get("source").is_none()
    {
        return Err(PrepareError::Refused(
            "submission metadata disagrees with its journal or store",
        ));
    }
    let pack = open_dir(&dir, "package").map_err(phase("open package for verification"))?;
    let files = read_exact_tree_at(pack).map_err(PrepareError::ReadStage)?;
    let inventory = serde_json::to_value(manifest(&files)).map_err(PrepareError::Json)?;
    if record["files"] != inventory || record["digest"].as_str() != Some(&tree_digest(&files)) {
        return Err(PrepareError::Refused(
            "submission package does not match the recorded inventory and digest",
        ));
    }
    let report = validation::validate(
        files.iter().map(|(path, file)| (path.as_str(), file)),
        Some(intent.name()),
    );
    if !report.ok {
        return Err(PrepareError::InvalidPackage(Box::new(report)));
    }
    require_stage_at(parent, name, intent.identity())?;
    Ok(record)
}

fn open_or_create_dir(
    parent: &impl AsFd,
    name: &str,
    create: bool,
) -> Result<Option<OwnedFd>, PrepareError> {
    match open_dir(parent, name) {
        Ok(dir) => Ok(Some(dir)),
        Err(Errno::NOENT) if !create => Ok(None),
        Err(Errno::NOENT) => {
            match fs::mkdirat(parent, name, PRIVATE_DIR) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(err) => return Err(phase("create version parent directory")(err)),
            };
            let dir = open_dir(parent, name).map_err(phase("open version parent directory"))?;
            fs::fsync(&dir).map_err(phase("sync version parent directory"))?;
            fs::fsync(parent).map_err(phase("sync version parent entry"))?;
            Ok(Some(dir))
        }
        Err(err) => Err(phase("open version parent directory")(err)),
    }
}

pub(crate) fn versions_at(
    root: &impl AsFd,
    name: &str,
    create: bool,
) -> Result<Option<OwnedFd>, PrepareError> {
    let skills = open_dir(root, "skills").map_err(phase("open registry skills"))?;
    let Some(skill) = open_or_create_dir(&skills, name, create)? else {
        return Ok(None);
    };
    open_or_create_dir(&skill, "versions", create)
}

fn directory_exists(parent: &impl AsFd, name: &str) -> Result<bool, PrepareError> {
    match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Directory => Ok(true),
        Ok(_) => Err(PrepareError::Refused(
            "submission stage or destination is not a directory",
        )),
        Err(Errno::NOENT) => Ok(false),
        Err(err) => Err(phase("inspect stage or destination")(err)),
    }
}

pub(crate) fn journal_bytes(
    root: &impl AsFd,
    limit: usize,
) -> Result<Option<Vec<u8>>, PrepareError> {
    match fs::statat(root, JOURNAL, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(None),
        Err(err) => Err(phase("inspect the submission journal")(err)),
        Ok(_) => {
            let fd = private_regular(root, JOURNAL)?;
            let file = File::from(fd);
            let mut raw = Vec::new();
            (&file)
                .take((limit + 1) as u64)
                .read_to_end(&mut raw)
                .map_err(|e| PrepareError::Io("read submission journal", e))?;
            if raw.len() > limit {
                return Err(PrepareError::Refused(
                    "submission journal exceeds its limit",
                ));
            }
            let same = private_regular(root, JOURNAL)?;
            let a = fs::fstat(&file).map_err(phase("inspect journal snapshot"))?;
            let b = fs::fstat(&same).map_err(phase("confirm journal snapshot"))?;
            if a.st_dev != b.st_dev
                || a.st_ino != b.st_ino
                || a.st_size != b.st_size
                || b.st_size != raw.len() as i64
            {
                return Err(PrepareError::Refused(
                    "submission journal changed during replay",
                ));
            }
            fs::fsync(&file).map_err(phase("sync submission journal"))?;
            fs::fsync(root).map_err(phase("sync durable journal name"))?;
            Ok(Some(raw))
        }
    }
}

fn receipt(intent: &SubmissionIntent, release: &Value) -> Value {
    json!({
        "event_id": intent.event_id(),
        "actor": release["provenance"]["submitted_by"],
        "action": "version.submitted",
        "subject": format!("{}@{}", intent.name(), intent.version()),
        "details": {"digest": release["digest"], "source": release["provenance"]["source"]},
    })
}

/// Recover only the closed submit-intent subset, under a compatible exclusive
/// lock. Legacy metadata transactions or unsupported inputs remain in place
/// for Python. This internal qualification API is not a public startup hook.
pub fn recover(root_path: impl AsRef<Path>) -> Result<Option<Value>, PrepareError> {
    let root = fs::open(root_path.as_ref(), directory_flags(), Mode::empty())
        .map_err(phase("open registry root for recovery"))?;
    let uid = rustix::process::geteuid().as_raw();
    let st = fs::fstat(&root).map_err(phase("inspect registry root"))?;
    if uid == 0 || st.st_uid != uid || st.st_mode & 0o022 != 0 {
        return Err(PrepareError::Refused(
            "registry root must be owned by the non-root caller and not writable by others",
        ));
    }
    let lock = private_regular(&root, ".lock")?;
    let _lock =
        crate::platform::FlockGuard::acquire(lock, FlockOperation::NonBlockingLockExclusive)
            .map_err(phase("acquire the registry recovery lock"))?;
    let Some(raw) = journal_bytes(&root, crate::submit_intent::MAX_JOURNAL_BYTES)? else {
        return Ok(None);
    };
    let intent = SubmissionIntent::decode(&raw).map_err(PrepareError::Intent)?;
    let config = crate::audit_log::strict_json(&read_bounded(
        private_regular(&root, "store.json")?,
        MAX_CONFIG,
    )?)
    .map_err(PrepareError::Json)?;
    let id = config["store_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(PrepareError::Refused("registry metadata has no store id"))?;
    if config["format"].as_u64() != Some(1) {
        return Err(PrepareError::Refused(
            "unsupported registry configuration format",
        ));
    }
    let staged = directory_exists(&root, intent.stage())?;
    let existing_parent = versions_at(&root, intent.name(), false)?;
    let published = match &existing_parent {
        Some(parent) => directory_exists(parent, intent.version())?,
        None => false,
    };
    let parent = match (staged, published) {
        (true, true) => {
            return Err(PrepareError::Refused(
                "submission recovery found both its stage and immutable destination",
            ))
        }
        (false, false) => {
            return Err(PrepareError::Refused(
                "submission recovery found neither stage nor destination",
            ))
        }
        (false, true) => {
            let parent =
                existing_parent.ok_or(PrepareError::Refused("publication parent disappeared"))?;
            let record = validate_recovery_directory(&parent, intent.version(), &intent, id)?;
            crate::audit_log::ensure_submission_audit(
                &root,
                &receipt(&intent, &record),
                false,
                &timestamp(),
            )
            .map_err(PrepareError::Audit)?;
            parent
        }
        (true, false) => {
            let record = validate_recovery_directory(&root, intent.stage(), &intent, id)?;
            crate::audit_log::ensure_submission_audit(
                &root,
                &receipt(&intent, &record),
                true,
                &timestamp(),
            )
            .map_err(PrepareError::Audit)?;
            let parent = versions_at(&root, intent.name(), true)?
                .ok_or(PrepareError::Refused("publication parent disappeared"))?;
            validate_recovery_directory(&root, intent.stage(), &intent, id)?;
            reject_existing(
                &parent,
                intent.version(),
                "release already exists; versions are immutable",
            )?;
            crate::platform::rename_directory_noreplace(
                &root,
                intent.stage(),
                &parent,
                intent.version(),
            )
            .map_err(phase("publish the staged release without replacement"))?;
            parent
        }
    };
    // A cross-directory rename changes both parents. Keep the journal through
    // both syncs and a second verification of the published content/identity.
    fs::fsync(&root).map_err(phase("sync published release source"))?;
    fs::fsync(&parent).map_err(phase("sync published release destination"))?;
    let release = validate_recovery_directory(&parent, intent.version(), &intent, id)?;
    if journal_bytes(&root, crate::submit_intent::MAX_JOURNAL_BYTES)?.as_deref()
        != Some(raw.as_slice())
    {
        return Err(PrepareError::Refused(
            "submission journal changed before completion",
        ));
    }
    fs::unlinkat(&root, JOURNAL, AtFlags::empty())
        .map_err(phase("clear verified submission journal"))?;
    fs::fsync(&root).map_err(phase("sync cleared submission journal"))?;
    Ok(Some(release))
}

/// Replay the validated one-release decision subset of a metadata journal.
/// This is not a general legacy journal interpreter.
pub fn recover_decision(root_path: impl AsRef<Path>) -> Result<Option<Value>, PrepareError> {
    use crate::metadata_journal::MAX_METADATA_JOURNAL;
    let root = fs::open(root_path.as_ref(), directory_flags(), Mode::empty())
        .map_err(phase("open registry root for decision recovery"))?;
    let st = fs::fstat(&root).map_err(phase("inspect registry root"))?;
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 || st.st_uid != uid || st.st_mode & 0o022 != 0 {
        return Err(PrepareError::Refused(
            "registry root must be owned by the non-root caller and not writable by others",
        ));
    }
    let lock = private_regular(&root, ".lock")?;
    let _lock =
        crate::platform::FlockGuard::acquire(lock, FlockOperation::NonBlockingLockExclusive)
            .map_err(phase("acquire the registry decision recovery lock"))?;
    let Some(raw) = journal_bytes(&root, MAX_METADATA_JOURNAL)? else {
        return Ok(None);
    };
    Ok(Some(apply_decision_journal(&root, &raw)?))
}

fn apply_decision_journal(root: &OwnedFd, raw: &[u8]) -> Result<Value, PrepareError> {
    use crate::metadata_journal::{MetadataJournal, MAX_METADATA_JOURNAL};
    let transaction = MetadataJournal::decode(raw).map_err(PrepareError::Metadata)?;
    let desired = transaction.record();
    let event = transaction.event();
    let name = desired["name"]
        .as_str()
        .ok_or(PrepareError::Refused("missing release name"))?;
    let version = desired["version"]
        .as_str()
        .ok_or(PrepareError::Refused("missing release version"))?;
    let versions = versions_at(&root, name, false)?
        .ok_or(PrepareError::Refused("decision has no release parent"))?;
    let dest = open_dir(&versions, version).map_err(phase("open release for decision recovery"))?;
    let config = crate::audit_log::strict_json(&read_bounded(
        private_regular(&root, "store.json")?,
        MAX_CONFIG,
    )?)
    .map_err(PrepareError::Json)?;
    let id = config["store_id"].as_str().filter(|s| !s.is_empty());
    if config["format"].as_u64() != Some(1)
        || id.is_none()
        || id != desired["provenance"]["store_id"].as_str()
    {
        return Err(PrepareError::Refused(
            "decision does not belong to this registry",
        ));
    }
    let old_bytes = read_bounded(private_regular(&dest, "release.json")?, MAX_METADATA)?;
    let current = crate::audit_log::strict_json(&old_bytes).map_err(PrepareError::Json)?;

    if &current != desired {
        let from = if event["action"] == "version.withdrawn" {
            "reviewed"
        } else {
            "pending"
        };
        let expected = if event["action"] == "version.withdrawn" {
            "withdrawal"
        } else {
            "review"
        };
        if current["status"] != from {
            return Err(PrepareError::Refused(
                "decision does not match the current release state",
            ));
        }
        let mut without_decision = desired.clone();
        without_decision["status"] = current["status"].clone();
        without_decision[expected] = current[expected].clone();
        if without_decision != current {
            return Err(PrepareError::Refused(
                "decision modifies fields outside its accepted transition",
            ));
        }
    }
    if event["action"] == "version.approved" {
        let pack = open_dir(&dest, "package").map_err(phase("open reviewed package"))?;
        let tree = read_exact_tree_at(pack).map_err(PrepareError::ReadStage)?;
        let inventory = serde_json::to_value(manifest(&tree)).map_err(PrepareError::Json)?;
        if desired["files"] != inventory || desired["digest"] != tree_digest(&tree) {
            return Err(PrepareError::Refused(
                "approval package differs from its recorded inventory and digest",
            ));
        }
        let report = validation::validate(
            tree.iter().map(|(path, file)| (path.as_str(), file)),
            Some(name),
        );
        if !report.ok {
            return Err(PrepareError::InvalidPackage(Box::new(report)));
        }
    }

    let mut prepared_bytes = serde_json::to_vec_pretty(desired).map_err(PrepareError::Json)?;
    prepared_bytes.push(b'\n');
    if prepared_bytes.len() > MAX_METADATA {
        return Err(PrepareError::Refused(
            "decision record exceeds the provisional size limit",
        ));
    }
    let old = private_regular(&dest, "release.json")?;
    let old_identity = fs::fstat(&old).map_err(phase("inspect pre-decision metadata"))?;
    if read_bounded(old, MAX_METADATA)? != old_bytes {
        return Err(PrepareError::Refused(
            "release changed before the decision was applied",
        ));
    }

    let append = &current != desired;
    crate::audit_log::ensure_submission_audit(&root, event, append, &timestamp())
        .map_err(PrepareError::Audit)?;
    if append {
        let stage = format!(".decision-{}.tmp", random_event_id()?);
        write_new(&dest, &stage, &prepared_bytes)?;
        let witness = fs::statat(&dest, "release.json", AtFlags::SYMLINK_NOFOLLOW)
            .map_err(phase("confirm decision destination file"))?;
        if witness.st_dev != old_identity.st_dev
            || witness.st_ino != old_identity.st_ino
            || witness.st_mtime != old_identity.st_mtime
            || witness.st_mtime_nsec != old_identity.st_mtime_nsec
            || witness.st_size != old_identity.st_size
        {
            return Err(PrepareError::Refused(
                "decision destination was replaced before applying it",
            ));
        }
        fs::renameat(&dest, stage.as_str(), &dest, "release.json")
            .map_err(phase("publish reviewed release metadata"))?;
    }
    let exact = private_regular(&dest, "release.json")?;
    fs::fsync(&exact).map_err(phase("sync reviewed metadata"))?;
    fs::fsync(&dest).map_err(phase("sync reviewed release directory"))?;
    let confirmed = crate::audit_log::strict_json(&read_bounded(exact, MAX_METADATA)?)
        .map_err(PrepareError::Json)?;
    if &confirmed != desired || journal_bytes(&root, MAX_METADATA_JOURNAL)?.as_deref() != Some(raw)
    {
        return Err(PrepareError::Refused(
            "metadata or decision journal changed before completion",
        ));
    }
    fs::unlinkat(&root, JOURNAL, AtFlags::empty())
        .map_err(phase("clear the durable decision journal"))?;
    fs::fsync(&root).map_err(phase("sync the cleared decision journal"))?;
    Ok(confirmed)
}

/// Commit a local, unauthenticated review decision while keeping the same
/// exclusive writer lock from policy and integrity checks through publication.
pub fn decide(
    root_path: impl AsRef<Path>,
    name: &str,
    version: &str,
    who: &str,
    kind: &str,
    decision: &str,
    note: &str,
) -> Result<Value, PrepareError> {
    decide_inner(root_path, name, version, who, kind, false, decision, note)
}

pub(crate) fn decide_http(
    root_path: impl AsRef<Path>,
    name: &str,
    version: &str,
    actor: &crate::access_tokens::Actor,
    decision: &str,
    note: &str,
) -> Result<Value, PrepareError> {
    if !actor.authenticated {
        return Err(PrepareError::Refused("access token is not authenticated"));
    }
    decide_inner(
        root_path,
        name,
        version,
        &actor.actor,
        &actor.kind,
        true,
        decision,
        note,
    )
}

fn decide_inner(
    root_path: impl AsRef<Path>,
    name: &str,
    version: &str,
    who: &str,
    kind: &str,
    authenticated: bool,
    decision: &str,
    note: &str,
) -> Result<Value, PrepareError> {
    use crate::metadata_journal::MetadataJournal;
    if !matches!(decision, "approve" | "reject" | "withdraw") {
        return Err(PrepareError::Refused(
            "decision must be 'approve', 'reject', or 'withdraw'",
        ));
    }
    if decision == "withdraw" && note.is_empty() {
        return Err(PrepareError::Refused(
            "a reason is required to withdraw a version",
        ));
    }
    if name.is_empty()
        || name.len() > 255
        || !name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
        || version.len() > 255
        || Version::parse(version).is_err()
        || who.is_empty()
        || who.len() > 1024
        || !matches!(kind, "human" | "agent" | "service")
    {
        return Err(PrepareError::Refused(
            "invalid skill, release, or local reviewer identity",
        ));
    }
    let root = fs::open(root_path.as_ref(), directory_flags(), Mode::empty())
        .map_err(phase("open registry root for review"))?;
    let st = fs::fstat(&root).map_err(phase("inspect registry root"))?;
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 || st.st_uid != uid || st.st_mode & 0o022 != 0 {
        return Err(PrepareError::Refused(
            "registry root must be owned by the non-root caller and not writable by others",
        ));
    }
    let lock = private_regular(&root, ".lock")?;
    let _lock =
        crate::platform::FlockGuard::acquire(lock, FlockOperation::NonBlockingLockExclusive)
            .map_err(phase("acquire the registry review lock"))?;
    reject_existing(
        &root,
        JOURNAL,
        "registry transaction pending; recover it before reviewing",
    )?;
    let config = crate::audit_log::strict_json(&read_bounded(
        private_regular(&root, "store.json")?,
        MAX_CONFIG,
    )?)
    .map_err(PrepareError::Json)?;
    let parent = versions_at(&root, name, false)?
        .ok_or_else(|| PrepareError::NotFound(format!("no skill named '{name}' in the store")))?;
    let dir = match open_dir(&parent, version) {
        Ok(dir) => dir,
        Err(Errno::NOENT) => {
            return Err(PrepareError::NotFound(format!(
                "skill '{name}' has no version {version}"
            )))
        }
        Err(err) => return Err(phase("open release for review")(err)),
    };
    let release = crate::audit_log::strict_json(&read_bounded(
        private_regular(&dir, "release.json")?,
        MAX_METADATA,
    )?)
    .map_err(PrepareError::Json)?;
    let id = config["store_id"].as_str().filter(|s| !s.is_empty());
    if config["format"].as_u64() != Some(1)
        || id.is_none()
        || id != release["provenance"]["store_id"].as_str()
        || release["name"].as_str() != Some(name)
        || release["version"].as_str() != Some(version)
    {
        return Err(PrepareError::Refused(
            "review record does not match the registry or requested release",
        ));
    }
    let actor = json!({"actor": who, "kind": kind, "authenticated": authenticated});
    let now = timestamp();
    let policy = &config["policy"];
    let (result, archive_checked) = if decision == "withdraw" {
        (
            crate::review_policy::withdraw(&release, policy, &actor, note, &now),
            false,
        )
    } else {
        let result =
            crate::review_policy::review(&release, policy, &actor, decision, note, &now, || {
                use crate::review_policy::ReviewError;
                let fd = open_dir(&dir, "package").map_err(|_| {
                    ReviewError::Integrity("could not open package for approval".into())
                })?;
                let tree =
                    read_exact_tree_at(fd).map_err(|e| ReviewError::Integrity(e.to_string()))?;
                let actual = serde_json::to_value(manifest(&tree))
                    .map_err(|e| ReviewError::Integrity(e.to_string()))?;
                if actual != release["files"] {
                    return Err(ReviewError::Integrity(
                        "approval package differs from its recorded inventory".into(),
                    ));
                }
                Ok(tree)
            });
        (result, decision == "approve")
    };
    let crate::review_policy::Transition { release, mut event } =
        result.map_err(|e| PrepareError::Review(Box::new(e)))?;
    if archive_checked && event["action"] != "version.approved" {
        return Err(PrepareError::Refused(
            "decision and package validation disagree",
        ));
    }
    let id = random_event_id()?;
    event["event_id"] = json!(id);
    let journal = MetadataJournal::decision(release, event).map_err(PrepareError::Metadata)?;
    let raw = journal.encode().map_err(PrepareError::Metadata)?;
    let file = format!(".decision-journal-{id}.tmp");
    write_new(&root, &file, &raw)?;
    crate::platform::rename_noreplace(&root, file.as_str(), &root, JOURNAL)
        .map_err(phase("admit the decision journal without replacement"))?;
    fs::fsync(&root).map_err(|e| PrepareError::PublishedButNotSynced(e.into()))?;
    apply_decision_journal(&root, &raw)
}

/// Submit a local, unauthenticated candidate, completing the compatible
/// closed journal. If a cooperating process replays it first, return the
/// exact release from the registry rather than replaying a second submission.
pub fn submit_local(
    root: impl AsRef<Path>,
    archive: &[u8],
    version: &str,
    actor: &str,
    actor_kind: &str,
    source: Value,
    changelog: &str,
) -> Result<Value, PrepareError> {
    submit_inner(
        root, archive, version, actor, actor_kind, false, source, changelog,
    )
}

pub(crate) fn submit_http(
    root: impl AsRef<Path>,
    archive: &[u8],
    version: &str,
    actor: &crate::access_tokens::Actor,
    source: Value,
    changelog: &str,
) -> Result<Value, PrepareError> {
    if !actor.authenticated {
        return Err(PrepareError::Refused("access token is not authenticated"));
    }
    submit_inner(
        root,
        archive,
        version,
        &actor.actor,
        &actor.kind,
        true,
        source,
        changelog,
    )
}

fn submit_inner(
    root: impl AsRef<Path>,
    archive: &[u8],
    version: &str,
    actor: &str,
    actor_kind: &str,
    authenticated: bool,
    source: Value,
    changelog: &str,
) -> Result<Value, PrepareError> {
    let root = root.as_ref();
    let planned = prepare_inner(
        root,
        archive,
        version,
        actor,
        actor_kind,
        authenticated,
        source,
        changelog,
    )?;
    let name = planned["name"]
        .as_str()
        .ok_or(PrepareError::Refused("planned release is missing its name"))?;
    if let Some(release) = recover(root)? {
        if release["name"] == name && release["version"] == version {
            return Ok(release);
        }
    }
    let record = crate::registry::Registry::open(root)
        .and_then(|registry| registry.release(name, version))
        .map_err(|_| {
            PrepareError::Refused(
                "submit outcome could not be confirmed; inspect this version before retrying",
            )
        })?;
    if record["digest"] != planned["digest"] || record["provenance"] != planned["provenance"] {
        return Err(PrepareError::Refused(
            "published release differs from the staged submission",
        ));
    }
    Ok(record)
}
