//! Linux-only target layout and locking for the experimental Rust installer.
//!
//! This layer never reads or updates installed skill trees, receipts or
//! deployment transactions. Legacy embedded state is identified and refused;
//! pending transactions must be handled by the authoritative implementation.

use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, Stat},
    io::Errno,
    process::geteuid,
};
use std::{
    error::Error,
    ffi::{OsStr, OsString},
    fmt,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

#[derive(Debug)]
pub enum LayoutError {
    InvalidTarget,
    UnsafeParent,
    MissingTarget,
    LegacyState,
    BothStates,
    PrivateStateRequired,
    InvalidPath(PathBuf),
    InvalidLock,
    Busy,
    Moved,
    CrossFilesystem,
    PendingTransaction,
    Io(&'static str, std::io::Error),
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTarget => f.write_str("invalid target: root, '..', and Skillstore state paths are reserved"),
            Self::UnsafeParent => f.write_str("creating Skillstore state requires an existing caller-owned parent not writable by other users"),
            Self::MissingTarget => f.write_str("skills target is missing while installation state exists"),
            Self::LegacyState => f.write_str("this Rust installer requires external state; use Python migrate-state first"),
            Self::BothStates => f.write_str("both legacy and external Skillstore state exist; inspect before proceeding"),
            Self::PrivateStateRequired => f.write_str("Skillstore state directory must be owned by the caller with mode 0700"),
            Self::InvalidPath(path) => write!(f, "installation paths cannot contain symlinks or non-directories: {}", path.display()),
            Self::InvalidLock => f.write_str("invalid or missing Skillstore lock file"),
            Self::Busy => f.write_str("installation is busy; retry after the writer finishes"),
            Self::Moved => f.write_str("Skillstore target, state, or lock moved while opening it; retry"),
            Self::CrossFilesystem => f.write_str("skills and Skillstore state must be on the same filesystem"),
            Self::PendingTransaction => f.write_str("pending installation transaction; use Python status to recover it"),
            Self::Io(step, error) => write!(f, "{step}: {error}"),
        }
    }
}

impl Error for LayoutError {}

const PRIVATE_DIR: Mode = Mode::from_bits_retain(0o700);
const PRIVATE_FILE: Mode = Mode::from_bits_retain(0o600);
const TARGET_DIR: Mode = Mode::from_bits_retain(0o755);

fn io_step(step: &'static str) -> impl FnOnce(Errno) -> LayoutError {
    move |error| LayoutError::Io(step, error.into())
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn descriptor_id(fd: &OwnedFd) -> Result<Identity, LayoutError> {
    fs::fstat(fd)
        .map(|stat| Identity::from(&stat))
        .map_err(io_step("inspect installation descriptor"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
}

impl From<&Stat> for Identity {
    fn from(stat: &Stat) -> Self {
        Self {
            dev: stat.st_dev as u64,
            ino: stat.st_ino as u64,
        }
    }
}

fn directory_at(
    parent: &OwnedFd,
    leaf: &OsStr,
    path: &Path,
) -> Result<Option<OwnedFd>, LayoutError> {
    match fs::openat(parent, leaf, dir_flags(), Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::NOTDIR | Errno::LOOP) => Err(LayoutError::InvalidPath(path.to_owned())),
        Err(error) => Err(io_step("open installation directory")(error)),
    }
}

fn open_parent(path: &Path) -> Result<OwnedFd, LayoutError> {
    let mut at =
        fs::open("/", dir_flags(), Mode::empty()).map_err(io_step("open filesystem root"))?;
    let mut resolved = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(segment) => {
                resolved.push(segment);
                at = directory_at(&at, segment, &resolved)?.ok_or_else(|| {
                    LayoutError::Io(
                        "open existing installation parent",
                        std::io::Error::from(std::io::ErrorKind::NotFound),
                    )
                })?;
            }
            _ => return Err(LayoutError::InvalidTarget),
        }
    }
    Ok(at)
}

#[derive(Debug)]
pub struct InstallationLayout {
    target_path: PathBuf,
    metadata_path: PathBuf,
    legacy_path: PathBuf,
}

impl InstallationLayout {
    /// Resolve a target without modifying the filesystem. No tilde expansion
    /// or scanning of alternate state paths; the parent must already exist.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LayoutError> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(LayoutError::InvalidTarget);
        }
        let raw = if path.is_absolute() {
            path.to_owned()
        } else {
            std::env::current_dir()
                .map_err(|e| LayoutError::Io("read current directory", e))?
                .join(path)
        };
        let mut normalized = PathBuf::from("/");
        for part in raw.components() {
            match part {
                Component::RootDir => {}
                Component::Normal(leaf) => {
                    let bytes = leaf.as_bytes();
                    if bytes == b".skillstore" || bytes.starts_with(b".skillstore-") {
                        return Err(LayoutError::InvalidTarget);
                    }
                    normalized.push(leaf);
                }
                _ => return Err(LayoutError::InvalidTarget),
            }
        }
        let target_name = normalized.file_name().ok_or(LayoutError::InvalidTarget)?;
        let mut metadata_name = OsString::from(".skillstore-");
        metadata_name.push(target_name);
        let layout = Self {
            metadata_path: normalized.with_file_name(metadata_name),
            legacy_path: normalized.join(".skillstore"),
            target_path: normalized,
        };
        let parent = open_parent(layout.parent_path())?;
        layout.scan(&parent)?;
        Ok(layout)
    }

    pub fn target_path(&self) -> &Path {
        &self.target_path
    }
    pub fn metadata_path(&self) -> &Path {
        &self.metadata_path
    }
    pub fn legacy_path(&self) -> &Path {
        &self.legacy_path
    }

    fn parent_path(&self) -> &Path {
        self.target_path.parent().expect("validated nonroot path")
    }

    fn target_name(&self) -> &OsStr {
        self.target_path.file_name().expect("validated target")
    }
    fn meta_name(&self) -> &OsStr {
        self.metadata_path
            .file_name()
            .expect("validated metadata name")
    }

    fn scan(&self, parent: &OwnedFd) -> Result<(Option<OwnedFd>, Option<OwnedFd>), LayoutError> {
        let target = directory_at(parent, self.target_name(), &self.target_path)?;
        let legacy = match target.as_ref() {
            Some(root) => directory_at(root, OsStr::new(".skillstore"), &self.legacy_path)?,
            None => None,
        };
        let external = directory_at(parent, self.meta_name(), &self.metadata_path)?;
        if legacy.is_some() && external.is_some() {
            return Err(LayoutError::BothStates);
        }
        if let Some(state) = legacy.as_ref().or(external.as_ref()) {
            let stat = fs::fstat(state).map_err(io_step("inspect installation state"))?;
            if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o7777 != 0o700 {
                return Err(LayoutError::PrivateStateRequired);
            }
        }
        if legacy.is_some() {
            return Err(LayoutError::LegacyState);
        }
        if let (Some(target), Some(external)) = (&target, &external) {
            if descriptor_id(target)?.dev != descriptor_id(external)?.dev {
                return Err(LayoutError::CrossFilesystem);
            }
        }
        Ok((target, external))
    }

    /// Open the private sibling and retain an exclusive nonblocking lock.
    /// With `create`, may create only the empty target, sibling and lock file.
    /// Never replays pending transactions or creates ancestor directories.
    pub fn lock(&self, create: bool) -> Result<Option<LockedLayout>, LayoutError> {
        self.lock_impl(create, false)
    }

    /// Acquire the same lock for the recovery engine without inspecting or
    /// replaying transaction.json. Caller owns all recovery validation.
    pub fn lock_for_recovery(&self, create: bool) -> Result<Option<LockedLayout>, LayoutError> {
        self.lock_impl(create, true)
    }

    fn lock_impl(
        &self,
        create: bool,
        allow_pending: bool,
    ) -> Result<Option<LockedLayout>, LayoutError> {
        let parent = open_parent(self.parent_path())?;
        let (mut target, mut metadata) = self.scan(&parent)?;
        if metadata.is_none() {
            if !create {
                return Ok(None);
            }
            require_owned_parent(&parent)?;
            if target.is_none() {
                create_dir(&parent, self.target_name(), TARGET_DIR)?;
            }
            let made = create_dir(&parent, self.meta_name(), PRIVATE_DIR)?;
            if made {
                let state = directory_at(&parent, self.meta_name(), &self.metadata_path)?
                    .ok_or(LayoutError::Moved)?;
                fs::fchmod(&state, PRIVATE_DIR)
                    .map_err(io_step("set external state directory permissions"))?;
                fs::fsync(&state).map_err(io_step("sync external state directory"))?;
                fs::fsync(&parent).map_err(io_step("sync installation parent"))?;
            }
            (target, metadata) = self.scan(&parent)?;
        }
        let target = target.ok_or(LayoutError::MissingTarget)?;
        let metadata = metadata.ok_or(LayoutError::Moved)?;
        if !allow_pending {
            reject_pending(&metadata)?;
        }
        let lock = open_lock(&metadata, create)?;
        let lock = match crate::platform::FlockGuard::acquire(
            lock,
            FlockOperation::NonBlockingLockExclusive,
        ) {
            Ok(guard) => guard,
            Err(Errno::AGAIN) => return Err(LayoutError::Busy),
            Err(error) => return Err(io_step("take exclusive Skillstore lock")(error)),
        };
        let guard = LockedLayout {
            layout: Self {
                target_path: self.target_path.clone(),
                metadata_path: self.metadata_path.clone(),
                legacy_path: self.legacy_path.clone(),
            },
            parent,
            target,
            metadata,
            lock,
        };
        guard.recheck()?;
        if !allow_pending {
            reject_pending(&guard.metadata)?;
        }
        Ok(Some(guard))
    }
}

fn require_owned_parent(parent: &OwnedFd) -> Result<(), LayoutError> {
    let stat = fs::fstat(parent).map_err(io_step("inspect installation parent"))?;
    if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o022 != 0 {
        return Err(LayoutError::UnsafeParent);
    }
    Ok(())
}

fn create_dir(parent: &OwnedFd, name: &OsStr, mode: Mode) -> Result<bool, LayoutError> {
    match fs::mkdirat(parent, name, mode) {
        Ok(()) => Ok(true),
        Err(Errno::EXIST) => Ok(false),
        Err(error) => Err(io_step("create installation directory")(error)),
    }
}

fn reject_pending(meta: &OwnedFd) -> Result<(), LayoutError> {
    match fs::statat(meta, "transaction.json", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Err(LayoutError::PendingTransaction),
        Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(io_step("check pending installation transaction")(error)),
    }
}

fn check_lock(stat: &Stat) -> Result<(), LayoutError> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_nlink != 1
        || stat.st_uid != geteuid().as_raw()
        || stat.st_mode & 0o077 != 0
    {
        return Err(LayoutError::InvalidLock);
    }
    Ok(())
}

fn open_lock(meta: &OwnedFd, create: bool) -> Result<OwnedFd, LayoutError> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let lock = match fs::openat(meta, "lock", flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) if create => {
            match fs::openat(
                meta,
                "lock",
                flags | OFlags::CREATE | OFlags::EXCL,
                PRIVATE_FILE,
            ) {
                Ok(fd) => {
                    fs::fchmod(&fd, PRIVATE_FILE)
                        .map_err(io_step("set installation lock permissions"))?;
                    fs::fsync(&fd).map_err(io_step("sync installation lock"))?;
                    fs::fsync(meta).map_err(io_step("sync lock directory"))?;
                    fd
                }
                Err(Errno::EXIST) => fs::openat(meta, "lock", flags, Mode::empty())
                    .map_err(io_step("open concurrently created installation lock"))?,
                Err(error) => return Err(io_step("exclusively create installation lock")(error)),
            }
        }
        Err(Errno::NOENT | Errno::LOOP) => return Err(LayoutError::InvalidLock),
        Err(error) => return Err(io_step("open installation lock")(error)),
    };
    check_lock(&fs::fstat(&lock).map_err(io_step("inspect installation lock"))?)?;
    Ok(lock)
}

/// Owns the descriptors and the lock until dropped. The caller should recheck
/// before publishing metadata or replacing a package.
#[derive(Debug)]
pub struct LockedLayout {
    layout: InstallationLayout,
    parent: OwnedFd,
    target: OwnedFd,
    metadata: OwnedFd,
    lock: crate::platform::FlockGuard<OwnedFd>,
}

impl LockedLayout {
    pub fn parent(&self) -> &OwnedFd {
        &self.parent
    }
    pub fn target(&self) -> &OwnedFd {
        &self.target
    }
    pub fn metadata(&self) -> &OwnedFd {
        &self.metadata
    }

    pub fn recheck(&self) -> Result<(), LayoutError> {
        let parent = open_parent(self.layout.parent_path())?;
        if descriptor_id(&parent)? != descriptor_id(&self.parent)? {
            return Err(LayoutError::Moved);
        }
        let (target, metadata) = self.layout.scan(&parent)?;
        let target = target.ok_or(LayoutError::Moved)?;
        let metadata = metadata.ok_or(LayoutError::Moved)?;
        if descriptor_id(&target)? != descriptor_id(&self.target)?
            || descriptor_id(&metadata)? != descriptor_id(&self.metadata)?
        {
            return Err(LayoutError::Moved);
        }
        let bound = fs::statat(&metadata, "lock", AtFlags::SYMLINK_NOFOLLOW).map_err(|error| {
            if error == Errno::NOENT {
                LayoutError::Moved
            } else {
                io_step("reinspect installation lock path")(error)
            }
        })?;
        check_lock(&bound)?;
        if Identity::from(&bound) != descriptor_id(&self.lock)? {
            return Err(LayoutError::Moved);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{symlink, PermissionsExt},
    };

    #[test]
    fn creates_private_sibling_and_holds_lock_until_drop() {
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("skills");
        let layout = InstallationLayout::open(&target).unwrap();
        assert_eq!(
            layout.metadata_path(),
            parent.path().join(".skillstore-skills")
        );
        assert_eq!(layout.legacy_path(), target.join(".skillstore"));
        assert!(layout.lock(false).unwrap().is_none());
        let guard = layout.lock(true).unwrap().unwrap();
        assert_eq!(
            fs::metadata(layout.metadata_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        guard.recheck().unwrap();
        assert!(matches!(layout.lock(false), Err(LayoutError::Busy)));
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        drop(guard);
        let guard = layout.lock(false).unwrap().unwrap();
        fs::rename(
            layout.metadata_path().join("lock"),
            layout.metadata_path().join("old-lock"),
        )
        .unwrap();
        assert!(matches!(guard.recheck(), Err(LayoutError::Moved)));
    }

    #[test]
    fn refuses_ancestor_and_sibling_symlinks_without_creating_a_target() {
        let parent = tempfile::tempdir().unwrap();
        let alias = parent.path().join("alias");
        symlink(parent.path(), &alias).unwrap();
        assert!(matches!(
            InstallationLayout::open(alias.join("skills")),
            Err(LayoutError::InvalidPath(_))
        ));
        symlink(parent.path(), parent.path().join(".skillstore-skills")).unwrap();
        let target = parent.path().join("skills");
        assert!(matches!(
            InstallationLayout::open(&target),
            Err(LayoutError::InvalidPath(_))
        ));
        assert!(!target.exists());
    }

    #[test]
    fn identifies_legacy_and_never_replays_pending_state() {
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("skills");
        fs::create_dir(&target).unwrap();
        let legacy = target.join(".skillstore");
        fs::create_dir(&legacy).unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            InstallationLayout::open(&target),
            Err(LayoutError::LegacyState)
        ));
        fs::remove_dir(legacy).unwrap();
        let layout = InstallationLayout::open(&target).unwrap();
        drop(layout.lock(true).unwrap());
        let transaction = layout.metadata_path().join("transaction.json");
        fs::write(&transaction, "intentionally unreplayed").unwrap();
        assert!(matches!(
            layout.lock(false),
            Err(LayoutError::PendingTransaction)
        ));
        assert!(layout.lock_for_recovery(false).unwrap().is_some());
        assert_eq!(
            fs::read_to_string(transaction).unwrap(),
            "intentionally unreplayed"
        );
    }
}
