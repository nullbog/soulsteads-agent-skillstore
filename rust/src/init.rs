//! Linux-only, fresh-registry initialization for the experimental Rust port.
//!
//! Publishes an unused name under an existing caller-owned directory. Does
//! not adopt a pre-existing directory (even empty), change an existing store,
//! or install a service. Inputs describe an unauthenticated local actor.

use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self, AtFlags, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use serde_json::{json, Value};
use std::{collections::BTreeSet, error::Error, fmt, fs::File, io::Write, path::Path};

#[derive(Debug)]
pub enum InitError {
    InvalidDestination,
    PrivilegedCaller,
    UnsafeParent,
    AlreadyExists,
    Encode(serde_json::Error),
    Audit(crate::audit::AuditError),
    Random(String),
    Io(&'static str, std::io::Error),
    PublishedButNotSynced(std::io::Error),
}

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDestination => {
                f.write_str("provide a new registry directory under an existing parent")
            }
            Self::PrivilegedCaller => {
                f.write_str("initialize the registry as your normal user, not root")
            }
            Self::UnsafeParent => {
                f.write_str("registry parent must be owned by you and not writable by other users")
            }
            Self::AlreadyExists => {
                f.write_str("registry destination already exists; nothing was replaced")
            }
            Self::Encode(err) => write!(f, "could not encode registry metadata: {err}"),
            Self::Audit(err) => write!(f, "could not hash registry audit entry: {err}"),
            Self::Random(err) => write!(f, "could not obtain registry randomness: {err}"),
            Self::Io(step, err) => write!(f, "could not {step}: {err}"),
            Self::PublishedButNotSynced(err) => write!(
                f,
                "registry was published but its parent could not be synced: {err}; inspect the existing registry before retrying"
            ),
        }
    }
}

impl Error for InitError {}

const FILE_MODE: Mode = Mode::from_bits_retain(0o600);
const DIRECTORY_MODE: Mode = Mode::from_bits_retain(0o700);

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW
}

fn stage_io(step: &'static str) -> impl FnOnce(Errno) -> InitError {
    move |error| InitError::Io(step, error.into())
}

fn random_hex<const N: usize>() -> Result<String, InitError> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).map_err(|e| InitError::Random(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn write_file(dir: &impl AsFd, name: &str, bytes: &[u8]) -> Result<(), InitError> {
    let fd = fs::openat(
        dir,
        name,
        OFlags::WRONLY | OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
        FILE_MODE,
    )
    .map_err(stage_io("create staged file"))?;
    fs::fchmod(&fd, FILE_MODE).map_err(stage_io("set staged file permissions"))?;
    let mut file = File::from(fd);
    file.write_all(bytes)
        .map_err(|e| InitError::Io("write staged file", e))?;
    file.sync_all()
        .map_err(|e| InitError::Io("sync staged file", e))
}

fn create_directory(dir: &impl AsFd, name: &str) -> Result<OwnedFd, InitError> {
    fs::mkdirat(dir, name, DIRECTORY_MODE).map_err(stage_io("create staged directory"))?;
    let fd = fs::openat(dir, name, directory_flags(), Mode::empty())
        .map_err(stage_io("open staged directory"))?;
    fs::fchmod(&fd, DIRECTORY_MODE).map_err(stage_io("set staged directory permissions"))?;
    Ok(fd)
}

pub(crate) fn first_records(
    reviewers: &[String],
    actor: &str,
    actor_kind: &str,
) -> Result<(Value, Value), InitError> {
    let time = time::OffsetDateTime::now_utc();
    let now = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        time.year(),
        u8::from(time.month()),
        time.day(),
        time.hour(),
        time.minute(),
        time.second()
    );
    let reviewers: Vec<&str> = reviewers
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let store_id = format!("store-{}", random_hex::<6>()?);
    let config = json!({
        "format": 1, "store_id": store_id, "created_at": now,
        "policy": { "reviewers": reviewers, "allow_self_review": false, "allow_agent_review": false },
    });
    let mut audit = json!({
        "seq": 0, "at": now, "actor": actor, "actor_kind": actor_kind, "authenticated": false,
        "action": "store.init", "subject": "store", "details": { "reviewers": reviewers },
        "prev": "0".repeat(64), "event_id": null,
    });
    let hash = crate::audit::entry_hash(&audit).map_err(InitError::Audit)?;
    audit["hash"] = Value::String(hash);
    Ok((config, audit))
}

pub fn init(
    path: impl AsRef<Path>,
    reviewers: &[String],
    actor: &str,
    actor_kind: &str,
) -> Result<Value, InitError> {
    let uid = geteuid();
    if uid.as_raw() == 0 {
        return Err(InitError::PrivilegedCaller);
    }
    let path = path.as_ref();
    let destination = path.file_name().ok_or(InitError::InvalidDestination)?;
    let parent_path = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::open(parent_path, directory_flags(), Mode::empty())
        .map_err(stage_io("open existing registry parent"))?;
    init_at(&parent, destination, reviewers, actor, actor_kind)
}

pub(crate) fn init_at(
    parent: &impl AsFd,
    destination: &std::ffi::OsStr,
    reviewers: &[String],
    actor: &str,
    actor_kind: &str,
) -> Result<Value, InitError> {
    let uid = geteuid();
    if uid.as_raw() == 0 {
        return Err(InitError::PrivilegedCaller);
    }
    let metadata = fs::fstat(&parent).map_err(stage_io("inspect registry parent"))?;
    if metadata.st_uid != uid.as_raw() || metadata.st_mode & 0o022 != 0 {
        return Err(InitError::UnsafeParent);
    }
    match fs::statat(&parent, destination, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => return Err(InitError::AlreadyExists),
        Err(Errno::NOENT) => {}
        Err(error) => return Err(stage_io("check registry destination")(error)),
    }
    let (config, audit) = first_records(reviewers, actor, actor_kind)?;
    let config_bytes = serde_json::to_string_pretty(&config).map_err(InitError::Encode)? + "\n";
    let audit_bytes = serde_json::to_string(&audit).map_err(InitError::Encode)? + "\n";
    let stage = format!(".skillstore-init-{}", random_hex::<12>()?);
    // Keep the candidate under the same retained parent descriptor as its
    // final destination. O_EXCL and RENAME_NOREPLACE preserve concurrent work.
    fs::mkdirat(&parent, stage.as_str(), DIRECTORY_MODE)
        .map_err(stage_io("create registry staging directory"))?;
    let candidate = match fs::openat(&parent, stage.as_str(), directory_flags(), Mode::empty()) {
        Ok(fd) => fd,
        Err(error) => {
            let _ = fs::unlinkat(&parent, stage.as_str(), AtFlags::REMOVEDIR);
            return Err(stage_io("open registry staging directory")(error));
        }
    };
    let preparation = (|| {
        fs::fchmod(&candidate, DIRECTORY_MODE)
            .map_err(stage_io("set registry directory permissions"))?;
        for name in ["skills", "proposals"] {
            let dir = create_directory(&candidate, name)?;
            fs::fsync(dir).map_err(stage_io("sync staged directory"))?;
        }
        write_file(&candidate, "store.json", config_bytes.as_bytes())?;
        write_file(&candidate, ".lock", b"")?;
        write_file(&candidate, "audit.jsonl", audit_bytes.as_bytes())?;
        fs::fsync(&candidate).map_err(stage_io("sync staged registry"))?;
        match crate::platform::rename_noreplace(&parent, stage.as_str(), &parent, destination) {
            Ok(()) => Ok(()),
            Err(Errno::EXIST) => Err(InitError::AlreadyExists),
            Err(error) => Err(stage_io("atomically publish registry")(error)),
        }
    })();
    if let Err(error) = preparation {
        for name in ["store.json", ".lock", "audit.jsonl"] {
            let _ = fs::unlinkat(&candidate, name, AtFlags::empty());
        }
        for name in ["skills", "proposals"] {
            let _ = fs::unlinkat(&candidate, name, AtFlags::REMOVEDIR);
        }
        let _ = fs::unlinkat(&parent, stage.as_str(), AtFlags::REMOVEDIR);
        return Err(error);
    }
    fs::fsync(parent).map_err(|e| InitError::PublishedButNotSynced(e.into()))?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_initializers_publish_only_one_registry() {
        if geteuid().as_raw() == 0 {
            return;
        }
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("registry");
        let barrier = std::sync::Barrier::new(2);
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                init(&path, &["one".into()], "one", "human")
            });
            let b = scope.spawn(|| {
                barrier.wait();
                init(&path, &["two".into()], "two", "human")
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        let winner = match (a, b) {
            (Ok(value), Err(InitError::AlreadyExists))
            | (Err(InitError::AlreadyExists), Ok(value)) => value,
            pair => panic!("expected one publication and one refusal: {pair:?}"),
        };
        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(path.join("store.json")).unwrap()).unwrap();
        assert_eq!(winner, on_disk);
        assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 1);
    }

    #[test]
    fn creates_python_shape_and_refuses_rerun() {
        if geteuid().as_raw() == 0 {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry");
        let config = init(
            &path,
            &["zoë".into(), "amy".into(), "zoë".into()],
            "local",
            "human",
        )
        .unwrap();
        assert_eq!(config["policy"]["reviewers"], json!(["amy", "zoë"]));
        assert_eq!(config["policy"]["allow_self_review"], false);
        let id = config["store_id"].as_str().unwrap();
        assert!(id.starts_with("store-") && id.len() == 18);
        let audit = std::fs::read_to_string(path.join("audit.jsonl")).unwrap();
        let value: Value = serde_json::from_str(&audit).unwrap();
        assert_eq!(value["action"], "store.init");
        assert_eq!(value["hash"], crate::audit::entry_hash(&value).unwrap());
        assert!(matches!(
            init(&path, &[], "other", "human"),
            Err(InitError::AlreadyExists)
        ));
        assert_eq!(
            std::fs::read_to_string(path.join("audit.jsonl")).unwrap(),
            audit
        );
        let empty = directory.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(matches!(
            init(&empty, &[], "local", "human"),
            Err(InitError::AlreadyExists)
        ));
        assert!(std::fs::read_dir(empty).unwrap().next().is_none());
    }
}
