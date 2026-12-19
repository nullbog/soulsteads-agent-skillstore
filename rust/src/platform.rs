//! Descriptor-relative publication and advisory lock helpers.

use rustix::{
    fs::{flock, renameat_with, FlockOperation, RenameFlags},
    io::{Errno, Result},
};
use std::{ffi::OsStr, os::fd::AsFd, os::unix::ffi::OsStrExt};

/// Unlock before closing. Even CLOEXEC descriptors can survive briefly in a
/// concurrent fork/exec, and flock is tied to the last open file description.
#[derive(Debug)]
pub(crate) struct FlockGuard<F: AsFd>(F);

impl<F: AsFd> FlockGuard<F> {
    pub(crate) fn acquire(fd: F, operation: FlockOperation) -> Result<Self> {
        flock(&fd, operation)?;
        Ok(Self(fd))
    }
}

impl<F: AsFd> std::ops::Deref for FlockGuard<F> {
    type Target = F;

    fn deref(&self) -> &F {
        &self.0
    }
}

impl<F: AsFd> Drop for FlockGuard<F> {
    fn drop(&mut self) {
        while matches!(flock(&self.0, FlockOperation::Unlock), Err(Errno::INTR)) {}
    }
}

#[cfg(target_os = "macos")]
const FLAGS: RenameFlags = RenameFlags::NOREPLACE.union(
    // RENAME_NOFOLLOW_ANY in Darwin sys/stdio.h. rustix's Apple flag
    // bitset explicitly supports externally defined flags.
    RenameFlags::from_bits_retain(0x0000_0010),
);

#[cfg(target_os = "linux")]
const FLAGS: RenameFlags = RenameFlags::NOREPLACE;

/// Move a single entry between already-opened directories without replacing
/// a different existing entry, including a dangling symlink. On case-folding
/// macOS filesystems, the kernel can allow a case-only rename of the same
/// entry; callers use distinct staging names. No fallback
/// performs a precheck followed by a replacing rename. Unsupported kernels
/// or filesystems fail with their original errno; callers still sync parent
/// directories as required by their own durability protocol.
pub(crate) fn rename_noreplace(
    source_dir: impl AsFd,
    source: impl AsRef<OsStr>,
    destination_dir: impl AsFd,
    destination: impl AsRef<OsStr>,
) -> Result<()> {
    let source = source.as_ref();
    let destination = destination.as_ref();
    for leaf in [source, destination] {
        let bytes = leaf.as_bytes();
        if matches!(bytes, b"" | b"." | b"..") || bytes.contains(&b'/') || bytes.contains(&0) {
            return Err(Errno::INVAL);
        }
    }
    renameat_with(source_dir, source, destination_dir, destination, FLAGS)
}

/// Like the single-entry helper, but require a directory at the source.
pub(crate) fn rename_directory_noreplace(
    source_dir: impl AsFd,
    source: &str,
    destination_dir: impl AsFd,
    destination: impl AsRef<OsStr>,
) -> Result<()> {
    let destination = destination.as_ref();
    if [source.as_bytes(), destination.as_bytes()]
        .iter()
        .any(|bytes| {
            matches!(*bytes, b"" | b"." | b"..") || bytes.contains(&b'/') || bytes.contains(&0)
        })
    {
        return Err(Errno::INVAL);
    }
    let source = format!("{source}/");
    renameat_with(
        source_dir,
        source.as_str(),
        destination_dir,
        destination,
        FLAGS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn explicitly_unlocks_even_if_the_file_description_is_still_open() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("lock");
        let original = fs::File::create(&path).unwrap();
        let inherited = original.try_clone().unwrap();
        let other = fs::File::open(path).unwrap();
        let guard =
            FlockGuard::acquire(original, FlockOperation::NonBlockingLockExclusive).unwrap();
        assert_eq!(
            flock(&other, FlockOperation::NonBlockingLockExclusive),
            Err(Errno::AGAIN)
        );
        drop(guard);
        let next = FlockGuard::acquire(other, FlockOperation::NonBlockingLockExclusive).unwrap();
        drop(inherited);
        drop(next);
    }

    #[test]
    fn publishes_between_parent_descriptors_and_never_replaces() {
        let root = tempfile::tempdir().unwrap();
        let left = root.path().join("left");
        let right = root.path().join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::create_dir(left.join("stage")).unwrap();
        fs::write(left.join("stage/payload"), "new").unwrap();
        fs::create_dir(right.join("release")).unwrap();
        let src = fs::File::open(&left).unwrap();
        let dst = fs::File::open(&right).unwrap();

        assert_eq!(
            rename_noreplace(&src, "stage", &dst, "release"),
            Err(Errno::EXIST)
        );
        assert!(left.join("stage/payload").exists());
        assert!(!right.join("release/payload").exists());

        fs::remove_dir(right.join("release")).unwrap();
        symlink("not-present", right.join("release")).unwrap();
        let error = rename_noreplace(&src, "stage", &dst, "release").unwrap_err();
        #[cfg(target_os = "linux")]
        assert_eq!(error, Errno::EXIST);
        #[cfg(target_os = "macos")]
        assert!(matches!(error, Errno::EXIST | Errno::LOOP));
        assert!(left.join("stage/payload").exists());
        assert_eq!(
            fs::read_link(right.join("release")).unwrap(),
            std::path::Path::new("not-present")
        );

        fs::remove_file(right.join("release")).unwrap();
        rename_noreplace(&src, "stage", &dst, "release").unwrap();
        assert_eq!(fs::read(right.join("release/payload")).unwrap(), b"new");
        assert!(!left.join("stage").exists());
    }

    #[test]
    fn refuses_non_leaf_sources_and_destinations_without_touching_state() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("stage")).unwrap();
        let parent = fs::File::open(root.path()).unwrap();
        for invalid in [
            "",
            ".",
            "..",
            "/stage",
            "./stage",
            "stage/",
            "some/name",
            "\0",
        ] {
            assert_eq!(
                rename_noreplace(&parent, invalid, &parent, "release"),
                Err(Errno::INVAL)
            );
            assert_eq!(
                rename_noreplace(&parent, "stage", &parent, invalid),
                Err(Errno::INVAL)
            );
        }
        assert!(root.path().join("stage").is_dir());
        assert!(!root.path().join("release").exists());
    }
}
