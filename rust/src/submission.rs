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
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, RenameFlags},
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
    Io(&'static str, std::io::Error),
    PublishedButNotSynced(std::io::Error),
    BadPackage(crate::package::PackageError),
    InvalidPackage(Box<validation::Report>),
    Stage(crate::package_stage::StageError),
    ReadStage(crate::package_tree::TreeError),
    Intent(crate::submit_intent::IntentError),
    Json(serde_json::Error),
}

impl fmt::Display for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => f.write_str(reason),
            Self::Io(phase, err) => write!(f, "could not {phase}: {err}"),
            Self::PublishedButNotSynced(err) => write!(f, "submit intent is visible but durability could not be confirmed: {err}; inspect and recover before retrying"),
            Self::BadPackage(err) => fmt::Display::fmt(err, f),
            Self::InvalidPackage(report) => write!(f, "package failed validation: {}", report.errors.join("; ")),
            Self::Stage(err) => fmt::Display::fmt(err, f),
            Self::ReadStage(err) => fmt::Display::fmt(err, f),
            Self::Intent(err) => fmt::Display::fmt(err, f),
            Self::Json(err) => fmt::Display::fmt(err, f),
        }
    }
}
impl Error for PrepareError {}

fn phase(phase: &'static str) -> impl FnOnce(Errno) -> PrepareError {
    move |err| PrepareError::Io(phase, err.into())
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW
}

fn open_dir(parent: &impl AsFd, name: &str) -> Result<OwnedFd, Errno> {
    fs::openat(parent, name, directory_flags(), Mode::empty())
}

fn private_regular(parent: &impl AsFd, name: &str) -> Result<OwnedFd, PrepareError> {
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

fn read_bounded(fd: OwnedFd, maximum: usize) -> Result<Vec<u8>, PrepareError> {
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

fn write_new(parent: &impl AsFd, name: &str, bytes: &[u8]) -> Result<(), PrepareError> {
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

fn reject_existing(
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

fn random_event_id() -> Result<String, PrepareError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| PrepareError::Refused("could not obtain an event id"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn timestamp() -> String {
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
    Version::parse(version).map_err(|_| PrepareError::Refused("invalid new release version"))?;
    if version.len() > 255 || actor.is_empty() || actor.len() > 1024 {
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
    fs::flock(&lock, FlockOperation::NonBlockingLockExclusive)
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
        "files": manifest(&files), "changelog": "",
        "provenance": {
            "store_id": store_id,
            "submitted_by": {"actor": actor, "kind": "human", "authenticated": false},
            "submitted_at": time, "source": {"type": "unspecified"}, "origin": {"type": "submission"},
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
        [actual.st_dev, actual.st_ino],
        &metadata,
    )
    .map_err(PrepareError::Intent)?;
    let intent = intent.encode().map_err(PrepareError::Intent)?;
    let staged_intent = format!(".submit-journal-{event_id}.tmp");
    write_new(&root, &staged_intent, &intent)?;
    fs::renameat_with(
        &root,
        staged_intent.as_str(),
        &root,
        JOURNAL,
        RenameFlags::NOREPLACE,
    )
    .map_err(phase("admit the submission intent without replacement"))?;
    fs::fsync(&root).map_err(|e| PrepareError::PublishedButNotSynced(e.into()))?;
    Ok(release)
}
