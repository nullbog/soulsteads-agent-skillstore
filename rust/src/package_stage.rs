//! Stage an in-memory package tree in an unpublished Linux directory.
//!
//! The caller owns the supplied parent descriptor and eventual publication.
//! No existing destination is opened for writing or replaced. A successful
//! stage (including its name in the parent) has been synced.

use crate::package::{Tree, MAX_FILES, MAX_FILE_BYTES, MAX_TOTAL_BYTES};
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self, AtFlags, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use std::{collections::BTreeSet, error::Error, fmt, fs::File, io::Write};

#[derive(Debug)]
pub enum StageError {
    InvalidPath(String),
    OverlappingPath(String),
    LimitsExceeded,
    UnsafeParent,
    AlreadyExists,
    Io(&'static str, std::io::Error),
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(path) => write!(f, "unsafe path in package stage: {path:?}"),
            Self::OverlappingPath(path) => {
                write!(f, "package file also serves as a directory: {path:?}")
            }
            Self::LimitsExceeded => f.write_str("package exceeds file count or size limits"),
            Self::UnsafeParent => f.write_str(
                "package staging parent must be owned by you and not writable by other users",
            ),
            Self::AlreadyExists => {
                f.write_str("package staging name already exists; nothing was replaced")
            }
            Self::Io(step, error) => write!(f, "could not {step}: {error}"),
        }
    }
}

impl Error for StageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(_, error) => Some(error),
            _ => None,
        }
    }
}

const PRIVATE: Mode = Mode::from_bits_retain(0o700);
const STANDARD_FILE: Mode = Mode::from_bits_retain(0o644);
const EXECUTABLE_FILE: Mode = Mode::from_bits_retain(0o755);

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW
}

fn io_step(step: &'static str) -> impl FnOnce(Errno) -> StageError {
    move |e| StageError::Io(step, e.into())
}

fn valid_component(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.chars().any(|c| c < ' ')
}

fn check_tree(files: &Tree) -> Result<BTreeSet<&str>, StageError> {
    if files.len() > MAX_FILES {
        return Err(StageError::LimitsExceeded);
    }
    let mut total = 0;
    let mut dirs = BTreeSet::new();
    for (path, file) in files {
        if !path.split('/').all(valid_component) {
            return Err(StageError::InvalidPath(path.clone()));
        }
        if path.bytes().filter(|byte| *byte == b'/').count() > crate::package_tree::MAX_DEPTH
            || file.content.len() > MAX_FILE_BYTES
        {
            return Err(StageError::LimitsExceeded);
        }
        total += file.content.len();
        if total > MAX_TOTAL_BYTES {
            return Err(StageError::LimitsExceeded);
        }
        for (i, _) in path.match_indices('/') {
            let prefix = &path[..i];
            if files.contains_key(prefix) {
                return Err(StageError::OverlappingPath(prefix.to_owned()));
            }
            dirs.insert(prefix);
        }
    }
    Ok(dirs)
}

fn open_relative(root: &impl AsFd, relative: &str) -> rustix::io::Result<OwnedFd> {
    let mut at = fs::openat(root, ".", directory_flags(), Mode::empty())?;
    if !relative.is_empty() {
        for part in relative.split('/') {
            at = fs::openat(&at, part, directory_flags(), Mode::empty())?;
        }
    }
    Ok(at)
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn cleanup(parent: &impl AsFd, name: &str, stage: &OwnedFd, paths: &[(&str, AtFlags)]) {
    // Only remove the known entries this invocation created. Never recurse
    // over unexpected contents and never follow a symlink during cleanup.
    for &(path, kind) in paths.iter().rev() {
        let (subdir, leaf) = split(path);
        if let Ok(dir) = open_relative(stage, subdir) {
            let _ = fs::unlinkat(dir, leaf, kind);
        }
    }
    if let (Ok(opened), Ok(current)) = (
        fs::fstat(stage),
        fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW),
    ) {
        if opened.st_dev == current.st_dev && opened.st_ino == current.st_ino {
            let _ = fs::unlinkat(parent, name, AtFlags::REMOVEDIR);
            let _ = fs::fsync(parent);
        }
    }
}

/// Create and sync a new private package directory relative to a caller-owned
/// parent. Supporting subdirectories stay private; file modes exactly match
/// Python's `write_tree_at`. Paths are traversed component-by-component so the
/// combined path may exceed PATH_MAX. No registry metadata or publication.
pub fn stage_package(
    parent: &impl AsFd,
    stage_name: &str,
    files: &Tree,
) -> Result<OwnedFd, StageError> {
    if !valid_component(stage_name) {
        return Err(StageError::InvalidPath(stage_name.to_owned()));
    }
    let dirs = check_tree(files)?;
    let owner = fs::fstat(parent).map_err(io_step("inspect staging parent"))?;
    if owner.st_uid != geteuid().as_raw() || owner.st_mode & 0o022 != 0 {
        return Err(StageError::UnsafeParent);
    }
    match fs::mkdirat(parent, stage_name, PRIVATE) {
        Ok(()) => {}
        Err(Errno::EXIST) => return Err(StageError::AlreadyExists),
        Err(error) => return Err(io_step("create new package stage")(error)),
    }
    let stage = match fs::openat(parent, stage_name, directory_flags(), Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => {
            let _ = fs::unlinkat(parent, stage_name, AtFlags::REMOVEDIR);
            return Err(io_step("open new package stage")(e));
        }
    };
    let mut created = Vec::new();
    let result = (|| {
        fs::fchmod(&stage, PRIVATE).map_err(io_step("set package stage permissions"))?;
        for path in dirs {
            let (relative, leaf) = split(path);
            let dir = open_relative(&stage, relative).map_err(io_step("open package directory"))?;
            fs::mkdirat(&dir, leaf, PRIVATE).map_err(io_step("create package directory"))?;
            created.push((path, AtFlags::REMOVEDIR));
            let child = fs::openat(&dir, leaf, directory_flags(), Mode::empty())
                .map_err(io_step("open newly staged directory"))?;
            fs::fchmod(&child, PRIVATE).map_err(io_step("set staged directory permissions"))?;
            fs::fsync(child).map_err(io_step("sync newly staged directory"))?;
            fs::fsync(dir).map_err(io_step("sync package parent directory"))?;
        }
        for (path, entry) in files {
            let (relative, leaf) = split(path);
            let dir =
                open_relative(&stage, relative).map_err(io_step("open staged file directory"))?;
            let mode = if entry.executable {
                EXECUTABLE_FILE
            } else {
                STANDARD_FILE
            };
            let fd = fs::openat(
                &dir,
                leaf,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                mode,
            )
            .map_err(io_step("exclusively create staged file"))?;
            created.push((path.as_str(), AtFlags::empty()));
            let mut output = File::from(fd);
            output
                .write_all(&entry.content)
                .map_err(|e| StageError::Io("write staged file", e))?;
            fs::fchmod(&output, mode).map_err(io_step("set exact staged file permissions"))?;
            output
                .sync_all()
                .map_err(|e| StageError::Io("sync staged file", e))?;
            fs::fsync(dir).map_err(io_step("sync staged file directory"))?;
        }
        fs::fsync(&stage).map_err(io_step("sync package stage"))?;
        fs::fsync(parent).map_err(io_step("sync package staging parent"))?;
        Ok(())
    })();
    if let Err(error) = result {
        cleanup(parent, stage_name, &stage, &created);
        return Err(error);
    }
    Ok(stage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::File as PackageFile;
    use std::{
        fs as stdfs,
        io::Read,
        os::unix::{fs::symlink, fs::PermissionsExt},
    };

    fn file(content: &[u8], executable: bool) -> PackageFile {
        PackageFile {
            content: content.to_vec(),
            executable,
        }
    }

    #[test]
    fn writes_exact_modes_and_traverses_long_paths_by_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let parent = File::open(dir.path()).unwrap();
        let long = (0..22)
            .map(|n| format!("{n:02}{}", "d".repeat(190)))
            .collect::<Vec<_>>()
            .join("/");
        assert!(long.len() > 4096);
        let files = Tree::from([
            ("SKILL.md".into(), file(b"plain\n", false)),
            (format!("{long}/helper"), file(b"not executed\n", true)),
        ]);
        let stage = stage_package(&parent, "stage", &files).unwrap();
        let top = dir.path().join("stage");
        assert_eq!(
            stdfs::metadata(&top).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let plain = top.join("SKILL.md");
        assert_eq!(stdfs::read(&plain).unwrap(), b"plain\n");
        assert_eq!(
            stdfs::metadata(plain).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let nested = open_relative(&stage, &long).unwrap();
        let fd = fs::openat(
            nested,
            "helper",
            OFlags::RDONLY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .unwrap();
        let mut helper = File::from(fd);
        let mut bytes = Vec::new();
        helper.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"not executed\n");
        assert_eq!(
            helper.metadata().unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn leaves_existing_directory_and_link_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let parent = File::open(dir.path()).unwrap();
        stdfs::create_dir(dir.path().join("existing")).unwrap();
        symlink("existing", dir.path().join("link")).unwrap();
        let files = Tree::from([("SKILL.md".into(), file(b"plain", false))]);
        for target in ["existing", "link"] {
            assert!(matches!(
                stage_package(&parent, target, &files),
                Err(StageError::AlreadyExists)
            ));
        }
        assert!(stdfs::read_dir(dir.path().join("existing"))
            .unwrap()
            .next()
            .is_none());
        assert_eq!(
            stdfs::read_link(dir.path().join("link")).unwrap(),
            std::path::Path::new("existing")
        );
    }

    #[test]
    fn does_not_leave_partial_staging_after_failed_file_write() {
        let dir = tempfile::tempdir().unwrap();
        let parent = File::open(dir.path()).unwrap();
        let files = Tree::from([
            ("SKILL.md".into(), file(b"plain", false)),
            (
                format!("attached/{}", "x".repeat(300)),
                file(b"too long", false),
            ),
        ]);
        assert!(matches!(
            stage_package(&parent, "test-stage", &files),
            Err(StageError::Io(_, _))
        ));
        assert!(stdfs::read_dir(dir.path()).unwrap().next().is_none());
    }
}
