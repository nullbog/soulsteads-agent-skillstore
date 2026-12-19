//! Explicit, locked legacy-to-external installation state migration.
//!
//! No skill trees, metadata records, or lock contents are edited. The kernel
//! moves the private directory itself without replacing a destination, and
//! receipt and lock identities survive the move.

use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, Stat},
    io::Errno,
    process::geteuid,
};
use serde::{
    de::{Error as _, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::{Map, Value};
use std::{
    error::Error,
    ffi::{OsStr, OsString},
    fmt,
    fs::File,
    io::Read,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

const LEGACY: &str = ".skillstore";
const MAX_STATE: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Migration {
    pub target: PathBuf,
    pub state: PathBuf,
}

#[derive(Debug)]
pub enum MigrationError {
    InvalidTarget,
    InvalidPath(PathBuf),
    NoState,
    BothStates,
    UnsafeParent,
    PrivateState,
    InvalidLock,
    Busy,
    Moved,
    Pending,
    ActiveSessions,
    InvalidState,
    CrossFilesystem,
    Io(&'static str, std::io::Error),
    PublishedButNotSynced(Box<MigrationError>),
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTarget => f.write_str("invalid target: root, '..', and Skillstore state paths are reserved"),
            Self::InvalidPath(path) => write!(f, "installation paths cannot contain symlinks or non-directories: {}", path.display()),
            Self::NoState => f.write_str("no Skillstore state to migrate"),
            Self::BothStates => f.write_str("both legacy and external Skillstore state exist; inspect before proceeding"),
            Self::UnsafeParent => f.write_str("migration requires caller-owned target and parent directories not writable by other users"),
            Self::PrivateState => f.write_str("Skillstore state directory must be owned by the caller with mode 0700"),
            Self::InvalidLock => f.write_str("missing or invalid Skillstore lock file"),
            Self::Busy => f.write_str("installation is busy; retry after the writer finishes"),
            Self::Moved => f.write_str("Skillstore target, state, or lock moved during migration; retry"),
            Self::Pending => f.write_str("finish the pending transaction with explicit --target before migration"),
            Self::ActiveSessions => f.write_str("active registered sessions use this target; end them before changing installed skills"),
            Self::InvalidState => f.write_str("invalid installed, removed, or session state"),
            Self::CrossFilesystem => f.write_str("legacy state and its destination must be on the same filesystem"),
            Self::Io(step, error) => write!(f, "{step}: {error}"),
            Self::PublishedButNotSynced(error) => write!(f, "state directory moved, but final verification or sync failed: {error}"),
        }
    }
}
impl Error for MigrationError {}

fn io_step(step: &'static str) -> impl FnOnce(Errno) -> MigrationError {
    move |error| MigrationError::Io(step, error.into())
}

fn dirs() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}
fn files() -> OFlags {
    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
}

fn stat(fd: &OwnedFd) -> Result<Stat, MigrationError> {
    fs::fstat(fd).map_err(io_step("inspect migration descriptor"))
}

fn same(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

fn stable_file(a: &Stat, b: &Stat) -> bool {
    same(a, b)
        && a.st_mode == b.st_mode
        && a.st_nlink == b.st_nlink
        && a.st_size == b.st_size
        && a.st_mtime == b.st_mtime
        && a.st_mtime_nsec == b.st_mtime_nsec
}

fn state_mode(info: &Stat) -> Result<(), MigrationError> {
    if info.st_uid != geteuid().as_raw() || info.st_mode & 0o7777 != 0o700 {
        return Err(MigrationError::PrivateState);
    }
    Ok(())
}

fn lock_mode(info: &Stat) -> Result<(), MigrationError> {
    if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile
        || info.st_nlink != 1
        || info.st_uid != geteuid().as_raw()
        || info.st_mode & 0o077 != 0
    {
        return Err(MigrationError::InvalidLock);
    }
    Ok(())
}

fn open_at(
    parent: &OwnedFd,
    leaf: &OsStr,
    shown: &Path,
) -> Result<Option<OwnedFd>, MigrationError> {
    match fs::openat(parent, leaf, dirs(), Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => Err(MigrationError::InvalidPath(shown.to_owned())),
        Err(error) => Err(io_step("open migration directory")(error)),
    }
}

fn walk(path: &Path) -> Result<Option<OwnedFd>, MigrationError> {
    let mut at = fs::open("/", dirs(), Mode::empty()).map_err(io_step("open filesystem root"))?;
    let mut shown = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(leaf) => {
                shown.push(leaf);
                let Some(next) = open_at(&at, leaf, &shown)? else {
                    return Ok(None);
                };
                at = next;
            }
            _ => return Err(MigrationError::InvalidTarget),
        }
    }
    Ok(Some(at))
}

fn lexical(path: &Path) -> Result<PathBuf, MigrationError> {
    if path.as_os_str().is_empty() {
        return Err(MigrationError::InvalidTarget);
    }
    let raw = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()
            .map_err(|e| MigrationError::Io("read current directory", e))?
            .join(path)
    };
    let mut absolute = PathBuf::from("/");
    for component in raw.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(leaf) => {
                if leaf.as_bytes() == b".skillstore" || leaf.as_bytes().starts_with(b".skillstore-")
                {
                    return Err(MigrationError::InvalidTarget);
                }
                absolute.push(leaf);
            }
            _ => return Err(MigrationError::InvalidTarget),
        }
    }
    if absolute.file_name().is_none() {
        return Err(MigrationError::InvalidTarget);
    }
    Ok(absolute)
}

struct Binding {
    target_path: PathBuf,
    external_path: PathBuf,
    parent: OwnedFd,
    target: OwnedFd,
}

impl Binding {
    fn open(path: &Path) -> Result<Self, MigrationError> {
        let target_path = lexical(path)?;
        let parent = walk(target_path.parent().ok_or(MigrationError::InvalidTarget)?)?
            .ok_or(MigrationError::NoState)?;
        let leaf = target_path
            .file_name()
            .ok_or(MigrationError::InvalidTarget)?;
        let mut external = OsString::from(".skillstore-");
        external.push(leaf);
        let external_path = target_path.with_file_name(external);
        let target = open_at(&parent, leaf, &target_path)?.ok_or(MigrationError::NoState)?;
        Ok(Self {
            target_path,
            external_path,
            parent,
            target,
        })
    }

    fn external_name(&self) -> &OsStr {
        self.external_path.file_name().expect("external leaf")
    }

    fn locate(&self) -> Result<(bool, OwnedFd), MigrationError> {
        let legacy = open_at(
            &self.target,
            OsStr::new(LEGACY),
            &self.target_path.join(LEGACY),
        )?;
        let external = open_at(&self.parent, self.external_name(), &self.external_path)?;
        match (legacy, external) {
            (Some(_), Some(_)) => Err(MigrationError::BothStates),
            (Some(state), None) => Ok((true, state)),
            (None, Some(state)) => Ok((false, state)),
            (None, None) => Err(MigrationError::NoState),
        }
    }

    fn verify(&self, legacy: bool, state: &OwnedFd, lock: &OwnedFd) -> Result<(), MigrationError> {
        let current = Self::open(&self.target_path)?;
        if !same(&stat(&self.parent)?, &stat(&current.parent)?)
            || !same(&stat(&self.target)?, &stat(&current.target)?)
        {
            return Err(MigrationError::Moved);
        }
        let (found_legacy, found) = current.locate()?;
        let info = stat(&found)?;
        if found_legacy != legacy || !same(&stat(state)?, &info) {
            return Err(MigrationError::Moved);
        }
        state_mode(&info)?;
        let bound_lock = fs::statat(state, "lock", AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
            if e == Errno::NOENT {
                MigrationError::Moved
            } else {
                io_step("inspect bound migration lock")(e)
            }
        })?;
        lock_mode(&bound_lock)?;
        if !same(&stat(lock)?, &bound_lock) {
            return Err(MigrationError::Moved);
        }
        Ok(())
    }
}

fn no_pending(state: &OwnedFd) -> Result<(), MigrationError> {
    match fs::statat(state, "transaction.json", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Err(MigrationError::Pending),
        Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(io_step("inspect installation transaction")(error)),
    }
}

struct State(Map<String, Value>);

impl<'de> Deserialize<'de> for State {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct StateVisitor;
        impl<'de> Visitor<'de> for StateVisitor {
            type Value = State;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("installation state with unique top-level keys")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<State, A::Error> {
                let mut values = Map::new();
                while let Some((key, value)) = map.next_entry()? {
                    if values.insert(key, value).is_some() {
                        return Err(A::Error::custom("duplicate state key"));
                    }
                }
                Ok(State(values))
            }
        }
        d.deserialize_map(StateVisitor)
    }
}

fn verify_idle(state: &OwnedFd) -> Result<(), MigrationError> {
    let fd = match fs::openat(state, "state.json", files(), Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(()),
        Err(Errno::LOOP) => return Err(MigrationError::InvalidState),
        Err(error) => return Err(io_step("open installation state record")(error)),
    };
    let before = stat(&fd)?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
        || before.st_nlink != 1
        || !u64::try_from(before.st_size).is_ok_and(|n| n <= MAX_STATE)
    {
        return Err(MigrationError::InvalidState);
    }
    let file = File::from(fd);
    let mut bytes = Vec::new();
    (&file)
        .take(before.st_size as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| MigrationError::Io("read installation state record", error))?;
    let now = fs::fstat(&file).map_err(io_step("reinspect open installation state"))?;
    let bound = fs::statat(state, "state.json", AtFlags::SYMLINK_NOFOLLOW)
        .map_err(io_step("reinspect installation state path"))?;
    if bytes.len() as u64 != before.st_size as u64
        || !stable_file(&before, &now)
        || !stable_file(&before, &bound)
    {
        return Err(MigrationError::Moved);
    }
    let State(data) = serde_json::from_slice(&bytes).map_err(|_| MigrationError::InvalidState)?;
    let installed = data
        .get("installed")
        .and_then(Value::as_object)
        .ok_or(MigrationError::InvalidState)?;
    let sessions = data
        .get("sessions")
        .and_then(Value::as_object)
        .ok_or(MigrationError::InvalidState)?;
    if let Some(removed) = data.get("removed") {
        let removed = removed.as_object().ok_or(MigrationError::InvalidState)?;
        if installed.keys().any(|name| removed.contains_key(name)) {
            return Err(MigrationError::InvalidState);
        }
    }
    if !sessions.is_empty() {
        return Err(MigrationError::ActiveSessions);
    }
    Ok(())
}

fn renamable(info: &Stat) -> bool {
    info.st_uid == geteuid().as_raw() && info.st_mode & 0o022 == 0
}

/// Move an existing legacy state sibling. Never creates state or lock files,
/// changes receipts or starts services. Already-external state is verified
/// and re-synced as a no-op.
pub fn migrate_state(path: impl AsRef<Path>) -> Result<Migration, MigrationError> {
    let binding = Binding::open(path.as_ref())?;
    let (legacy, state) = binding.locate()?;
    let state_info = stat(&state)?;
    state_mode(&state_info)?;
    let lock = match fs::openat(&state, "lock", files(), Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::LOOP) => return Err(MigrationError::InvalidLock),
        Err(error) => return Err(io_step("open existing migration lock")(error)),
    };
    lock_mode(&stat(&lock)?)?;
    let lock = match crate::platform::FlockGuard::acquire(
        lock,
        FlockOperation::NonBlockingLockExclusive,
    ) {
        Ok(guard) => guard,
        Err(Errno::AGAIN) => return Err(MigrationError::Busy),
        Err(error) => return Err(io_step("take migration lock")(error)),
    };
    binding.verify(legacy, &state, &lock)?;
    no_pending(&state)?;
    verify_idle(&state)?;
    if legacy {
        let parent_info = stat(&binding.parent)?;
        let target_info = stat(&binding.target)?;
        if state_info.st_dev != parent_info.st_dev || state_info.st_dev != target_info.st_dev {
            return Err(MigrationError::CrossFilesystem);
        }
        if !renamable(&parent_info) || !renamable(&target_info) {
            return Err(MigrationError::UnsafeParent);
        }
        binding.verify(true, &state, &lock)?;
        no_pending(&state)?;
        match crate::platform::rename_directory_noreplace(
            &binding.target,
            LEGACY,
            &binding.parent,
            binding.external_name(),
        ) {
            Ok(()) => {}
            Err(Errno::EXIST) => return Err(MigrationError::BothStates),
            Err(error) => return Err(io_step("publish external state without replacing")(error)),
        }
    }
    let verified = (|| {
        binding.verify(false, &state, &lock)?;
        fs::fsync(&state).map_err(io_step("sync migrated state"))?;
        fs::fsync(&binding.target).map_err(io_step("sync skills target"))?;
        fs::fsync(&binding.parent).map_err(io_step("sync state parent"))?;
        Ok::<_, MigrationError>(())
    })();
    if let Err(error) = verified {
        return Err(if legacy {
            MigrationError::PublishedButNotSynced(Box::new(error))
        } else {
            error
        });
    }
    Ok(Migration {
        target: binding.target_path,
        state: binding.external_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs as stdfs,
        os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    };

    const PYTHON_STATE: &str = "{\n  \"installed\": {\n    \"demo\": {\n      \"digest\": \"sha256:cfafaee5eb8a5c0de376078acbda9579cde8e2613413c9aa9dcce708712f8f05\",\n      \"history\": [],\n      \"installed_at\": \"2026-12-16T18:00:00Z\",\n      \"name\": \"demo\",\n      \"provenance\": {\n        \"origin\": \"fixture\"\n      },\n      \"review\": {\n        \"decision\": \"approve\"\n      },\n      \"store\": \"fixture\",\n      \"version\": \"1.0.0\"\n    }\n  },\n  \"sessions\": {}\n}\n";

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let parent = stdfs::canonicalize(dir.path()).unwrap();
        let target = parent.join("skills");
        stdfs::create_dir(&target).unwrap();
        let legacy = target.join(LEGACY);
        stdfs::create_dir(&legacy).unwrap();
        stdfs::set_permissions(&legacy, stdfs::Permissions::from_mode(0o700)).unwrap();
        stdfs::write(legacy.join("lock"), b"").unwrap();
        stdfs::set_permissions(legacy.join("lock"), stdfs::Permissions::from_mode(0o600)).unwrap();
        stdfs::write(legacy.join("state.json"), PYTHON_STATE).unwrap();
        stdfs::create_dir(target.join("demo")).unwrap();
        stdfs::write(
            target.join("demo/SKILL.md"),
            b"---\nname: demo\ndescription: Plain fixture\n---\nHello.\n",
        )
        .unwrap();
        (dir, target, legacy)
    }

    #[test]
    fn moves_python_receipt_and_exact_lock_once() {
        let (_dir, target, legacy) = fixture();
        let inode = stdfs::metadata(legacy.join("lock")).unwrap().ino();
        let payload = stdfs::read(target.join("demo/SKILL.md")).unwrap();
        let first = migrate_state(&target).unwrap();
        assert_eq!(first.state.file_name().unwrap(), ".skillstore-skills");
        assert!(!legacy.exists());
        assert_eq!(
            stdfs::metadata(first.state.join("lock")).unwrap().ino(),
            inode
        );
        assert_eq!(
            stdfs::read_to_string(first.state.join("state.json")).unwrap(),
            PYTHON_STATE
        );
        assert_eq!(stdfs::read(target.join("demo/SKILL.md")).unwrap(), payload);
        assert_eq!(migrate_state(&target).unwrap(), first);
    }

    #[test]
    fn refuses_pending_active_other_state_and_target_absence() {
        let (_dir, target, legacy) = fixture();
        assert!(matches!(
            migrate_state(target.with_file_name("absent")),
            Err(MigrationError::NoState)
        ));
        let journal = legacy.join("transaction.json");
        stdfs::write(&journal, b"not replayed").unwrap();
        assert!(matches!(
            migrate_state(&target),
            Err(MigrationError::Pending)
        ));
        assert_eq!(stdfs::read(&journal).unwrap(), b"not replayed");
        stdfs::remove_file(journal).unwrap();
        let mut active: Value = serde_json::from_str(PYTHON_STATE).unwrap();
        active["sessions"]["fixture"] = true.into();
        stdfs::write(legacy.join("state.json"), active.to_string()).unwrap();
        assert!(matches!(
            migrate_state(&target),
            Err(MigrationError::ActiveSessions)
        ));
        stdfs::write(legacy.join("state.json"), PYTHON_STATE).unwrap();
        let external = target.with_file_name(".skillstore-skills");
        stdfs::create_dir(&external).unwrap();
        assert!(matches!(
            migrate_state(&target),
            Err(MigrationError::BothStates)
        ));
        stdfs::remove_dir(&external).unwrap();
        symlink("unrelated", &external).unwrap();
        assert!(matches!(
            migrate_state(&target),
            Err(MigrationError::InvalidPath(_))
        ));
        assert_eq!(stdfs::read_link(&external).unwrap(), Path::new("unrelated"));
        assert_eq!(
            stdfs::read_to_string(legacy.join("state.json")).unwrap(),
            PYTHON_STATE
        );
    }
}
